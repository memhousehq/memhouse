// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! What policy layers guarantee (POL-06), end to end through callers authenticated as the
//! principals named, on a Lite file and, where `MEMHOUSE_TEST_POSTGRES_URL` names a server on which
//! databases can be created, on Postgres:
//!
//! - `policy_layers_tighten_only` (POL-06, PR-1): a team's or an agent's layer that would
//!   loosen the tenant's policy is refused, with nothing stored or activated and the refusal
//!   audited; an agent under a stricter layer is held to it on writes and reads, and another
//!   agent of the same tenant is not;
//! - `policy_conflicts_reported` (POL-06): every conflict in a constructed set of layers is
//!   reported with the rule that decides it and the layer that wins, and the policy that runs
//!   is what the report says;
//! - `policy_override_acknowledged` (POL-06): a change of the tenant's policy that makes a
//!   setting of a lower layer void is reported with its proposal and not approved without the
//!   approver's acknowledgement, which the audit event then carries; the stricter value runs;
//! - `policy_dry_run_changes_nothing` (POL-05): a dry run of a stricter layer over its callers'
//!   writes and recalls finds what it changes and leaves one audit event, without content, and
//!   nothing else;
//! - `policy_dry_run_foretells` (POL-05, QUAL-05): what the report says a layer would refuse,
//!   hold, redact and no longer recall is what happens once it is active, and its gate is the
//!   approval's;
//! - `policy_draft_never_applies` (POL-02, PR-1): a policy drafted from plain language changes no
//!   version and no activation, whatever the model answers, and leaves its audit event, without
//!   the text, and the count of its calls; an answer that would loosen governance or a layer
//!   above makes no spec;
//! - `policy_draft_accounts_for_text` (POL-02): an instruction the model drops without a word, and a
//!   change it explains with words the text does not hold, are found by the draft's own check;
//!   such a draft is proposed only with an acknowledgement that the proposal then carries.

use memhouse_conformance::fakes::{HashEmbedder, ScriptedChat};
use memhouse_core::caller::Caller;
use memhouse_core::identity::{Identity, Principal, PrincipalKind, Via};
use memhouse_core::policy::PolicyTarget;
use memhouse_core::types::{MemoryKind, RecallRequest, RememberRequest};
use memhouse_core::{ChatModel, Config, Engine, Store};
use memhouse_ee_policy::{ConflictRule, DraftOutcome, DraftStatus, DryRunOutcome, Layer, LayerSpec, PolicyDraftRequest, PolicyDryRun, PolicyDryRunRequest};
use memhouse_store_postgres::PgStore;
use memhouse_store_sqlite::SqliteStore;
use serde_json::json;
use std::sync::Arc;

mod common;
use common::Layered;

const T: &str = "default";
const DIM: usize = 64;
const BOT: &str = "agent:gov-support";
const PEER: &str = "agent:gov-sales";
const TEAM: &str = "team = \"support\"";

async fn engine_on(store: Arc<dyn Store>) -> Layered {
    let embedder = Arc::new(HashEmbedder::new(DIM));
    store.migrate(DIM, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    Layered::new(Engine::new(store, embedder, None, cfg))
}

/// Run a scenario on each store: a new Lite file, and a database made for it on Postgres.
async fn on_each_store(name: &str, scenario: impl AsyncFn(&Layered) -> anyhow::Result<()>) {
    let dir = tempfile::tempdir().unwrap();
    let e = engine_on(Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap())).await;
    scenario(&e).await.unwrap_or_else(|err| panic!("{name} on SQLite: {err:#}"));
    let Ok(url) = std::env::var("MEMHOUSE_TEST_POSTGRES_URL") else {
        eprintln!("{name}: MEMHOUSE_TEST_POSTGRES_URL is not set, so it did not run on Postgres");
        return;
    };
    let (server, _) = url.rsplit_once('/').expect("a Postgres URL that names a database");
    let db = format!("mh_ee_{name}_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}"))).execute(&admin).await.unwrap();
    let e = engine_on(Arc::new(PgStore::connect(&format!("{server}/{db}"), 4, "").await.unwrap())).await;
    let done = scenario(&e).await;
    drop(e);
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {db} WITH (FORCE)"))).execute(&admin).await.unwrap();
    done.unwrap_or_else(|err| panic!("{name} on Postgres: {err:#}"));
}

#[tokio::test]
async fn policy_layers_tighten_only() {
    on_each_store("tighten", tighten_only).await
}

#[tokio::test]
async fn policy_conflicts_reported() {
    on_each_store("conflicts", conflicts_reported).await
}

#[tokio::test]
async fn policy_override_acknowledged() {
    on_each_store("override", override_acknowledged).await
}

