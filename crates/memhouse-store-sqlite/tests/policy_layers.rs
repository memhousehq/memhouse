// SPDX-License-Identifier: Apache-2.0
//! Layered policies through the engine on the Lite store (G24, POL-06): each layer's own
//! versions and activations, what a caller under a layer is held to, what is refused, what an
//! upper layer's change overrides, and that the cache follows an activation at once. The same
//! properties run on Postgres in the governance suite (`policy2_checks.rs`).

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::identity::{Principal, PrincipalKind};
use memhouse_core::policy::{parse_spec, ConflictRule, Layer, PolicySpec, PolicyTarget};
use memhouse_core::types::{MemoryKind, RememberRequest};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::sync::Arc;

const T: &str = "acme";
const DIM: usize = 16;
const BOT: &str = "agent:support-bot";
const OTHER: &str = "agent:sales-bot";

async fn engine(dir: &std::path::Path) -> Engine {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(DIM));
    store.migrate(DIM, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    let e = Engine::new(Arc::new(store), embedder, None, cfg);
    // Two agents of the tenant; one is in the support team.
    let mut bot = Principal::new(BOT, T, PrincipalKind::Agent, "test");
    bot.team = Some("support".into());
    e.store.principal_put(&bot).await.unwrap();
    e.store.principal_put(&Principal::new(OTHER, T, PrincipalKind::Agent, "test")).await.unwrap();
    e
}

fn spec(scope: &str, extra: &str) -> PolicySpec {
    parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\n{scope}\n{extra}")).unwrap()
}

const TEAM: &str = "team = \"support\"";
const AGENT: &str = "agent = \"agent:support-bot\"";

async fn activate(e: &Engine, s: &PolicySpec) -> u32 {
    let v = e.policy_propose(T, s, "cli:ada", None).await.unwrap().version;
    e.policy_approve(T, v, "Dana").await.unwrap();
    v
}

async fn audits(e: &Engine, action: &str) -> Vec<serde_json::Value> {
    let mut all: Vec<_> = e.store.audit_log(T, 10_000).await.unwrap().into_iter().filter(|a| a.action == action).collect();
    all.sort_by_key(|a| a.id);
    all.into_iter().map(|a| a.detail).collect()
}

fn says(r: anyhow::Result<impl std::fmt::Debug>, what: &str) -> String {
    let e = format!("{:#}", r.expect_err("it was not refused"));
    assert!(e.contains(what), "{e}");
    e
}

fn write(actor: &str, kind: MemoryKind, content: &str) -> RememberRequest {
    RememberRequest {
        tenant: Some(T.into()),
        subject: Some("customer:1".into()),
        content: content.into(),
        kind: Some(kind),
        actor: Some(actor.into()),
        wait: true,
        ..Default::default()
    }
}

/// Without team or agent layers every caller runs the tenant's policy itself, whoever it is.
#[tokio::test]
async fn without_layers_nothing_changes() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let default = e.policy_for(T).await.unwrap();
    for actor in [Some(BOT), Some(OTHER), Some("cli"), None] {
        assert!(Arc::ptr_eq(&e.policy_for_actor(T, actor).await.unwrap(), &default));
    }
    activate(&e, &spec("", "[ranking]\nrecency_weight = 0.3")).await;
    let org = e.policy_for(T).await.unwrap();
    assert!(org.version.starts_with("policy-v1-") && org.policy.layers.is_empty());
    assert!(Arc::ptr_eq(&e.policy_for_actor(T, Some(BOT)).await.unwrap(), &org));
    let s = e.policy_status(T).await.unwrap();
    assert!(s.layers.is_empty() && s.layer.is_none() && s.specs.len() == 1 && s.specs[0].conflicts.is_empty());
    assert!(e.policy_conflicts(T, None).await.unwrap().conflicts.is_empty());
    // The audit events name the layer.
    assert_eq!(audits(&e, "policy.approve").await[0]["layer"], "org");
}

