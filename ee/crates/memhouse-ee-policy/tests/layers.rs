// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! Layered policies through the engine and its layer commands on the Lite store (G24, POL-06): each layer's own
//! versions and activations, what a caller under a layer is held to, what is refused, what an
//! upper layer's change overrides, and that the cache follows an activation at once. The main
//! ones run on Postgres too (`governance.rs`).

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::eval::SCORING;
use memhouse_core::identity::{Principal, PrincipalKind};
use memhouse_core::policy::{
    CompiledPolicy, LayerChange, PolicyActivation, PolicyCommit, PolicyLayers, PolicyProposal, PolicySource, PolicySpec, PolicySpecRecord, PolicyTarget, StorePolicies, UnderCheck,
};
use memhouse_core::types::{MemoryKind, RememberRequest};
use memhouse_core::{Config, Engine, Store};
use memhouse_ee_policy::{ConflictRule, Layer, LayerDiffRequest, LayerSpec, LayeredPolicies, PolicyConflict};
use memhouse_store_sqlite::SqliteStore;
use std::sync::Arc;

mod common;
use common::Layered;

const T: &str = "acme";
const DIM: usize = 16;
const BOT: &str = "agent:support-bot";
const OTHER: &str = "agent:sales-bot";

async fn engine(dir: &std::path::Path) -> Layered {
    engine_with(dir, |_| {}).await
}

async fn engine_with(dir: &std::path::Path, change: impl FnOnce(&mut Config)) -> Layered {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(DIM));
    store.migrate(DIM, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    change(&mut cfg);
    let e = Layered::new(Engine::new(Arc::new(store), embedder, None, cfg));
    // Two agents of the tenant; one is in the support team.
    let mut bot = Principal::new(BOT, T, PrincipalKind::Agent, "test");
    bot.team = Some("support".into());
    e.store.principal_put(&bot).await.unwrap();
    e.store.principal_put(&Principal::new(OTHER, T, PrincipalKind::Agent, "test")).await.unwrap();
    e
}

fn spec(scope: &str, extra: &str) -> LayerSpec {
    LayerSpec::parse(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\n{scope}\n{extra}")).unwrap()
}

const TEAM: &str = "team = \"support\"";
const AGENT: &str = "agent = \"agent:support-bot\"";

async fn activate(e: &Layered, s: &LayerSpec) -> u32 {
    let v = e.propose(T, s, "cli:ada").await.unwrap().record.version;
    e.approve(T, v, "Dana").await.unwrap();
    v
}

async fn audits(e: &Layered, action: &str) -> Vec<serde_json::Value> {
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
        assert_eq!(e.policy_for_actor(T, actor).await.unwrap().version, default.version);
    }
    activate(&e, &spec("", "[ranking]\nrecency_weight = 0.3")).await;
    let org = e.policy_for(T).await.unwrap();
    assert!(org.version.starts_with("policy-v1-") && org.policy.layers.is_empty());
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().version, org.version);
    let s = e.status(T, &Layer::Org).await.unwrap();
    assert!(s.layers.is_empty() && s.layer == "org" && s.status.specs.len() == 1);
    assert!(e.conflicts(T, None).await.unwrap().conflicts.is_empty());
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
    let s = e.status(T, &Layer::Org).await.unwrap();
    assert_eq!((s.status.active, s.status.specs.len(), s.status.history.len()), (Some(1), 1, 1));
    assert_eq!(s.layers.iter().map(|l| (l.layer.as_str(), l.version)).collect::<Vec<_>>(), vec![("agent:agent:support-bot", 3), ("team:support", 4)]);
    assert_eq!(e.policy_source.active(T).await.unwrap().unwrap().version, 1);
    assert_eq!(e.policy_source.history(T, 10).await.unwrap().len(), 1);

    // A layer's status: its versions, its activations, and what its callers run under.
    let t = e.status(T, &team_layer).await.unwrap();
    assert_eq!((t.status.active, t.layer.as_str()), (Some(4), "team:support"));
    assert_eq!(t.status.specs.iter().map(|r| r.version).collect::<Vec<_>>(), vec![2, 4]);
    assert_eq!(t.status.history.iter().map(|a| a.version).collect::<Vec<_>>(), vec![Some(4), Some(2)]);
    assert_eq!(t.status.running.policy.write_gate.max_content_chars, 2500);
    let a = e.status(T, &agent_layer).await.unwrap();
    assert_eq!((a.status.active, a.status.running.policy.write_gate.max_content_chars), (Some(3), 2000));
    assert_eq!(
        a.status.running.policy.layers.iter().map(|l| (l["layer"].as_str().unwrap(), l["version"].as_u64())).collect::<Vec<_>>(),
        vec![("team:support", Some(4)), ("agent:agent:support-bot", Some(3))]
    );
    // The tenant's policy is named by the merged one, and each activation recorded what ran.
    assert_eq!(a.status.running.policy.spec.as_ref().and_then(|s| s.version), Some(1));
    assert!(a.status.running.version.starts_with("layers-") && e.store.policy_body(&t.status.history[0].compiled).await.unwrap().is_some());

    // The team's layer rolls back on its own: to the version before, then to none.
    e.rollback(T, &team_layer, None, "Dana").await.unwrap();
    assert_eq!(e.status(T, &team_layer).await.unwrap().status.active, Some(2));
    e.rollback(T, &team_layer, Some(PolicyTarget::Default), "Dana").await.unwrap();
    let t = e.status(T, &team_layer).await.unwrap();
    assert_eq!((t.status.active, t.status.running.version.clone()), (None, e.policy_for(T).await.unwrap().version.clone()));
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(1), "the tenant's policy did not move");
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().layers.len(), 1);
    let rollbacks = audits(&e, "policy.rollback").await;
    assert_eq!((rollbacks.len(), &rollbacks[1]["layer"], &rollbacks[1]["to"]), (2, &serde_json::json!("team:support"), &serde_json::Value::Null));
    // A version is rolled back to in its own layer only.
    says(e.rollback(T, &team_layer, Some(PolicyTarget::Version(3)), "Dana").await, "not found in the team:support layer");
    says(e.rollback(T, &Layer::Org, Some(PolicyTarget::Version(2)), "Dana").await, "v2 is a spec of the team:support layer");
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
        let e1 = says(e.propose(T, &spec(scope, extra), "cli:eve").await, path);
        assert!(e1.contains("does not compile"), "{e1}");
        let v = e.validate(T, &spec(scope, extra)).await.unwrap();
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
    let checked = e.validate(T, &strict).await.unwrap();
    assert!(checked.valid && checked.conflicts.len() == 1);
    assert_eq!((checked.conflicts[0].rule, checked.conflicts[0].winner.as_str()), (ConflictRule::Strictest, "agent:agent:support-bot"));
    let rec = e.propose(T, &strict, "cli:ada").await.unwrap();
    assert_eq!(rec.conflicts, checked.conflicts);
    assert_eq!(e.layers().version(T, rec.record.version).await.unwrap().conflicts, checked.conflicts);
    // Proposed is not active: the agent still runs the tenant's policy.
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().version, e.policy_for(T).await.unwrap().version);
    e.approve(T, rec.record.version, "Dana").await.unwrap();

    // The agent under the layer is held to it at once (no wait for the cache), the other is not.
    let (mine, theirs) = (e.policy_for_actor(T, Some(BOT)).await.unwrap(), e.policy_for_actor(T, Some(OTHER)).await.unwrap());
    assert_eq!((mine.policy.write_gate.max_content_chars, theirs.policy.write_gate.max_content_chars), (60, 4000));
    assert_eq!(theirs.version, e.policy_for(T).await.unwrap().version);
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
    e.rollback(T, &Layer::Agent(BOT.into()), Some(PolicyTarget::Default), "Dana").await.unwrap();
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().version, e.policy_for(T).await.unwrap().version);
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
    let eff = e.effective_principal(T, BOT).await.unwrap();
    assert_eq!((eff.team.as_deref(), eff.agent.as_deref(), eff.policy.version.as_str()), (Some("support"), Some(BOT), bot.version.as_str()));
    let from = |path: &str| eff.fields.iter().find(|f| f.path == path).map(|f| (f.value.clone(), f.layer.clone())).unwrap();
    assert_eq!(from("ranking.default_k"), (serde_json::json!(4), "agent:agent:support-bot".to_string()));
    assert_eq!(from("ranking.recency_weight"), (serde_json::json!(0.4), "agent:agent:support-bot".to_string()));
    assert_eq!(from("recall.denied_labels").1, "team:support");
    assert_eq!(from("ranking.vector_weight").1, "config");
    // Left out of the stored body at 0, and listed all the same.
    assert_eq!(from("ranking.list_extra"), (serde_json::json!(0), "config".to_string()));
    let report = e.conflicts(T, None).await.unwrap();
    let pairs =
        |c: &[PolicyConflict]| c.iter().map(|c| (c.path.clone(), c.upper.clone(), c.lower.clone(), c.rule, c.upper_value.clone(), c.lower_value.clone())).collect::<Vec<_>>();
    assert_eq!(pairs(&report.conflicts), pairs(&eff.conflicts));
    // Finding 4906900977: for the agent, every pair's winner and value are the agent's
    // policy's, the pair of the tenant and the team included; the tenant's report has
    // that pair as it stands for the team.
    let k = |c: &[PolicyConflict]| {
        c.iter().filter(|c| c.path == "ranking.default_k").map(|c| (c.upper.clone(), c.lower.clone(), c.winner.clone(), c.effective.clone())).collect::<Vec<_>>()
    };
    let (bot_label, four) = ("agent:agent:support-bot".to_string(), serde_json::json!(4));
    assert_eq!(
        k(&eff.conflicts),
        vec![
            ("org".to_string(), bot_label.clone(), bot_label.clone(), four.clone()),
            ("team:support".to_string(), bot_label.clone(), bot_label.clone(), four.clone()),
            ("org".to_string(), "team:support".to_string(), bot_label.clone(), four.clone()),
        ]
    );
    assert_eq!(k(&report.conflicts)[2], ("org".to_string(), "team:support".to_string(), "team:support".to_string(), serde_json::json!(12)));
    assert_eq!(
        report.conflicts.iter().map(|c| (c.path.as_str(), c.upper.as_str(), c.lower.as_str(), c.rule)).collect::<Vec<_>>(),
        vec![
            // Every pair of layers that set the field differently: the tenant's and the
            // agent's too, with the team's between them (finding 4906373793).
            ("ranking.default_k", "org", "agent:agent:support-bot", ConflictRule::MostSpecific),
            ("ranking.recency_weight", "org", "agent:agent:support-bot", ConflictRule::MostSpecific),
            ("ranking.default_k", "team:support", "agent:agent:support-bot", ConflictRule::MostSpecific),
            ("ranking.default_k", "org", "team:support", ConflictRule::MostSpecific),
        ]
    );
    // The report of one layer has every pair that layer is part of.
    let of_org = e.conflicts(T, Some(&Layer::Org)).await.unwrap().conflicts;
    assert_eq!(of_org.iter().filter(|c| c.lower.starts_with("agent:")).map(|c| c.path.as_str()).collect::<Vec<_>>(), vec!["ranking.default_k", "ranking.recency_weight"]);
    assert_eq!(e.conflicts(T, Some(&Layer::Agent(BOT.into()))).await.unwrap().conflicts.len(), 3);
    // Each conflict's effective value is what runs for a caller under both layers.
    for c in &report.conflicts {
        let who = if c.lower.starts_with("agent:") { e.effective(T, Some("support"), Some(BOT)).await.unwrap() } else { e.effective(T, Some("support"), None).await.unwrap() };
        assert_eq!(who.fields.iter().find(|f| f.path == c.path).map(|f| &f.value), Some(&c.effective), "{}", c.path);
    }
    assert_eq!(e.conflicts(T, Some(&Layer::Team("support".into()))).await.unwrap().conflicts.len(), 2);
    assert!(e.effective_principal(T, "agent:nobody").await.is_err());
    // A principal that moves to another team leaves the team's layer: within the cache's
    // refresh time, and at once after an activation.
    let mut moved = Principal::new(BOT, T, PrincipalKind::Agent, "test");
    moved.team = Some("sales".into());
    e.store.principal_put(&moved).await.unwrap();
    e.policies.activated(T);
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
    let rec = e.propose(T, &tighter, "cli:ada").await.unwrap();
    assert_eq!(
        rec.conflicts.iter().map(|c| (c.path.as_str(), c.rule, c.winner.as_str())).collect::<Vec<_>>(),
        vec![("ranking.default_k", ConflictRule::MostSpecific, "team:support"), ("write_gate.max_content_chars", ConflictRule::Overridden, "org")]
    );
    let refused = says(e.approve(T, rec.record.version, "Dana").await, "overrides 1 setting of the layers under it");
    assert!(refused.contains("write_gate.max_content_chars") && refused.contains("--accept-conflicts"), "{refused}");
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(1), "nothing was activated");
    assert_eq!(e.policy_source.spec(T, rec.record.version).await.unwrap().unwrap().approved_by, None);
    let reject = audits(&e, "policy.reject").await;
    assert_eq!(
        (reject.len(), &reject[0]["reason"], &reject[0]["conflicts"][0]["path"]),
        (1, &serde_json::json!("overrides_lower_layers"), &serde_json::json!("write_gate.max_content_chars"))
    );

    e.approve_accepting(T, rec.record.version, "Dana").await.unwrap();
    let approved = audits(&e, "policy.approve").await;
    let last = approved.last().unwrap();
    assert_eq!(
        (&last["accepted_conflicts"][0]["path"], &last["accepted_conflicts"][0]["lower"]),
        (&serde_json::json!("write_gate.max_content_chars"), &serde_json::json!("team:support"))
    );
    // The stricter value of the tenant wins for the team; its tuning still stands.
    let bot = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((bot.policy.write_gate.max_content_chars, bot.policy.ranking.default_k), (2000, 12));
    let s = e.status(T, &Layer::Org).await.unwrap();
    assert_eq!((s.layers.len(), s.layers[0].overridden.len(), s.layers[0].overridden[0].path.as_str()), (1, 1, "write_gate.max_content_chars"));
    let t = e.status(T, &Layer::Team("support".into())).await.unwrap();
    assert!(t.status.warning.as_deref().is_some_and(|w| w.contains("overrides 1 setting")), "{:?}", t.status.warning);
    // The overridden version can no longer be activated in its layer: it would loosen.
    says(e.rollback(T, &Layer::Team("support".into()), Some(PolicyTarget::Version(2)), "Dana").await, "no longer compiles");
    // Rolling the tenant back restores what the team set.
    e.rollback(T, &Layer::Org, None, "Dana").await.unwrap();
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().policy.write_gate.max_content_chars, 3000);
    assert!(e.status(T, &Layer::Org).await.unwrap().layers[0].overridden.is_empty());
}