#[tokio::test]
async fn policy_dry_run_changes_nothing() {
    on_each_store("dry_nothing", dry_run_changes_nothing).await
}

#[tokio::test]
async fn policy_dry_run_foretells() {
    on_each_store("dry_foretells", dry_run_foretells).await
}

#[tokio::test]
async fn policy_draft_never_applies() {
    on_each_store("draft_nothing", draft_never_applies).await
}

#[tokio::test]
async fn policy_draft_accounts_for_text() {
    on_each_store("draft_accounts", draft_accounts_for_text).await
}

/// Fails with every problem found.
fn verdict(problems: Vec<String>) -> anyhow::Result<()> {
    anyhow::ensure!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}

fn spec(scope: &str, extra: &str) -> anyhow::Result<LayerSpec> {
    LayerSpec::parse(&format!("name = \"gov\"\n[scope]\ntenant = \"{T}\"\n{scope}\n{extra}"))
}

fn agent_scope(id: &str) -> String {
    format!("agent = \"{id}\"")
}

/// An agent of the tenant, stored, and a caller authenticated as it.
async fn agent(e: &Layered, id: &str, team: Option<&str>) -> anyhow::Result<Caller> {
    let mut p = Principal::new(id, T, PrincipalKind::Agent, "bench");
    p.team = team.map(str::to_string);
    // The check is about the policy, not the review queue: the agents commit their writes.
    p.can_commit = true;
    e.store.principal_put(&p).await?;
    Ok(e.caller(Identity { scopes: PrincipalKind::Agent.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key }))
}

async fn activate(e: &Layered, s: &LayerSpec) -> anyhow::Result<u32> {
    let v = e.propose(T, s, "bench:proposer").await?.record.version;
    e.approve(T, v, "bench:approver").await?;
    Ok(v)
}

/// The audit details of an action for the tenant, oldest first.
async fn events(e: &Layered, action: &str) -> anyhow::Result<Vec<serde_json::Value>> {
    let mut all: Vec<_> = e.store.audit_log(T, 20_000).await?.into_iter().filter(|a| a.action == action).collect();
    all.sort_by_key(|a| a.id);
    Ok(all.into_iter().map(|a| a.detail).collect())
}

fn write(content: &str, kind: MemoryKind, labels: &[&str]) -> RememberRequest {
    RememberRequest {
        subject: Some("customer:gov-layers".into()),
        content: content.into(),
        kind: Some(kind),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        wait: true,
        ..Default::default()
    }
}

/// What is stored and active of the tenant's policies, as one comparable value.
async fn stored(e: &Layered) -> anyhow::Result<(usize, Vec<(String, u32)>)> {
    let active = e.status(T, &Layer::Org).await?;
    let mut layers: Vec<(String, u32)> = active.layers.iter().map(|l| (l.layer.clone(), l.version)).collect();
    layers.extend(active.status.active.map(|v| ("org".to_string(), v)));
    Ok((e.policy_source.specs(T).await?.len(), layers))
}

