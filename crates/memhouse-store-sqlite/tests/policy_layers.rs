// SPDX-License-Identifier: Apache-2.0
//! Policy layers on an engine that can't merge them (POL-06): a tenant with a layer active is
//! refused, never served under its tenant-wide policy alone, until the layers are turned off. The
//! governance check `policy_layers_fail_closed` holds both stores to the same.

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::error::{code_of, ErrorCode};
use memhouse_core::policy::{LayerChange, PolicyCommit};
use memhouse_core::types::{RecallRequest, RememberRequest};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::json;
use std::sync::Arc;

const T: &str = "acme";

fn write(tenant: &str) -> RememberRequest {
    RememberRequest {
        tenant: Some(tenant.into()),
        subject: Some("customer:1".into()),
        content: "The customer's plan is called Falcon".into(),
        actor: Some("agent:bot".into()),
        wait: true,
        ..Default::default()
    }
}

/// A version stored and active in a layer, as a build that merges layers leaves it.
async fn activate(e: &Engine, scope: serde_json::Value, layer: &str) -> u32 {
    let version = e.store.policy_propose(T, "t", &json!({ "name": "t", "scope": scope }), "h", "ada", None).await.unwrap().version;
    assert!(e.store.policy_commit(&PolicyCommit::new(T, layer, LayerChange::Approve { version }, "Dana", "layers-elsewhere")).await.unwrap());
    version
}

#[tokio::test]
async fn a_tenant_with_layers_is_refused_until_they_are_off() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(16));
    store.migrate(16, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 16;
    let e = Engine::new(Arc::new(store), embedder, None, cfg);
    let ask = || RecallRequest { tenant: Some(T.into()), subject: Some("customer:1".into()), query: "Which plan?".into(), ..Default::default() };
    e.remember(write(T)).await.unwrap();

    let team = activate(&e, json!({ "tenant": T, "team": "support" }), "team:support").await;
    activate(&e, json!({ "tenant": T, "agent": "agent:bot" }), "agent:agent:bot").await;
    e.policy_activated(T);
    for refused in [e.remember(write(T)).await.map(|_| ()), e.recall(ask()).await.map(|_| ())] {
        let err = refused.expect_err("served without the restrictions of its layers");
        assert_eq!(code_of(&err), ErrorCode::Forbidden, "{err:#}");
        assert!(format!("{err:#}").contains("team:support, agent:agent:bot") && format!("{err:#}").contains("drop-layers"), "{err:#}");
    }
    // Another tenant has no layers and is served; the tenant's own policy can still be read.
    e.remember(write("other")).await.unwrap();
    assert_eq!(e.policy_status(T).await.unwrap().active, None);
    // A layer's version is not taken for the tenant's policy.
    for r in [e.policy_approve(T, team, "Dana").await, e.policy_rollback(T, Some(memhouse_core::policy::PolicyTarget::Version(team)), "Dana").await] {
        let err = format!("{:#}", r.expect_err("a team's spec ran for the whole tenant"));
        assert!(err.contains("is a spec of the team:support layer"), "{err}");
    }

    // Nor is the tenant's own policy changed by a build that can't say what that does to the layers.
    let org = e.store.policy_propose(T, "t", &json!({ "name": "t", "scope": { "tenant": T } }), "h", "ada", None).await.unwrap().version;
    for r in [e.policy_approve(T, org, "Dana").await, e.policy_rollback(T, Some(memhouse_core::policy::PolicyTarget::Default), "Dana").await] {
        assert_eq!(code_of(&r.expect_err("the tenant's policy changed over layers nobody compared it with")), ErrorCode::Forbidden);
    }

    // Only a named operator turns them off; each has its audit event, and the tenant is served.
    assert!(e.policy_drop_layers(T, " ").await.is_err());
    assert_eq!(e.policy_drop_layers(T, "Dana").await.unwrap(), ["team:support", "agent:agent:bot"]);
    assert!(e.policy_drop_layers(T, "Dana").await.unwrap().is_empty());
    let mut audited: Vec<_> = e.store.audit_log(T, 100).await.unwrap().into_iter().filter(|a| a.action == "policy.rollback").map(|a| a.detail["layer"].clone()).collect();
    audited.sort_by_key(|l| l.to_string());
    assert_eq!(audited, [json!("agent:agent:bot"), json!("team:support")]);
    assert_eq!(e.recall(ask()).await.unwrap().hits.len(), 1);
}