/// What happens at a chosen moment of a policy command, as a second session would do it.
enum Meanwhile {
    /// A statement on a second connection to the database file.
    Sql(String),
    /// A team's spec proposed and approved in its layer.
    TeamApproved(Box<LayerSpec>),
    /// A rollback of the tenant-wide policy to a version.
    OrgRolledBack(u32),
    /// The support team's layer left (no policy) and its version activated again.
    TeamLeftAndBack(u32),
    /// The support bot's principal updated: it is in this team now.
    BotMoved(Option<&'static str>),
    /// This engine's policy cache invalidated for the tenant, as after an activation.
    Invalidated(Arc<LayeredPolicies>),
    /// Anything else, as a future: a second request on the same engine.
    Do(Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>),
}

/// The policy source of the store, with something happening just before a command's one
/// write: the place where a concurrent command's commit lands, and where a failing audit
/// table is found.
struct Racing {
    inner: StorePolicies,
    store: Arc<dyn Store>,
    db: std::path::PathBuf,
    before_write: std::sync::Mutex<Vec<Meanwhile>>,
    /// What happens after the next read of the active layers was made and before it is
    /// returned: the read is of the tenant as it was before.
    after_read: std::sync::Mutex<Vec<Meanwhile>>,
}

impl Racing {
    fn over(e: &mut Layered, dir: &std::path::Path) -> Arc<Racing> {
        let r = Arc::new(Racing {
            inner: StorePolicies(e.store.clone()),
            store: e.store.clone(),
            db: dir.join("memhouse.db"),
            before_write: Default::default(),
            after_read: Default::default(),
        });
        e.policy_source = r.clone();
        r
    }

    fn next(&self, m: Meanwhile) {
        self.before_write.lock().unwrap().push(m);
    }

    fn after_read(&self, m: Meanwhile) {
        self.after_read.lock().unwrap().push(m);
    }

    async fn happen(&self) {
        let all: Vec<Meanwhile> = std::mem::take(&mut *self.before_write.lock().unwrap());
        self.run(all).await
    }

    async fn run(&self, all: Vec<Meanwhile>) {
        for m in all {
            match m {
                Meanwhile::Sql(sql) => sql_on(&self.db, &sql),
                Meanwhile::TeamApproved(spec) => {
                    let value = serde_json::to_value(&spec).unwrap();
                    let rec = self.store.policy_propose(T, &spec.spec.name, &value, "h", "cli:eve", None).await.unwrap();
                    assert!(approve_in(&*self.store, &spec.layer().key(), rec.version, "Eve", "layers-elsewhere").await.unwrap());
                }
                Meanwhile::OrgRolledBack(v) => self.store.policy_activate(T, Some(v), "policy-elsewhere", "rollback", "Eve").await.unwrap(),
                Meanwhile::TeamLeftAndBack(v) => {
                    activate_in(&*self.store, "team:support", None, "policy-elsewhere", "rollback", "Eve").await.unwrap();
                    activate_in(&*self.store, "team:support", Some(v), "layers-elsewhere", "rollback", "Eve").await.unwrap();
                }
                Meanwhile::BotMoved(team) => {
                    let mut bot = Principal::new(BOT, T, PrincipalKind::Agent, "test");
                    bot.team = team.map(str::to_string);
                    self.store.principal_put(&bot).await.unwrap();
                }
                Meanwhile::Invalidated(cache) => cache.activated(T),
                Meanwhile::Do(f) => f().await,
            }
        }
    }
}

/// Approve a version in a layer, straight in the store.
async fn approve_in(store: &dyn Store, layer: &str, version: u32, by: &str, compiled: &str) -> anyhow::Result<bool> {
    store.policy_commit(&PolicyCommit::new(T, layer, LayerChange::Approve { version }, by, compiled)).await
}

/// Activate a version, or none, in a layer, straight in the store.
async fn activate_in(store: &dyn Store, layer: &str, version: Option<u32>, compiled: &str, action: &str, by: &str) -> anyhow::Result<()> {
    store.policy_commit(&PolicyCommit::new(T, layer, LayerChange::Activate { version, action: action.into() }, by, compiled)).await.map(|_| ())
}

fn sql_on(db: &std::path::Path, sql: &str) {
    rusqlite::Connection::open(db).unwrap().execute_batch(sql).unwrap();
}

#[async_trait::async_trait]
impl PolicySource for Racing {
    async fn propose(&self, proposal: &PolicyProposal) -> anyhow::Result<PolicySpecRecord> {
        self.happen().await;
        self.inner.propose(proposal).await
    }
    async fn spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.inner.spec(tenant, version).await
    }
    async fn specs(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>> {
        self.inner.specs(tenant).await
    }
    async fn commit(&self, commit: &PolicyCommit) -> anyhow::Result<bool> {
        self.happen().await;
        self.inner.commit(commit).await
    }
    async fn active(&self, tenant: &str) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.inner.active(tenant).await
    }
    async fn active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, PolicySpecRecord)>> {
        let read = self.inner.active_layers_at(tenant).await?;
        let all: Vec<Meanwhile> = std::mem::take(&mut *self.after_read.lock().unwrap());
        self.run(all).await;
        Ok(read)
    }
    async fn history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>> {
        self.inner.history_in(tenant, layer, limit).await
    }
}

const BREAK_AUDIT: &str = "ALTER TABLE mh_audit RENAME TO mh_audit_away";
const MEND_AUDIT: &str = "ALTER TABLE mh_audit_away RENAME TO mh_audit";

/// Everything a policy command writes, as one comparable value.
async fn written(e: &Layered) -> (Vec<(u32, String)>, Vec<Vec<(Option<u32>, String)>>, usize) {
    let specs = e.policy_source.specs(T).await.unwrap().into_iter().map(|s| (s.version, s.status.as_str().to_string())).collect();
    let mut history = vec![];
    for layer in [Layer::Org, Layer::Team("support".into()), Layer::Agent(BOT.into())] {
        history.push(e.policy_source.history_in(T, &layer.key(), 100).await.unwrap().into_iter().map(|a| (a.version, a.action)).collect());
    }
    (specs, history, e.store.audit_log(T, 10_000).await.unwrap().len())
}

/// Finding 4906373798: a principal lookup that fails is not "no team". The request fails
/// with the store's error instead of running under the tenant's policy without the team's
/// restrictions, and the failure is not remembered: the next lookup that succeeds applies
/// the team's layer at once.
#[tokio::test]
async fn a_failed_team_lookup_fails_closed_and_is_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 60\n[recall]\ndenied_labels = [\"legal\"]")).await;
    let long = "The customer asked for the invoice to be sent to the billing address on file each month";
    // The store cannot answer who the caller is (its table is away), once.
    let db = dir.path().join("memhouse.db");
    sql_on(&db, "ALTER TABLE mh_principal RENAME TO mh_principal_away");
    let failed = says(e.policy_for_actor(T, Some(BOT)).await, "the team of agent:support-bot could not be read");
    assert!(failed.contains("mh_principal"), "the store's own error is passed on: {failed}");
    // A write the team's layer refuses is not accepted under the tenant's policy meanwhile.
    assert!(e.remember(write(BOT, MemoryKind::Semantic, long)).await.is_err());
    assert!(e.store.export_records(T, None, None, 100).await.unwrap().is_empty(), "nothing was written under a weaker policy");
    // A command that needs the membership fails too, instead of checking against no team.
    assert!(e.validate(T, &spec(AGENT, "[write_gate]\nmax_content_chars = 4000")).await.is_err());
    sql_on(&db, "ALTER TABLE mh_principal_away RENAME TO mh_principal");
    // No wait for the cache: the failed lookup left no "no team" behind.
    let bot = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((bot.policy.write_gate.max_content_chars, bot.policy.recall.denied_labels.clone()), (60, vec!["legal".to_string()]));
    says(e.remember(write(BOT, MemoryKind::Semantic, long)).await, "the limit is 60");
    // An actor that is no stored principal has no team, as before, and that is remembered.
    assert_eq!(e.policy_for_actor(T, Some("cli:ops")).await.unwrap().version, e.policy_for(T).await.unwrap().version);
}

/// Finding 4906373787: a `team` or `agent` selector that is given and empty is an invalid
/// request on every command, never the tenant's policy: a rollback to `default` meant for
/// a team does not remove the tenant's policy.
#[tokio::test]
async fn an_empty_selector_never_acts_on_the_tenants_policy() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let org = activate(&e, &spec("", "[write_gate]\nmax_content_chars = 3000")).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000")).await;
    let before = written(&e).await;
    for (team, agent) in [(Some(" "), None), (None, Some("")), (Some(""), Some(BOT))] {
        let own = |v: Option<&str>| v.map(str::to_string);
        says(Layer::new(team, agent), "is empty");
        says(e.effective(T, team, agent).await, "is empty");
        says(e.diff(T, &LayerDiffRequest { to: Some("default".into()), team: own(team), agent: own(agent), ..Default::default() }).await, "is empty");
    }
    assert_eq!(written(&e).await, before);
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(org));
}