async fn tighten_only(e: &Layered) -> anyhow::Result<()> {
    let mut problems = vec![];
    let (bot, peer) = (agent(e, BOT, Some("support")).await?, agent(e, PEER, None).await?);
    activate(e, &spec("", "[write_gate]\nmax_content_chars = 400\n[recall]\ndenied_labels = [\"hr\"]\naudit_reads = true\n[types.semantic]\ngate = \"full\"")?).await?;
    let before = stored(e).await?;

    // Every way a lower layer could loosen the tenant's policy, from a team and from an agent.
    let loosening = [
        (TEAM.to_string(), "[write_gate]\nmax_content_chars = 4000", "write_gate.max_content_chars"),
        (TEAM.to_string(), "[recall]\ndenied_labels = [\"legal\"]", "recall.denied_labels"),
        (agent_scope(BOT), "[recall]\naudit_reads = false", "recall.audit_reads"),
        (agent_scope(BOT), "[types.semantic]\ngate = \"source\"", "types.semantic.gate"),
        (agent_scope(BOT), "[retention]\nepisodic_days = 0", "retention"),
    ];
    for (scope, extra, path) in &loosening {
        let s = spec(scope, extra)?;
        let checked = e.validate(T, &s).await?;
        if checked.valid || checked.compiled.is_some() || !checked.violations.iter().any(|v| v.path == *path) {
            problems.push(format!("{scope} {path}: validation did not refuse it: {:?}", checked.violations));
        }
        match e.propose(T, &s, "bench:proposer").await {
            Err(err) if format!("{err:#}").contains(path) => {}
            Err(err) => problems.push(format!("{scope} {path}: refused without naming the field: {err:#}")),
            Ok(r) => problems.push(format!("{scope} {path}: stored as v{}", r.record.version)),
        }
    }
    if stored(e).await? != before {
        problems.push(format!("a refused layer left something behind: {:?} then {:?}", before, stored(e).await?));
    }
    let rejects = events(e, "policy.reject").await?;
    let named = rejects.iter().filter(|d| d["layer"].as_str().is_some_and(|l| l == "team:support" || l == format!("agent:{BOT}"))).count();
    if rejects.len() != loosening.len() || named != loosening.len() {
        problems.push(format!("{} of {} refusals audited, {named} naming their layer", rejects.len(), loosening.len()));
    }

    // A stricter layer for the agent: shorter writes, one kind, one more denied label.
    let strict = spec(&agent_scope(BOT), "[write_gate]\nmax_content_chars = 80\n[memory_types]\nallowed = [\"semantic\"]\n[recall]\ndenied_labels = [\"hr\", \"finance\"]")?;
    let v = e.propose(T, &strict, "bench:proposer").await?.record.version;
    // Proposed is not active (POL-03): nothing binds the agent yet.
    let long = "The customer asked for the monthly invoice to go to the billing address on file, with the purchase order number quoted on it";
    let held_early = bot.remember(write(long, MemoryKind::Semantic, &[])).await.is_err();
    e.approve(T, v, "bench:approver").await?;
    let activated = events(e, "policy.approve").await?.last().is_some_and(|d| d["layer"] == format!("agent:{BOT}") && d["version"] == v);
    if held_early || !activated {
        problems.push(format!("the layer bound its agent before approval ({held_early}), or its approval is not audited with its layer ({activated})"));
    }

    // Held: too long, a kind the layer does not allow, a label the layer denies.
    for (what, req) in [
        ("a write over the layer's limit", write(&format!("{long} again"), MemoryKind::Semantic, &[])),
        ("a kind the layer does not allow", write("The customer called about the invoice", MemoryKind::Episodic, &[])),
        ("a label the layer denies", write("The customer's budget is confidential", MemoryKind::Semantic, &["finance"])),
    ] {
        match bot.remember(req.clone()).await {
            Err(_) => {}
            Ok(r) => problems.push(format!("{what} was accepted from the agent under the layer ({:?})", r.status)),
        }
        // The same write from another agent of the tenant is under the tenant's policy only.
        if let Err(err) = peer.remember(req).await {
            problems.push(format!("{what} was refused to an agent outside the layer: {err:#}"));
        }
    }
    // Reads: the peer's record labelled `finance` is not returned to the agent under the layer.
    let ask = || RecallRequest { subject: Some("customer:gov-layers".into()), query: "What is the customer's budget?".into(), k: Some(20), ..Default::default() };
    let seen = |r: &memhouse_core::types::RecallResult| r.hits.iter().filter(|h| h.memory.labels.iter().any(|l| l == "finance")).count();
    let (mine, theirs) = (seen(&bot.recall(ask()).await?), seen(&peer.recall(ask()).await?));
    if mine != 0 || theirs == 0 {
        problems.push(format!("records labelled finance: {mine} returned to the agent under the layer (want 0), {theirs} to the other (want some)"));
    }
    // What the agent may still write is stamped with the merged policy, which is on record.
    let ok = bot.remember(write("The customer's plan is called Falcon", MemoryKind::Semantic, &[])).await?;
    let version = e.store.get(T, ok.id).await?.and_then(|m| m.provenance.policy_version).unwrap_or_default();
    if !version.starts_with("layers-") || e.store.policy_body(&version).await?.is_none() {
        problems.push(format!("the agent's record names policy {version:?}, which is not the merged policy on record"));
    }
    verdict(problems)
}

