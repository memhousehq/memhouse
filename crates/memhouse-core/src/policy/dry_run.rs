// SPDX-License-Identifier: Apache-2.0
//! Policy dry run (G24, POL-05): a proposed spec is evaluated against the tenant's recent
//! traffic and its evaluation suites before anyone approves it, and nothing is changed by it.
//!
//! **What "recent traffic" is.** Only what the store already holds; the dry run records nothing
//! to feed itself.
//! - *Writes*: the records written in the window, in every state (committed, candidate,
//!   quarantined, rejected, superseded, expired), newest first up to a limit. A write that was
//!   refused before it was queued (a kind the policy forbids, a text over the limit, a category
//!   under `reject`, a denied label) left no record and cannot be evaluated.
//! - *Recalls*: the recall explanations of the window (GOV-04, `mh_recall`), which hold each
//!   query as it was asked, with its subject, principal and filters. The audit log holds no
//!   query text, so it is not a source. Besides them: the questions of the tenant's evaluation
//!   suites and the queries the operator passes, asked of the subjects the window wrote to.
//!
//! **How a write is re-evaluated.** For each record the policy-dependent decisions of the write
//! path are taken twice, under what its writer runs under now and under what it would run under
//! with the candidate active (`layers::Sides`), by the functions the write path uses: the allowed
//! kinds, the denied labels, the length limit, the redaction detector with the policy's rules,
//! [`entry_under`](crate::caller::entry_under) and the gate stage itself, then the type's TTL,
//! the retention rule that matches, agent-privacy and the author's partition. Both sides read
//! the same stored record, so a difference is the policy's.
//!
//! **What cannot be re-evaluated** is counted, never guessed: stored text is the text *after*
//! the redaction of the policy that admitted it, so where the two policies treat an already
//! redacted category differently the text cannot show what the other would have kept
//! (`already_redacted`), nor how long the original was (`length_unknown`); a statement the gate
//! would have to classify with a model is not classified (`needs_model`: a dry run calls no
//! model for the write pass); and a record whose content was removed has nothing to read
//! (`content_removed`).
//!
//! **Layers.** A record is traffic of the layer its writer is under: for a team's candidate the
//! records written by principals whose `team` is that team, for an agent's those written by
//! that principal, as the principals are now. Records extracted by enrichment are the tenant's
//! (background work runs under the tenant's policy). The same goes for recorded recalls, by the
//! principal that recalled.
//!
//! **What it leaves.** One audit event, `policy.dry_run`. The regression gate, when it runs,
//! replays the tenant's suites as it does at approval: in scratch tenants that are erased, which
//! leaves what every replay leaves (the candidate's compiled body in `mh_policy`, the erasure
//! of each scratch tenant in the deletion ledger, embeddings in the embedding cache) and nothing
//! about the tenant. No replay made here is recorded as a run.

use super::*;
use crate::access::{AccessRequest, Operation};
use crate::caller::entry_under;
use crate::classify::Classification;
use crate::config::{ClassifierKind, RedactAction};
use crate::engine::RecallContext;
use crate::eval::GateReport;
use crate::identity::{perm, Identity, Principal, PrincipalKind, Via};
use crate::intake::{Entry, Item, SOURCE_ERASED};
use crate::types::{ListQuery, Memory, MemoryStatus, NewMemory, RecallRecord, RecallRequest, Statement};
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::BTreeSet;
use uuid::Uuid;

/// The window when the request names none: seven days.
pub const DEFAULT_SINCE_SECS: u64 = 7 * 86_400;
/// The longest window: recall explanations are purged after
/// `telemetry.explanation_retention_days`, and old traffic says little about a change made now.
pub const MAX_SINCE_SECS: u64 = 90 * 86_400;
pub const DEFAULT_LIMIT: usize = 2_000;
pub const MAX_LIMIT: usize = 20_000;
pub const DEFAULT_PROBES: usize = 50;
pub const MAX_PROBES: usize = 200;
pub const DEFAULT_BUDGET_SECS: u64 = 120;
pub const MAX_BUDGET_SECS: u64 = 900;
/// The most queries and subjects a request may pass, and the longest query.
pub const MAX_QUERIES: usize = 100;
pub const MAX_SUBJECTS: usize = 10;
pub const MAX_QUERY_CHARS: usize = 2_000;
/// Records read per statement; the task yields between two of them.
const BATCH: usize = 200;
/// Record ids kept per kind of change.
const SAMPLE: usize = 5;
/// Probes whose difference is listed one by one; the totals count all of them.
const PROBE_DETAILS: usize = 50;
/// A record counts as reordered when it moved by at least this many places.
const REORDER_BY: usize = 2;
/// Subjects the suites' and the operator's questions are asked of when the request names none.
const AUTO_SUBJECTS: usize = 3;
/// Characters of a record shown with `show_content`.
const SNIPPET: usize = 200;
/// Dry-run events read to find the one of a spec.
const EVENTS: usize = 500;

/// `POST /v1/policies/dry-run`: a spec to evaluate, and the bounds of the evaluation.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyDryRunRequest {
    /// The candidate. Its `scope` names its layer, as for a proposal.
    pub spec: PolicySpec,
    /// How far back the traffic is read, in seconds (default 604800, seven days; at most 90 days).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_secs: Option<u64>,
    /// The most records read, newest first (default 2000, at most 20000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Queries to ask under both policies, besides the suites' questions and the recorded recalls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queries: Vec<String>,
    /// The subjects the suites' questions and `queries` are asked of (default: the subjects
    /// the window wrote to most, at most three).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
    /// The most recalls asked under each policy (default 50, at most 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_probes: Option<usize>,
    /// Seconds the write and recall passes may take; what is not reached is reported as
    /// skipped (default 120, at most 900). The regression gate starts only within it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_secs: Option<u64>,
    /// `false` leaves the regression gate out: the dry run then replays no suite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<bool>,
    /// Show the start of each sampled record and the text of recorded queries. Needs
    /// `memory:read`; a record the caller may not read is still listed by id only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub show_content: bool,
}

impl PolicyDryRunRequest {
    pub fn new(spec: PolicySpec) -> PolicyDryRunRequest {
        PolicyDryRunRequest { spec, since_secs: None, limit: None, queries: vec![], subjects: vec![], max_probes: None, budget_secs: None, gate: None, show_content: false }
    }
}

