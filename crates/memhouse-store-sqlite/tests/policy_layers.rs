// SPDX-License-Identifier: Apache-2.0
//! Policy layers on an engine that can't merge them (POL-06): a tenant with a layer active is
//! refused, never served under its tenant-wide policy alone, until the layers are turned off. The
//! governance check `policy_layers_fail_closed` holds both stores to the same.

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::error::{code_of, ErrorCode};
use memhouse_core::identity::Principal;
use memhouse_core::policy::{
    CompiledPolicy, LayerChange, PolicyActivation, PolicyCommit, PolicyLayers, PolicyProposal, PolicySource, PolicySpec, PolicySpecRecord, PolicyTarget, StorePolicies, UnderCheck,
};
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

/// The store's policies, with a team's layer approved elsewhere just before this engine's commit.
struct LayerBeforeCommit {
    inner: StorePolicies,
    store: Arc<dyn Store>,
    /// Set: it happens just after this many commits instead, one by one.
    after_commits: Option<std::sync::Mutex<usize>>,
}

impl LayerBeforeCommit {
    async fn activate(&self) {
        let version = self.store.policy_propose(T, "t", &json!({ "name": "t", "scope": { "tenant": T, "team": "support" } }), "h", "eve", None).await.unwrap().version;
        assert!(self.store.policy_commit(&PolicyCommit::new(T, "team:support", LayerChange::Approve { version }, "Eve", "layers-elsewhere")).await.unwrap());
    }
}

#[async_trait::async_trait]
impl PolicySource for LayerBeforeCommit {
    async fn propose(&self, p: &PolicyProposal) -> anyhow::Result<PolicySpecRecord> {
        self.inner.propose(p).await
    }
    async fn spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.inner.spec(tenant, version).await
    }
    async fn specs(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>> {
        self.inner.specs(tenant).await
    }
    async fn commit(&self, c: &PolicyCommit) -> anyhow::Result<bool> {
        let Some(left) = &self.after_commits else {
            self.activate().await;
            return self.inner.commit(c).await;
        };
        let done = self.inner.commit(c).await?;
        let again = std::mem::replace(&mut *left.lock().unwrap(), 0);
        if again > 0 {
            *left.lock().unwrap() = again - 1;
            self.activate().await;
        }
        Ok(done)
    }
    async fn active(&self, tenant: &str) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.inner.active(tenant).await
    }
    async fn active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, PolicySpecRecord)>> {
        self.inner.active_layers_at(tenant).await
    }
    async fn history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>> {
        self.inner.history_in(tenant, layer, limit).await
    }
}

/// "No layer is active" is a condition of the commit, not only a check before it: a first layer
/// activated in between refuses the tenant's policy, which nobody compared with it.
#[tokio::test]
async fn a_first_layer_activated_meanwhile_refuses_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(16));
    store.migrate(16, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 16;
    let mut e = Engine::new(Arc::new(store), embedder, None, cfg);
    let mut versions = vec![];
    for _ in 0..3 {
        versions.push(e.store.policy_propose(T, "t", &json!({ "name": "t", "scope": { "tenant": T } }), "h", "ada", None).await.unwrap().version);
    }
    e.policy_approve(T, versions[0], "Dana").await.unwrap();
    e.policy_approve(T, versions[1], "Dana").await.unwrap();
    let plain = e.policy_source.clone();
    let racing = Arc::new(LayerBeforeCommit { inner: StorePolicies(e.store.clone()), store: e.store.clone(), after_commits: None });
    for back in [None, Some(PolicyTarget::Version(versions[0])), Some(PolicyTarget::Default)] {
        e.policy_source = racing.clone();
        let refused = match back {
            None => e.policy_approve(T, versions[2], "Dana").await,
            to => e.policy_rollback(T, to, "Dana").await,
        };
        let refused = refused.expect_err("the tenant's policy changed over a layer nobody compared it with");
        assert_eq!(code_of(&refused), ErrorCode::Conflict, "{refused:#}");
        e.policy_source = plain.clone();
        assert_eq!(e.policy_status(T).await.unwrap().active, Some(versions[1]));
        e.policy_drop_layers(T, "Dana").await.unwrap();
    }
}

/// Turning the layers off reads them once more after its last round: it reports a conflict only
/// when one is active then.
#[tokio::test]
async fn dropping_layers_succeeds_when_the_last_round_left_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(16));
    store.migrate(16, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 16;
    let mut e = Engine::new(Arc::new(store), embedder, None, cfg);
    let mut drop_while = async |activations: usize| {
        let racing = LayerBeforeCommit { inner: StorePolicies(e.store.clone()), store: e.store.clone(), after_commits: Some(activations.into()) };
        racing.activate().await;
        e.policy_source = Arc::new(racing);
        (e.policy_drop_layers(T, "Dana").await, e.store.policy_active_layers_at(T).await.unwrap().len())
    };
    let (dropped, active) = drop_while(4).await;
    assert_eq!((dropped.unwrap(), active), (vec!["team:support".to_string()], 0));
    let (refused, active) = drop_while(5).await;
    assert_eq!((code_of(&refused.unwrap_err()), active), (ErrorCode::Conflict, 1));
}

/// Layers that merge nothing: a caller runs the tenant's policy as the engine has it.
struct NoLayers;

#[async_trait::async_trait]
impl PolicyLayers for NoLayers {
    async fn policy_for(&self, engine: &Engine, tenant: &str, _: &str) -> anyhow::Result<Arc<CompiledPolicy>> {
        engine.policy_for(tenant).await
    }