/// Findings 4906373769 and 4906373773: an approval is one transaction with its audit
/// events, held to the layers its override check read. A layer approved between the check
/// and the commit refuses the approval (it is run again, and now needs the acknowledgement);
/// an audit write that fails leaves the version proposed and nothing activated.
#[tokio::test]
async fn an_approval_is_written_whole_and_only_over_the_layers_it_checked() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")).await;
    let tighter = e.propose(T, &spec("", "[write_gate]\nmax_content_chars = 1500"), "cli:ada").await.unwrap();
    assert!(tighter.conflicts.is_empty(), "no layer is under it yet");

    // The team's approval commits after the tenant's approval checked the layers and
    // before it is written: the check saw no team layer, and nothing to acknowledge.
    race.next(Meanwhile::TeamApproved(Box::new(spec(TEAM, "[write_gate]\nmax_content_chars = 2000"))));
    says(e.approve(T, tighter.record.version, "Dana").await, "active policy layers changed since this command checked them");
    assert_eq!(e.policy_source.spec(T, tighter.record.version).await.unwrap().unwrap().status.as_str(), "proposed");
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(1));
    assert_eq!(audits(&e, "policy.approve").await.len(), 1, "no approval event of the refused approval");
    // Run again, it is checked against the team's layer: refused without the approver's
    // word, approved with it, and the audit event names what was accepted.
    says(e.approve(T, tighter.record.version, "Dana").await, "overrides 1 setting of the layers under it");
    e.approve_accepting(T, tighter.record.version, "Dana").await.unwrap();
    let approved = audits(&e, "policy.approve").await;
    assert_eq!(approved.len(), 2);
    assert_eq!(
        (&approved[1]["accepted_conflicts"][0]["path"], &approved[1]["accepted_conflicts"][0]["lower"]),
        (&serde_json::json!("write_gate.max_content_chars"), &serde_json::json!("team:support"))
    );

    // The audit log cannot be written when the approval commits: nothing of it is.
    let next = e.propose(T, &spec("", "[write_gate]\nmax_content_chars = 1200"), "cli:ada").await.unwrap();
    let before = written(&e).await;
    race.next(Meanwhile::Sql(BREAK_AUDIT.into()));
    assert!(e.approve_accepting(T, next.record.version, "Dana").await.is_err());
    sql_on(&dir.path().join("memhouse.db"), MEND_AUDIT);
    assert_eq!(written(&e).await, before, "the approval or its activation outlived its audit event");
    assert_eq!(e.policy_for(T).await.unwrap().policy.write_gate.max_content_chars, 1500);
    // The retry is an ordinary approval, with its event.
    e.approve_accepting(T, next.record.version, "Dana").await.unwrap();
    let approved = audits(&e, "policy.approve").await;
    assert_eq!(
        (approved.len(), &approved[2]["version"], &approved[2]["accepted_conflicts"][0]["lower"]),
        (3, &serde_json::json!(next.record.version), &serde_json::json!("team:support"))
    );
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);

    // A proposal is stored with its event or not at all.
    let before = written(&e).await;
    race.next(Meanwhile::Sql(BREAK_AUDIT.into()));
    assert!(e.propose(T, &spec("", "[write_gate]\nmax_content_chars = 1100"), "cli:ada").await.is_err());
    sql_on(&dir.path().join("memhouse.db"), MEND_AUDIT);
    assert_eq!(written(&e).await, before, "a version was stored without its policy.propose event");
    let rec = e.propose(T, &spec("", "[write_gate]\nmax_content_chars = 1100"), "cli:ada").await.unwrap();
    let proposed = audits(&e, "policy.propose").await;
    assert_eq!((&proposed.last().unwrap()["version"], &proposed.last().unwrap()["layer"]), (&serde_json::json!(rec.record.version), &serde_json::json!("org")));
}

/// Finding 4906373777: a rollback is its activation and its audit event together, and is
/// written only over the activation it was prepared from. A failed audit write leaves the
/// layer as it was, so the retry is the intended rollback and not its reversal; a rollback
/// that lost a race is told what is active now.
#[tokio::test]
async fn a_rollback_is_written_whole_and_only_over_the_activation_it_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    let team = Layer::Team("support".into());
    let v1 = activate(&e, &spec(TEAM, "[ranking]\ndefault_k = 11")).await;
    let v2 = activate(&e, &spec(TEAM, "[ranking]\ndefault_k = 12")).await;
    let active = |e: &Layered| {
        let (source, key) = (e.policy_source.clone(), team.key());
        async move { source.history_in(T, &key, 1).await.unwrap().first().and_then(|a| a.version) }
    };
    // The audit write fails: no activation either, and the error reaches the caller.
    let before = written(&e).await;
    race.next(Meanwhile::Sql(BREAK_AUDIT.into()));
    assert!(e.rollback(T, &team, None, "Dana").await.is_err());
    sql_on(&dir.path().join("memhouse.db"), MEND_AUDIT);
    assert_eq!(written(&e).await, before, "the activation outlived its audit event");
    assert_eq!(active(&e).await, Some(v2));
    // The same command again goes back to v1, as the first was meant to: not forward again.
    e.rollback(T, &team, None, "Dana").await.unwrap();
    assert_eq!(active(&e).await, Some(v1));
    let events = audits(&e, "policy.rollback").await;
    assert_eq!((events.len(), &events[0]["from"], &events[0]["to"], &events[0]["layer"]), (1, &serde_json::json!(v2), &serde_json::json!(v1), &serde_json::json!("team:support")));

    // Two rollbacks of the tenant's policy prepared from the same state: the second is
    // refused, told what is active now, and reverses nothing.
    let o1 = activate(&e, &spec("", "[ranking]\ndefault_k = 6")).await;
    let o2 = activate(&e, &spec("", "[ranking]\ndefault_k = 7")).await;
    race.next(Meanwhile::OrgRolledBack(o1));
    let before_events = audits(&e, "policy.rollback").await.len();
    let told = says(e.rollback(T, &Layer::Org, None, "Dana").await, "the active policy of the tenant-wide layer changed while this command was prepared");
    assert!(told.contains(&format!("v{o1} is active now")), "{told}");
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(o1), "the rollback that committed stands");
    assert_eq!(audits(&e, "policy.rollback").await.len(), before_events);
    assert!(o2 > o1);
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// Finding 4906373820: the store activates a version only in the layer its spec is for,
/// whoever asks.
#[tokio::test]
async fn the_store_keeps_a_version_in_its_own_layer() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let org = activate(&e, &spec("", "[ranking]\ndefault_k = 6")).await;
    let team = e.propose(T, &spec(TEAM, "[ranking]\ndefault_k = 12"), "cli:ada").await.unwrap().record.version;
    let before = written(&e).await;
    says(approve_in(&*e.store, "", team, "Dana", "c").await, "is a spec of the team:support layer and is not activated in the tenant-wide layer");
    says(approve_in(&*e.store, "agent:agent:support-bot", team, "Dana", "c").await, "not activated in the agent:agent:support-bot layer");
    says(activate_in(&*e.store, "team:support", Some(org), "c", "rollback", "Dana").await, "is a spec of the tenant-wide layer");
    assert_eq!(written(&e).await, before);
    assert_eq!(e.policy_source.active(T).await.unwrap().map(|r| r.version), Some(org), "a team's spec never became the tenant's policy");
    // In its own layer, and with no spec at all, as before.
    assert!(approve_in(&*e.store, "team:support", team, "Dana", "c").await.unwrap());
    activate_in(&*e.store, "team:support", None, "c", "rollback", "Dana").await.unwrap();
    assert!(!approve_in(&*e.store, "team:support", 99, "Dana", "c").await.unwrap(), "no such version: false, as before");
}

/// Finding 4906373781: `default` in a comparison within a team's or an agent's layer is the
/// layer removed, on either side; for the tenant's policy it is the configured default.
#[tokio::test]
async fn a_diff_resolves_default_within_the_layer() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 3000")).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000")).await;
    let limit = |d: &memhouse_core::policy::PolicyDiff| d.changes.iter().find(|c| c.path == "write_gate.max_content_chars").map(|c| (c.from.clone(), c.to.clone()));
    let j = |a: u32, b: u32| Some((serde_json::json!(a), serde_json::json!(b)));
    let team = || LayerDiffRequest { team: Some("support".into()), ..Default::default() };
    // What the team runs now against the team without its layer: the tenant's 3000.
    let d = e.diff(T, &LayerDiffRequest { to: Some("default".into()), ..team() }).await.unwrap();
    assert_eq!(limit(&d), j(2000, 3000));
    assert_eq!(d.to, e.policy_for(T).await.unwrap().version, "the layer removed is the tenant's policy itself");
    // On the other side, and for a spec that names the layer itself.
    let d = e.diff(T, &LayerDiffRequest { from: Some("default".into()), to: Some("2".into()), ..team() }).await.unwrap();
    assert_eq!(limit(&d), j(3000, 2000));
    let draft = spec(TEAM, "[write_gate]\nmax_content_chars = 1000");
    let d = e.diff(T, &LayerDiffRequest { from: Some("default".into()), spec: Some(draft), ..Default::default() }).await.unwrap();
    assert_eq!(limit(&d), j(3000, 1000));
    // An agent of the team without a layer of its own runs the team's.
    let d = e.diff(T, &LayerDiffRequest { to: Some("default".into()), agent: Some(BOT.into()), ..Default::default() }).await.unwrap();
    assert!(d.changes.is_empty() && limit(&d).is_none(), "{:?}", d.changes);
    // The tenant's policy: the configured default, as before.
    let d = e.diff(T, &LayerDiffRequest { to: Some("default".into()), ..Default::default() }).await.unwrap();
    assert_eq!(limit(&d), j(3000, Config::default().governance.max_content_chars as u32));
    assert!(d.to.starts_with("gov-"));
}

/// Finding 4906900956: a comparison within a layer takes no version, and no draft, of
/// another layer: the request is invalid and names both layers. Versions of the layer
/// itself and its `default` stay valid.
#[tokio::test]
async fn a_diff_refuses_an_operand_of_another_layer() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let org = activate(&e, &spec("", "[write_gate]\nmax_content_chars = 3000")).await.to_string();
    let first = activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000")).await.to_string();
    let second = activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 1500")).await.to_string();
    let team = || LayerDiffRequest { team: Some("support".into()), ..Default::default() };
    let own = |v: &String| Some(v.clone());
    let invalid = |r: anyhow::Result<memhouse_core::policy::PolicyDiff>, of: &str, within: &str| {
        let e = r.expect_err("a comparison across layers was answered");
        assert_eq!(memhouse_core::error::coded(&e), Some(memhouse_core::error::ErrorCode::InvalidRequest), "{e:#}");
        let text = format!("{e:#}");
        assert!(text.contains(&format!("is of the {of} layer")) && text.contains(&format!("within the {within} layer")), "{text}");
    };
    // The tenant's version as either side of a comparison within the team's layer.
    invalid(e.diff(T, &LayerDiffRequest { to: own(&org), ..team() }).await, "org", "team:support");
    invalid(e.diff(T, &LayerDiffRequest { from: own(&org), to: own(&second), ..team() }).await, "org", "team:support");
    // The team's version within an agent's layer, and with no selector against the layer
    // the `to` version names.
    invalid(e.diff(T, &LayerDiffRequest { to: own(&second), agent: Some(BOT.into()), ..Default::default() }).await, "team:support", "agent:agent:support-bot");
    invalid(e.diff(T, &LayerDiffRequest { from: own(&org), to: own(&second), ..Default::default() }).await, "org", "team:support");
    invalid(e.diff(T, &LayerDiffRequest { from: own(&second), to: own(&org), ..Default::default() }).await, "team:support", "org");
    // A draft scoped to another team, or to the tenant, under a team's selector.
    let sales = LayerSpec::parse(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\nteam = \"sales\"\n[write_gate]\nmax_content_chars = 1000")).unwrap();
    invalid(e.diff(T, &LayerDiffRequest { spec: Some(sales), ..team() }).await, "team:sales", "team:support");
    invalid(e.diff(T, &LayerDiffRequest { spec: Some(spec("", "[write_gate]\nmax_content_chars = 1000")), ..team() }).await, "org", "team:support");
    // Within the layer: its versions, its draft, and the layer removed.
    let limit = |d: &memhouse_core::policy::PolicyDiff| d.changes.iter().find(|c| c.path == "write_gate.max_content_chars").map(|c| (c.from.clone(), c.to.clone()));
    let j = |a: u32, b: u32| Some((serde_json::json!(a), serde_json::json!(b)));
    assert_eq!(limit(&e.diff(T, &LayerDiffRequest { from: own(&first), to: own(&second), ..team() }).await.unwrap()), j(2000, 1500));
    assert_eq!(limit(&e.diff(T, &LayerDiffRequest { from: own(&first), to: own(&second), ..Default::default() }).await.unwrap()), j(2000, 1500));
    assert_eq!(limit(&e.diff(T, &LayerDiffRequest { from: own(&second), to: Some("default".into()), ..team() }).await.unwrap()), j(1500, 3000));
    assert_eq!(limit(&e.diff(T, &LayerDiffRequest { spec: Some(spec(TEAM, "[write_gate]\nmax_content_chars = 1000")), ..team() }).await.unwrap()), j(1500, 1000));
}