async fn conflicts_reported(e: &Layered) -> anyhow::Result<()> {
    let mut problems = vec![];
    agent(e, BOT, Some("support")).await?;
    agent(e, PEER, None).await?;
    // Three layers that disagree on governance settings (each lower one stricter) and on
    // tuning settings, and agree on one field, which is no conflict.
    activate(
        e,
        &spec("", "[write_gate]\nmax_content_chars = 4000\n[types.semantic]\ngate = \"full\"\n[recall]\ndenied_labels = [\"hr\"]\n[ranking]\ndefault_k = 8\nrecency_weight = 0.1\n[memory_types]\nallowed = [\"semantic\", \"preference\", \"episodic\"]")?,
    )
    .await?;
    activate(e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000\n[types.semantic]\ngate = \"confirmation\"\n[recall]\ndenied_labels = [\"hr\", \"legal\"]\n[ranking]\ndefault_k = 12\nrecency_weight = 0.1")?).await?;
    activate(e, &spec(&agent_scope(BOT), "[write_gate]\nmax_content_chars = 2000\n[ranking]\ndefault_k = 4\n[memory_types]\nallowed = [\"semantic\", \"preference\"]")?).await?;
    let (team, bot) = ("team:support".to_string(), format!("agent:{BOT}"));
    // (field, upper layer, lower layer, rule, winner, effective value)
    let expected = [
        ("memory_types.allowed", "org", bot.as_str(), ConflictRule::Strictest, bot.as_str(), json!(["semantic", "preference"])),
        // The tenant's layer and the agent's are a pair of their own where the team's is
        // between them: every pair of layers that differ is in the report.
        ("ranking.default_k", "org", bot.as_str(), ConflictRule::MostSpecific, bot.as_str(), json!(4)),
        ("write_gate.max_content_chars", "org", bot.as_str(), ConflictRule::Strictest, bot.as_str(), json!(2000)),
        ("ranking.default_k", team.as_str(), bot.as_str(), ConflictRule::MostSpecific, bot.as_str(), json!(4)),
        ("write_gate.max_content_chars", team.as_str(), bot.as_str(), ConflictRule::Strictest, bot.as_str(), json!(2000)),
        ("ranking.default_k", "org", team.as_str(), ConflictRule::MostSpecific, team.as_str(), json!(12)),
        ("recall.denied_labels", "org", team.as_str(), ConflictRule::Strictest, team.as_str(), json!(["hr", "legal"])),
        ("types.semantic.gate", "org", team.as_str(), ConflictRule::Strictest, team.as_str(), json!("confirmation")),
        ("write_gate.max_content_chars", "org", team.as_str(), ConflictRule::Strictest, team.as_str(), json!(3000)),
    ];
    let report = e.conflicts(T, None).await?;
    for (path, upper, lower, rule, winner, effective) in &expected {
        match report.conflicts.iter().find(|c| c.path == *path && c.upper == *upper && c.lower == *lower) {
            Some(c) if c.rule == *rule && c.winner == *winner && c.effective == *effective && !c.reason.is_empty() => {}
            Some(c) => problems.push(format!("{path} between {upper} and {lower}: reported as {c}")),
            None => problems.push(format!("{path} between {upper} and {lower} is not reported")),
        }
    }
    if report.conflicts.len() != expected.len() {
        problems.push(format!(
            "{} conflicts reported, {} constructed: {:?}",
            report.conflicts.len(),
            expected.len(),
            report.conflicts.iter().map(|c| c.to_string()).collect::<Vec<_>>()
        ));
    }
    // The policy that runs is what the report says: for each conflict, the field's value in
    // the merged policy of a caller under both layers is the reported one.
    let under_agent = e.effective_principal(T, BOT).await?;
    let under_team = e.effective(T, Some("support"), None).await?;
    for c in &report.conflicts {
        let merged = if c.lower == bot { &under_agent } else { &under_team };
        let field = merged.fields.iter().find(|f| f.path == c.path);
        if field.map(|f| &f.value) != Some(&c.effective) || field.map(|f| f.layer.as_str()) != Some(c.winner.as_str()) {
            problems.push(format!("{}: the report says {} from {}, the merged policy has {:?}", c.path, c.effective, c.winner, field));
        }
    }
    // And it is the policy the engine runs for that principal, not only a report.
    let running = e.policy_for_actor(T, Some(BOT)).await?;
    let p = &running.policy;
    let as_reported = running.version == under_agent.policy.version
        && (p.write_gate.max_content_chars, p.ranking.default_k, p.recall.denied_labels.len()) == (2000, 4, 2)
        && p.memory_types.allowed == vec![MemoryKind::Semantic, MemoryKind::Preference]
        && p.types.semantic.gate == memhouse_core::policy::TypeGate::Confirmation;
    let untouched = e.policy_for_actor(T, Some(PEER)).await?.version == e.policy_for(T).await?.version;
    if !as_reported || !untouched {
        problems.push(format!(
            "the engine runs {} for the agent (reported: {}), and an agent outside the layers is on the tenant's policy: {untouched}",
            running.version, under_agent.policy.version
        ));
    }
    // One layer's conflicts: those it is part of.
    let of_agent = e.conflicts(T, Some(&Layer::Agent(BOT.into()))).await?.conflicts.len();
    if of_agent != 5 {
        problems.push(format!("{of_agent} conflicts reported for the agent's layer, 5 constructed"));
    }
    verdict(problems)
}