/// Each layer has its own versions, activations and rollback; version numbers are the tenant's.
#[tokio::test]
async fn each_layer_has_its_own_history() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let org = activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")).await;
    let team = activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000")).await;
    let agent = activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 2000")).await;
    let team2 = activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2500")).await;
    assert_eq!((org, team, agent, team2), (1, 2, 3, 4));
    let (team_layer, agent_layer) = (Layer::Team("support".into()), Layer::Agent(BOT.into()));

    // The tenant's own status is as before, and lists its layers.
    let s = e.policy_status(T).await.unwrap();
    assert_eq!((s.active, s.specs.len(), s.history.len()), (Some(1), 1, 1));
    assert_eq!(s.layers.iter().map(|l| (l.layer.as_str(), l.version)).collect::<Vec<_>>(), vec![("agent:agent:support-bot", 3), ("team:support", 4)]);
    assert_eq!(e.policy_source.active(T).await.unwrap().unwrap().version, 1);
    assert_eq!(e.policy_source.history(T, 10).await.unwrap().len(), 1);

    // A layer's status: its versions, its activations, and what its callers run under.
    let t = e.policy_status_layer(T, &team_layer).await.unwrap();
    assert_eq!((t.active, t.layer.as_deref()), (Some(4), Some("team:support")));
    assert_eq!(t.specs.iter().map(|r| r.version).collect::<Vec<_>>(), vec![2, 4]);
    assert_eq!(t.history.iter().map(|a| (a.version, a.layer.as_deref())).collect::<Vec<_>>(), vec![(Some(4), Some("team:support")), (Some(2), Some("team:support"))]);
    assert_eq!(t.running.policy.write_gate.max_content_chars, 2500);
    let a = e.policy_status_layer(T, &agent_layer).await.unwrap();
    assert_eq!((a.active, a.running.policy.write_gate.max_content_chars), (Some(3), 2000));
    assert_eq!(a.running.policy.layers.iter().map(|l| (l.layer.as_str(), l.version)).collect::<Vec<_>>(), vec![("team:support", Some(4)), ("agent:agent:support-bot", Some(3))]);
    // The tenant's policy is named by the merged one, and each activation recorded what ran.
    assert_eq!(a.running.policy.spec.as_ref().and_then(|s| s.version), Some(1));
    assert!(a.running.version.starts_with("layers-") && e.store.policy_body(&t.history[0].compiled).await.unwrap().is_some());

    // The team's layer rolls back on its own: to the version before, then to none.
    e.policy_rollback_layer(T, &team_layer, None, "Dana").await.unwrap();
    assert_eq!(e.policy_status_layer(T, &team_layer).await.unwrap().active, Some(2));
    e.policy_rollback_layer(T, &team_layer, Some(PolicyTarget::Default), "Dana").await.unwrap();
    let t = e.policy_status_layer(T, &team_layer).await.unwrap();
    assert_eq!((t.active, t.running.version.clone()), (None, e.policy_for(T).await.unwrap().version.clone()));
    assert_eq!(e.policy_status(T).await.unwrap().active, Some(1), "the tenant's policy did not move");
    assert_eq!(e.policy_status(T).await.unwrap().layers.len(), 1);
    let rollbacks = audits(&e, "policy.rollback").await;
    assert_eq!((rollbacks.len(), &rollbacks[1]["layer"], &rollbacks[1]["to"]), (2, &serde_json::json!("team:support"), &serde_json::Value::Null));
    // A version is rolled back to in its own layer only.
    says(e.policy_rollback_layer(T, &team_layer, Some(PolicyTarget::Version(3)), "Dana").await, "not found in the team:support layer");
    says(e.policy_rollback(T, Some(PolicyTarget::Version(2)), "Dana").await, "v2 not found");
    // The audit of a layer's proposal and approval names it.
    assert_eq!(
        audits(&e, "policy.propose").await.iter().map(|d| d["layer"].as_str().unwrap().to_string()).collect::<Vec<_>>(),
        vec!["org", "team:support", "agent:agent:support-bot", "team:support"]
    );
    assert_eq!(audits(&e, "policy.approve").await[2]["layer"], "agent:agent:support-bot");
}