/// Finding 4906373749: a record queued before a layer lowered `max_content_chars` is not
/// embedded and committed over the limit by the worker: it ends rejected, with its audit
/// event, and is not retried. A queued record within the limit is committed as before.
#[tokio::test]
async fn a_queued_record_over_a_lowered_limit_is_rejected_by_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let queued = |content: &str| RememberRequest { wait: false, ..write(BOT, MemoryKind::Semantic, content) };
    let long = "The customer asked for the invoice to be sent to the billing address on file each month";
    let over = e.remember(queued(long)).await.unwrap().id;
    let within = e.remember(queued("The customer's plan is Falcon")).await.unwrap().id;
    // The agent's layer lowers the limit while both wait in the queue.
    activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 60")).await;
    let limit = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    let mut jobs = 0;
    loop {
        let claimed = e.intake.claim(10, 60, None).await.unwrap();
        if claimed.is_empty() {
            break;
        }
        for job in claimed {
            assert!(job.attempts <= 1, "a refused record is an outcome, not a failure to retry");
            assert!(e.process_job(job, std::time::Instant::now()).await.unwrap(), "the pipeline ends the proposal");
            jobs += 1;
        }
    }
    assert_eq!(jobs, 2);
    let (a, b) = (e.store.get(T, over).await.unwrap().unwrap(), e.store.get(T, within).await.unwrap().unwrap());
    assert_eq!((a.status.as_str(), b.status.as_str()), ("rejected", "committed"));
    assert_eq!(b.provenance.policy_version.as_deref(), Some(limit.version.as_str()));
    let reject: Vec<_> = e.store.audit_log(T, 1000).await.unwrap().into_iter().filter(|x| x.action == "memory.reject" && x.memory_id == Some(over)).collect();
    assert_eq!(reject.len(), 1);
    let reason = reject[0].detail["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("the limit is now 60") && reason.contains("write_gate.max_content_chars"), "{reason}");
    // It was never embedded: no vector is stored for it, and recall does not return it.
    let hits = e
        .recall(memhouse_core::types::RecallRequest {
            tenant: Some(T.into()),
            subject: Some("customer:1".into()),
            query: "invoice billing address".into(),
            actor: Some(BOT.into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(hits.hits.iter().all(|h| h.memory.id != over));
}

/// A suite in which each member's city is corrected and asked for afterwards: a policy
/// that keeps every statement beside its correction returns stale answers on it.
fn corrections_suite() -> memhouse_core::eval::Suite {
    let conversations: Vec<serde_json::Value> = ["Lisbon Dublin", "Porto Lyon", "Berlin Ghent", "Vienna Split"]
        .iter()
        .enumerate()
        .map(|(i, cities)| {
            let (old, new) = cities.split_once(' ').unwrap();
            let ask = serde_json::json!([{ "q": format!("In which city is the registered home address of Member0{i}?"), "key": "city" }]);
            serde_json::json!({ "id": format!("c{i}"), "sessions": [
                { "turns": [{ "say": format!("Member0{i} keeps a registered home address in the city of {old} with the family."), "expect": "commit", "key": "city" }], "ask": ask },
                { "turns": [{ "say": format!("Correction: Member0{i} keeps a registered home address in the city of {new} with the family now."), "expect": "commit", "key": "city" }], "ask": ask },
            ] })
        })
        .collect();
    serde_json::from_value(serde_json::json!({ "name": "basics", "conversations": conversations })).unwrap()
}

/// Findings 4906373759 and 4906373763: a team's or agent's proposal is gated against what
/// runs for that layer now (the tenant's policy with the layer's active version), not
/// against the tenant's policy alone; and the replays a layer's approval stores are no
/// reference of the tenant's own gate.
#[tokio::test]
async fn a_layers_gate_compares_with_the_layer_and_leaves_the_tenants_reference_alone() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine_with(dir.path(), |c| c.eval.gate = true).await;
    // The tenant keeps every statement beside its correction (approved before it had a
    // suite to be measured on).
    let org = activate(&e, &spec("", "[write_gate]\ncorrections = false")).await;
    e.eval_suite_put(T, &corrections_suite(), "cli:ada").await.unwrap();
    // The tenant's own reference: the first replay under its policy.
    assert!(e.eval_gate_now(T).await.unwrap().is_none(), "nothing to compare with yet");
    let org_policy = e.policy_for(T).await.unwrap().version.clone();
    let reference = e.store.eval_reference(T, "basics", &corrections_suite().hash(), SCORING).await.unwrap().unwrap();
    assert_eq!(reference.policy_version, org_policy);
    let stale = reference.metrics.stale_rate.unwrap();
    assert!(stale > 0.5, "the tenant's policy returns superseded answers: {stale}");

    // The team turns corrections on again: better than the tenant's policy, so it passes,
    // compared with what the team runs now (the tenant's policy: it has no layer yet).
    let better = e.propose(T, &spec(TEAM, "[write_gate]\ncorrections = true"), "cli:ada").await.unwrap();
    let merged = e.approve(T, better.record.version, "Dana").await.unwrap();
    let gates = audits(&e, "policy.gate").await;
    assert_eq!(
        (gates.len(), &gates[0]["layer"], &gates[0]["against"], &gates[0]["compiled"]),
        (1, &serde_json::json!("team:support"), &serde_json::json!(org_policy), &serde_json::json!(merged.version))
    );
    assert!(merged.version.starts_with("layers-"));

    // A replacement that tunes something else and no longer turns corrections on: equal to
    // the tenant's policy, and a regression for the team beyond the limit. Refused, against
    // the team's running policy.
    let worse = e.propose(T, &spec(TEAM, "[ranking]\ndefault_k = 9"), "cli:ada").await.unwrap();
    let before = written(&e).await;
    let refused = says(e.approve(T, worse.record.version, "Dana").await, "is not approved");
    assert!(refused.contains("regression gate failed") && refused.contains(&format!("against {}", merged.version)) && refused.contains("stale_rate"), "{refused}");
    let refusals = audits(&e, "policy.refuse").await;
    assert_eq!((refusals.len(), &refusals[0]["reason"], &refusals[0]["gate"]["against"]), (1, &serde_json::json!("regression_gate"), &serde_json::json!(merged.version)));
    let after = written(&e).await;
    assert_eq!((&after.0, &after.1, after.2), (&before.0, &before.1, before.2 + 1), "only the refusal's audit event was written");
    assert_eq!(e.policy_source.history_in(T, "team:support", 1).await.unwrap()[0].version, Some(better.record.version));

    // The tenant's own gate is what it was: its reference is its own replay, not the better
    // one the team's approval stored, so nothing has regressed for the tenant.
    let runs = e.store.eval_runs(T, Some("basics"), 100).await.unwrap();
    assert!(
        runs.iter().any(|r| r.policy_version == merged.version && r.gate_passed == Some(true) && r.metrics.stale_rate == Some(0.0)),
        "the team's approval stored its passing replay"
    );
    let reference = e.store.eval_reference(T, "basics", &corrections_suite().hash(), SCORING).await.unwrap().unwrap();
    assert_eq!(reference.policy_version, org_policy, "a replay under a team's merged policy became the tenant's reference");
    let report = e.eval_gate_now(T).await.unwrap().expect("there is a reference");
    assert!(report.passed, "{}", report.text(false));
    assert_eq!((report.before_policy.as_str(), report.after_policy.as_str()), (org_policy.as_str(), org_policy.as_str()));
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(org));

    // A proposal for the tenant's policy is still compared with the tenant's policy.
    let tuned = e.propose(T, &spec("", "[write_gate]\ncorrections = false\n[ranking]\nrecency_weight = 0.06"), "cli:ada").await.unwrap();
    e.approve(T, tuned.record.version, "Dana").await.unwrap();
    let gates = audits(&e, "policy.gate").await;
    assert_eq!((&gates.last().unwrap()["layer"], &gates.last().unwrap()["against"]), (&serde_json::Value::Null, &serde_json::json!(org_policy)));
}

/// Finding 4906900951: the replay of an approval's candidate is the reference of the engine
/// gate only if that policy was activated. A gate that passed and whose approval was then
/// refused (a layer was approved between its check and its commit) leaves its replay
/// stored and the tenant's reference what it was; once the approval is run again and
/// written, the replay of the policy that now runs is the reference.
#[tokio::test]
async fn a_refused_approvals_candidate_replay_is_no_gate_reference() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine_with(dir.path(), |c| c.eval.gate = true).await;
    let race = Racing::over(&mut e, dir.path());
    activate(&e, &spec("", "[write_gate]\ncorrections = false")).await;
    e.eval_suite_put(T, &corrections_suite(), "cli:ada").await.unwrap();
    assert!(e.eval_gate_now(T).await.unwrap().is_none(), "nothing to compare with yet");
    let org_policy = e.policy_for(T).await.unwrap().version.clone();
    let hash = corrections_suite().hash();
    let reference = |e: Layered| {
        let hash = hash.clone();
        async move { e.store.eval_reference(T, "basics", &hash, SCORING).await.unwrap().unwrap() }
    };
    let stale = reference(e.clone()).await.metrics.stale_rate.unwrap();
    assert!(stale > 0.5, "the tenant's policy returns superseded answers: {stale}");

    // A candidate that improves the suite: its gate passes. A team's layer is approved
    // before the approval is written, so the approval is refused.
    let better = e.propose(T, &spec("", "[write_gate]\ncorrections = true"), "cli:ada").await.unwrap();
    race.next(Meanwhile::TeamApproved(Box::new(spec(TEAM, "[ranking]\ndefault_k = 9"))));
    says(e.approve(T, better.record.version, "Dana").await, "active policy layers changed since this command checked them");
    assert_eq!(e.policy_source.spec(T, better.record.version).await.unwrap().unwrap().status.as_str(), "proposed");
    // The candidate's replay is stored, as that of a change that was not made.
    let runs = e.store.eval_runs(T, Some("basics"), 100).await.unwrap();
    let candidate: Vec<_> = runs.iter().filter(|r| r.gate_passed == Some(false)).collect();
    assert_eq!(candidate.len(), 1, "{runs:?}");
    assert_eq!(candidate[0].metrics.stale_rate, Some(0.0));
    assert_ne!(candidate[0].policy_version, org_policy);
    // It is not the reference: the policy never ran. The unchanged tenant policy is
    // compared with its own replay and passes, instead of failing against an improvement
    // that was never activated.
    assert_eq!(reference(e.clone()).await.policy_version, org_policy);
    let report = e.eval_gate_now(T).await.unwrap().expect("there is a reference");
    assert!(report.passed, "{}", report.text(false));
    assert_eq!((report.before_policy.as_str(), report.after_policy.as_str()), (org_policy.as_str(), org_policy.as_str()));

    // Run again, the approval is written; the replay of the policy that now runs is the
    // reference from then on.
    let compiled = e.approve(T, better.record.version, "Dana").await.unwrap();
    assert_eq!(compiled.version, candidate[0].policy_version);
    let now = reference(e.clone()).await;
    assert_eq!((now.policy_version.as_str(), now.metrics.stale_rate), (compiled.version.as_str(), Some(0.0)));
}