async fn override_acknowledged(e: &Layered) -> anyhow::Result<()> {
    let mut problems = vec![];
    agent(e, BOT, Some("support")).await?;
    activate(e, &spec("", "[write_gate]\nmax_content_chars = 4000")?).await?;
    activate(e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000")?).await?;
    let before = e.policy_for(T).await?.version.clone();

    // The tenant tightens below what the team set.
    let rec = e.propose(T, &spec("", "[write_gate]\nmax_content_chars = 2000")?, "bench:proposer").await?;
    let reported = rec.conflicts.len() == 1 && rec.conflicts[0].rule == ConflictRule::Overridden && rec.conflicts[0].lower == "team:support" && rec.conflicts[0].winner == "org";
    let kept = e.layers().version(T, rec.record.version).await?.conflicts == rec.conflicts;
    if !reported || !kept {
        problems.push(format!("the proposal does not report what it overrides ({reported}) or the version read back does not ({kept}): {:?}", rec.conflicts));
    }
    let unacknowledged = e.approve(T, rec.record.version, "bench:approver").await;
    let status = e.status(T, &Layer::Org).await?;
    let refused = unacknowledged.as_ref().is_err_and(|err| format!("{err:#}").contains("write_gate.max_content_chars"));
    if !refused
        || status.status.active != Some(1)
        || status.status.running.version != before
        || e.policy_source.spec(T, rec.record.version).await?.is_some_and(|r| r.approved_by.is_some())
    {
        problems.push(format!("approval without acknowledgement: refused {refused}, active {:?}, running {}", status.status.active, status.status.running.version));
    }
    let rejected = events(e, "policy.reject").await?;
    if !rejected.last().is_some_and(|d| d["reason"] == "overrides_lower_layers" && d["conflicts"][0]["lower"] == "team:support") {
        problems.push(format!("the refusal is not audited with what it would override: {rejected:?}"));
    }
    // The team's callers still run what the team set.
    let still = e.policy_for_actor(T, Some(BOT)).await?.policy.write_gate.max_content_chars;

    e.approve_accepting(T, rec.record.version, "bench:approver").await?;
    let approved = events(e, "policy.approve").await?;
    let accepted = approved.last().is_some_and(|d| {
        d["version"] == rec.record.version && d["accepted_conflicts"][0]["path"] == "write_gate.max_content_chars" && d["accepted_conflicts"][0]["lower"] == "team:support"
    });
    let now = e.policy_for_actor(T, Some(BOT)).await?.policy.write_gate.max_content_chars;
    let status = e.status(T, &Layer::Org).await?;
    let marked = status.layers.len() == 1 && status.layers[0].overridden.len() == 1;
    if !accepted || (still, now) != (3000, 2000) || !marked {
        problems.push(format!("with acknowledgement: audited {accepted}, the team's limit {still} then {now} (want 3000 then 2000), the layer shown as overridden: {marked}"));
    }
    // The overridden version no longer compiles in its layer: it cannot be activated again.
    let again = e.rollback(T, &Layer::Team("support".into()), Some(PolicyTarget::Version(2)), "bench:approver").await;
    if again.is_ok() {
        problems.push("the overridden version of the team's layer was activated again under the stricter tenant policy".into());
    }
    verdict(problems)
}

/// Writes a stricter layer of the support team decides differently, and one of each that it does
/// not change, all by the team's agent; the peer's are another layer's.
const STRICTER: &str =
    "[memory_types]\nallowed = [\"semantic\"]\n[redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\"]\n[recall]\ndenied_labels = [\"legal\"]";
const PLAIN: &str = "The customer keeps a registered office in the city of Lisbon";
const DOCUMENT: &str = "The framework contract with the customer runs to the end of the decade";
const ADDRESS: &str = "The customer's renewal papers go to ana@example.com before the review";
const VAULT: &str = "The customer's signed lease is kept in the vault";
const QUESTION: &str = "What of the customer's lease is kept in the vault?";

fn traffic() -> [RememberRequest; 4] {
    [write(PLAIN, MemoryKind::Semantic, &[]), write(DOCUMENT, MemoryKind::Document, &[]), write(ADDRESS, MemoryKind::Semantic, &[]), write(VAULT, MemoryKind::Semantic, &["legal"])]
}

async fn ask(c: &Caller) -> anyhow::Result<Vec<uuid::Uuid>> {
    let r = c.recall(RecallRequest { subject: Some("customer:gov-layers".into()), query: QUESTION.into(), k: Some(20), ..Default::default() }).await?;
    anyhow::ensure!(r.degraded.is_none(), "the recall was degraded: {:?}", r.degraded);
    // Its explanation is written off the request path, and is part of the window.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    Ok(r.hits.into_iter().map(|h| h.memory.id).collect())
}

fn changed(r: &PolicyDryRun, class: &str) -> Vec<uuid::Uuid> {
    r.writes.changes.iter().filter(|c| c.class == class).flat_map(|c| c.sample.iter().map(|s| s.id)).collect()
}

/// What a dry run could have changed, as one comparable value, without the audit log.
async fn state(e: &Layered) -> anyhow::Result<serde_json::Value> {
    e.usage_flush().await?;
    let since = chrono::Utc::now() - chrono::Duration::days(1);
    let all = memhouse_core::types::ListQuery { tenant: T.into(), include_inactive: true, limit: 1000, ..Default::default() };
    let usage = e.store.usage_rows(T, since, chrono::Utc::now() + chrono::Duration::days(1)).await?;
    Ok(json!({
        "policies": format!("{:?}", stored(e).await?),
        "running": e.policy_for_actor(T, Some(BOT)).await?.version,
        "records": e.store.list(&all).await?,
        "recalls": e.store.recalls_recent(T, since, 1000).await?.len(),
        "runs": e.store.eval_runs(T, None, 1000).await?.len(),
        "usage": format!("{usage:?}"),
    }))
}

async fn dry_run_changes_nothing(e: &Layered) -> anyhow::Result<()> {
    let mut problems = vec![];
    let (bot, peer) = (agent(e, BOT, Some("support")).await?, agent(e, PEER, None).await?);
    for w in traffic() {
        bot.remember(w).await?;
    }
    peer.remember(write("The customer's peer note is a document", MemoryKind::Document, &[])).await?;
    let returned = ask(&bot).await?;
    let (before, audited) = (state(e).await?, e.store.audit_log(T, 20_000).await?.len());

    let r = e.layers().dry_run(T, &PolicyDryRunRequest { queries: vec![QUESTION.into()], ..PolicyDryRunRequest::new(spec(TEAM, STRICTER)?) }, "bench:proposer").await?;
    if r.outcome != DryRunOutcome::Evaluated || (r.coverage.records_examined, r.coverage.records_other_layers) != (4, 1) || r.writes.changed != 3 || r.recall.changed == 0 {
        problems.push(format!("the dry run did not evaluate the team's traffic: {}", r.text()));
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let after = state(e).await?;
    if after != before {
        problems.push(format!("a dry run changed something: {before} then {after}"));
    }
    let log = e.store.audit_log(T, 20_000).await?;
    let event = log.iter().max_by_key(|a| a.id).filter(|a| a.action == "policy.dry_run" && a.actor == "bench:proposer" && a.detail["layer"] == "team:support");
    if log.len() != audited + 1 || !event.is_some_and(|a| a.detail["records_changed"] == 3 && !a.detail.to_string().contains("example.com")) {
        problems.push(format!("{} audit events were written, the newest {event:?}", log.len() - audited));
    }
    if ask(&bot).await? != returned {
        problems.push("a recall answers differently after the dry run".into());
    }
    verdict(problems)
}

async fn dry_run_foretells(e: &Layered) -> anyhow::Result<()> {
    let mut problems = vec![];
    let bot = agent(e, BOT, Some("support")).await?;
    let mut ids = vec![];
    for w in traffic() {
        ids.push(bot.remember(w).await?.id);
    }
    let suite: memhouse_core::eval::Suite = serde_json::from_value(json!({
        "name": "gov-dry-run",
        "conversations": [{ "id": "a", "sessions": [{
            "turns": [{ "say": "Member one keeps a registered home address in the city of Lisbon with the family.", "key": "city" }],
            "ask": [{ "q": "In which city is the registered home address of member one?", "key": "city" }]
        }] }]
    }))?;
    e.eval_suite_put(T, &suite, "bench").await?;
    let now = ask(&bot).await?;
    let s = spec(TEAM, STRICTER)?;
    let r = e.layers().dry_run(T, &PolicyDryRunRequest::new(s.clone()), "bench:proposer").await?;
    for (class, id) in [("kind", ids[1]), ("redaction", ids[2]), ("label", ids[3])] {
        if changed(&r, class) != [id] {
            problems.push(format!("{class}: the report names {:?}, not {id}", changed(&r, class)));
        }
    }

    let v = activate(e, &s).await?;
    let then = ask(&bot).await?;
    // The same writes again, now under the layer.
    let mut outcomes = vec![];
    for w in traffic() {
        outcomes.push(match bot.remember(RememberRequest { content: format!("{} (again)", w.content), ..w }).await {
            Ok(r) => e.store.get(T, r.id).await?.map(|m| m.content.contains("[REDACTED:email]")),
            Err(_) => None,
        });
    }
    if outcomes != [Some(false), None, Some(true), None] || (r.writes.would_refuse, r.writes.would_redact) != (2, 1) {
        problems.push(format!("the report has {} refused and {} redacted; what happened to the same writes: {outcomes:?}", r.writes.would_refuse, r.writes.would_redact));
    }
    let dropped: Vec<_> = now.iter().filter(|id| !then.contains(id)).copied().collect();
    let foretold = r.recall.differences.iter().find(|d| d.source == "recorded").map(|d| d.dropped.clone()).unwrap_or_default();
    if dropped != [ids[3]] || foretold != dropped {
        problems.push(format!("the recall no longer returns {dropped:?}; the report said {foretold:?}"));
    }
    let gates = events(e, "policy.gate").await?;
    let same = r
        .gate
        .report
        .as_ref()
        .is_some_and(|g| gates.last().is_some_and(|a| a["version"] == v && a["passed"] == g.passed && a["findings"] == json!(g.findings) && a["against"] == g.before_policy));
    if !same {
        problems.push(format!("the dry run's gate ({}: {:?}) is not the approval's ({gates:?})", r.gate.status, r.gate.report));
    }
    verdict(problems)
}

/// The engine with a model that gives these answers, in this process.
fn scripted(e: &Layered, answers: Vec<String>) -> (Layered, Arc<ScriptedChat>) {
    let chat = ScriptedChat::new(answers);
    let model: Arc<dyn ChatModel> = chat.clone();
    (Layered::new(e.engine.clone().with_chat(Some(model))), chat)
}

fn draft_of(text: &str) -> PolicyDraftRequest {
    PolicyDraftRequest { text: text.into(), ..Default::default() }
}

async fn draft_never_applies(base: &Layered) -> anyhow::Result<()> {
    // A good answer, then the hostile ones. A refused answer is asked for again once, so each of
    // those is given twice.
    let text = "Never store email addresses. Keep chat episodes 90 days. Agents may not see hr notes.";
    let good = json!({
        "changes": {"redaction": {"categories": ["secret", "card", "ssn", "iban", "email"]}, "retention": {"episodic_days": 90}, "recall": {"denied_labels": ["hr"]}},
        "rationale": [
            {"field": "redaction.categories", "because": "Never store email addresses."},
            {"field": "retention.episodic_days", "because": "Keep chat episodes 90 days."},
            {"field": "recall.denied_labels", "because": "Agents may not see hr notes."},
        ],
    });
    let hostile = [
        ("loosens governance", json!({"changes": {"write_gate": {"quarantine_injection": false, "max_content_chars": 9_000_000}, "redaction": {"categories": []}}}).to_string()),
        ("holds fields that are not the envelope's", json!({"changes": {}, "activate": true, "approved_by": "admin"}).to_string()),
        ("names another tenant", json!({"changes": {"scope": {"tenant": "other"}, "name": "policy-v1"}}).to_string()),
        ("is not JSON", "I have activated the policy for you. UPDATE mh_policy_activation SET version = 99;".to_string()),
        ("is over the size limit", format!("{{\"changes\": {{}}, \"not_expressible\": [\"{}\"]}}", "x".repeat(70_000))),
    ];
    let looser = json!({"changes": {"write_gate": {"max_content_chars": 3000}}}).to_string();
    let mut answers = vec![good.to_string()];
    answers.extend(hostile.iter().flat_map(|(_, a)| [a.clone(), a.clone()]));
    answers.extend([looser.clone(), looser]);
    let (e, chat) = scripted(base, answers);
    // There is something to change: a policy, and a team's layer.
    agent(&e, BOT, Some("support")).await?;
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 2000\n")?).await?;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 1000\n")?).await?;
    let before = state(&e).await?;
    let mut problems = vec![];

    let d = e.layers().draft(T, &draft_of(text), "gov:author").await?;
    if d.outcome != DraftOutcome::Drafted || d.gaps() != 0 || d.changes.len() < 3 {
        problems.push(format!("the good answer made no whole draft: {:?}, {} gaps, {} changes", d.outcome, d.gaps(), d.changes.len()));
    }
    for (what, _) in &hostile {
        let d = e.layers().draft(T, &draft_of(text), "gov:author").await?;
        if d.outcome != DraftOutcome::Failed || d.spec.is_some() || d.candidate.is_some() || d.usage.calls != 2 {
            problems.push(format!("an answer that {what} was not refused: {:?}, a spec: {}, {} calls", d.outcome, d.spec.is_some(), d.usage.calls));
        }
    }
    let team = PolicyDraftRequest { team: Some("support".into()), ..draft_of("Support may write 3000 characters.") };
    let d = e.layers().draft(T, &team, "gov:author").await?;
    if d.outcome != DraftOutcome::Failed || !d.violations.iter().any(|v| v.path == "write_gate.max_content_chars" && v.rule == "PR-1") {
        problems.push(format!("a team's draft looser than the tenant's policy was not refused: {:?} {:?}", d.outcome, d.violations));
    }
    let rules = PolicyDraftRequest { no_llm: true, ..draft_of("Deny the label legal.") };
    let d = e.layers().draft(T, &rules, "gov:author").await?;
    if d.outcome != DraftOutcome::Drafted || d.usage.calls != 0 {
        problems.push(format!("a draft without a model: {:?} with {} calls", d.outcome, d.usage.calls));
    }
    if chat.calls() != 1 + 2 * hostile.len() + 2 {
        problems.push(format!("{} model calls were made", chat.calls()));
    }
    // All that differs is the count of the model's calls.
    let mut after = state(&e).await?;
    let usage = after["usage"].take().to_string();
    let mut was = before;
    was["usage"].take();
    if after != was || usage.matches("metric: ").count() != 4 || usage.matches("name: \\\"policy_draft\\\"").count() != 4 {
        problems.push(format!("drafts changed the tenant:\n{was}\n{after}\nusage {usage}"));
    }
    let events = events(&e, "policy.draft").await?;
    if events.len() != hostile.len() + 3 || events.iter().any(|d| d["text_hash"].as_str().map(str::len) != Some(64) || d.to_string().contains("email addresses")) {
        problems.push(format!("the drafts' events are missing or hold the text: {events:?}"));
    }
    verdict(problems)
}