/// A record named by a dry run: its id and kind, and its text only when asked for and allowed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyDryRunSample")]
pub struct DryRunSample {
    pub id: Uuid,
    pub kind: MemoryKind,
    /// The first characters of the stored text (`show_content`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// Records for which one decision of the write path would differ in the same way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyDryRunWriteChange")]
pub struct DryRunWriteChange {
    /// `kind`, `label`, `length`, `redaction`, `gate`, `ttl`, `retention`, `agent_private`
    /// or `partition`.
    pub class: String,
    /// What the running policy decides, e.g. `stored`, `committed`, `email kept`, `365 days`.
    pub from: String,
    /// What the candidate would decide, e.g. `refused: kind not allowed`, `candidate (review)`,
    /// `email redacted`, `90 days`.
    pub to: String,
    pub count: usize,
    /// Up to five of the records, newest first.
    pub sample: Vec<DryRunSample>,
}

/// What would be stored differently (POL-05).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyDryRunWrites")]
pub struct DryRunWrites {
    /// Records with at least one change.
    pub changed: usize,
    /// Records the running policy stores and the candidate would refuse.
    pub would_refuse: usize,
    /// Records the running policy commits and the candidate would hold for a reviewer.
    pub would_review: usize,
    /// Records in which the candidate would redact, mask or refuse more.
    pub would_redact: usize,
    /// By class, then by what changes.
    pub changes: Vec<DryRunWriteChange>,
}

/// One recall asked under both policies whose answer differs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyDryRunProbe")]
pub struct DryRunProbe {
    /// `suite`, `recorded` (a recall explanation of the window) or `operator`.
    pub source: String,
    /// The query; of a recorded recall only with `show_content`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// The recorded recall, whose explanation holds the query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_id: Option<Uuid>,
    pub subject: String,
    pub returned_before: usize,
    pub returned_after: usize,
    /// Returned now, not under the candidate.
    pub dropped: Vec<Uuid>,
    /// Returned under the candidate, not now.
    pub added: Vec<Uuid>,
    /// Records returned under both that moved by two places or more.
    pub moved: usize,
}

/// What would be recalled differently (POL-05).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyDryRunRecall")]
pub struct DryRunRecall {
    /// Recalls asked under each policy.
    pub probes: usize,
    /// How many of them came from each source.
    pub sources: BTreeMap<String, usize>,
    /// Probes whose answer differs.
    pub changed: usize,
    pub dropped: usize,
    pub added: usize,
    /// Probes with the same records in another order.
    pub reordered: usize,
    /// Probes that failed under one of the policies; they count as neither same nor different.
    pub errors: usize,
    /// The probes that differ, at most fifty.
    pub differences: Vec<DryRunProbe>,
}

/// The regression gate's result for the candidate (QUAL-05), as an approval would get it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyDryRunGate")]
pub struct DryRunGate {
    /// `passed`, `failed`, `not_run` or `error`.
    pub status: String,
    /// Why it did not run, or the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Every metric compared, per suite: the report an approval's gate returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<GateReport>,
}

/// What the dry run looked at, and what it could not.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyDryRunCoverage")]
pub struct DryRunCoverage {
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
    /// The most records that would be read.
    pub limit: usize,
    /// Records of the window that were read.
    pub records_read: usize,
    /// Of those, the records of the candidate's layer: the ones evaluated.
    pub records_examined: usize,
    /// Read, and written by callers the candidate's layer does not apply to.
    pub records_other_layers: usize,
    /// Examined records every decision could be taken for.
    pub reevaluable: usize,
    /// Examined records with at least one decision that could not be taken.
    pub not_reevaluable: usize,
    /// Why, by reason (`already_redacted`, `length_unknown`, `needs_model`, `content_removed`);
    /// a record with two reasons counts under both.
    pub not_reevaluable_reasons: BTreeMap<String, usize>,
    /// What a bound cut short: the record limit, the probe limit, the time budget.
    pub skipped: Vec<String>,
    /// What a dry run never covers, and what it assumed.
    pub notes: Vec<String>,
    /// The embedder the probes' queries were embedded with: the one recall uses.
    pub embedder: String,
}

/// A dry run's outcome in one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PolicyDryRunOutcome")]
pub enum DryRunOutcome {
    /// Traffic, probes or suites were evaluated; the report says what would change.
    Evaluated,
    /// The regression gate would refuse the candidate at approval.
    GateFailed,
    /// No record, no probe and no suite: the report says nothing about the candidate, and is
    /// not a pass.
    NoEvidence,
}

impl DryRunOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            DryRunOutcome::Evaluated => "evaluated",
            DryRunOutcome::GateFailed => "gate_failed",
            DryRunOutcome::NoEvidence => "no_evidence",
        }
    }
}

/// The difference report of a policy dry run (POL-05).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyDryRun {
    pub tenant: String,
    /// `org`, `team:<id>` or `agent:<id>`.
    pub layer: String,
    pub name: String,
    /// The hash a proposal of the same spec is stored with.
    pub spec_hash: String,
    /// What the layer's callers run under now.
    pub current: String,
    /// What they would run under: the candidate compiled in its layer (a draft version).
    pub candidate: String,
    /// The settings that differ between the two.
    pub settings: Vec<PolicyChange>,
    /// The conflicts with other layers, as a validation reports them (POL-06).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PolicyConflict>,
    pub outcome: DryRunOutcome,
    pub coverage: DryRunCoverage,
    pub writes: DryRunWrites,
    pub recall: DryRunRecall,
    pub gate: DryRunGate,
    pub at: DateTime<Utc>,
    pub took_ms: f64,
}

/// A dry run as its audit event keeps it, and as a proposal of the same spec shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyDryRunSummary {
    pub at: DateTime<Utc>,
    pub by: String,
    pub spec_hash: String,
    pub layer: String,
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub records_examined: usize,
    pub not_reevaluable: usize,
    pub records_changed: usize,
    pub would_refuse: usize,
    pub would_review: usize,
    pub would_redact: usize,
    pub probes: usize,
    pub probes_changed: usize,
    /// `passed`, `failed`, `not_run` or `error`.
    pub gate: String,
    pub outcome: DryRunOutcome,
}

impl PolicyDryRunSummary {
    /// One line for an approver.
    pub fn line(&self) -> String {
        format!(
            "{} records examined ({} not re-evaluable), {} would change ({} refused, {} to review, {} redacted further); {} of {} probe recalls differ; gate {}{}",
            self.records_examined,
            self.not_reevaluable,
            self.records_changed,
            self.would_refuse,
            self.would_review,
            self.would_redact,
            self.probes_changed,
            self.probes,
            self.gate.replace('_', " "),
            if self.outcome == DryRunOutcome::NoEvidence { "; no traffic and no suite: it says nothing about the candidate" } else { "" }
        )
    }

    /// Seconds since the dry run.
    pub fn age_secs(&self) -> u64 {
        (Utc::now() - self.at).num_seconds().max(0) as u64
    }
}

/// Who may read the content a report shows.
pub(crate) enum Reader<'a> {
    /// The operator: an embedded engine, the CLI on the database's own credentials.
    Operator,
    /// An authenticated caller: each record is shown only if its access decision allows it.
    Caller(&'a Identity),
}

static REDACTED: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[REDACTED:([a-z]+)\]").expect("valid regex"));
static MASKED: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[MASKED:([a-z]+):").expect("valid regex"));

/// The categories a stored text was already redacted or masked for: the marks its redaction left.
#[derive(Debug, Default)]
struct Marks {
    redacted: BTreeSet<String>,
    masked: BTreeSet<String>,
}

impl Marks {
    fn of(m: &Memory) -> Marks {
        let mut out = Marks::default();
        let mut scan = |s: &str| {
            out.redacted.extend(REDACTED.captures_iter(s).map(|c| c[1].to_string()));
            out.masked.extend(MASKED.captures_iter(s).map(|c| c[1].to_string()));
        };
        scan(&m.content);
        strings(&m.metadata, &mut scan);
        out
    }

    fn any(&self) -> bool {
        !self.redacted.is_empty() || !self.masked.is_empty()
    }
}

/// Every string of a JSON value.
fn strings(v: &Value, f: &mut impl FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(a) => a.iter().for_each(|x| strings(x, f)),
        Value::Object(o) => o.values().for_each(|x| strings(x, f)),
        _ => {}
    }
}

/// What a policy does with a category: nothing, or its action.
fn action_of(policy: &CompiledPolicy, category: &str) -> Option<RedactAction> {
    let r = &policy.policy.redaction;
    r.categories.iter().any(|c| c == category).then(|| r.actions.get(category).copied().unwrap_or(RedactAction::Redact))
}

/// The days after which retention purges this record under a policy; 0 keeps it. The most
/// specific scope rule that matches wins over the type's own, as in
/// [`retention_plan`](crate::governance::retention_plan) (GOV-06).
pub(crate) fn retention_days(policy: &CompiledPolicy, m: &Memory) -> u32 {
    use crate::governance::ScopeLevel as L;
    let mut rules: Vec<&RetentionScope> = policy.policy.retention.scopes.iter().filter(|r| r.kind == m.kind).collect();
    rules.sort_by(|a, b| (a.level, &a.value).cmp(&(b.level, &b.value)));
    let value = |l: L| match l {
        L::Session => m.scope.session.as_deref(),
        L::User => m.scope.user.as_deref(),
        L::Agent => m.scope.agent.as_deref(),
        L::Team => m.scope.team.as_deref(),
        L::Org => m.scope.org.as_deref(),
        L::Subject => Some(m.subject.as_str()),
    };
    rules.into_iter().find(|r| value(r.level) == Some(r.value.as_str())).map(|r| r.days).unwrap_or(policy.of(m.kind).retention_days)
}