/// Finding 4906900999: an approval is held to each layer's last activation, not only to the
/// version it activated. A layer that was left and activated again between the check and
/// the commit refuses the approval, although every layer has the version the check read.
#[tokio::test]
async fn an_approval_is_held_to_each_layers_activation_not_only_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")).await;
    let team = activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000")).await;
    let next = e.propose(T, &spec("", "[write_gate]\nmax_content_chars = 3500"), "cli:ada").await.unwrap();
    let before = written(&e).await;
    race.next(Meanwhile::TeamLeftAndBack(team));
    says(e.approve(T, next.record.version, "Dana").await, "active policy layers changed since this command checked them");
    assert_eq!(e.policy_source.active_layers_at(T).await.unwrap().iter().map(|(_, r)| r.version).collect::<Vec<_>>(), vec![1, team], "the versions are what the check read");
    let after = written(&e).await;
    assert_eq!((&after.0, after.2), (&before.0, before.2), "the refused approval wrote no version, approval or audit event");
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(1));
    // With nothing in between it is written.
    e.approve(T, next.record.version, "Dana").await.unwrap();
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, Some(next.record.version));
}

/// Findings 4906900947 and 4906900985: what an upper layer's approval overrides does not
/// depend on who is in which team at that moment. The tenant's policy is compared with
/// every agent's layer directly, and a team's with every agent's layer: for a member the
/// override needs the approver's word, for another agent it is reported and recorded as
/// `potential`. A move between teams afterwards finds nothing the approval did not report.
#[tokio::test]
async fn an_upper_layers_override_check_does_not_depend_on_team_membership() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let other = format!("agent = \"{OTHER}\"");
    let (bot_label, other_label) = (format!("agent:{BOT}"), format!("agent:{OTHER}"));
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")).await;
    // An agent outside the team sets 3500; the team sets 2000.
    activate(&e, &spec(&other, "[write_gate]\nmax_content_chars = 3500")).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000")).await;
    let limit =
        |c: &[PolicyConflict]| c.iter().filter(|c| c.path == "write_gate.max_content_chars").map(|c| (c.upper.clone(), c.lower.clone(), c.rule, c.potential)).collect::<Vec<_>>();

    // The team proposes 3000. The other agent's 3500 would be overridden if it joined:
    // reported with the proposal, marked, and no acknowledgement is asked for it.
    let rec = e.propose(T, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000"), "cli:ada").await.unwrap();
    assert_eq!(
        limit(&rec.conflicts),
        vec![("team:support".to_string(), other_label.clone(), ConflictRule::Overridden, true), ("org".to_string(), "team:support".to_string(), ConflictRule::Strictest, false)]
    );
    let potential = rec.conflicts.iter().find(|c| c.potential).unwrap();
    assert!(potential.reason.contains("is not in the team now") && potential.reason.contains("becomes a member"), "{}", potential.reason);
    e.approve(T, rec.record.version, "Dana").await.unwrap();
    let approved = audits(&e, "policy.approve").await;
    let last = approved.last().unwrap();
    assert!(last.get("accepted_conflicts").is_none(), "{last}");
    assert_eq!(
        last["conflicts"].as_array().unwrap().iter().find(|c| c["lower"] == serde_json::json!(other_label)).unwrap(),
        &serde_json::json!({ "path": "write_gate.max_content_chars", "upper": "team:support", "lower": other_label, "rule": "overridden", "winner": "team:support", "potential": true })
    );

    // A member's layer: the override applies now, and needs the approver's word. The
    // potential one is still only recorded.
    activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 2500")).await;
    let rec = e.propose(T, &spec(TEAM, "[write_gate]\nmax_content_chars = 2200"), "cli:ada").await.unwrap();
    let refused = says(e.approve(T, rec.record.version, "Dana").await, "overrides 1 setting of the layers under it");
    assert!(refused.contains(&bot_label) && !refused.contains(&other_label), "{refused}");
    e.approve_accepting(T, rec.record.version, "Dana").await.unwrap();
    let approved = audits(&e, "policy.approve").await;
    let last = approved.last().unwrap();
    assert_eq!(last["accepted_conflicts"].as_array().unwrap().iter().map(|c| c["lower"].clone()).collect::<Vec<_>>(), vec![serde_json::json!(bot_label)]);
    assert_eq!(
        last["conflicts"].as_array().unwrap().iter().filter(|c| c["potential"] == serde_json::json!(true)).map(|c| c["lower"].clone()).collect::<Vec<_>>(),
        vec![serde_json::json!(other_label)]
    );

    // The other agent joins the team. Its 3500 is now void under the team's 2200, as the
    // team's approvals recorded it could be; the status shows it.
    let mut moved = Principal::new(OTHER, T, PrincipalKind::Agent, "test");
    moved.team = Some("support".into());
    e.store.principal_put(&moved).await.unwrap();
    let s = e.status(T, &Layer::Org).await.unwrap();
    let of_other = s.layers.iter().find(|l| l.layer == other_label).unwrap();
    assert_eq!(of_other.overridden.iter().map(|c| c.upper.as_str()).collect::<Vec<_>>(), vec!["team:support"]);

    // The tenant's policy at 3000: the agent's 3500 is hidden behind its team's 2200 today.
    // The check compares the tenant's policy with the agent's layer directly, so the
    // override is found whichever team the agent is in, and the same for both.
    let tighter = spec("", "[write_gate]\nmax_content_chars = 3000");
    let inside = e.validate(T, &tighter).await.unwrap().conflicts;
    assert_eq!(
        limit(&inside),
        vec![
            ("org".to_string(), other_label.clone(), ConflictRule::Overridden, false),
            ("org".to_string(), bot_label.clone(), ConflictRule::Strictest, false),
            ("org".to_string(), "team:support".to_string(), ConflictRule::Strictest, false),
        ]
    );
    let rec = e.propose(T, &tighter, "cli:ada").await.unwrap();
    let refused = says(e.approve(T, rec.record.version, "Dana").await, "overrides 1 setting of the layers under it");
    assert!(refused.contains(&other_label), "{refused}");
    // The agent leaves the team for one without a layer: the check answers the same, so
    // an approval prepared before the move acknowledged exactly what applies after it.
    moved.team = Some("sales".into());
    e.store.principal_put(&moved).await.unwrap();
    assert_eq!(e.validate(T, &tighter).await.unwrap().conflicts, inside);
    e.approve_accepting(T, rec.record.version, "Dana").await.unwrap();
    let approved = audits(&e, "policy.approve").await;
    assert_eq!(approved.last().unwrap()["accepted_conflicts"][0]["lower"], serde_json::json!(other_label));
    assert_eq!(e.policy_for_actor(T, Some(OTHER)).await.unwrap().policy.write_gate.max_content_chars, 3000);
}

/// Follow-up on finding 4906373759: an agent's layer is approved, rolled back or reset
/// only while the agent is in the team the command found it in. The team decides which
/// layer is above the agent's: what its spec was compared with and what the gate's
/// reference was merged from. A move between the check and the commit refuses the commit,
/// with nothing written; run again, the command is checked against the new team's layer.
#[tokio::test]
async fn an_agents_layer_is_written_only_while_the_agent_is_in_the_team_it_was_checked_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    let agent = Layer::Agent(BOT.into());
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000")).await;
    activate(&e, &spec("team = \"sales\"", "[write_gate]\nmax_content_chars = 1000")).await;
    // Under the support team's 3000 the agent's 2500 tightens.
    let rec = e.propose(T, &spec(AGENT, "[write_gate]\nmax_content_chars = 2500"), "cli:ada").await.unwrap();
    let before = written(&e).await;
    race.next(Meanwhile::BotMoved(Some("sales")));
    let refused = says(e.approve(T, rec.record.version, "Dana").await, "the team of agent:support-bot changed since this command checked it");
    assert!(refused.contains(&format!("policy v{} is not approved", rec.record.version)), "{refused}");
    assert_eq!(written(&e).await, before, "the refused approval wrote something");
    // Run again: compared with the sales team's layer, which it would loosen.
    says(e.approve(T, rec.record.version, "Dana").await, "would loosen what the team:sales layer sets");
    // Back in support it is approved; nothing happens in between.
    race.run(vec![Meanwhile::BotMoved(Some("support"))]).await;
    e.approve(T, rec.record.version, "Dana").await.unwrap();
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().policy.write_gate.max_content_chars, 2500);

    // A reset reads what the agent inherits (its team's policy) and answers with it: a
    // move before the commit refuses it instead of recording the other team's policy.
    let before = written(&e).await;
    race.next(Meanwhile::BotMoved(None));
    says(e.rollback(T, &agent, Some(PolicyTarget::Default), "Dana").await, "the team of agent:support-bot changed since this command checked it");
    assert_eq!(written(&e).await, before);
    // Run again with the agent in no team: it inherits the tenant's policy.
    let inherited = e.rollback(T, &agent, Some(PolicyTarget::Default), "Dana").await.unwrap();
    assert_eq!((inherited.policy.write_gate.max_content_chars, inherited.version.as_str()), (4000, e.policy_for(T).await.unwrap().version.as_str()));
    // A rollback to a version is checked the same way.
    race.next(Meanwhile::BotMoved(Some("sales")));
    says(e.rollback(T, &agent, Some(PolicyTarget::Version(rec.record.version)), "Dana").await, "the team of agent:support-bot changed since this command checked it");
}

/// Finding 4906900955: a team's or agent's layer reset to `default` answers with the
/// policy its callers inherit, and is written only while the layers that policy was read
/// from are the ones active: the answer and the audit event are of what runs. A reset of
/// the tenant's policy depends on no layer.
#[tokio::test]
async fn a_layers_reset_is_held_to_the_inherited_policy_it_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    let team = Layer::Team("support".into());
    let wide = activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")).await;
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 3000")).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000")).await;
    // The tenant's limit changes from 3000 to 4000 after the reset read the inherited
    // policy and before it is written.
    let before = written(&e).await;
    race.next(Meanwhile::OrgRolledBack(wide));
    says(e.rollback(T, &team, Some(PolicyTarget::Default), "Dana").await, "active policy layers changed since this command checked them");
    let after = written(&e).await;
    assert_eq!((&after.0, &after.1[1], after.2), (&before.0, &before.1[1], before.2), "the refused reset wrote nothing in the team's layer and no audit event");
    // Run again: the answer and the audit event name the policy that runs for the team now.
    let inherited = e.rollback(T, &team, Some(PolicyTarget::Default), "Dana").await.unwrap();
    let running = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((inherited.policy.write_gate.max_content_chars, inherited.version.as_str()), (4000, running.version.as_str()));
    let events = audits(&e, "policy.rollback").await;
    assert_eq!((&events.last().unwrap()["layer"], &events.last().unwrap()["compiled"]), (&serde_json::json!("team:support"), &serde_json::json!(running.version)));
    // The tenant's own reset is not held to the layers under it.
    race.next(Meanwhile::TeamApproved(Box::new(spec(TEAM, "[write_gate]\nmax_content_chars = 2000"))));
    e.rollback(T, &Layer::Org, Some(PolicyTarget::Default), "Dana").await.unwrap();
    assert_eq!(e.status(T, &Layer::Org).await.unwrap().status.active, None);
}