/// A team or agent layer cannot loosen what is above it: refused, nothing stored, audited. A
/// caller under a stricter layer is held to it; the tenant's other callers are not.
#[tokio::test]
async fn a_layer_only_tightens_and_binds_its_callers() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000\n[recall]\ndenied_labels = [\"hr\"]")).await;
    for (scope, extra, path) in [
        (TEAM, "[write_gate]\nmax_content_chars = 8000", "write_gate.max_content_chars"),
        (AGENT, "[recall]\ndenied_labels = [\"legal\"]", "recall.denied_labels"),
        (AGENT, "[retention]\nepisodic_days = 7", "retention"),
    ] {
        let e1 = says(e.policy_propose(T, &spec(scope, extra), "cli:eve", None).await, path);
        assert!(e1.contains("does not compile"), "{e1}");
        let v = e.policy_check(T, &spec(scope, extra)).await.unwrap();
        assert!(!v.valid && v.compiled.is_none() && v.violations.iter().any(|x| x.path == path), "{v:?}");
    }
    assert_eq!(e.policy_source.specs(T).await.unwrap().len(), 1, "a refused proposal stores nothing");
    let rejects = audits(&e, "policy.reject").await;
    assert_eq!(rejects.len(), 3);
    assert_eq!(
        (&rejects[0]["layer"], &rejects[0]["violations"][0]["rule"], &rejects[0]["conflicts"][0]["rule"]),
        (&serde_json::json!("team:support"), &serde_json::json!("PR-1"), &serde_json::json!("refused"))
    );
    assert_eq!(rejects[2]["violations"][0]["rule"], "layer");

    // Tightening is accepted, reported with the rule that decides, and kept with the version.
    let strict = spec(AGENT, "[memory_types]\nallowed = [\"semantic\"]\n[write_gate]\nmax_content_chars = 60\n[ranking]\ndefault_k = 3");
    let checked = e.policy_check(T, &strict).await.unwrap();
    assert!(checked.valid && checked.conflicts.len() == 1);
    assert_eq!((checked.conflicts[0].rule, checked.conflicts[0].winner.as_str()), (ConflictRule::Strictest, "agent:agent:support-bot"));
    let rec = e.policy_propose(T, &strict, "cli:ada", None).await.unwrap();
    assert_eq!(rec.conflicts, checked.conflicts);
    assert_eq!(e.policy_source.spec(T, rec.version).await.unwrap().unwrap().conflicts, checked.conflicts);
    // Proposed is not active: the agent still runs the tenant's policy.
    assert!(Arc::ptr_eq(&e.policy_for_actor(T, Some(BOT)).await.unwrap(), &e.policy_for(T).await.unwrap()));
    e.policy_approve(T, rec.version, "Dana").await.unwrap();

    // The agent under the layer is held to it at once (no wait for the cache), the other is not.
    let (mine, theirs) = (e.policy_for_actor(T, Some(BOT)).await.unwrap(), e.policy_for_actor(T, Some(OTHER)).await.unwrap());
    assert_eq!((mine.policy.write_gate.max_content_chars, theirs.policy.write_gate.max_content_chars), (60, 4000));
    assert!(Arc::ptr_eq(&theirs, &e.policy_for(T).await.unwrap()));
    assert!(Arc::ptr_eq(&mine, &e.policy_for_actor(T, Some(BOT)).await.unwrap()), "the merged policy is cached");
    let long = "The customer asked for the invoice to be sent to the billing address on file each month";
    says(e.remember(write(BOT, MemoryKind::Semantic, long)).await, "the limit is 60");
    says(e.remember(write(BOT, MemoryKind::Episodic, "The customer called")).await, "not allowed by policy");
    let ok = e.remember(write(BOT, MemoryKind::Semantic, "The customer's plan is Falcon")).await.unwrap();
    let stored = e.store.get(T, ok.id).await.unwrap().unwrap();
    assert_eq!(stored.provenance.policy_version.as_deref(), Some(mine.version.as_str()), "the record names the merged policy");
    assert!(e.store.policy_body(&mine.version).await.unwrap().is_some());
    let other = e.remember(write(OTHER, MemoryKind::Semantic, long)).await.unwrap();
    assert_eq!(e.store.get(T, other.id).await.unwrap().unwrap().provenance.policy_version.as_deref(), Some(theirs.version.as_str()));
    e.remember(write(OTHER, MemoryKind::Episodic, "The customer called")).await.unwrap();

    // A rollback of the layer frees the agent again, at once.
    e.policy_rollback_layer(T, &Layer::Agent(BOT.into()), Some(PolicyTarget::Default), "Dana").await.unwrap();
    assert!(Arc::ptr_eq(&e.policy_for_actor(T, Some(BOT)).await.unwrap(), &e.policy_for(T).await.unwrap()));
}

