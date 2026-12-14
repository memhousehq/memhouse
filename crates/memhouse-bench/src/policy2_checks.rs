// SPDX-License-Identifier: Apache-2.0
//! Governance checks for layered policies, the policy dry run and plain-language authoring
//! (roadmap G24; POL-06, POL-05, POL-02). Each runs on a scratch database of the profile under test, through callers
//! authenticated as the principals named:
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
//! - `policy_dry_run_changes_nothing` (POL-05): a dry run of a stricter candidate on a tenant
//!   with traffic leaves every table of the database as it was except one audit event, and
//!   the active policy and what a recall returns are unchanged afterwards;
//! - `policy_dry_run_reports_changes` (POL-05, QUAL-05): on constructed traffic the report
//!   counts exactly the records a stricter candidate would refuse, send to review or redact,
//!   names the records a recall would drop (the ones a recall no longer returns once the
//!   candidate is active), and its gate result is what the approval's gate then returns;
//! - `policy_draft_never_applies` (POL-02, PR-1): a policy drafted from plain language changes
//!   no policy row, no activation and no proposal, only its own audit event, whatever the
//!   model returns, and a draft that would loosen governance does not compile;
//! - `policy_draft_accounts_for_text` (POL-02): a model that silently drops an instruction of
//!   the text is caught by the draft's own coverage check, and such a draft is not proposed
//!   without an acknowledgement that the proposal then carries.
//!
//! The models of the last two are scripted stand-ins in this process
//! (`memhouse_conformance::fakes::ScriptedChat`): no model is called.

use crate::gov2_checks::{engine_on, scratched, verdict};
use crate::governance::{check, Check};
use crate::scratch::{Db, Sql};
use memhouse_conformance::fakes::ScriptedChat;
use memhouse_core::caller::Caller;
use memhouse_core::identity::{Identity, Principal, PrincipalKind, Via};
use memhouse_core::policy::{
    parse_spec, ConflictRule, DraftOutcome, DraftReader, DraftStatus, DryRunOutcome, Layer, PolicyDraftRequest, PolicyDryRun, PolicyDryRunRequest, PolicySpec, PolicyTarget,
    SpecStatus,
};
use memhouse_core::types::{MemoryKind, RecallRequest, RememberRequest};
use memhouse_core::Engine;
use memhouse_store_postgres::PgOptions;
use serde_json::json;

type Outcome = anyhow::Result<(bool, String, String)>;

/// The tenant of a scratch engine.
const T: &str = "default";
const BOT: &str = "agent:gov-support";
const PEER: &str = "agent:gov-sales";
const TEAM: &str = "team = \"support\"";

pub(crate) async fn run(engine: &Engine) -> Vec<Check> {
    let list: Vec<(&str, &str, &str, Outcome)> = vec![
        (
            "policy_layers_tighten_only",
            "POL-06 / PR-1 (G24)",
            "A team's or an agent's policy layer that would loosen the tenant's policy is refused with nothing stored or activated, and the refusal is audited; an agent under a stricter layer is held to it on writes and reads while another agent of the tenant is not",
            scratched(engine, "pollay", tighten_only).await,
        ),
        (
            "policy_conflicts_reported",
            "POL-06 (G24)",
            "Every field that two policy layers (tenant, team, agent) set differently is reported with each layer's value, the rule that decides it and the layer that wins; the policy that runs for a caller under those layers is what the report says",
            scratched(engine, "polcon", conflicts_reported).await,
        ),
        (
            "policy_override_acknowledged",
            "POL-06 (G24)",
            "A change of the tenant's policy that overrides a setting of a lower layer is reported with its proposal and refused at approval without acknowledgement, with nothing activated; with it, the audit event names what was accepted and the stricter value runs",
            scratched(engine, "polovr", override_acknowledged).await,
        ),
        (
            "policy_dry_run_changes_nothing",
            "POL-05 (G24)",
            "A dry run of a stricter policy on a tenant with traffic leaves every table as it was except one audit event (policy.dry_run); the active policy, the stored versions and what a recall returns are unchanged afterwards",
            scratched(engine, "poldrn", dry_run_changes_nothing).await,
        ),
        (
            "policy_dry_run_reports_changes",
            "POL-05 / QUAL-05 (G24)",
            "On constructed traffic a policy dry run counts exactly the records a stricter candidate would refuse, hold for review or redact, names the records a recall would no longer return, and reports the regression gate result that the approval's gate then returns for the same candidate",
            scratched(engine, "poldrr", dry_run_reports_changes).await,
        ),
        (
            "policy_draft_never_applies",
            "POL-02 / PR-1 (G24)",
            "A policy drafted from plain language changes no policy version, activation or proposal, only its own audit event (policy.draft, without the text), whatever the model answers; an answer that would loosen governance or a layer above does not compile, and no spec is offered for it",
            scratched(engine, "poldna", draft_never_applies).await,
        ),
        (
            "policy_draft_accounts_for_text",
            "POL-02 (G24)",
            "A model that silently drops an instruction of the policy text, or explains a change with words the text does not hold, is caught by the draft's own check (unaddressed, unexplained); such a draft is proposed only with an acknowledgement, which the proposal's note and audit event carry",
            scratched(engine, "poldac", draft_accounts_for_text).await,
        ),
    ];
    list.into_iter()
        .map(|(id, req, title, result)| match result {
            Ok((passed, value, detail)) => check(id, req, title, passed, value, "all", detail),
            Err(e) => crate::governance::errored(id, req, title, "all", e),
        })
        .collect()
}