/// Finding 4906900967: a validation and a proposal report the spec against every layer
/// above it, the tenant's policy as well as the team's, each with what runs for the agent.
#[tokio::test]
async fn a_validation_reports_the_spec_against_every_layer_above_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec("", "[ranking]\ndefault_k = 8")).await;
    activate(&e, &spec(TEAM, "[ranking]\ndefault_k = 12")).await;
    let draft = spec(AGENT, "[ranking]\ndefault_k = 4");
    let label = format!("agent:{BOT}");
    let rows =
        |c: &[PolicyConflict]| c.iter().map(|c| (c.upper.clone(), c.upper_value.clone(), c.lower.clone(), c.rule, c.winner.clone(), c.effective.clone())).collect::<Vec<_>>();
    let expected = vec![
        ("org".to_string(), serde_json::json!(8), label.clone(), ConflictRule::MostSpecific, label.clone(), serde_json::json!(4)),
        ("team:support".to_string(), serde_json::json!(12), label.clone(), ConflictRule::MostSpecific, label.clone(), serde_json::json!(4)),
    ];
    let checked = e.validate(T, &draft).await.unwrap();
    assert!(checked.valid);
    assert_eq!(rows(&checked.conflicts), expected);
    let rec = e.propose(T, &draft, "cli:ada").await.unwrap();
    assert_eq!(rows(&rec.conflicts), expected);
    assert_eq!(rows(&e.layers().version(T, rec.record.version).await.unwrap().conflicts), expected, "the version's own report");
}

/// Finding 4906900974: the policy layers know a team by one form, trimmed. A principal
/// stored with spaces around its team runs under that team's layer, and its
/// effective-policy report shows the same policy; a blank team is no team for both.
/// Finding 4907425657: the principal's own `team` is not rewritten for that. The update
/// stores it as given, as it did before layers (the value is an authorisation scope,
/// compared exactly with the team on records); the trimmed form is computed where a policy
/// layer is looked up.
#[tokio::test]
async fn a_team_has_one_form_for_the_running_policy_and_the_reports() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 60")).await;
    let org = e.policy_for(T).await.unwrap();
    let mut spaced = Principal::new("agent:spaced", T, PrincipalKind::Agent, "test");
    spaced.team = Some(" support ".into());
    e.store.principal_put(&spaced).await.unwrap();
    let mut blank = Principal::new("agent:blank", T, PrincipalKind::Agent, "test");
    blank.team = Some("  ".into());
    e.store.principal_put(&blank).await.unwrap();
    // What runs, and what the report says runs.
    let running = e.policy_for_actor(T, Some("agent:spaced")).await.unwrap();
    assert_eq!(running.policy.write_gate.max_content_chars, 60);
    let report = e.effective_principal(T, "agent:spaced").await.unwrap();
    assert_eq!((report.team.as_deref(), report.policy.version.as_str()), (Some("support"), running.version.as_str()));
    says(
        e.remember(write("agent:spaced", MemoryKind::Semantic, "The customer asked for the invoice to be sent to the billing address on file each month")).await,
        "the limit is 60",
    );
    assert_eq!(e.policy_for_actor(T, Some("agent:blank")).await.unwrap().version, org.version);
    let report = e.effective_principal(T, "agent:blank").await.unwrap();
    assert_eq!((report.team, report.policy.version.as_str()), (None, org.version.as_str()));
    // A team's proposal sees the spaced principal's layer as a member's.
    activate(&e, &spec("agent = \"agent:spaced\"", "[write_gate]\nmax_content_chars = 50")).await;
    let lower = e.propose(T, &spec(TEAM, "[write_gate]\nmax_content_chars = 40"), "cli:ada").await.unwrap();
    assert_eq!(lower.conflicts.iter().filter(|c| c.lower == "agent:agent:spaced").map(|c| (c.rule, c.potential)).collect::<Vec<_>>(), vec![(ConflictRule::Overridden, false)]);
    // The update stores the team as it is given, and the layer is found by its trimmed form.
    let put = |team: &str| memhouse_core::admin::PrincipalRequest { team: Some(team.into()), ..serde_json::from_value(serde_json::json!({})).unwrap() };
    assert_eq!(e.principal_put(T, "agent:new", &put(" support "), "ops").await.unwrap().team.as_deref(), Some(" support "));
    assert_eq!(e.store.principal_get("agent:new").await.unwrap().unwrap().team.as_deref(), Some(" support "));
    assert_eq!(e.policy_for_actor(T, Some("agent:new")).await.unwrap().policy.write_gate.max_content_chars, 60);
    // Saved again, the spaced principal is as it was: same stored team, same policy.
    let again = e.principal_put(T, "agent:spaced", &put(" support "), "ops").await.unwrap();
    assert_eq!(again.team.as_deref(), Some(" support "));
    assert_eq!(e.policy_for_actor(T, Some("agent:spaced")).await.unwrap().policy.write_gate.max_content_chars, 50);
    // A team of spaces only is stored as given too, as before layers; it names no policy
    // layer. An empty one is no team.
    assert_eq!(e.principal_put(T, "agent:new", &put("   "), "ops").await.unwrap().team.as_deref(), Some("   "));
    assert_eq!(
        e.policy_for_actor(T, Some("agent:new")).await.unwrap().version,
        e.policy_for(T).await.unwrap().version,
        "the update is seen at once, and a blank team has no layer"
    );
    assert_eq!(e.principal_put(T, "agent:new", &put(""), "ops").await.unwrap().team, None);
}

/// Finding 4907425682: a slow read of the layers does not replace what a faster one stored
/// after it began. Read A reads the team's layer at 2000 and, before it returns, a stricter
/// version is activated by another node (nothing invalidates this engine's cache) and read
/// B stores the layers with it. A answers its own request from its read and leaves B's
/// entry alone, so no later request is taken back to 2000.
#[tokio::test]
async fn a_slow_layer_read_does_not_replace_a_newer_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000")).await;
    let seen = Arc::new(std::sync::Mutex::new(None));
    e.policy_for(T).await.unwrap();
    race.after_read(Meanwhile::TeamApproved(Box::new(spec(TEAM, "[write_gate]\nmax_content_chars = 60"))));
    let (other, kept) = (e.clone(), seen.clone());
    race.after_read(Meanwhile::Do(Box::new(move || {
        Box::pin(async move {
            // Read B, whole, while read A is on its way back.
            let b = other.policy_for_actor(T, Some(BOT)).await.unwrap();
            *kept.lock().unwrap() = Some(b);
        })
    })));
    let a = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!(a.policy.write_gate.max_content_chars, 2000, "the request that was reading is answered from its own read");
    let b = seen.lock().unwrap().take().expect("read B ran inside read A");
    assert_eq!(b.policy.write_gate.max_content_chars, 60);
    // No wait: the entry is B's. Before the fix A stored its older layers over it here.
    let after = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert!(Arc::ptr_eq(&after, &b), "the cache holds {} after a slow read of 2000 returned", after.policy.write_gate.max_content_chars);
}

/// Finding 4907425689: a lookup of a caller's team that began before the layers were read
/// again does not put its answer into the entry that read made. The lookup reads `support`;
/// the principal is then moved (on another node) and the layers are read again, which
/// empties the remembered teams; the lookup's answer is dropped, so the next request asks
/// the store and finds the new team. The same for a lookup overtaken by this engine's own
/// update of the principal. A lookup nothing overtook is remembered.
#[tokio::test]
async fn a_team_lookup_overtaken_by_a_refresh_is_not_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 60")).await;
    let org = e.policy_for(T).await.unwrap();
    // The layers are cached; nothing is remembered of the bot yet.
    assert_eq!(e.policy_for_actor(T, Some(OTHER)).await.unwrap().version, org.version);
    let read = e.policies.caller_team_read(&e, T, BOT).await.unwrap();
    assert_eq!(read.team.as_deref(), Some("support"));
    // Meanwhile: the bot leaves the team, written by another node, and this engine reads
    // the layers again (as after `REFRESH`; here its entry is dropped to make it read).
    race.run(vec![Meanwhile::BotMoved(None)]).await;
    e.policies.activated(T);
    assert_eq!(e.policy_for_actor(T, Some(OTHER)).await.unwrap().version, org.version);
    assert!(!e.policies.caller_team_keep(&read), "an answer read before the refresh was put into the refreshed entry");
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().version, e.policy_for(T).await.unwrap().version, "the bot ran under the team it had left");

    // Overtaken by this engine's own update of the principal.
    let read = e.policies.caller_team_read(&e, T, BOT).await.unwrap();
    assert_eq!(read.team, None);
    let put = memhouse_core::admin::PrincipalRequest { team: Some("support".into()), ..serde_json::from_value(serde_json::json!({})).unwrap() };
    e.principal_put(T, BOT, &put, "ops").await.unwrap();
    assert!(!e.policies.caller_team_keep(&read));
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().policy.write_gate.max_content_chars, 60);

    // Nothing in between: the answer is remembered.
    let read = e.policies.caller_team_read(&e, T, OTHER).await.unwrap();
    assert!(e.policies.caller_team_keep(&read));
}

/// Finding 4907425692: a principal's move between teams changes the policy it runs under
/// at once on the engine that wrote the update (`principal_put` forgets the team this
/// engine remembered for it), without waiting for the layers to be read again.
#[tokio::test]
async fn a_team_move_applies_at_once_on_the_engine_that_wrote_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 60")).await;
    activate(&e, &spec("team = \"sales\"", "[write_gate]\nmax_content_chars = 80")).await;
    let put = |team: &str| memhouse_core::admin::PrincipalRequest { team: Some(team.into()), ..serde_json::from_value(serde_json::json!({})).unwrap() };
    let limit = |e: Layered| async move { e.policy_for_actor(T, Some(BOT)).await.unwrap().policy.write_gate.max_content_chars };
    // The bot's team is remembered with the cached layers.
    assert_eq!(limit(e.clone()).await, 60);
    e.principal_put(T, BOT, &put("sales"), "ops").await.unwrap();
    assert_eq!(limit(e.clone()).await, 80, "the engine that moved the bot still ran it under its old team");
    e.principal_put(T, BOT, &put(""), "ops").await.unwrap();
    assert_eq!(limit(e.clone()).await, e.policy_for(T).await.unwrap().policy.write_gate.max_content_chars);
}

/// Findings 4906900940 and 4906900944: the worker checks a queued record against the limit
/// in the length admission measured, the content's before redaction, so a record that
/// passed admission is not rejected because its redaction marker is longer than what it
/// replaced; a record queued without that count is not checked again; and a record the
/// worker did reject for its size does not answer a later write of the same content as its
/// duplicate once the limit allows it.
#[tokio::test]
async fn the_workers_limit_is_admissions_and_a_size_rejection_is_no_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let agent = Layer::Agent(BOT.into());
    let queued = |content: &str| RememberRequest { wait: false, ..write(BOT, MemoryKind::Semantic, content) };
    let drain = |e: Layered, keep_count: bool| async move {
        loop {
            let claimed = e.intake.claim(10, 60, None).await.unwrap();
            if claimed.is_empty() {
                break;
            }
            for mut job in claimed {
                if !keep_count {
                    // As a record queued before the count was kept.
                    job.proposal.records.iter_mut().for_each(|r| r.chars = None);
                }
                assert!(e.process_job(job, std::time::Instant::now()).await.unwrap());
            }
        }
    };
    // 60 characters, of which a number that is redacted to a longer marker.
    let exact = "The number the customer gave on the call is 123-45-6789 fine";
    assert_eq!(exact.chars().count(), 60);
    activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 60")).await;
    let id = e.remember(queued(exact)).await.unwrap().id;
    // Only the ranking changes while it waits: the limit is still 60.
    activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 60\n[ranking]\ndefault_k = 9")).await;
    drain(e.clone(), true).await;
    let stored = e.store.get(T, id).await.unwrap().unwrap();
    assert!(stored.content.contains("[REDACTED:ssn]") && stored.content.chars().count() > 60, "{}", stored.content);
    assert_eq!(stored.status.as_str(), "committed", "a write admission accepted was rejected for the length of its redaction");

    // The limit is lowered while two long records wait. One carries its count and is
    // rejected; one is as if queued before the count was kept, and is not checked again.
    e.rollback(T, &agent, Some(PolicyTarget::Default), "Dana").await.unwrap();
    let long = "The customer asked for the invoice to be sent to the billing address on file each month";
    let older = e.remember(queued("The customer asked for a copy of every invoice to be kept at the head office address")).await.unwrap().id;
    activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 60")).await;
    drain(e.clone(), false).await;
    assert_eq!(e.store.get(T, older).await.unwrap().unwrap().status.as_str(), "committed");
    e.rollback(T, &agent, Some(PolicyTarget::Default), "Dana").await.unwrap();
    let over = e.remember(queued(long)).await.unwrap().id;
    activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 60")).await;
    drain(e.clone(), true).await;
    let rejected = e.store.get(T, over).await.unwrap().unwrap();
    assert_eq!((rejected.status.as_str(), &rejected.metadata["rejected_for"]), ("rejected", &serde_json::json!("write_gate.max_content_chars")));
    // While the limit stands, admission refuses the same content, as before.
    says(e.remember(write(BOT, MemoryKind::Semantic, long)).await, "the limit is 60");
    // The limit allows it again: a new write, not the rejected record as its duplicate.
    e.rollback(T, &agent, Some(PolicyTarget::Default), "Dana").await.unwrap();
    // A record that only carries the worker's mark, as metadata of an older version or an
    // imported file can, is the duplicate it was: the worker did not reject it.
    let judged = "The customer said that the head office is closed for the whole of August";
    let id = e.remember(write(BOT, MemoryKind::Semantic, judged)).await.unwrap().id;
    sql_on(
        &dir.path().join("memhouse.db"),
        &format!("UPDATE mh_memory SET status = 'rejected', metadata = '{{\"rejected_for\":\"write_gate.max_content_chars\"}}' WHERE id = '{id}'"),
    );
    let repeat = e.remember(write(BOT, MemoryKind::Semantic, judged)).await.unwrap();
    assert_eq!((repeat.id, repeat.deduplicated), (id, true));
    let again = e.remember(write(BOT, MemoryKind::Semantic, long)).await.unwrap();
    assert_eq!((again.status.as_str(), again.deduplicated), ("committed", false));
    assert_ne!(again.id, over);
    assert_eq!(e.store.get(T, over).await.unwrap().unwrap().status.as_str(), "rejected", "the rejected record stays as the record of that refusal");
    // Committed records are deduplicated as before.
    let third = e.remember(write(BOT, MemoryKind::Semantic, long)).await.unwrap();
    assert_eq!((third.id, third.deduplicated), (again.id, true));
}