/// A team's layer applies to the principals of the team, and an agent's own layer over it.
#[tokio::test]
async fn a_team_layer_applies_to_its_members() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec("", "[ranking]\ndefault_k = 8\nrecency_weight = 0.1")).await;
    activate(&e, &spec(TEAM, "[ranking]\ndefault_k = 12\n[recall]\ndenied_labels = [\"legal\"]")).await;
    let bot = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((bot.policy.ranking.default_k, bot.policy.recall.denied_labels.clone()), (12, vec!["legal".to_string()]));
    assert_eq!(e.policy_for_actor(T, Some(OTHER)).await.unwrap().policy.ranking.default_k, 8);
    activate(&e, &spec(AGENT, "[ranking]\ndefault_k = 4\nrecency_weight = 0.4")).await;
    let bot = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((bot.policy.ranking.default_k, bot.policy.ranking.recency_weight, bot.policy.recall.denied_labels.len()), (4, 0.4, 1));

    // The effective policy says where each setting is from, and the report says who won.
    let eff = e.policy_effective_principal(T, BOT).await.unwrap();
    assert_eq!((eff.team.as_deref(), eff.agent.as_deref(), eff.policy.version.as_str()), (Some("support"), Some(BOT), bot.version.as_str()));
    let from = |path: &str| eff.fields.iter().find(|f| f.path == path).map(|f| (f.value.clone(), f.layer.clone())).unwrap();
    assert_eq!(from("ranking.default_k"), (serde_json::json!(4), "agent:agent:support-bot".to_string()));
    assert_eq!(from("ranking.recency_weight"), (serde_json::json!(0.4), "agent:agent:support-bot".to_string()));
    assert_eq!(from("recall.denied_labels").1, "team:support");
    assert_eq!(from("ranking.vector_weight").1, "config");
    let report = e.policy_conflicts(T, None).await.unwrap();
    assert_eq!(report.conflicts, eff.conflicts);
    assert_eq!(
        report.conflicts.iter().map(|c| (c.path.as_str(), c.upper.as_str(), c.lower.as_str(), c.rule)).collect::<Vec<_>>(),
        vec![
            ("ranking.recency_weight", "org", "agent:agent:support-bot", ConflictRule::MostSpecific),
            ("ranking.default_k", "team:support", "agent:agent:support-bot", ConflictRule::MostSpecific),
            ("ranking.default_k", "org", "team:support", ConflictRule::MostSpecific),
        ]
    );
    // Each conflict's effective value is what runs for a caller under both layers.
    for c in &report.conflicts {
        let who = if c.lower.starts_with("agent:") {
            e.policy_effective(T, Some("support"), Some(BOT)).await.unwrap()
        } else {
            e.policy_effective(T, Some("support"), None).await.unwrap()
        };
        assert_eq!(who.fields.iter().find(|f| f.path == c.path).map(|f| &f.value), Some(&c.effective), "{}", c.path);
    }
    assert_eq!(e.policy_conflicts(T, Some(&Layer::Team("support".into()))).await.unwrap().conflicts.len(), 2);
    assert!(e.policy_effective_principal(T, "agent:nobody").await.is_err());
    // A principal that moves to another team leaves the team's layer: within the cache's
    // refresh time, and at once where the status is read (as after an activation).
    let mut moved = Principal::new(BOT, T, PrincipalKind::Agent, "test");
    moved.team = Some("sales".into());
    e.store.principal_put(&moved).await.unwrap();
    e.policy_status(T).await.unwrap();
    assert!(e.policy_for_actor(T, Some(BOT)).await.unwrap().policy.recall.denied_labels.is_empty());
}