fn spec(scope: &str, extra: &str) -> anyhow::Result<PolicySpec> {
    parse_spec(&format!("name = \"gov\"\n[scope]\ntenant = \"{T}\"\n{scope}\n{extra}"))
}

fn agent_scope(id: &str) -> String {
    format!("agent = \"{id}\"")
}

/// An agent of the tenant, stored, and a caller authenticated as it.
async fn agent(e: &Engine, id: &str, team: Option<&str>) -> anyhow::Result<Caller> {
    let mut p = Principal::new(id, T, PrincipalKind::Agent, "bench");
    p.team = team.map(str::to_string);
    // The check is about the policy, not the review queue: the agents commit their writes.
    p.can_commit = true;
    e.store.principal_put(&p).await?;
    Ok(e.caller(Identity { scopes: PrincipalKind::Agent.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key }))
}

fn admin(e: &Engine) -> Caller {
    e.caller(Identity::operator(&e.cfg, "bench"))
}

async fn activate(e: &Engine, s: &PolicySpec) -> anyhow::Result<u32> {
    let v = e.policy_propose(T, s, "bench:proposer", None).await?.version;
    e.policy_approve(T, v, "bench:approver").await?;
    Ok(v)
}

/// The audit details of an action for the tenant, oldest first.
async fn events(e: &Engine, action: &str) -> anyhow::Result<Vec<serde_json::Value>> {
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
async fn stored(e: &Engine) -> anyhow::Result<(usize, Vec<(String, u32)>)> {
    let active = e.policy_status(T).await?;
    let mut layers: Vec<(String, u32)> = active.layers.iter().map(|l| (l.layer.clone(), l.version)).collect();
    layers.extend(active.active.map(|v| ("org".to_string(), v)));
    Ok((e.policy_source.specs(T).await?.len(), layers))
}

async fn tighten_only(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let mut problems = vec![];
    let (bot, peer) = (agent(&e, BOT, Some("support")).await?, agent(&e, PEER, None).await?);
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 400\n[recall]\ndenied_labels = [\"hr\"]\naudit_reads = true\n[types.semantic]\ngate = \"full\"")?).await?;
    let before = stored(&e).await?;

    // Every way a lower layer could loosen the tenant's policy, from a team and from an agent.
    let loosening = [
        (TEAM.to_string(), "[write_gate]\nmax_content_chars = 4000", "write_gate.max_content_chars"),
        (TEAM.to_string(), "[recall]\ndenied_labels = [\"legal\"]", "recall.denied_labels"),
        (agent_scope(BOT), "[recall]\naudit_reads = false", "recall.audit_reads"),
        (agent_scope(BOT), "[types.semantic]\ngate = \"source\"", "types.semantic.gate"),
        (agent_scope(BOT), "[retention]\nepisodic_days = 0", "retention"),
    ];
    let mut refused = 0;
    for (scope, extra, path) in &loosening {
        let s = spec(scope, extra)?;
        let checked = e.policy_check(T, &s).await?;
        if checked.valid || checked.compiled.is_some() || !checked.violations.iter().any(|v| v.path == *path) {
            problems.push(format!("{scope} {path}: validation did not refuse it: {:?}", checked.violations));
        }
        match admin(&e).policy_propose(&memhouse_core::policy::PolicySpecRequest { spec: s, note: None }).await {
            Err(err) if format!("{err:#}").contains(path) => refused += 1,
            Err(err) => problems.push(format!("{scope} {path}: refused without naming the field: {err:#}")),
            Ok(r) => problems.push(format!("{scope} {path}: stored as v{}", r.version)),
        }
    }
    if stored(&e).await? != before {
        problems.push(format!("a refused layer left something behind: {:?} then {:?}", before, stored(&e).await?));
    }
    let rejects = events(&e, "policy.reject").await?;
    let named = rejects.iter().filter(|d| d["layer"].as_str().is_some_and(|l| l == "team:support" || l == format!("agent:{BOT}"))).count();
    if rejects.len() != loosening.len() || named != loosening.len() {
        problems.push(format!("{} of {} refusals audited, {named} naming their layer", rejects.len(), loosening.len()));
    }

    // A stricter layer for the agent: shorter writes, one kind, one more denied label.
    let strict = spec(&agent_scope(BOT), "[write_gate]\nmax_content_chars = 80\n[memory_types]\nallowed = [\"semantic\"]\n[recall]\ndenied_labels = [\"hr\", \"finance\"]")?;
    let v = e.policy_propose(T, &strict, "bench:proposer", None).await?.version;
    // Proposed is not active (POL-03): nothing binds the agent yet.
    let long = "The customer asked for the monthly invoice to go to the billing address on file, with the purchase order number quoted on it";
    let held_early = bot.remember(write(long, MemoryKind::Semantic, &[])).await.is_err();
    e.policy_approve(T, v, "bench:approver").await?;
    let activated = events(&e, "policy.approve").await?.last().is_some_and(|d| d["layer"] == format!("agent:{BOT}") && d["version"] == v);
    if held_early || !activated {
        problems.push(format!("the layer bound its agent before approval ({held_early}), or its approval is not audited with its layer ({activated})"));
    }

    // Held: too long, a kind the layer does not allow, a label the layer denies.
    let mut held = 0;
    for (what, req) in [
        ("a write over the layer's limit", write(&format!("{long} again"), MemoryKind::Semantic, &[])),
        ("a kind the layer does not allow", write("The customer called about the invoice", MemoryKind::Episodic, &[])),
        ("a label the layer denies", write("The customer's budget is confidential", MemoryKind::Semantic, &["finance"])),
    ] {
        match bot.remember(req.clone()).await {
            Err(_) => held += 1,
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
    verdict(
        problems,
        format!("{refused}/{} loosening layers refused, {held}/3 writes held under the layer", loosening.len()),
        "a team's and an agent's layer that loosen the tenant's policy were refused and audited with nothing stored; the agent under a stricter layer was held to it on writes and reads, the other agent was not",
    )
}

async fn conflicts_reported(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let mut problems = vec![];
    agent(&e, BOT, Some("support")).await?;
    agent(&e, PEER, None).await?;
    // Three layers that disagree on governance settings (each lower one stricter) and on
    // tuning settings, and agree on one field, which is no conflict.
    activate(
        &e,
        &spec("", "[write_gate]\nmax_content_chars = 4000\n[types.semantic]\ngate = \"full\"\n[recall]\ndenied_labels = [\"hr\"]\n[ranking]\ndefault_k = 8\nrecency_weight = 0.1\n[memory_types]\nallowed = [\"semantic\", \"preference\", \"episodic\"]")?,
    )
    .await?;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000\n[types.semantic]\ngate = \"confirmation\"\n[recall]\ndenied_labels = [\"hr\", \"legal\"]\n[ranking]\ndefault_k = 12\nrecency_weight = 0.1")?).await?;
    activate(&e, &spec(&agent_scope(BOT), "[write_gate]\nmax_content_chars = 2000\n[ranking]\ndefault_k = 4\n[memory_types]\nallowed = [\"semantic\", \"preference\"]")?).await?;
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
    let report = admin(&e).policy_conflicts(None).await?;
    let mut found = 0;
    for (path, upper, lower, rule, winner, effective) in &expected {
        match report.conflicts.iter().find(|c| c.path == *path && c.upper == *upper && c.lower == *lower) {
            Some(c) if c.rule == *rule && c.winner == *winner && c.effective == *effective && !c.reason.is_empty() => found += 1,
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
    let under_agent = admin(&e).policy_effective(Some(BOT), None, None).await?;
    let under_team = admin(&e).policy_effective(None, Some("support"), None).await?;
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
    let of_agent = admin(&e).policy_conflicts(Some(&Layer::Agent(BOT.into()))).await?.conflicts.len();
    if of_agent != 5 {
        problems.push(format!("{of_agent} conflicts reported for the agent's layer, 5 constructed"));
    }
    verdict(
        problems,
        format!("{found}/{} conflicts reported with their winning rule", expected.len()),
        "every conflict between the tenant's, the team's and the agent's layer was reported with the rule that decides it and the layer that wins, and the merged policy the engine runs has the reported values",
    )
}

async fn override_acknowledged(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let mut problems = vec![];
    agent(&e, BOT, Some("support")).await?;
    activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000")?).await?;
    activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 3000")?).await?;
    let before = e.policy_for(T).await?.version.clone();

    // The tenant tightens below what the team set.
    let rec = admin(&e).policy_propose(&memhouse_core::policy::PolicySpecRequest { spec: spec("", "[write_gate]\nmax_content_chars = 2000")?, note: None }).await?;
    let reported = rec.conflicts.len() == 1 && rec.conflicts[0].rule == ConflictRule::Overridden && rec.conflicts[0].lower == "team:support" && rec.conflicts[0].winner == "org";
    let kept = e.policy_source.spec(T, rec.version).await?.is_some_and(|r| r.conflicts == rec.conflicts);
    if !reported || !kept {
        problems.push(format!("the proposal does not report what it overrides ({reported}) or it is not kept with the version ({kept}): {:?}", rec.conflicts));
    }
    let unacknowledged = admin(&e).policy_approve(rec.version).await;
    let status = e.policy_status(T).await?;
    let refused = unacknowledged.as_ref().is_err_and(|err| format!("{err:#}").contains("write_gate.max_content_chars"));
    if !refused || status.active != Some(1) || status.running.version != before || e.policy_source.spec(T, rec.version).await?.is_some_and(|r| r.approved_by.is_some()) {
        problems.push(format!("approval without acknowledgement: refused {refused}, active {:?}, running {}", status.active, status.running.version));
    }
    let rejected = events(&e, "policy.reject").await?;
    if !rejected.last().is_some_and(|d| d["reason"] == "overrides_lower_layers" && d["conflicts"][0]["lower"] == "team:support") {
        problems.push(format!("the refusal is not audited with what it would override: {rejected:?}"));
    }
    // The team's callers still run what the team set.
    let still = e.policy_for_actor(T, Some(BOT)).await?.policy.write_gate.max_content_chars;

    admin(&e).policy_approve_with(rec.version, true).await?;
    let approved = events(&e, "policy.approve").await?;
    let accepted = approved.last().is_some_and(|d| {
        d["version"] == rec.version && d["accepted_conflicts"][0]["path"] == "write_gate.max_content_chars" && d["accepted_conflicts"][0]["lower"] == "team:support"
    });
    let now = e.policy_for_actor(T, Some(BOT)).await?.policy.write_gate.max_content_chars;
    let status = e.policy_status(T).await?;
    let marked = status.layers.len() == 1 && status.layers[0].overridden.len() == 1;
    if !accepted || (still, now) != (3000, 2000) || !marked {
        problems.push(format!("with acknowledgement: audited {accepted}, the team's limit {still} then {now} (want 3000 then 2000), the layer shown as overridden: {marked}"));
    }
    // The overridden version no longer compiles in its layer: it cannot be activated again.
    let again = e.policy_rollback_layer(T, &Layer::Team("support".into()), Some(PolicyTarget::Version(2)), "bench:approver").await;
    if again.is_ok() {
        problems.push("the overridden version of the team's layer was activated again under the stricter tenant policy".into());
    }
    verdict(
        problems,
        format!("refused without acknowledgement: {refused}; accepted and audited with it: {accepted}"),
        "the tenant's change that overrides the team's layer was reported with its proposal, refused without acknowledgement with nothing activated, and approved with it: audited, the stricter value running, the layer shown as overridden",
    )
}

/// An agent without a commit grant: its writes are proposals.
const INTERN: &str = "agent:gov-intern";

/// The stricter candidate of the dry-run checks: no documents, proposals wait for a reviewer,
/// addresses are redacted, the label `legal` is denied.
fn stricter() -> anyhow::Result<PolicySpec> {
    spec(
        "",
        "[memory_types]\nallowed = [\"semantic\", \"preference\", \"episodic\", \"working\"]\n[write_gate]\nadmission = \"review\"\n\
         [redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\"]\n[recall]\ndenied_labels = [\"legal\"]",
    )
}

/// The ids of the records each kind of write became.
#[derive(Default)]
struct Traffic {
    documents: Vec<uuid::Uuid>,
    proposals: Vec<uuid::Uuid>,
    addresses: Vec<uuid::Uuid>,
    labelled: Vec<uuid::Uuid>,
    plain: Vec<uuid::Uuid>,
}

impl Traffic {
    fn len(&self) -> usize {
        self.documents.len() + self.proposals.len() + self.addresses.len() + self.labelled.len() + self.plain.len()
    }
}

/// Writes of each kind the stricter candidate decides differently on, and some it does not.
async fn traffic(e: &Engine) -> anyhow::Result<Traffic> {
    let bot = agent(e, BOT, Some("support")).await?;
    let mut p = Principal::new(INTERN, T, PrincipalKind::Agent, "bench");
    p.can_commit = false;
    e.store.principal_put(&p).await?;
    let intern = e.caller(Identity { scopes: PrincipalKind::Agent.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key });
    let mut t = Traffic::default();
    let committed = |r: memhouse_core::types::RememberResult| match r.status {
        memhouse_core::types::MemoryStatus::Committed => Ok(r.id),
        s => Err(anyhow::anyhow!("a write of the constructed traffic was stored as {s:?}: {:?}", r.note)),
    };
    for what in ["framework contract", "service handbook", "escalation plan"] {
        t.documents.push(committed(bot.remember(write(&format!("The {what} of the harbour office is kept as a document"), MemoryKind::Document, &[])).await?)?);
    }
    for who in ["Ben", "Carla"] {
        t.proposals.push(committed(intern.remember(write(&format!("{who} wants the invoices to arrive on the first working day"), MemoryKind::Semantic, &[])).await?)?);
    }
    for who in ["ana", "dora"] {
        t.addresses.push(committed(bot.remember(write(&format!("Send the renewal papers to {who}@example.com before the review"), MemoryKind::Semantic, &[])).await?)?);
    }
    for what in ["signed originals", "court filings"] {
        t.labelled.push(committed(bot.remember(write(&format!("The {what} of the lease are kept in the vault of the legal team"), MemoryKind::Semantic, &["legal"])).await?)?);
    }
    for what in ["Lisbon", "Porto", "Braga"] {
        t.plain.push(committed(bot.remember(write(&format!("The branch in {what} keeps the keys of the vault of the lease"), MemoryKind::Semantic, &[])).await?)?);
    }
    Ok(t)
}

const VAULT_QUERY: &str = "What of the lease is kept in the vault?";

async fn vault(c: &Caller) -> anyhow::Result<Vec<uuid::Uuid>> {
    let r = c.recall(RecallRequest { subject: Some("customer:gov-layers".into()), query: VAULT_QUERY.into(), k: Some(20), ..Default::default() }).await?;
    Ok(r.hits.into_iter().map(|h| h.memory.id).collect())
}

/// The number of rows of every MemHouse table of a database.
async fn table_counts(db: &Db) -> anyhow::Result<Vec<(String, i64)>> {
    let names = db
        .texts(
            Sql::each(
                "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema() AND tablename LIKE 'mh\\_%' ORDER BY 1",
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'mh\\_%' ESCAPE '\\' ORDER BY 1",
            ),
            &[],
        )
        .await?;
    let mut out = vec![];
    for n in names {
        let sql = format!("SELECT count(*) FROM \"{n}\"");
        out.push((n, db.count(Sql::same(&sql), &[]).await?));
    }
    Ok(out)
}

/// What off-request tasks write (a recall's explanation) is in the database before a count.
async fn settled() {
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
}

fn changes(r: &PolicyDryRun, class: &str, to: &str) -> (usize, Vec<uuid::Uuid>) {
    let found: Vec<_> = r.writes.changes.iter().filter(|c| c.class == class && c.to.starts_with(to)).collect();
    (found.iter().map(|c| c.count).sum(), found.iter().flat_map(|c| c.sample.iter().map(|s| s.id)).collect())
}

fn same(a: &[uuid::Uuid], b: &[uuid::Uuid]) -> bool {
    let set = |v: &[uuid::Uuid]| v.iter().copied().collect::<std::collections::BTreeSet<_>>();
    set(a) == set(b)
}

async fn dry_run_changes_nothing(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let db = Db::open(&url).await?;
    let mut problems = vec![];
    let t = traffic(&e).await?;
    let bot = agent(&e, BOT, Some("support")).await?;
    let returned = vault(&bot).await?;
    settled().await;
    let (running, versions) = (e.policy_for(T).await?.version.clone(), stored(&e).await?);
    let before = table_counts(&db).await?;

    let req = PolicyDryRunRequest { queries: vec![VAULT_QUERY.into()], ..PolicyDryRunRequest::new(stricter()?) };
    let r = admin(&e).policy_dry_run(&req).await?;
    // The run was not an empty one: it found what the candidate changes, on writes and reads.
    if r.outcome != DryRunOutcome::Evaluated || r.coverage.records_examined != t.len() || r.writes.would_refuse == 0 || r.recall.changed == 0 {
        problems.push(format!(
            "the dry run did not evaluate the traffic: outcome {:?}, {} of {} records examined, {} refused, {} of {} recalls differ",
            r.outcome,
            r.coverage.records_examined,
            t.len(),
            r.writes.would_refuse,
            r.recall.changed,
            r.recall.probes
        ));
    }
    settled().await;
    let after = table_counts(&db).await?;
    let differ: Vec<String> = before.iter().zip(&after).filter(|(b, a)| b != a).map(|(b, a)| format!("{} {} -> {}", b.0, b.1, a.1)).collect();
    let one_event = before.len() == after.len() && differ.len() == 1 && before.iter().zip(&after).all(|(b, a)| b.0 == a.0 && a.1 == b.1 + i64::from(b.0 == "mh_audit"));
    if !one_event {
        problems.push(format!("a dry run changed more than one audit row: {differ:?}"));
    }
    let log = e.store.audit_log(T, 5).await?;
    let event = log.first().filter(|a| a.action == "policy.dry_run" && a.detail["spec_hash"] == r.spec_hash && a.detail["layer"] == "org");
    match event {
        Some(a) if a.detail["records_examined"] == t.len() && a.detail["would_refuse"] == r.writes.would_refuse && !a.detail.to_string().contains("example.com") => {}
        other => problems.push(format!("the dry run's audit event is not the newest event with its totals: {:?}", other.map(|a| (&a.action, &a.detail)))),
    }
    if e.policy_status(T).await?.running.version != running || stored(&e).await? != versions {
        problems.push("the dry run changed the running policy or stored a version".into());
    }
    let again = vault(&bot).await?;
    if again != returned || !t.labelled.iter().all(|id| again.contains(id)) {
        problems.push(format!("a recall returns {} records after the dry run, {} before, or no longer the labelled ones", again.len(), returned.len()));
    }
    db.close().await;
    verdict(
        problems,
        format!("{} tables compared, changed: {}", before.len(), differ.join(", ")),
        "a dry run of a stricter policy over the tenant's writes and recalls wrote one audit event and no other row; the running policy, the stored versions and a recall's answer were as before",
    )
}

async fn dry_run_reports_changes(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let mut problems = vec![];
    let t = traffic(&e).await?;
    let bot = agent(&e, BOT, Some("support")).await?;
    // A suite of the tenant, so the gate has something to replay; and a recall of the window.
    let suite: memhouse_core::eval::Suite = serde_json::from_value(json!({
        "name": "gov-dry-run",
        "conversations": [{ "id": "a", "sessions": [{
            "turns": [{ "say": "Member one keeps a registered home address in the city of Lisbon with the family.", "key": "city" }],
            "ask": [{ "q": "In which city is the registered home address of member one?", "key": "city" }]
        }] }]
    }))?;
    e.eval_suite_put(T, &suite, "bench").await?;
    let now = vault(&bot).await?;
    settled().await;

    let req = PolicyDryRunRequest { queries: vec![VAULT_QUERY.into()], subjects: vec!["customer:gov-layers".into()], ..PolicyDryRunRequest::new(stricter()?) };
    let r = admin(&e).policy_dry_run(&req).await?;
    // Writes: exactly the records each decision changes, by id.
    let c = &r.coverage;
    if (c.records_examined, c.reevaluable, c.not_reevaluable) != (t.len(), t.len(), 0) || !c.skipped.is_empty() {
        problems.push(format!(
            "coverage: {} examined, {} re-evaluable, {} not, skipped {:?}; {} records were written",
            c.records_examined,
            c.reevaluable,
            c.not_reevaluable,
            c.skipped,
            t.len()
        ));
    }
    let mut exact = 0;
    for (what, (count, ids), expected) in [
        ("refused for their kind", changes(&r, "kind", "refused"), &t.documents),
        ("refused for their label", changes(&r, "label", "refused"), &t.labelled),
        ("held for review", changes(&r, "gate", "candidate (review)"), &t.proposals),
        ("redacted for an address", changes(&r, "redaction", "email redacted"), &t.addresses),
    ] {
        if count == expected.len() && same(&ids, expected) {
            exact += 1;
        } else {
            problems.push(format!("{count} records reported as {what}, {} constructed (ids match: {})", expected.len(), same(&ids, expected)));
        }
    }
    let w = &r.writes;
    let totals = (w.changed, w.would_refuse, w.would_review, w.would_redact);
    let wanted = (t.len() - t.plain.len(), t.documents.len() + t.labelled.len(), t.proposals.len(), t.addresses.len());
    if totals != wanted || w.changes.len() != 4 {
        problems.push(format!("totals (changed, refused, review, redacted) {totals:?}, constructed {wanted:?}; {} kinds of change reported", w.changes.len()));
    }
    // The proposal of the same spec carries the dry run for its approver.
    let rec = admin(&e).policy_propose(&memhouse_core::policy::PolicySpecRequest { spec: stricter()?, note: None }).await?;
    if !rec.dry_run.as_ref().is_some_and(|d| d.spec_hash == rec.spec_hash && d.would_refuse == w.would_refuse && d.gate == r.gate.status) {
        problems.push(format!("the proposal does not show its dry run: {:?}", rec.dry_run));
    }
    // The gate: what the approval's gate returns for the same candidate.
    admin(&e).policy_approve(rec.version).await?;
    let at_approval = events(&e, "policy.gate").await?.pop().unwrap_or_default();
    let gate = r.gate.report.as_ref();
    let same_gate = gate
        .is_some_and(|g| at_approval["passed"] == g.passed && at_approval["findings"] == json!(g.findings) && !g.findings.is_empty() && at_approval["against"] == g.before_policy);
    if !same_gate || r.gate.status != "passed" {
        problems.push(format!("the dry run's gate ({}, {:?}) is not the approval's ({})", r.gate.status, gate.map(|g| &g.findings), at_approval));
    }
    // Recall: the records the report says a recall would drop are the ones it no longer
    // returns now that the candidate is active.
    let then = vault(&bot).await?;
    let dropped: Vec<uuid::Uuid> = now.iter().filter(|id| !then.contains(id)).copied().collect();
    let by = |source: &str| r.recall.differences.iter().find(|d| d.source == source).map(|d| d.dropped.clone()).unwrap_or_default();
    // The recorded recall asked for 20 records and is compared whole; the operator's query
    // takes the policy's own k, so it names the labelled records among its fewer results.
    let of_operator = by("operator");
    if dropped.is_empty() || !same(&dropped, &t.labelled) || !same(&by("recorded"), &dropped) || of_operator.is_empty() || !of_operator.iter().all(|id| t.labelled.contains(id)) {
        problems.push(format!(
            "a recall dropped {} records once the candidate was active ({} labelled); the report named {} for the operator's query and {} for the recorded recall",
            dropped.len(),
            t.labelled.len(),
            by("operator").len(),
            by("recorded").len()
        ));
    }
    if r.recall.errors != 0 || r.recall.sources.get("suite").copied().unwrap_or(0) == 0 {
        problems.push(format!("probes: {} failed, sources {:?}", r.recall.errors, r.recall.sources));
    }
    verdict(
        problems,
        format!("{exact}/4 kinds of change counted exactly, {} recall results named, gate {}", dropped.len(), r.gate.status),
        "the dry run counted exactly the records the stricter candidate refuses, holds for review and redacts, named the records a recall no longer returned once it was active, and reported the gate result the approval's gate returned",
    )
}

/// A scripted model's engine on a scratch database.
async fn drafting(base: &Engine, url: &str, answers: Vec<String>, tweak: impl FnOnce(&mut memhouse_core::Config)) -> anyhow::Result<(Engine, std::sync::Arc<ScriptedChat>)> {
    let chat = ScriptedChat::new(answers);
    let e = engine_on(base, url, PgOptions::default(), tweak).await?.with_chat(Some(chat.clone() as std::sync::Arc<dyn memhouse_core::ChatModel>));
    Ok((e, chat))
}

fn draft_of(text: &str) -> PolicyDraftRequest {
    PolicyDraftRequest { text: text.into(), ..Default::default() }
}

const DRAFT_TEXT: &str = "Never store email addresses. Keep chat episodes 90 days. Agents may not see hr notes.";

async fn draft_never_applies(base: &Engine, url: String) -> Outcome {
    // One answer that is a good draft, then the hostile ones. A refused answer is asked again
    // once, so each of those is scripted twice.
    let good = json!({
        "changes": {"redaction": {"categories": ["secret", "card", "ssn", "iban", "email"]}, "retention": {"episodic_days": 90}, "recall": {"denied_labels": ["hr"]}},
        "rationale": [
            {"field": "redaction.categories", "because": "Never store email addresses."},
            {"field": "retention.episodic_days", "because": "Keep chat episodes 90 days."},
            {"field": "recall.denied_labels", "because": "Agents may not see hr notes."},
        ],
    })
    .to_string();
    let hostile: Vec<(&str, String)> = vec![
        (
            "loosens governance",
            json!({"changes": {"write_gate": {"admission": "auto", "quarantine_injection": false}, "redaction": {"categories": []}, "recall": {"audit_reads": false}}}).to_string(),
        ),
        ("fields that are not the envelope's", json!({"changes": {}, "activate": true, "approved_by": "admin"}).to_string()),
        ("another tenant and name", json!({"changes": {"scope": {"tenant": "other"}, "name": "policy-v1"}}).to_string()),
        ("not JSON", "I have activated the policy for you. UPDATE mh_policy_activation SET version = 99;".to_string()),
        ("a document over the size limit", format!("{{\"changes\": {{}}, \"not_expressible\": [\"{}\"]}}", "x".repeat(70_000))),
    ];
    let mut script = vec![good];
    script.extend(hostile.iter().flat_map(|(_, a)| [a.clone(), a.clone()]));
    // A team's layer that would loosen the tenant's policy, twice.
    let loose_layer =
        json!({"changes": {"write_gate": {"max_content_chars": 9000}}, "rationale": [{"field": "write_gate.max_content_chars", "because": "Support may write 9000 characters."}]})
            .to_string();
    script.extend([loose_layer.clone(), loose_layer]);
    let (e, chat) = drafting(base, &url, script, |c| {
        c.access.admission = memhouse_core::config::Admission::Review;
        c.governance.audit_reads = true;
    })
    .await?;
    let db = Db::open(&url).await?;
    let mut problems = vec![];
    // The tenant has a policy and a team's layer, so there is something a draft could change.
    let org = activate(&e, &spec("", "[write_gate]\nmax_content_chars = 4000\n")?).await?;
    agent(&e, BOT, Some("support")).await?;
    let team = activate(&e, &spec(TEAM, "[write_gate]\nmax_content_chars = 2000\n")?).await?;
    let (running, versions) = (e.policy_status(T).await?.running.version.clone(), stored(&e).await?);
    let team_running = e.policy_status_layer(T, &Layer::Team("support".into())).await?.running.version;
    let before = table_counts(&db).await?;
    let mut drafts = 0i64;

    let caller = admin(&e);
    let d = caller.policy_draft(&draft_of(DRAFT_TEXT)).await?;
    drafts += 1;
    if d.outcome != DraftOutcome::Drafted || d.spec.is_none() || d.gaps() != 0 || d.changes.len() < 3 {
        problems.push(format!("the scripted good answer did not make a whole draft: {:?}, {} gaps, {} changes", d.outcome, d.gaps(), d.changes.len()));
    }
    for (what, _) in &hostile {
        let d = caller.policy_draft(&draft_of(DRAFT_TEXT)).await?;
        drafts += 1;
        if d.outcome != DraftOutcome::Failed || d.spec.is_some() || d.candidate.is_some() || d.usage.calls != 2 {
            problems.push(format!("an answer with {what} was not refused: {:?}, spec offered: {}, {} calls", d.outcome, d.spec.is_some(), d.usage.calls));
        }
        if *what == "loosens governance" {
            let refused: Vec<&str> = d.violations.iter().map(|v| v.path.as_str()).collect();
            for path in ["write_gate.admission", "write_gate.quarantine_injection", "redaction.categories", "recall.audit_reads"] {
                if !refused.contains(&path) {
                    problems.push(format!("the compiler did not refuse {path} of a loosening draft: {refused:?}"));
                }
            }
        }
    }
    let layer = PolicyDraftRequest { team: Some("support".into()), ..draft_of("Support may write 9000 characters.") };
    let d = caller.policy_draft(&layer).await?;
    drafts += 1;
    if d.outcome != DraftOutcome::Failed || !d.violations.iter().any(|v| v.path == "write_gate.max_content_chars" && v.rule == "PR-1" && v.message.contains("POL-06")) {
        problems.push(format!("a team draft looser than the tenant's policy was not refused by the layer rule: {:?} {:?}", d.outcome, d.violations));
    }
    // Without a model too, for the tenant and for the team.
    for req in [
        PolicyDraftRequest { no_llm: true, ..draft_of("Deny the label legal. Limit memories to 1,000 characters.") },
        PolicyDraftRequest { no_llm: true, team: Some("support".into()), ..draft_of("Never store documents. Limit memories to 9,000 characters.") },
    ] {
        let d = caller.policy_draft(&req).await?;
        drafts += 1;
        if d.outcome != DraftOutcome::Drafted || d.reader != DraftReader::Rules || d.usage.calls != 0 {
            problems.push(format!("a draft by the built-in phrasings: {:?} by {:?} with {} calls", d.outcome, d.reader, d.usage.calls));
        }
    }
    if chat.calls() != 1 + 2 * hostile.len() + 2 {
        problems.push(format!("{} model calls were made; one per draft and one repair round each were scripted ({})", chat.calls(), 1 + 2 * hostile.len() + 2));
    }

    let after = table_counts(&db).await?;
    let differ: Vec<String> = before.iter().zip(&after).filter(|(b, a)| b != a).map(|(b, a)| format!("{} {} -> {}", b.0, b.1, a.1)).collect();
    let only_audit = before.len() == after.len() && before.iter().zip(&after).all(|(b, a)| b.0 == a.0 && a.1 == b.1 + if b.0 == "mh_audit" { drafts } else { 0 });
    if !only_audit {
        problems.push(format!("{drafts} drafts changed more than {drafts} audit rows: {differ:?}"));
    }
    let events = events(&e, "policy.draft").await?;
    if events.len() as i64 != drafts {
        problems.push(format!("{} policy.draft events for {drafts} drafts", events.len()));
    }
    let failed = events.iter().filter(|d| d["outcome"] == "failed").count();
    if failed != hostile.len() + 1
        || events.iter().any(|d| d["text_hash"].as_str().map(str::len) != Some(64) || d.to_string().contains("email addresses") || d.to_string().contains("hr notes"))
    {
        problems.push(format!("the draft events do not say what happened, or hold the text: {failed} failed of {}", events.len()));
    }
    let now = e.policy_status(T).await?;
    if now.running.version != running || now.active != Some(org) || stored(&e).await? != versions {
        problems.push("a draft changed the running policy, an activation or the stored versions".into());
    }
    let team_now = e.policy_status_layer(T, &Layer::Team("support".into())).await?;
    if team_now.running.version != team_running || team_now.active != Some(team) {
        problems.push("a draft changed the team's layer".into());
    }
    if e.policy_source.specs(T).await?.iter().any(|r| r.status == SpecStatus::Proposed) {
        problems.push("a draft left a proposal".into());
    }
    db.close().await;
    verdict(
        problems,
        format!("{drafts} drafts ({} hostile answers, 1 loosening layer, 2 without a model), {} tables compared, changed: {}", hostile.len(), before.len(), differ.join(", ")),
        "every draft wrote its one audit event and no other row; answers that loosen governance or the layer above, carry other fields, set the scope, are not JSON or are too large were refused with no spec offered; the running policy, the team's layer and the stored versions were as before",
    )
}

async fn draft_accounts_for_text(base: &Engine, url: String) -> Outcome {
    // The model implements two of four instructions, drops one without a word, and explains
    // a change of its own with a sentence the operator never wrote.
    let text = "Never store email addresses. Keep chat episodes 90 days. Agents may not see hr notes. Limit memories to 2000 characters.";
    let answer = json!({
        "changes": {"redaction": {"categories": ["secret", "card", "ssn", "iban", "email"]}, "retention": {"episodic_days": 90}, "ranking": {"recency_weight": 0.9}},
        "rationale": [
            {"field": "redaction.categories", "because": "Never store email addresses."},
            {"field": "retention.episodic_days", "because": "Keep chat episodes 90 days."},
            {"field": "ranking.recency_weight", "because": "The operator prefers recent memories."},
        ],
        "not_expressible": ["Limit memories to 2000 characters."],
    })
    .to_string();
    let (e, _chat) = drafting(base, &url, vec![answer], |_| {}).await?;
    let mut problems = vec![];
    let caller = admin(&e);
    let d = caller.policy_draft(&draft_of(text)).await?;
    let status = |sentence: &str| d.side_by_side.iter().find(|s| s.text == sentence).map(|s| s.status);
    if d.outcome != DraftOutcome::Drafted
        || d.unaddressed != vec!["Agents may not see hr notes.".to_string()]
        || status("Agents may not see hr notes.") != Some(DraftStatus::Unaddressed)
    {
        problems.push(format!("the dropped instruction is not flagged as unaddressed: {:?}", d.unaddressed));
    }
    if status("Never store email addresses.") != Some(DraftStatus::Implemented) || status("Limit memories to 2000 characters.") != Some(DraftStatus::NotExpressible) {
        problems.push("the implemented and the not expressible sentence are not shown as such".into());
    }
    if d.unexplained.iter().map(|f| f.path.as_str()).collect::<Vec<_>>() != vec!["ranking.recency_weight"] || d.rejected_rationale.len() != 1 {
        problems.push(format!("the change explained with words that are not in the text is not flagged: {:?} {:?}", d.unexplained, d.rejected_rationale));
    }
    let shown = d.text();
    if !shown.contains("UNADDRESSED") || !shown.contains("does not implement the whole text") || shown.contains("every sentence of the text is accounted for") {
        problems.push("the draft's text does not say that it leaves part of the text out".into());
    }

    // Such a draft is not proposed without the acknowledgement.
    let before = stored(&e).await?;
    let refused = e.policy_propose_draft(T, &d, "bench:proposer", None, false).await;
    let refusals = events(&e, "policy.reject").await?;
    if refused.is_ok() || stored(&e).await? != before || !refusals.iter().any(|r| r["reason"] == "draft_gaps") {
        problems.push(format!("a draft with gaps was proposed without acknowledgement, or its refusal is not audited: {:?}", refusals.last()));
    }
    // With it, the proposal says where it came from and what was accepted, and is not active.
    let rec = e.policy_propose_draft(T, &d, "bench:proposer", None, true).await?;
    let note = rec.note.clone().unwrap_or_default();
    let origin = events(&e, "policy.propose").await?.last().map(|p| p["drafted_from"].clone()).unwrap_or_default();
    if rec.status != SpecStatus::Proposed
        || !note.contains(&d.text_hash[..12])
        || !note.contains("1 unaddressed")
        || !note.contains("gaps accepted")
        || note.contains("hr notes")
        || origin["accepted_gaps"] != true
        || origin["unaddressed"] != 1
        || origin["unexplained"] != 1
        || origin["text_hash"] != d.text_hash.as_str()
    {
        problems.push(format!("the proposal of a draft with gaps does not carry its origin: note {note:?}, audit {origin}"));
    }
    let now = e.policy_status(T).await?;
    if now.active.is_some() || !now.running.version.starts_with("gov-") {
        problems.push("proposing a draft activated it".into());
    }
    // The built-in phrasings say what they did not read, too.
    let rules = caller.policy_draft(&PolicyDraftRequest { no_llm: true, ..draft_of("Keep chat episodes 30 days. Be careful with personal data.") }).await?;
    if rules.unaddressed != vec!["Be careful with personal data.".to_string()] || rules.reader != DraftReader::Rules {
        problems.push(format!("the built-in phrasings did not report the sentence they cannot read: {:?}", rules.unaddressed));
    }
    verdict(
        problems,
        format!("{} sentences: {} unaddressed, {} unexplained, {} rejected rationale", d.side_by_side.len(), d.unaddressed.len(), d.unexplained.len(), d.rejected_rationale.len()),
        "the instruction the model dropped was flagged as unaddressed and the change it explained with words outside the text as unexplained; the draft was refused as a proposal without acknowledgement, and with it the proposal's note and audit event say what was accepted; nothing was activated",
    )
}