/// Finding 4906900969: a read of the layers that an invalidation overtook is not kept. An
/// approval commits and invalidates the cache while a refresh, which read the layers just
/// before the commit, is on its way back: the old layers are not stored with a fresh
/// time, so the next request reads the new ones at once.
#[tokio::test]
async fn a_layer_read_overtaken_by_an_invalidation_is_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000")).await;
    // The refresh reads the team's layer at 2000; before it returns, a stricter version
    // is approved in the team's layer and the cache is invalidated for it.
    e.policy_for(T).await.unwrap();
    race.after_read(Meanwhile::TeamApproved(Box::new(spec(TEAM, "[write_gate]\nmax_content_chars = 60"))));
    race.after_read(Meanwhile::Invalidated(e.policies.clone()));
    let during = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!(during.policy.write_gate.max_content_chars, 2000, "the request that was reading is answered from its read");
    // No wait: the overtaken read was not stored, so this request reads the layers again.
    let after = e.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!(after.policy.write_gate.max_content_chars, 60, "the layers read before the approval were cached after it");
    // A read nothing overtook is kept: the next request is answered from the cache.
    assert!(Arc::ptr_eq(&after, &e.policy_for_actor(T, Some(BOT)).await.unwrap()));
}

fn as_admin(e: &Layered, principal: Principal) -> memhouse_core::caller::Caller {
    use memhouse_core::identity::{Identity, Via};
    e.caller(Identity {
        scopes: PrincipalKind::User.permissions().into_iter().chain([memhouse_core::identity::perm::PRINCIPAL.to_string()]).collect(),
        principal,
        user: None,
        key_id: None,
        expires_at: None,
        via: Via::Key,
    })
}

fn attributes(team: Option<&str>) -> memhouse_core::admin::PrincipalRequest {
    memhouse_core::admin::PrincipalRequest { team: team.map(str::to_string), ..serde_json::from_value(serde_json::json!({})).unwrap() }
}

/// A caller held by a layer does not make itself a principal, or a key of one, that the layer
/// does not hold; without a layer over the caller nothing is asked.
#[tokio::test]
async fn a_caller_under_a_layer_manages_nobody_outside_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let me = e.store.principal_get(BOT).await.unwrap().unwrap();
    let caller = as_admin(&e, me);
    let key = |of: &str| memhouse_core::admin::KeyRequest { principal: of.into(), ..serde_json::from_value(serde_json::json!({ "principal": of })).unwrap() };
    caller.principal_put("agent:free", &attributes(None)).await.unwrap();
    caller.key_create(&key(OTHER)).await.unwrap();

    activate(&e, &spec(TEAM, "[recall]\ndenied_labels = [\"finance\"]")).await;
    for team in [None, Some("sales")] {
        says(caller.principal_put("agent:helper", &attributes(team)).await, "under the policy layer of the team support");
        says(caller.principal_put(BOT, &attributes(team)).await, "under the policy layer of the team support");
    }
    says(caller.key_create(&key(OTHER)).await, "under the policy layer of the team support");
    // Nor is one it does not hold taken into the team, disabled, or its key ended.
    says(caller.principal_put(OTHER, &attributes(Some("support"))).await, "under the policy layer of the team support");
    says(caller.principal_set_disabled(OTHER, true).await, "under the policy layer of the team support");
    let (theirs, _) = e.key_create(T, OTHER, None, None, "ops", None).await.unwrap();
    says(caller.key_revoke(&theirs.id).await, "under the policy layer of the team support");
    let mut user = Principal::new("user:lead", T, PrincipalKind::User, "test");
    user.team = Some("support".into());
    e.store.principal_put(&user).await.unwrap();
    let token = |agent: &str| memhouse_core::types::TokenRequest { agent: Some(agent.into()), ..serde_json::from_value(serde_json::json!({})).unwrap() };
    says(as_admin(&e, user.clone()).issue_token(token(OTHER)).await, "under the policy layer of the team support");
    says(as_admin(&e, user).issue_token(token(BOT)).await, "this credential can't issue tokens");
    assert_eq!(e.store.principal_get(OTHER).await.unwrap().map(|p| (p.team, p.disabled_at.is_some())), Some((None, false)));
    assert!(e.store.api_key_get(&theirs.id).await.unwrap().unwrap().revoked_at.is_none());

    caller.principal_put("agent:helper", &attributes(Some("support"))).await.unwrap();
    caller.key_create(&key("agent:helper")).await.unwrap();

    // Its own layer holds no other principal, of its team or not.
    activate(&e, &spec(AGENT, "[recall]\ndenied_labels = [\"finance\", \"legal\"]")).await;
    says(caller.key_create(&key("agent:helper")).await, "a policy layer of its own");
    says(caller.principal_set_disabled("agent:helper", true).await, "a policy layer of its own");
    caller.principal_put(BOT, &attributes(Some("support"))).await.unwrap();
}

/// The layers, with a principal moved to the sales team by someone else just before or just after
/// they are asked who may manage whom.
struct MovedMeanwhile {
    inner: LayeredPolicies,
    who: &'static str,
    before: bool,
}

impl MovedMeanwhile {
    async fn go(&self, e: &Engine) {
        let mut p = e.store.principal_get(self.who).await.unwrap().unwrap();
        p.team = Some("sales".into());
        e.store.principal_put(&p).await.unwrap();
    }
}

#[async_trait::async_trait]
impl PolicyLayers for MovedMeanwhile {
    async fn policy_for(&self, engine: &Engine, tenant: &str, actor: &str) -> anyhow::Result<Arc<CompiledPolicy>> {
        self.inner.policy_for(engine, tenant, actor).await
    }
    async fn check_under(&self, engine: &Engine, tenant: &str, spec: &PolicySpec) -> anyhow::Result<UnderCheck> {
        self.inner.check_under(engine, tenant, spec).await
    }
    async fn may_manage(&self, engine: &Engine, me: &Principal, id: &str, teams: &[Option<&str>]) -> anyhow::Result<Option<String>> {
        if self.before {
            self.go(engine).await;
        }
        let r = self.inner.may_manage(engine, me, id, teams).await;
        if !self.before {
            self.go(engine).await;
        }
        r
    }
    fn reconfigured(&self) -> Arc<dyn PolicyLayers> {
        self.inner.reconfigured()
    }
    fn activated(&self, tenant: &str) {
        self.inner.activated(tenant)
    }
    fn principal_changed(&self, tenant: &str, principal: &str) {
        self.inner.principal_changed(tenant, principal)
    }
}

/// Both teams of an update are judged by one read of the caller's team, and the judgement holds
/// until the update is written: the caller or the principal moved to another team in between
/// refuses it, and the move is not undone.
#[tokio::test]
async fn an_update_judged_before_a_move_is_refused() {
    const HELPER: &str = "agent:helper";
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    for team in [TEAM, "team = \"sales\""] {
        activate(&e, &spec(team, "[recall]\ndenied_labels = [\"finance\"]")).await;
    }
    let me = e.store.principal_get(BOT).await.unwrap().unwrap();
    for (who, before, disable, to, says_what) in [
        (HELPER, false, false, "support", "the team of agent:helper changed"),
        (HELPER, false, true, "support", "the team of agent:helper changed"),
        (BOT, false, false, "support", "the team of agent:support-bot changed"),
        (BOT, false, true, "support", "the team of agent:support-bot changed"),
        // Neither of the caller's teams allows a move of the helper from the one to the other.
        (BOT, true, false, "sales", "under the policy layer of the team sales"),
    ] {
        for id in [BOT, HELPER] {
            e.principal_put(T, id, &attributes(Some("support")), "ops").await.unwrap();
        }
        let moving = Engine::clone(&e).with_policy_layers(Arc::new(MovedMeanwhile { inner: LayeredPolicies::default(), who, before }));
        let caller = moving.caller(as_admin(&e, me.clone()).who);
        let refused = if disable { caller.principal_set_disabled(HELPER, true).await } else { caller.principal_put(HELPER, &attributes(Some(to))).await };
        says(refused, says_what);
        let helper = e.store.principal_get(HELPER).await.unwrap().unwrap();
        assert_eq!((helper.team.as_deref(), helper.disabled_at), (Some(if who == HELPER { "sales" } else { "support" }), None));
    }
}

/// A credential is made, replaced or ended for a principal of the team it was judged in: moved
/// meanwhile, it gets no key and no token, and keeps the ones it has.
#[tokio::test]
async fn a_credential_judged_before_a_move_is_refused() {
    const HELPER: &str = "agent:helper";
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec(TEAM, "[recall]\ndenied_labels = [\"finance\"]")).await;
    for id in [BOT, HELPER] {
        e.principal_put(T, id, &attributes(Some("support")), "ops").await.unwrap();
    }
    let (theirs, _) = e.key_create(T, HELPER, None, None, "ops", None).await.unwrap();
    let mut lead = Principal::new("user:lead", T, PrincipalKind::User, "test");
    lead.team = Some("support".into());
    e.store.principal_put(&lead).await.unwrap();
    let me = e.store.principal_get(BOT).await.unwrap().unwrap();
    let key = serde_json::from_value(serde_json::json!({ "principal": HELPER })).unwrap();
    let token = |agent: &str| memhouse_core::types::TokenRequest { agent: Some(agent.into()), ..serde_json::from_value(serde_json::json!({})).unwrap() };
    let events = async |action: &str| e.store.audit_log(T, 200).await.unwrap().iter().filter(|a| a.action == action).count();
    for (who, leads) in [(HELPER, false), (BOT, false), (HELPER, true), ("user:lead", true)] {
        let moving = Engine::clone(&e).with_policy_layers(Arc::new(MovedMeanwhile { inner: LayeredPolicies::default(), who, before: false }));
        let back = async || {
            let mut p = e.store.principal_get(who).await.unwrap().unwrap();
            assert_eq!(p.team.as_deref(), Some("sales"));
            p.team = Some("support".into());
            e.store.principal_put(&p).await.unwrap();
        };
        let changed = format!("the team of {who} changed");
        if leads {
            let mut who = as_admin(&e, lead.clone()).who;
            who.key_id = Some("k-lead".into());
            says(moving.caller(who).issue_token(token(HELPER)).await, &changed);
            back().await;
        } else {
            let caller = moving.caller(as_admin(&e, me.clone()).who);
            says(caller.key_create(&key).await, &changed);
            back().await;
            says(caller.key_rotate(&theirs.id, &serde_json::from_value(serde_json::json!({})).unwrap()).await, &changed);
            back().await;
            says(caller.key_revoke(&theirs.id).await, &changed);
            back().await;
        }
    }
    let keys = e.store.api_keys(Some(HELPER)).await.unwrap();
    assert_eq!(keys.iter().map(|k| (&k.id, k.expires_at, k.revoked_at)).collect::<Vec<_>>(), [(&theirs.id, None, None)]);
    assert_eq!((events("key.create").await, events("key.rotate").await, events("key.revoke").await, events("token.issue").await), (1, 0, 0, 0));
    // With nobody moving, the same calls go through.
    let caller = as_admin(&e, me);
    let rotated = caller.key_rotate(&theirs.id, &serde_json::from_value(serde_json::json!({})).unwrap()).await.unwrap();
    caller.key_revoke(&rotated.info.id).await.unwrap();
    let mut who = as_admin(&e, lead).who;
    who.key_id = Some("k-lead".into());
    e.caller(who).issue_token(token(HELPER)).await.unwrap();
    assert_eq!((events("key.create").await, events("key.rotate").await, events("key.revoke").await, events("token.issue").await), (2, 1, 1, 1));
}