fn days(n: u32) -> String {
    match n {
        0 => "kept".into(),
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

/// A statement the gate read when the record was written, answered again without a model.
struct StoredStatement(Statement);

#[async_trait::async_trait]
impl crate::traits::Classifier for StoredStatement {
    fn id(&self) -> String {
        "stored".into()
    }
    async fn classify(&self, _text: &str, _kind: MemoryKind, _lang: &crate::lang::Detected) -> anyhow::Result<Classification> {
        Ok(Classification { statement: self.0, confidence: 1.0, reason: "stored".into() })
    }
}

/// The decisions of the write path for one stored record under one policy.
#[derive(Debug, Default)]
struct Verdict {
    kind_refused: bool,
    denied_label: bool,
    over_length: bool,
    /// Categories under `reject` the text holds, or held when it was written.
    rejects: BTreeSet<String>,
    /// Categories the policy's detector would still take out of the stored text, with how.
    found: BTreeMap<String, &'static str>,
    /// The gate's decision, as shown: `committed`, `candidate (review)`, `quarantined`…
    state: Option<String>,
    /// Why the gate's decision could not be taken.
    gate_unknown: Option<&'static str>,
    ttl_secs: Option<u64>,
    retention_days: u32,
    agent_private: bool,
    author_partition: bool,
}

impl Verdict {
    /// The first refusal on the write path, in its order: the access decision's labels, the
    /// kind, the length, the redaction action. A conversation's round over the limit is cut,
    /// not refused.
    fn refusal(&self, ingested: bool, over_length: bool) -> Option<(&'static str, String)> {
        if self.denied_label {
            Some(("label", "refused: label denied".into()))
        } else if self.kind_refused {
            Some(("kind", "refused: kind not allowed".into()))
        } else if over_length && !ingested {
            Some(("length", "refused: over max_content_chars".into()))
        } else if !self.rejects.is_empty() {
            Some(("redaction", format!("refused: holds {} (reject)", self.rejects.iter().cloned().collect::<Vec<_>>().join(", "))))
        } else {
            None
        }
    }
}

/// The differences of one record, and what could not be compared.
#[derive(Debug, Default)]
struct Compared {
    changes: Vec<(&'static str, String, String)>,
    blocked: BTreeSet<&'static str>,
}

fn compare(m: &Memory, marks: &Marks, cur: (&CompiledPolicy, &Verdict), cand: (&CompiledPolicy, &Verdict)) -> Compared {
    let (pa, a) = cur;
    let (pb, b) = cand;
    let mut out = Compared::default();
    let ingested = m.kind == MemoryKind::Episodic && m.session_id.is_some();
    // A text with redaction marks is not as long as it was written: where the two limits
    // decide differently on it, the original's length would be needed.
    let (mut la, mut lb) = (a.over_length, b.over_length);
    if la != lb && marks.any() {
        out.blocked.insert("length_unknown");
        (la, lb) = (false, false);
    }
    // A category the text was already redacted for: a `reject` on either side is known (the
    // text held it), every other difference would need the text as it was.
    let mut hidden: BTreeSet<&str> = BTreeSet::new();
    for c in marks.redacted.iter().chain(&marks.masked) {
        let (x, y) = (action_of(pa, c), action_of(pb, c));
        let known = if marks.redacted.contains(c) { x == Some(RedactAction::Reject) || y == Some(RedactAction::Reject) } else { x.is_some() && y.is_some() };
        if x != y && !known {
            out.blocked.insert("already_redacted");
            hidden.insert(c.as_str());
        }
    }
    match (a.refusal(ingested, la), b.refusal(ingested, lb)) {
        (None, Some((class, why))) => out.changes.push((class, "stored".into(), why)),
        (Some((class, why)), None) => out.changes.push((class, why, "stored".into())),
        // Refused either way: nothing of it would be stored under either policy.
        (Some(_), Some(_)) => {}
        (None, None) => {
            if ingested && la != lb {
                let side = |over: bool| if over { "cut at max_content_chars" } else { "stored whole" };
                out.changes.push(("length", side(la).into(), side(lb).into()));
            }
            let cats: BTreeSet<&String> = a.found.keys().chain(b.found.keys()).collect();
            for c in cats.into_iter().filter(|c| !hidden.contains(c.as_str())) {
                let side = |v: &Verdict| match v.found.get(c) {
                    Some(how) => format!("{c} {how}"),
                    None if marks.masked.contains(c) => format!("{c} masked"),
                    None => format!("{c} kept"),
                };
                if a.found.get(c) != b.found.get(c) {
                    out.changes.push(("redaction", side(a), side(b)));
                }
            }
            match (a.gate_unknown.or(b.gate_unknown), &a.state, &b.state) {
                (Some(why), _, _) => {
                    out.blocked.insert(why);
                }
                (None, Some(x), Some(y)) if x != y => out.changes.push(("gate", x.clone(), y.clone())),
                _ => {}
            }
            if a.ttl_secs != b.ttl_secs {
                let side = |t: Option<u64>| t.map(|s| format!("expires {s} s after its session's last write")).unwrap_or_else(|| "no expiry".into());
                out.changes.push(("ttl", side(a.ttl_secs), side(b.ttl_secs)));
            }
            if a.retention_days != b.retention_days {
                out.changes.push(("retention", days(a.retention_days), days(b.retention_days)));
            }
            if a.agent_private != b.agent_private {
                let side = |p: bool| if p { "private to its agent" } else { "shared in its scope" };
                out.changes.push(("agent_private", side(a.agent_private).into(), side(b.agent_private).into()));
            }
            if a.author_partition != b.author_partition {
                let side = |p: bool| if p { "in its author's partition" } else { "in the subject named" };
                out.changes.push(("partition", side(a.author_partition).into(), side(b.author_partition).into()));
            }
        }
    }
    out
}

/// The ids a recall returned under each policy, compared.
fn recall_diff(before: &[Uuid], after: &[Uuid]) -> (Vec<Uuid>, Vec<Uuid>, usize) {
    let dropped: Vec<Uuid> = before.iter().filter(|id| !after.contains(id)).copied().collect();
    let added: Vec<Uuid> = after.iter().filter(|id| !before.contains(id)).copied().collect();
    let moved = before.iter().enumerate().filter(|(i, id)| after.iter().position(|x| x == *id).is_some_and(|j| i.abs_diff(j) >= REORDER_BY)).count();
    (dropped, added, moved)
}

/// A recall to ask under both policies.
struct Probe {
    source: &'static str,
    subject: String,
    request: RecallRequest,
    /// Who asks: the team and agent its policy is merged for.
    key: (Option<String>, Option<String>),
    principal: String,
    user: Option<String>,
    denied_labels: Vec<String>,
    shared_agents: Vec<String>,
    recall_id: Option<Uuid>,
}

type Pair = (Arc<CompiledPolicy>, Arc<CompiledPolicy>);

impl Engine {
    /// Evaluate a candidate spec against the tenant's recent traffic and its evaluation suites
    /// without changing anything but the audit log, which gets one event (POL-05). An error if
    /// the spec does not compile in its layer; differences are not an error. `by` is named in
    /// the event. With `show_content` the report shows the start of the sampled records: this
    /// is the operator's call, for an authenticated caller see
    /// [`Caller::policy_dry_run`](crate::caller::Caller::policy_dry_run).
    pub async fn policy_dry_run(&self, tenant: &str, req: &PolicyDryRunRequest, by: &str) -> anyhow::Result<PolicyDryRun> {
        self.policy_dry_run_as(tenant, req, by, Reader::Operator).await
    }

    pub(crate) async fn policy_dry_run_as(&self, tenant: &str, req: &PolicyDryRunRequest, by: &str, reader: Reader<'_>) -> anyhow::Result<PolicyDryRun> {
        let started = Instant::now();
        let until = Utc::now();
        let bound = |what: &str, v: u64, max: u64| if v == 0 || v > max { Err(error::invalid(format!("{what} is 1 to {max}"))) } else { Ok(v) };
        let since_secs = bound("since_secs", req.since_secs.unwrap_or(DEFAULT_SINCE_SECS), MAX_SINCE_SECS)?;
        let limit = bound("limit", req.limit.unwrap_or(DEFAULT_LIMIT) as u64, MAX_LIMIT as u64)? as usize;
        let max_probes = bound("max_probes", req.max_probes.unwrap_or(DEFAULT_PROBES) as u64, MAX_PROBES as u64)? as usize;
        let budget = Duration::from_secs(bound("budget_secs", req.budget_secs.unwrap_or(DEFAULT_BUDGET_SECS), MAX_BUDGET_SECS)?);
        if req.queries.len() > MAX_QUERIES || req.subjects.len() > MAX_SUBJECTS {
            return Err(error::invalid(format!("a dry run takes at most {MAX_QUERIES} queries and {MAX_SUBJECTS} subjects")));
        }
        if req.queries.iter().any(|q| q.trim().is_empty() || q.chars().count() > MAX_QUERY_CHARS) || req.subjects.iter().any(|s| s.trim().is_empty()) {
            return Err(error::invalid(format!("a query is 1 to {MAX_QUERY_CHARS} characters, and a subject is not empty")));
        }
        let since = until - chrono::Duration::seconds(since_secs as i64);
        let deadline = started + budget;

        // The candidate in its layer, with its conflicts, as a validation compiles it.
        let spec = &req.spec;
        let layer = Layer::of(&spec.scope);
        let check = match compile(spec, &self.cfg, tenant, None) {
            Err(v) => return Err(violations_error(&v)),
            Ok(_) => self.layer_check(tenant, spec, None).await?,
        };
        let compiled = match check.compiled {
            Some(c) if check.violations.is_empty() => c,
            _ => return Err(violations_error(&check.violations)),
        };
        let spec_hash = content_hash(&serde_json::to_value(spec)?.to_string());
        let sides = self.layer_sides(tenant, spec).await?;
        let principals: HashMap<String, Principal> = self.store.principals(Some(tenant)).await?.into_iter().map(|p| (p.id.clone(), p)).collect();
        // A team in its one form, as the caller's own requests resolve it (`team_id`).
        let team_of = |id: &str| principals.get(id).and_then(|p| team_id(p.team.as_deref()).map(str::to_string));
        // The callers the layer is for.
        let own: (Option<String>, Option<String>) = match &layer {
            Layer::Org => (None, None),
            Layer::Team(t) => (Some(t.clone()), None),
            Layer::Agent(a) => (team_of(a), Some(a.clone())),
        };
        let mut pairs: HashMap<(Option<String>, Option<String>), Pair> = HashMap::new();
        let mut pair = |team: Option<&str>, agent: Option<&str>| -> Pair {
            let key = sides.key(team, agent);
            pairs
                .entry(key.clone())
                .or_insert_with(|| {
                    let (t, a) = (key.0.as_deref(), key.1.as_deref());
                    (Arc::new(sides.current(&self.cfg, tenant, t, a)), Arc::new(sides.candidate(&self.cfg, tenant, t, a)))
                })
                .clone()
        };
        let (running, _) = pair(own.0.as_deref(), own.1.as_deref());
        let settings: Vec<PolicyChange> = diff(&running.policy, &compiled.policy).into_iter().filter(|c| !c.path.starts_with("spec") && !c.path.starts_with("layers")).collect();

        let mut coverage = DryRunCoverage { since, until, limit, embedder: self.embedder.id().to_string(), ..Default::default() };
        coverage.notes = vec![
            "a write refused before it was queued (a forbidden kind, a text over the limit, a category under `reject`, a denied label) left no record: a candidate that would accept it cannot show that".into(),
            "decisions are taken on the stored text and metadata; structured attributes are not read".into(),
            "a writer is read as the principal is now (its team, its commit grant, its role's permissions); a writer that is not a stored principal is read as the operator".into(),
            "deduplication, corrections and supersession are not re-run for stored records; the regression gate's replays measure them".into(),
        ];

        // Writes: every record of the window, newest first, a batch at a time.
        let mut groups: BTreeMap<(&'static str, String, String), (usize, Vec<DryRunSample>)> = BTreeMap::new();
        let mut sampled: HashMap<Uuid, Memory> = HashMap::new();
        let mut writes = DryRunWrites::default();
        let mut subjects: HashMap<String, usize> = HashMap::new();
        let mut before = None;
        let mut done = false;
        while !done {
            if coverage.records_read >= limit {
                // Said only if the window holds more than was read.
                let next = self.store.list(&ListQuery { tenant: tenant.to_string(), include_inactive: true, limit: 1, before, ..Default::default() }).await?;
                if next.first().is_some_and(|m| m.created_at >= since) {
                    coverage.skipped.push(format!("records: the limit of {limit} was reached, so older records of the window were not read"));
                }
                break;
            }
            if Instant::now() > deadline {
                coverage.skipped.push(format!("records: the time budget of {} s ran out after {} records", budget.as_secs(), coverage.records_read));
                break;
            }
            let want = BATCH.min(limit - coverage.records_read);
            let page = self.store.list(&ListQuery { tenant: tenant.to_string(), include_inactive: true, limit: want, before, ..Default::default() }).await?;
            done = page.len() < want;
            before = page.last().map(|m| (m.created_at, m.id));
            for m in &page {
                if m.created_at < since {
                    done = true;
                    break;
                }
                coverage.records_read += 1;
                // Extracted facts are background work: they run under the tenant's policy.
                let derived = m.provenance.extractor.is_some();
                let writer = m.provenance.agent.as_deref().filter(|_| !derived);
                let team = writer.and_then(team_of);
                if !sides.applies(team.as_deref(), writer) {
                    coverage.records_other_layers += 1;
                    continue;
                }
                coverage.records_examined += 1;
                *subjects.entry(m.subject.clone()).or_default() += 1;
                if m.content == SOURCE_ERASED {
                    coverage.not_reevaluable += 1;
                    *coverage.not_reevaluable_reasons.entry("content_removed".into()).or_default() += 1;
                    continue;
                }
                let (cur, cand) = pair(team.as_deref(), writer);
                let marks = Marks::of(m);
                let principal = writer.and_then(|w| principals.get(w));
                let a = self.verdict(&cur, m, principal, derived, &marks).await?;
                let b = self.verdict(&cand, m, principal, derived, &marks).await?;
                let c = compare(m, &marks, (&cur, &a), (&cand, &b));
                if c.blocked.is_empty() {
                    coverage.reevaluable += 1;
                } else {
                    coverage.not_reevaluable += 1;
                    for why in &c.blocked {
                        *coverage.not_reevaluable_reasons.entry(why.to_string()).or_default() += 1;
                    }
                }
                if c.changes.is_empty() {
                    continue;
                }
                writes.changed += 1;
                writes.would_refuse += usize::from(c.changes.iter().any(|(_, from, to)| from == "stored" && to.starts_with("refused")));
                writes.would_review += usize::from(c.changes.iter().any(|(class, from, to)| *class == "gate" && from == "committed" && to.starts_with("candidate")));
                let further = |from: &str, to: &str| to.starts_with("refused") || from.ends_with(" kept") || (from.ends_with(" masked") && to.ends_with(" redacted"));
                writes.would_redact += usize::from(c.changes.iter().any(|(class, from, to)| *class == "redaction" && further(from, to)));
                for key in c.changes {
                    let g = groups.entry(key).or_default();
                    g.0 += 1;
                    if g.1.len() < SAMPLE {
                        g.1.push(DryRunSample { id: m.id, kind: m.kind, content: None });
                        sampled.insert(m.id, m.clone());
                    }
                }
            }
            // A production tenant is being read: let other tasks of the process run.
            tokio::task::yield_now().await;
        }
        writes.changes = groups.into_iter().map(|((class, from, to), (count, sample))| DryRunWriteChange { class: class.into(), from, to, count, sample }).collect();

        // Recall: the same questions under both policies.
        let suites = self.store.eval_suites(tenant).await?;
        let mut recall = DryRunRecall::default();
        let mut probes: Vec<Probe> = vec![];
        let asked_of: Vec<String> = if req.subjects.is_empty() {
            let mut by_count: Vec<(String, usize)> = subjects.into_iter().collect();
            by_count.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            by_count.into_iter().take(AUTO_SUBJECTS).map(|(s, _)| s).collect()
        } else {
            req.subjects.clone()
        };
        let free = |source: &'static str, query: &str, subject: &str| Probe {
            source,
            subject: subject.to_string(),
            request: RecallRequest { tenant: Some(tenant.to_string()), subject: Some(subject.to_string()), query: query.to_string(), actor: own.1.clone(), ..Default::default() },
            key: own.clone(),
            principal: own.1.clone().unwrap_or_else(|| "policy-dry-run".into()),
            user: None,
            denied_labels: self.cfg.governance.denied_labels.clone(),
            shared_agents: vec![],
            recall_id: None,
        };
        // The operator's own queries always run; the suites' questions and the recorded
        // recalls share what the bound leaves.
        for q in &req.queries {
            probes.extend(asked_of.iter().map(|s| free("operator", q, s)));
        }
        let mut questions: Vec<String> = suites
            .iter()
            .flat_map(|s| s.suite.conversations.iter())
            .flat_map(|c| c.sessions.iter())
            .flat_map(|s| s.ask.iter())
            .filter(|q| q.touch.is_none() && !q.q.trim().is_empty())
            .map(|q| q.q.clone())
            .collect();
        let mut seen = std::collections::HashSet::new();
        questions.retain(|q| seen.insert(q.clone()));
        let from_suites: Vec<Probe> = questions.iter().flat_map(|q| asked_of.iter().map(move |s| (q, s))).map(|(q, s)| free("suite", q, s)).collect();
        let mut recorded: Vec<Probe> = vec![];
        let mut seen = std::collections::HashSet::new();
        for r in self.store.recalls_recent(tenant, since, max_probes * 4).await? {
            let team = team_of(&r.principal);
            if !sides.applies(team.as_deref(), Some(&r.principal)) || !seen.insert((r.principal.clone(), r.subject.clone(), r.query.clone())) {
                continue;
            }
            let (running, _) = pair(team.as_deref(), Some(&r.principal));
            if let Some(p) = self.recorded_probe(tenant, &r, principals.get(&r.principal), team, &running).await {
                recorded.push(p);
            }
        }
        if asked_of.is_empty() && (!req.queries.is_empty() || !questions.is_empty()) {
            coverage
                .skipped
                .push("probes: no record was written in the window, so there is no subject to ask the suites' questions and the passed queries of; name subjects".into());
        }
        let room = max_probes.saturating_sub(probes.len());
        let (available_suite, available_recorded) = (from_suites.len(), recorded.len());
        let take_recorded = available_recorded.min(room - (room / 2).min(available_suite));
        let take_suite = available_suite.min(room - take_recorded);
        if probes.len() > max_probes || take_suite < available_suite || take_recorded < available_recorded {
            coverage.skipped.push(format!(
                "probes: the limit of {max_probes} left out {} of the operator's, {} of the suites' and {} of the recorded recalls",
                probes.len().saturating_sub(max_probes),
                available_suite - take_suite,
                available_recorded - take_recorded
            ));
        }
        probes.truncate(max_probes);
        probes.extend(from_suites.into_iter().take(take_suite));
        probes.extend(recorded.into_iter().take(take_recorded));
        let mut shown_queries = false;
        for (i, p) in probes.iter().enumerate() {
            if Instant::now() > deadline {
                coverage.skipped.push(format!("probes: the time budget of {} s ran out after {i} of {} recalls", budget.as_secs(), probes.len()));
                break;
            }
            let (cur, cand) = pair(p.key.0.as_deref(), p.key.1.as_deref());
            let (x, y) = (self.probe(tenant, cur, p).await, self.probe(tenant, cand, p).await);
            recall.probes += 1;
            *recall.sources.entry(p.source.to_string()).or_default() += 1;
            let (Ok(x), Ok(y)) = (x, y) else {
                recall.errors += 1;
                continue;
            };
            let (dropped, added, moved) = recall_diff(&x, &y);
            if dropped.is_empty() && added.is_empty() && moved == 0 {
                continue;
            }
            recall.changed += 1;
            recall.dropped += dropped.len();
            recall.added += added.len();
            recall.reordered += usize::from(dropped.is_empty() && added.is_empty());
            if recall.differences.len() < PROBE_DETAILS {
                // A recorded query is someone's words: shown like a record's content.
                let own_words = p.source != "recorded";
                let show = own_words || (req.show_content && matches!(reader, Reader::Operator));
                shown_queries |= show && !own_words;
                recall.differences.push(DryRunProbe {
                    source: p.source.into(),
                    query: show.then(|| p.request.query.clone()),
                    recall_id: p.recall_id,
                    subject: p.subject.clone(),
                    returned_before: x.len(),
                    returned_after: y.len(),
                    dropped,
                    added,
                    moved,
                });
            }
            tokio::task::yield_now().await;
        }
        if recall.errors > 0 {
            coverage.skipped.push(format!("probes: {} recalls failed or were degraded under one of the policies and are not compared", recall.errors));
        }

        // The gate an approval would run, with nothing recorded: the candidate against what
        // the layer's callers run under now (for a team's or agent's candidate the tenant's
        // policy with the layer's active version, as its approval compares).
        let gate = if req.gate == Some(false) {
            DryRunGate { status: "not_run".into(), reason: Some("the request left the gate out".into()), report: None }
        } else if !self.cfg.eval.gate {
            DryRunGate { status: "not_run".into(), reason: Some("the regression gate is turned off ([eval] gate)".into()), report: None }
        } else if suites.is_empty() {
            DryRunGate { status: "not_run".into(), reason: Some("the tenant has no evaluation suite".into()), report: None }
        } else if Instant::now() > deadline {
            DryRunGate { status: "not_run".into(), reason: Some(format!("the time budget of {} s was used up before the gate", budget.as_secs())), report: None }
        } else {
            match self.eval_gate_preview(tenant, running.clone(), Arc::new(compiled.clone())).await {
                Ok(Some(r)) => DryRunGate { status: if r.passed { "passed" } else { "failed" }.into(), reason: None, report: Some(r) },
                Ok(None) => DryRunGate { status: "not_run".into(), reason: Some("the tenant has no evaluation suite".into()), report: None },
                Err(e) => DryRunGate { status: "error".into(), reason: Some(format!("{e:#}").chars().take(500).collect()), report: None },
            }
        };

        // Content, for a reader who may see it; listed in the audit event, which stands for
        // the read (no `memory.get` event is written for each record).
        let mut shown: Vec<Uuid> = vec![];
        if req.show_content {
            for change in writes.changes.iter_mut() {
                for s in change.sample.iter_mut() {
                    let Some(m) = sampled.get(&s.id) else { continue };
                    if self.may_show(tenant, &reader, m).await? {
                        s.content = Some(m.content.chars().take(SNIPPET).collect());
                        shown.push(m.id);
                    }
                }
            }
        }
        let outcome = match gate.status.as_str() {
            "failed" => DryRunOutcome::GateFailed,
            "passed" => DryRunOutcome::Evaluated,
            _ if coverage.records_examined == 0 && recall.probes == recall.errors => DryRunOutcome::NoEvidence,
            _ => DryRunOutcome::Evaluated,
        };
        let report = PolicyDryRun {
            tenant: tenant.to_string(),
            layer: layer.label(),
            name: spec.name.clone(),
            spec_hash,
            current: running.version.clone(),
            candidate: compiled.version.clone(),
            settings,
            conflicts: check.conflicts,
            outcome,
            coverage,
            writes,
            recall,
            gate,
            at: until,
            took_ms: started.elapsed().as_secs_f64() * 1000.0,
        };
        // The one row a dry run writes (POL-05): what was evaluated, over which window, with
        // which totals. Counts and identifiers only, never content.
        let mut detail = serde_json::to_value(report.summary(by))?;
        if let Some(o) = detail.as_object_mut() {
            o.remove("at");
            o.remove("by");
            o.insert("name".into(), json!(report.name));
            o.insert("current".into(), json!(report.current));
            o.insert("candidate".into(), json!(report.candidate));
            o.insert("limit".into(), json!(report.coverage.limit));
            o.insert("skipped".into(), json!(report.coverage.skipped.len()));
            if !shown.is_empty() {
                o.insert("content_shown".into(), json!(shown));
            }
            if shown_queries {
                o.insert("queries_shown".into(), json!(true));
            }
        }
        self.store.audit(by, "policy.dry_run", tenant, None, None, detail).await?;
        Ok(report)
    }

    /// The decisions of the write path for a stored record under a policy.
    async fn verdict(&self, policy: &CompiledPolicy, m: &Memory, writer: Option<&Principal>, derived: bool, marks: &Marks) -> anyhow::Result<Verdict> {
        let rules = policy.of(m.kind);
        let mut v = Verdict {
            kind_refused: !policy.allows(m.kind),
            denied_label: m.labels.iter().any(|l| policy.policy.recall.denied_labels.contains(l)),
            over_length: m.content.chars().count() > policy.policy.write_gate.max_content_chars,
            ttl_secs: rules.ttl_secs,
            retention_days: retention_days(policy, m),
            agent_private: rules.access.agent_private && writer.is_some_and(|p| p.kind == PrincipalKind::Agent),
            author_partition: rules.access.partition == Partition::Author && m.provenance.user.is_some() && m.supersedes.is_none(),
            ..Default::default()
        };
        // The detector of the write path, with this policy's rules, over the text and every
        // string of the metadata (stage 2 redacts both).
        let detector_rules = policy.policy.redaction.rules();
        let mut texts = vec![m.content.clone()];
        strings(&m.metadata, &mut |s| texts.push(s.to_string()));
        for t in &texts {
            for found in self.pii.redact(t, &detector_rules).await?.1 {
                match found.strip_suffix(crate::gate::REJECT_MARK) {
                    Some(c) => {
                        v.rejects.insert(c.to_string());
                    }
                    None => {
                        let how = if action_of(policy, &found) == Some(RedactAction::Mask) { "masked" } else { "redacted" };
                        v.found.insert(found, how);
                    }
                }
            }
        }
        // What the text was redacted for when it was stored, it held: a `reject` refuses it.
        v.rejects.extend(marks.redacted.iter().filter(|c| action_of(policy, c) == Some(RedactAction::Reject)).cloned());
        if v.kind_refused || v.denied_label || !v.rejects.is_empty() {
            return Ok(v);
        }
        // The gate stage itself, on the record as it reaches the gate. The statement is the one
        // the gate read when the record was written; without one, the deterministic rules read
        // it, and a model is never asked.
        let stored = m.metadata.get("statement").and_then(Value::as_str).and_then(Statement::parse);
        let classifier: Arc<dyn crate::traits::Classifier> = match stored {
            Some(s) => Arc::new(StoredStatement(s)),
            None if !rules.gate.judges_statements() || self.cfg.intake.classifier == ClassifierKind::Rules => Arc::new(crate::classify::RuleClassifier),
            None => {
                v.gate_unknown = Some("needs_model");
                return Ok(v);
            }
        };
        let approves = |approver: Approver| match writer {
            Some(p) => p.kind.permissions().iter().any(|s| s == perm::REVIEW) && (approver == Approver::Reviewer || p.kind == PrincipalKind::Admin),
            None => true,
        };
        let propose_only = writer.is_some_and(|p| p.kind == PrincipalKind::Agent && !p.can_commit);
        let entry = if derived { Entry::Commit } else { entry_under(policy, m.kind, propose_only, approves) };
        let mut as_written = m.clone();
        as_written.status = MemoryStatus::Candidate;
        if !as_written.metadata.is_object() {
            as_written.metadata = json!({});
        }
        let mut item = Item::new(NewMemory::new(as_written, String::new()), None, vec![]);
        item.derived = derived;
        let mut gate = self.clone();
        gate.classifier = classifier;
        gate.probe = true;
        let mut items = [item];
        gate.gate_stage(policy, entry, &mut items).await?;
        let after = &items[0].rec.memory;
        v.state = Some(match after.status {
            MemoryStatus::Candidate => {
                let why = match after.metadata.get("held").and_then(Value::as_str) {
                    Some("signal") => "signal",
                    Some("untrusted_source") => "untrusted source",
                    Some(statement) => statement,
                    None => "review",
                };
                format!("candidate ({why})")
            }
            s => s.as_str().to_string(),
        });
        Ok(v)
    }

    /// A recorded recall as a probe: the request as it was made, and the reader's labels from
    /// the access decision of the principal as it is now. `None` when the principal may no
    /// longer recall the subject.
    async fn recorded_probe(&self, tenant: &str, r: &RecallRecord, principal: Option<&Principal>, team: Option<String>, running: &CompiledPolicy) -> Option<Probe> {
        let denied_labels = match principal {
            Some(p) => {
                let who = Identity { principal: p.clone(), user: r.user.clone(), scopes: p.kind.permissions(), key_id: None, expires_at: None, via: Via::Key };
                let d = self.authorizer.authorize(&who, &AccessRequest::new(Operation::Recall).subject(&r.subject)).await;
                if !d.allowed {
                    return None;
                }
                d.denied_labels
            }
            None => self.cfg.governance.denied_labels.clone(),
        };
        Some(Probe {
            source: "recorded",
            subject: r.subject.clone(),
            request: RecallRequest {
                tenant: Some(tenant.to_string()),
                subject: Some(r.subject.clone()),
                query: r.query.clone(),
                // A recall that took the policy's own `default_k` takes it again, so a
                // candidate that changes it shows.
                k: Some(r.k).filter(|k| *k != running.policy.ranking.default_k),
                kinds: r.kinds.clone(),
                tags: r.tags.clone(),
                scope: Some(r.scope.clone()).filter(|s| !s.is_empty()),
                as_of: r.as_of,
                mode: Some(r.mode),
                token_budget: r.token_budget,
                include_stale: r.include_stale && r.as_of.is_none(),
                actor: Some(r.principal.clone()),
                ..Default::default()
            },
            key: (team, Some(r.principal.clone())),
            principal: r.principal.clone(),
            user: r.user.clone(),
            denied_labels,
            shared_agents: r.shared_agents.clone(),
            recall_id: Some(r.recall_id),
        })
    }

    /// One recall through the real recall path with `policy` in the tenant's place: nothing is
    /// audited, explained or counted. A degraded answer is an error, never an empty result.
    async fn probe(&self, tenant: &str, policy: Arc<CompiledPolicy>, p: &Probe) -> anyhow::Result<Vec<Uuid>> {
        let mut e = self.clone().with_policy_pin(tenant, policy);
        e.probe = true;
        e.explain_recalls = false;
        let ctx = RecallContext {
            principal: p.principal.clone(),
            user: p.user.clone(),
            denied_labels: p.denied_labels.clone(),
            authorizer: "policy-dry-run".into(),
            shared_agents: p.shared_agents.clone(),
            // A probe asks about the subject's own records under two policies; whether its
            // reader may read the org partition is not recorded with a recall.
            org: Some(vec![]),
        };
        let r = e.recall_with(p.request.clone(), ctx).await?;
        if let Some(why) = r.degraded {
            anyhow::bail!("degraded: {why}");
        }
        Ok(r.hits.into_iter().map(|h| h.memory.id).collect())
    }

    /// Whether a report may show this record's text to its reader.
    async fn may_show(&self, tenant: &str, reader: &Reader<'_>, m: &Memory) -> anyhow::Result<bool> {
        let Reader::Caller(who) = reader else { return Ok(true) };
        let mut d = self.authorizer.authorize(who, &AccessRequest::new(Operation::Get).record(m)).await;
        if !d.allowed {
            return Ok(false);
        }
        let policy = self.policy_for_actor(tenant, Some(who.id())).await?;
        d.denied_labels = crate::engine::with_policy_labels(&d.denied_labels, &policy);
        Ok(d.visible(m))
    }

    /// The tenant's newest dry run of each spec, by spec hash, from its audit log: the dry
    /// run's event is its only row, so this is where a proposal's dry run is found (POL-05).
    pub async fn policy_dry_runs(&self, tenant: &str) -> anyhow::Result<HashMap<String, PolicyDryRunSummary>> {
        let mut out = HashMap::new();
        for e in self.store.audit_of_action(tenant, "policy.dry_run", EVENTS).await? {
            let mut d = e.detail.clone();
            if let Some(o) = d.as_object_mut() {
                o.insert("at".into(), json!(e.at));
                o.insert("by".into(), json!(e.actor));
            }
            // Newest first: the first of a hash is the one that counts.
            if let Ok(s) = serde_json::from_value::<PolicyDryRunSummary>(d) {
                out.entry(s.spec_hash.clone()).or_insert(s);
            }
        }
        Ok(out)
    }

    /// The newest dry run of a spec, if it has one.
    pub async fn policy_dry_run_of(&self, tenant: &str, spec_hash: &str) -> anyhow::Result<Option<PolicyDryRunSummary>> {
        Ok(self.policy_dry_runs(tenant).await?.remove(spec_hash))
    }
}

impl PolicyDryRun {
    /// The report's totals: what its audit event keeps.
    pub fn summary(&self, by: &str) -> PolicyDryRunSummary {
        PolicyDryRunSummary {
            at: self.at,
            by: by.to_string(),
            spec_hash: self.spec_hash.clone(),
            layer: self.layer.clone(),
            since: self.coverage.since,
            until: self.coverage.until,
            records_examined: self.coverage.records_examined,
            not_reevaluable: self.coverage.not_reevaluable,
            records_changed: self.writes.changed,
            would_refuse: self.writes.would_refuse,
            would_review: self.writes.would_review,
            would_redact: self.writes.would_redact,
            probes: self.recall.probes,
            probes_changed: self.recall.changed,
            gate: self.gate.status.clone(),
            outcome: self.outcome,
        }
    }

    /// The report as the command line prints it: a compact table of what would change, the
    /// recalls that differ and the gate's result.
    pub fn text(&self) -> String {
        let mut out = vec![format!("dry run of {} for tenant {}, layer {}: {} → {}", self.name, self.tenant, self.layer, self.current, self.candidate)];
        let c = &self.coverage;
        out.push(format!(
            "window {} to {}: {} records read, {} examined ({} of other layers), {} fully re-evaluated, {} not",
            c.since.format("%Y-%m-%d %H:%M"),
            c.until.format("%Y-%m-%d %H:%M"),
            c.records_read,
            c.records_examined,
            c.records_other_layers,
            c.reevaluable,
            c.not_reevaluable
        ));
        for (why, n) in &c.not_reevaluable_reasons {
            out.push(format!("  not re-evaluable: {n} {why}"));
        }
        if self.outcome == DryRunOutcome::NoEvidence {
            out.push("! no record in the window, no probe recall and no evaluation suite: this report says nothing about the candidate and is not a pass".into());
        }
        out.push(format!("\nsettings that differ ({}):", self.settings.len()));
        for s in &self.settings {
            out.push(format!("  {}: {} → {}", s.path, s.from, s.to));
        }
        if !self.conflicts.is_empty() {
            out.push(format!("\nconflicts with other layers ({}):", self.conflicts.len()));
            out.extend(self.conflicts.iter().map(|c| format!("  {c}")));
        }
        let w = &self.writes;
        out.push(format!(
            "\nwhat would be stored: {} of {} records change ({} refused, {} to review, {} redacted further)",
            w.changed, c.records_examined, w.would_refuse, w.would_review, w.would_redact
        ));
        if !w.changes.is_empty() {
            out.push(format!("  {:<14} {:<34} {:<38} {:>7}  sample", "class", "now", "candidate", "records"));
        }
        for ch in &w.changes {
            let ids: Vec<String> = ch.sample.iter().map(|s| format!("{} ({})", s.id, s.kind.as_str())).collect();
            out.push(format!("  {:<14} {:<34} {:<38} {:>7}  {}", ch.class, ch.from, ch.to, ch.count, ids.join(", ")));
            for s in ch.sample.iter().filter(|s| s.content.is_some()) {
                out.push(format!("      {}: {}", s.id, s.content.as_deref().unwrap_or_default().replace('\n', " ")));
            }
        }
        let r = &self.recall;
        let sources: Vec<String> = r.sources.iter().map(|(s, n)| format!("{n} {s}")).collect();
        out.push(format!(
            "\nwhat would be recalled: {} of {} probe recalls differ ({} records dropped, {} added, {} recalls reordered){}",
            r.changed,
            r.probes,
            r.dropped,
            r.added,
            r.reordered,
            if sources.is_empty() { String::new() } else { format!("; probes: {}", sources.join(", ")) }
        ));
        for p in &r.differences {
            let what = match (&p.query, p.recall_id) {
                (Some(q), _) => format!("{q:?}"),
                (None, Some(id)) => format!("recall {id}"),
                (None, None) => "a query".into(),
            };
            out.push(format!("  {:<9} {} of {}: {} → {} returned, {} moved", p.source, what, p.subject, p.returned_before, p.returned_after, p.moved));
            out.extend(p.dropped.iter().map(|id| format!("      - {id}")));
            out.extend(p.added.iter().map(|id| format!("      + {id}")));
        }
        out.push(match (&self.gate.report, &self.gate.reason) {
            (Some(g), _) => format!("\n{}", g.text(true)),
            (None, Some(why)) => format!("\nregression gate {}: {why}", self.gate.status.replace('_', " ")),
            (None, None) => format!("\nregression gate {}", self.gate.status.replace('_', " ")),
        });
        if !c.skipped.is_empty() {
            out.push("\nskipped because of a bound:".into());
            out.extend(c.skipped.iter().map(|s| format!("  {s}")));
        }
        out.push("\nnot covered by any dry run:".into());
        out.extend(c.notes.iter().map(|n| format!("  {n}")));
        out.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Scope;

    fn policy(extra: &str) -> CompiledPolicy {
        let spec = parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"acme\"\n{extra}")).unwrap();
        compile(&spec, &Config::default(), "acme", None).unwrap()
    }

    fn record(kind: MemoryKind, content: &str) -> Memory {
        let now = Utc::now();
        Memory {
            id: Uuid::now_v7(),
            tenant: "acme".into(),
            subject: "customer:1".into(),
            kind,
            status: MemoryStatus::Committed,
            content: content.into(),
            session_id: None,
            turn_ref: None,
            occurred_at: None,
            valid_from: now,
            valid_to: None,
            supersedes: None,
            labels: vec![],
            tags: vec![],
            source: "cli".into(),
            confidence: 1.0,
            metadata: json!({}),
            created_at: now,
            expires_at: None,
            scope: Scope::default(),
            provenance: Default::default(),
            language: None,
            stale_since: None,
        }
    }

    fn verdict(v: impl FnOnce(&mut Verdict)) -> Verdict {
        let mut out = Verdict { state: Some("committed".into()), ..Default::default() };
        v(&mut out);
        out
    }

    /// Both sides refused, or both stored the same way, is no change; one refusal is one
    /// change of the refusing decision's class, and nothing else of that record is compared.
    #[test]
    fn a_refusal_is_one_change_and_hides_the_rest() {
        let (p, m) = (policy(""), record(MemoryKind::Semantic, "Ana lives in Lisbon."));
        let marks = Marks::of(&m);
        let same = compare(&m, &marks, (&p, &verdict(|_| {})), (&p, &verdict(|_| {})));
        assert!(same.changes.is_empty() && same.blocked.is_empty());
        let refused = verdict(|v| {
            v.kind_refused = true;
            v.retention_days = 7;
        });
        let c = compare(&m, &marks, (&p, &verdict(|_| {})), (&p, &refused));
        assert_eq!(c.changes, vec![("kind", "stored".to_string(), "refused: kind not allowed".to_string())]);
        let both = compare(&m, &marks, (&p, &refused), (&p, &refused));
        assert!(both.changes.is_empty());
        // The other direction reads the other way round.
        let c = compare(&m, &marks, (&p, &refused), (&p, &verdict(|_| {})));
        assert_eq!(c.changes[0].2, "stored");
    }

    /// A label is checked before the kind, the kind before the length, the length before a
    /// rejected category; a conversation's round over the limit is cut, not refused.
    #[test]
    fn refusals_follow_the_order_of_the_write_path() {
        let all = verdict(|v| {
            v.denied_label = true;
            v.kind_refused = true;
            v.rejects.insert("ssn".into());
        });
        assert_eq!(all.refusal(false, true).unwrap().0, "label");
        let v = verdict(|v| {
            v.rejects.insert("ssn".into());
        });
        assert_eq!(v.refusal(false, true).unwrap().0, "length");
        assert_eq!(v.refusal(true, true).unwrap(), ("redaction", "refused: holds ssn (reject)".to_string()));
        assert!(verdict(|_| {}).refusal(true, true).is_none());
        let p = policy("");
        let mut round = record(MemoryKind::Episodic, "user: hello");
        round.session_id = Some("s1".into());
        let c = compare(&round, &Marks::default(), (&p, &verdict(|_| {})), (&p, &verdict(|v| v.over_length = true)));
        assert_eq!(c.changes, vec![("length", "stored whole".to_string(), "cut at max_content_chars".to_string())]);
    }

    /// Text that was stored redacted cannot show what a policy that treats the category
    /// differently would have kept: counted as not re-evaluable, never as a change. A `reject`
    /// is known, since the mark says the text held the category.
    #[test]
    fn already_redacted_text_is_not_guessed() {
        let m = record(MemoryKind::Semantic, "Write to [REDACTED:email] or call [MASKED:phone:4567].");
        let marks = Marks::of(&m);
        assert!(marks.redacted.contains("email") && marks.masked.contains("phone"));
        let categories = |more: &str| format!("[redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"phone\"{more}]\n[redaction.actions]\nphone = \"mask\"");
        let (with_email, without) = (policy(&categories(", \"email\"")), policy(&categories("")));
        let c = compare(&m, &marks, (&with_email, &verdict(|_| {})), (&without, &verdict(|_| {})));
        assert!(c.changes.is_empty(), "{:?}", c.changes);
        assert_eq!(c.blocked.into_iter().collect::<Vec<_>>(), vec!["already_redacted"]);
        // The same treatment on both sides is nothing to guess about.
        let c = compare(&m, &marks, (&with_email, &verdict(|_| {})), (&with_email, &verdict(|_| {})));
        assert!(c.blocked.is_empty());
        // Where the two length limits decide differently, the original's length is not known.
        let c = compare(&m, &marks, (&with_email, &verdict(|_| {})), (&with_email, &verdict(|v| v.over_length = true)));
        assert!(c.changes.is_empty() && c.blocked.contains("length_unknown"));
        // Without marks the stored text is the text that was written.
        let plain = record(MemoryKind::Semantic, "A long note.");
        let c = compare(&plain, &Marks::default(), (&with_email, &verdict(|_| {})), (&with_email, &verdict(|v| v.over_length = true)));
        assert_eq!(c.changes[0].0, "length");
    }

    /// The most specific scope rule that matches decides, as the retention job carries it out.
    #[test]
    fn retention_follows_the_most_specific_rule() {
        let p = policy(
            "[types.semantic]\nretention_days = 730\n[[retention.scopes]]\nlevel = \"team\"\nvalue = \"legal\"\nkind = \"semantic\"\ndays = 7\n\
             [[retention.scopes]]\nlevel = \"user\"\nvalue = \"user:vip\"\nkind = \"semantic\"\ndays = 0\n[[retention.scopes]]\nlevel = \"subject\"\nvalue = \"customer:1\"\nkind = \"episodic\"\ndays = 30",
        );
        let mut m = record(MemoryKind::Semantic, "x");
        assert_eq!(retention_days(&p, &m), 730);
        m.scope.team = Some("legal".into());
        assert_eq!(retention_days(&p, &m), 7);
        m.scope.user = Some("user:vip".into());
        assert_eq!(retention_days(&p, &m), 0);
        assert_eq!(retention_days(&p, &record(MemoryKind::Episodic, "x")), 30);
        assert_eq!((days(0), days(1), days(30)), ("kept".to_string(), "1 day".to_string(), "30 days".to_string()));
    }

    #[test]
    fn a_recall_difference_names_what_is_dropped_added_and_moved() {
        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::now_v7()).collect();
        let (dropped, added, moved) = recall_diff(&ids[..4], &[ids[0], ids[1], ids[4]]);
        assert_eq!((dropped, added, moved), (vec![ids[2], ids[3]], vec![ids[4]], 0));
        // One place is not a reordering; two are.
        assert_eq!(recall_diff(&ids[..3], &[ids[1], ids[0], ids[2]]).2, 0);
        assert_eq!(recall_diff(&ids[..3], &[ids[2], ids[1], ids[0]]).2, 2);
        assert_eq!(recall_diff(&ids, &ids), (vec![], vec![], 0));
    }

    #[test]
    fn a_summary_reads_back_from_its_audit_detail() {
        let at = Utc::now();
        let s = PolicyDryRunSummary {
            at,
            by: "cli:ada".into(),
            spec_hash: "h".into(),
            layer: "org".into(),
            since: at,
            until: at,
            records_examined: 3,
            not_reevaluable: 1,
            records_changed: 2,
            would_refuse: 1,
            would_review: 1,
            would_redact: 0,
            probes: 4,
            probes_changed: 1,
            gate: "not_run".into(),
            outcome: DryRunOutcome::NoEvidence,
        };
        let back: PolicyDryRunSummary = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        assert!(s.line().contains("3 records examined (1 not re-evaluable)") && s.line().contains("says nothing about the candidate"));
    }
}