    async fn check_under(&self, _: &Engine, _: &str, _: &PolicySpec) -> anyhow::Result<UnderCheck> {
        Ok(UnderCheck::default())
    }

    async fn may_manage(&self, _: &Engine, _: &Principal, _: &str, _: &[Option<&str>]) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    fn reconfigured(&self) -> Arc<dyn PolicyLayers> {
        Arc::new(NoLayers)
    }

    fn activated(&self, _: &str) {}

    fn principal_changed(&self, _: &str, _: &str) {}
}

/// Governance got stricter than the active policy. An engine without layers runs what still
/// compiles of it, one with layers the default policy, and neither runs what the other cached.
#[tokio::test]
async fn an_engine_with_layers_does_not_run_what_one_without_them_cached() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(16));
    store.migrate(16, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 16;
    let e = Engine::new(Arc::new(store), embedder, None, cfg.clone());
    let spec: PolicySpec = serde_json::from_value(json!({
        "format": 1, "name": "t", "scope": { "tenant": T }, "retention": { "episodic_days": 300 }, "write_gate": { "max_content_chars": 100 },
    }))
    .unwrap();
    let approved = e.policy_propose(T, &spec, "ada", None).await.unwrap();
    e.policy_approve(T, approved.version, "Dana").await.unwrap();

    cfg.governance.episodic_retention_days = 90;
    let plain = e.reconfigure(cfg);
    let part = plain.policy_for(T).await.unwrap();
    assert_eq!((part.policy.write_gate.max_content_chars, part.policy.retention.episodic_days), (100, 90));
    // The reference to the approved version has the hash of its record.
    assert_eq!(part.policy.spec.as_ref().unwrap().spec_hash, approved.spec_hash);

    let layered = plain.clone().with_policy_layers(Arc::new(NoLayers));
    assert!(layered.policy_for(T).await.unwrap().version.starts_with("gov-"));
    assert_eq!(plain.policy_for(T).await.unwrap().version, part.version);
}

/// The store's policies, with another of `turns` activated just after each read of the active one.
struct ActivatedMeanwhile {
    inner: StorePolicies,
    turns: std::sync::Mutex<Vec<Option<u32>>>,
    reads: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl PolicySource for ActivatedMeanwhile {
    async fn propose(&self, p: &PolicyProposal) -> anyhow::Result<PolicySpecRecord> {
        self.inner.propose(p).await
    }
    async fn spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.inner.spec(tenant, version).await
    }
    async fn specs(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>> {
        self.inner.specs(tenant).await
    }
    async fn commit(&self, c: &PolicyCommit) -> anyhow::Result<bool> {
        self.inner.commit(c).await
    }
    async fn active(&self, tenant: &str) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.inner.active(tenant).await
    }
    async fn active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, PolicySpecRecord)>> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let read = self.inner.active_layers_at(tenant).await?;
        let next = self.turns.lock().unwrap().pop();
        if let Some(version) = next {
            assert!(self.inner.commit(&PolicyCommit::new(T, "", LayerChange::Activate { version, action: "rollback".into() }, "Eve", "elsewhere")).await?);
        }
        Ok(read)
    }
    async fn history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>> {
        self.inner.history_in(tenant, layer, limit).await
    }
}

/// The status blames a version only for what that version does: an activation while it reads is
/// read again, and said when it does not come to rest. A version that does not compile is one read.
#[tokio::test]
async fn a_status_is_of_one_activation() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(16));
    store.migrate(16, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 16;
    let mut e = Engine::new(Arc::new(store), embedder, None, cfg);
    let propose = async |tenant: &str| e.store.policy_propose(T, "t", &json!({ "name": "t", "scope": { "tenant": tenant } }), "h", "ada", None).await.unwrap().version;
    let (good, bad) = (propose(T).await, propose("other").await);
    e.policy_approve(T, good, "Dana").await.unwrap();
    assert!(e.store.policy_commit(&PolicyCommit::new(T, "", LayerChange::Approve { version: bad }, "Eve", "elsewhere")).await.unwrap());

    // What is active at first, what is activated after each read, the reads and the warning.
    for (first, turns, reads, says) in [
        (Some(bad), vec![], 1, Some("does not compile here")),
        (Some(good), vec![], 1, None),
        (None, vec![Some(good)], 2, None),
        (None, vec![Some(good), None, Some(good)], 3, Some("v1 was activated while this was read")),
        (Some(good), vec![None, Some(good), None], 3, Some("the default policy was activated while this was read")),
    ] {
        assert!(e.store.policy_commit(&PolicyCommit::new(T, "", LayerChange::Activate { version: first, action: "rollback".into() }, "Eve", "elsewhere")).await.unwrap());
        let turns = turns.into_iter().rev().collect::<Vec<_>>();
        let source = Arc::new(ActivatedMeanwhile { inner: StorePolicies(e.store.clone()), turns: turns.into(), reads: 0.into() });
        e.policy_source = source.clone();
        let status = e.policy_status(T).await.unwrap();
        assert_eq!(source.reads.load(std::sync::atomic::Ordering::SeqCst), reads, "{says:?}");
        match says {
            None => {
                assert_eq!(status.warning, None);
                assert_eq!((status.active, status.running.policy.spec.and_then(|s| s.version)), (Some(good), Some(good)));
            }
            Some(s) => assert!(status.warning.as_deref().is_some_and(|w| w.contains(s)), "{s}: {:?}", status.warning),
        }
    }
}