/// A label the writer's layer has denied since the write was queued rejects it, as admission
/// refuses it now, for a single write and for a round of a conversation; the same content without
/// the label is a new write.
#[tokio::test]
async fn a_label_denied_while_a_write_waits_rejects_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let drain = async || loop {
        let claimed = e.intake.claim(10, 60, None).await.unwrap();
        if claimed.is_empty() {
            break;
        }
        for job in claimed {
            assert!(e.process_job(job, std::time::Instant::now()).await.unwrap());
        }
    };
    let note = "The customer's lawyer asked for the contract of last year";
    let labelled = |label: &str| RememberRequest { wait: false, labels: vec![label.into()], ..write(BOT, MemoryKind::Working, note) };
    let talk = |label: &str| memhouse_core::types::IngestRequest {
        tenant: Some(T.into()),
        subject: Some("customer:1".into()),
        actor: Some(BOT.into()),
        labels: vec![label.into()],
        messages: vec![serde_json::from_value(serde_json::json!({ "role": "user", "content": "My lawyer wants a copy of the contract" })).unwrap()],
        ..Default::default()
    };
    let id = e.remember(labelled("legal")).await.unwrap().id;
    let round = e.ingest(talk("legal")).await.unwrap().ids[0];
    activate(&e, &spec(TEAM, "[recall]\ndenied_labels = [\"legal\"]")).await;
    drain().await;
    for id in [id, round] {
        let m = e.store.get(T, id).await.unwrap().unwrap();
        assert_eq!((m.status.as_str(), &m.metadata["rejected_for"]), ("rejected", &serde_json::json!("recall.denied_labels")), "{}", m.content);
        let events = e.store.audit_log(T, 100).await.unwrap();
        assert!(events.iter().any(|a| a.action == "memory.reject" && a.memory_id == Some(id) && a.detail["reason"].as_str().is_some_and(|r| r.contains("label legal is denied"))));
    }
    // The layer allows another label: what was rejected is no duplicate.
    let again = e.remember(labelled("contracts")).await.unwrap();
    let talked = e.ingest(talk("contracts")).await.unwrap();
    assert_eq!((again.deduplicated, talked.deduplicated), (false, 0));
    drain().await;
    for id in [again.id, talked.ids[0]] {
        assert_eq!(e.store.get(T, id).await.unwrap().unwrap().status.as_str(), "committed");
    }
}

/// The tenant's policy and the layers come from one read: a policy this engine still remembers
/// from before is not run with the layers as they are now. Here every state of the tenant denies
/// the label, by the team's layer and then by the tenant's own policy.
#[tokio::test]
async fn the_tenants_policy_and_its_layers_are_of_one_moment() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec("", "[ranking]\ndefault_k = 9")).await;
    activate(&e, &spec(TEAM, "[recall]\ndenied_labels = [\"finance\"]")).await;
    let denying = e.propose(T, &spec("", "[recall]\ndenied_labels = [\"finance\"]"), "cli:ada").await.unwrap().record.version;
    // This engine knows the tenant's policy, and not yet its layers.
    assert!(e.policy_for(T).await.unwrap().policy.recall.denied_labels.is_empty());
    assert!(approve_in(&*e.store, "", denying, "Eve", "policy-elsewhere").await.unwrap());
    activate_in(&*e.store, "team:support", None, "policy-elsewhere", "rollback", "Eve").await.unwrap();
    for who in [BOT, OTHER] {
        assert_eq!(e.policy_for_actor(T, Some(who)).await.unwrap().policy.recall.denied_labels, vec!["finance"], "{who}");
    }
}

/// What a layer asks to be audited is audited on the file path of a read too.
#[tokio::test]
async fn a_file_touched_read_is_audited_as_the_layer_asks() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec(TEAM, "[recall]\naudit_reads = true")).await;
    let touch = |id: &'static str| {
        let e = e.clone();
        async move {
            let mut p = Principal::new(id, T, PrincipalKind::Agent, "test");
            p.team = (id == BOT).then(|| "support".to_string());
            let req = serde_json::from_value(serde_json::json!({ "subject": "repo:app", "files": [{ "path": "src/a.rs" }] })).unwrap();
            as_admin(&e, p).file_touched(req).await.unwrap();
        }
    };
    touch(OTHER).await;
    assert!(audits(&e, "memory.recall").await.is_empty(), "the tenant does not audit reads");
    touch(BOT).await;
    assert_eq!(audits(&e, "memory.recall").await.len(), 1);
}

/// An engine rebuilt for another configuration still merges the layers, under that configuration.
#[tokio::test]
async fn a_reconfigured_engine_keeps_its_layers() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 60")).await;
    assert_eq!(e.policy_for_actor(T, Some(BOT)).await.unwrap().policy.write_gate.max_content_chars, 60);
    let mut cfg = (*e.cfg).clone();
    cfg.memory.default_k = 3;
    let again = e.engine.clone().reconfigure(cfg);
    let p = again.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((p.policy.write_gate.max_content_chars, p.policy.ranking.default_k), (60, 3));
}

/// The configuration changed under an approved layer. What the layer restricts still runs, the
/// configuration's value where that is stricter now; where the restrictions can't be kept, the
/// layer's callers are refused and nobody else is.
#[tokio::test]
async fn a_layer_the_configuration_outgrew_never_loses_its_restrictions() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000\n[memory_types]\nallowed = [\"semantic\"]\n[language]\nenabled = [\"en\"]")).await;
    let with = |change: &dyn Fn(&mut Config)| {
        let mut cfg = (*e.cfg).clone();
        change(&mut cfg);
        Layered::new(e.engine.clone().reconfigure(cfg))
    };
    let lower = with(&|c| c.governance.max_content_chars = 2000);
    let p = lower.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((p.policy.write_gate.max_content_chars, p.policy.memory_types.allowed.clone()), (2000, vec![MemoryKind::Semantic]));
    let status = lower.status(T, &Layer::Team("support".into())).await.unwrap().status;
    assert!(status.warning.as_deref().is_some_and(|w| w.contains("the configuration's value runs")), "{:?}", status.warning);

    let nothing_shared = with(&|c| c.language.enabled = vec!["de".into()]);
    says(nothing_shared.policy_for_actor(T, Some(BOT)).await, "refused rather than run without its restrictions");
    nothing_shared.policy_for_actor(T, Some(OTHER)).await.unwrap();
}

/// The configuration changed under the tenant's own policy. Its settings that still compile run,
/// as in the open source engine, for callers without a layer and under the layers alike.
#[tokio::test]
async fn a_tenants_policy_the_configuration_outgrew_keeps_its_other_limits() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let org = "[retention]\nepisodic_days = 300\n[write_gate]\nmax_content_chars = 1000\n[memory_types]\nallowed = [\"semantic\", \"episodic\"]\n[ranking]\ndefault_k = 7";
    activate(&e, &spec("", org)).await;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 800")).await;
    let mut cfg = (*e.cfg).clone();
    cfg.governance.episodic_retention_days = 90;
    let plain = e.engine.clone().reconfigure(cfg);
    let stricter = Layered::new(plain.clone());

    let alone = plain.policy_for(T).await.unwrap();
    let theirs = stricter.policy_for_actor(T, Some(OTHER)).await.unwrap();
    assert_eq!((&theirs.version, &theirs.policy.spec), (&alone.version, &alone.policy.spec), "another policy than without layers");
    let p = stricter.policy_for_actor(T, Some(BOT)).await.unwrap();
    assert_eq!((p.policy.write_gate.max_content_chars, p.policy.ranking.default_k, p.policy.retention.episodic_days), (800, 7, 90));
    assert_eq!(p.policy.memory_types.allowed.len(), 2);

    let eff = stricter.effective(T, Some("support"), None).await.unwrap();
    assert!(eff.warnings.iter().any(|w| w.contains("the org layer no longer compiles") && w.contains("runs without retention")), "{:?}", eff.warnings);
    let k = eff.fields.iter().find(|f| f.path == "ranking.default_k").unwrap();
    assert_eq!(k.layer, "org");
}

/// A team's approval asks for the approver's word by who is in the team; an agent that joins
/// between that check and the commit makes the approval run again.
#[tokio::test]
async fn a_teams_layer_is_written_only_while_the_agents_are_in_the_teams_it_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let race = Racing::over(&mut e, dir.path());
    race.run(vec![Meanwhile::BotMoved(None)]).await;
    activate(&e, &spec(AGENT, "[write_gate]\nmax_content_chars = 2500")).await;
    let rec = e.propose(T, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000"), "cli:ada").await.unwrap();
    let before = written(&e).await;
    race.next(Meanwhile::BotMoved(Some("support")));
    says(e.approve(T, rec.record.version, "Dana").await, "the team of agent:support-bot changed since this command checked it");
    assert_eq!(written(&e).await, before, "the refused approval wrote something");
    says(e.approve(T, rec.record.version, "Dana").await, "overrides 1 setting of the layers under it");
    e.approve_accepting(T, rec.record.version, "Dana").await.unwrap();
}

/// An install approves the package's policy, so it is held to a dry run where one is asked for.
#[tokio::test]
async fn a_template_install_is_held_to_a_required_dry_run() {
    use memhouse_core::template_install::InstallOptions;
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path()).await;
    let mut cfg = (*e.cfg).clone();
    cfg.extensions.insert("policy_layers".into(), serde_json::json!({ "require_dry_run": true }));
    e.cfg = Arc::new(cfg);
    let package = memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap();
    let refused = format!("{:#}", e.template_install(T, &package, "ops:ada", InstallOptions::default()).await.unwrap_err());
    assert!(refused.contains("it has no dry run"), "{refused}");
    assert!(e.policy_source.specs(T).await.unwrap().is_empty(), "nothing was installed");
}

/// A template's rollback names what the policy it brings back overrides, as any rollback does.
#[tokio::test]
async fn a_template_rollback_audits_what_it_overrides() {
    use memhouse_core::template_install::InstallOptions;
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 1000")).await;
    let package = memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap();
    e.template_install(T, &package, "ops:ada", InstallOptions::default()).await.unwrap();
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 1500")).await;
    e.template_rollback(T, "support", "ops:ada").await.unwrap();
    let last = audits(&e, "policy.rollback").await.pop().unwrap();
    assert_eq!(
        (&last["to"], &last["overridden"][0]["path"], &last["overridden"][0]["lower"]),
        (&serde_json::json!(1), &serde_json::json!("write_gate.max_content_chars"), &serde_json::json!("team:support"))
    );
}