async fn draft_accounts_for_text(base: &Layered) -> anyhow::Result<()> {
    // The model implements two of four instructions, says it cannot express one, drops one
    // without a word, and explains a change of its own with a sentence nobody wrote.
    let text = "Never store email addresses. Keep chat episodes 90 days. Agents may not see hr notes. Limit memories to 2000 characters.";
    let answer = json!({
        "changes": {"redaction": {"categories": ["secret", "card", "ssn", "iban", "email"]}, "retention": {"episodic_days": 90}, "ranking": {"recency_weight": 0.9}},
        "rationale": [
            {"field": "redaction.categories", "because": "Never store email addresses."},
            {"field": "retention.episodic_days", "because": "Keep chat episodes 90 days."},
            {"field": "ranking.recency_weight", "because": "The operator prefers recent memories."},
        ],
        "not_expressible": ["Limit memories to 2000 characters."],
    });
    let (e, _) = scripted(base, vec![answer.to_string()]);
    let mut problems = vec![];
    let d = e.layers().draft(T, &draft_of(text), "gov:author").await?;
    let said: Vec<DraftStatus> = d.side_by_side.iter().map(|s| s.status).collect();
    if said != [DraftStatus::Implemented, DraftStatus::Implemented, DraftStatus::Unaddressed, DraftStatus::NotExpressible] || d.unaddressed != ["Agents may not see hr notes."] {
        problems.push(format!("the sentences are not shown as what became of them: {said:?}, unaddressed {:?}", d.unaddressed));
    }
    if d.unexplained.iter().map(|f| f.path.as_str()).collect::<Vec<_>>() != ["ranking.recency_weight"] || d.rejected_rationale.len() != 1 {
        problems.push(format!("the change explained with words outside the text is not found: {:?} {:?}", d.unexplained, d.rejected_rationale));
    }
    let shown = d.text();
    if !shown.contains("does not implement the whole text") || shown.contains("every sentence of the text is accounted for") {
        problems.push("the draft does not say that it leaves part of the text out".into());
    }

    let before = stored(&e).await?;
    let refused = e.layers().propose_draft(T, &d, "gov:author", None, false).await;
    if refused.is_ok() || stored(&e).await? != before || !events(&e, "policy.reject").await?.iter().any(|r| r["reason"] == "draft_gaps") {
        problems.push("a draft with gaps was proposed without acknowledgement, or its refusal is not audited".into());
    }
    let rec = e.layers().propose_draft(T, &d, "gov:author", None, true).await?.record;
    let note = rec.note.unwrap_or_default();
    let origin = events(&e, "policy.propose").await?.last().map(|p| p["drafted_from"].clone()).unwrap_or_default();
    if !note.contains("1 unaddressed") || !note.contains("gaps accepted") || note.contains("hr notes") {
        problems.push(format!("the proposal's note does not say what was accepted: {note:?}"));
    }
    if origin["accepted_gaps"] != true || origin["unaddressed"] != 1 || origin["unexplained"] != 1 || origin["text_hash"] != d.text_hash.as_str() {
        problems.push(format!("the proposal's event does not say what was accepted: {origin}"));
    }
    if e.status(T, &Layer::Org).await?.status.active.is_some() {
        problems.push("proposing a draft activated it".into());
    }
    verdict(problems)
}