/// An upper layer's change that makes a lower layer's setting void is reported with its
/// proposal and approved only with the approver's word; the stricter value runs either way.
#[tokio::test]
async fn an_upper_change_that_overrides_a_lower_layer_needs_acceptance() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000\n[ranking]\ndefault_k = 12")).await;
    // The tenant tightens below what the team set, and tunes what the team tuned.
    let tighter = spec("", "[write_gate]\nmax_content_chars = 2000\n[ranking]\ndefault_k = 6");
    let rec = e.policy_propose(T, &tighter, "cli:ada", None).await.unwrap();
    assert_eq!(
        rec.conflicts.iter().map(|c| (c.path.as_str(), c.rule, c.winner.as_str())).collect::<Vec<_>>(),
        vec![("ranking.default_k", ConflictRule::MostSpecific, "team:support"), ("write_gate.max_content_chars", ConflictRule::Overridden, "org")]
    );
    let refused = says(e.policy_approve(T, rec.version, "Dana").await, "overrides 1 setting of lower layers");
    assert!(refused.contains("write_gate.max_content_chars") && refused.contains("--accept-conflicts"), "{refused}");
    assert_eq!(e.policy_status(T).await.unwrap().active, Some(1), "nothing was activated");
    assert_eq!(e.policy_source.spec(T, rec.version).await.unwrap().unwrap().approved_by, None);
    let reject = audits(&e, "policy.reject").await;
    assert_eq!(
        (reject.len(), &reject[0]["reason"], &reject[0]["conflicts"][0]["path"]),
        (1, &serde_json::json!("overrides_lower_layers"), &serde_json::json!("write_gate.max_content_chars"))
    );

    e.policy_approve_with(T, rec.version, "Dana", true).await.unwrap();
    let approved = audits(&e, "policy.approve").await;
    let last = approved.last().unwrap();
    assert_eq!(
        (&last["accepted_conflicts"][0]["path"], &last["accepted_conflicts"][0]["lower"], &last["layer"]),
        (&serde_json::json!("write_gate.max_content_chars"), &serde_json::json!("team:support"), &serde_json::json!("org"))
    );
    // The stricter value of the tenant wins for the team; its tuning still stands.
    let bot = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((bot.policy.write_gate.max_content_chars, bot.policy.ranking.default_k), (2000, 12));
    let s = e.policy_status(T).await.unwrap();
    assert_eq!((s.layers.len(), s.layers[0].overridden.len(), s.layers[0].overridden[0].path.as_str()), (1, 1, "write_gate.max_content_chars"));
    let t = e.policy_status_layer(T, &Layer::Team("support".into())).await.unwrap();
    assert!(t.warning.as_deref().is_some_and(|w| w.contains("overrides 1 setting")), "{:?}", t.warning);
    // The overridden version can no longer be activated in its layer: it would loosen.
    says(e.policy_rollback_layer(T, &Layer::Team("support".into()), Some(PolicyTarget::Version(2)), "Dana").await, "no longer compiles");
    // Rolling the tenant back restores what the team set.
    e.policy_rollback(T, None, "Dana").await.unwrap();
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().policy.write_gate.max_content_chars, 3000);
    assert!(e.policy_status(T).await.unwrap().layers[0].overridden.is_empty());
}
