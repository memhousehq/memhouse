// SPDX-License-Identifier: Apache-2.0
//! The write pipeline (G10). Every write goes through the same stages, in this order
//! (TR-IN-04):
//!
//! 1. **authorize**: [`crate::caller::Caller`] asks the authorizer (in the request);
//! 2. **redact**: personal data and secrets are removed from the text and from structured
//!    attributes (in the request, so nothing unredacted is ever written, not even to the queue);
//! 3. the redacted proposal is **queued** durably ([`IntakeQueue`]) and the write is answered
//!    with `candidate` (CORE-02, TR-LT-05);
//! 4. **classify and gate**: injection check, then the statement classifier (QUAL-02): facts,
//!    events, preferences and instructions are committed, plans and speculation held as
//!    candidates, corrections supersede what they correct;
//! 5. **route** by data type (HYB-01): narrative, fact, structured, relationship, code;
//! 6. **embed**;
//! 7. **insert**: duplicates, corrections and plan confirmations are resolved against what is
//!    stored, then everything is written in one transaction with the proposal's completion and
//!    its audit events ([`Store::apply_intake`]), so a proposal takes effect exactly once
//!    (TR-IN-03).
//!
//! Stages 4 to 7 run in a worker ([`JobRunner`]) or, right after the answer, in the request's own
//! task; a proposal left behind by a crash is claimed again when its lease expires, and one that
//! keeps failing is set aside and its records quarantined (TR-IN-07). Enrichment is a later stage
//! of the same pipeline: an ingested session's insert queues its enrichment job, and the facts it
//! extracts go through stages 4 to 7 like any write.

use crate::classify::{self, Classification};
use crate::engine::{content_hash, Engine, Origin, StillThere};
use crate::error;
use crate::metrics;
use crate::policy::CompiledPolicy;
use crate::traits::{Held, IntakeQueue};
use crate::types::*;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::Instrument;
use uuid::Uuid;

/// How a write enters the lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    /// Committed once it passes the gate (operators, agents with a commit grant, users, admins).
    Commit,
    /// A proposal the engine admits as soon as it has passed the gate.
    ProposeAdmit,
    /// A proposal that waits for a reviewer (`access.admission = "review"`).
    Propose,
}

/// Which operation a proposal came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Remember,
    Revise,
    Ingest,
    /// A promotion between types (MEM-05): a write whose metadata names its source records.
    Promote,
}

/// A write between intake and the gate. It only ever holds redacted text (TR-IN-04).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    /// The proposal's id: the id of its first record.
    pub id: Uuid,
    pub tenant: String,
    pub subject: String,
    pub actor: String,
    #[serde(default)]
    pub user: Option<String>,
    pub source: String,
    pub op: Op,
    pub entry: Entry,
    pub records: Vec<PendingRecord>,
    /// Ingest: the session, the unit of enrichment.
    #[serde(default)]
    pub session_id: Option<String>,
    pub enqueued_at: DateTime<Utc>,
}

/// One record of a proposal, redacted, with `status: candidate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRecord {
    pub memory: Memory,
    pub content_hash: String,
    #[serde(default)]
    pub redactions: Vec<String>,
    /// The user's own words of a round, embedded as its second vector.
    #[serde(default)]
    pub focus: Option<String>,
    #[serde(default)]
    pub structured: Option<Structured>,
    #[serde(default)]
    pub code_refs: Vec<CodeRef>,
    /// See [`NewMemory::refs_inherited`].
    #[serde(default)]
    pub refs_inherited: bool,
    /// See [`NewMemory::refs_from`].
    #[serde(default)]
    pub refs_from: Option<Uuid>,
    /// How many characters the content had when the request was admitted, before redaction:
    /// the number `write_gate.max_content_chars` was checked against then, kept so the worker
    /// can check it against the limit in force when the record is processed (a redaction
    /// replaces a match with a marker of another length, so the stored text's length is not
    /// that number). Only the count: the unredacted text is never queued (TR-IN-04). Absent
    /// on a record queued before this was kept, and on a round of a conversation, which is
    /// cut to the limit at admission instead of being refused for its length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars: Option<usize>,
}

/// The metadata key of a record the worker rejected because a policy in force when it was
/// processed refused what the policy it was queued under had admitted, with the setting as
/// its value ([`REJECTED_FOR_SIZE`], [`REJECTED_FOR_LABEL`]). Such a rejection is of the
/// moment, not of the content: the same content submitted again is a new write, held to the policy in force
/// then, and not answered with this record as its duplicate.
///
/// The `memory.reject` audit event of such a record has the same field with the same value. The
/// mark on the record alone proves nothing: before it had a meaning a caller could write the same
/// metadata, and an import keeps what the file says. Only the worker writes the event, so a store
/// leaves a rejected record out of the lookups by hash only when it has both
/// ([`crate::Store::find_by_hash`]).
pub const REJECTED_FOR: &str = "rejected_for";
/// [`REJECTED_FOR`] of a record over `write_gate.max_content_chars`.
pub const REJECTED_FOR_SIZE: &str = "write_gate.max_content_chars";
/// [`REJECTED_FOR`] of a record with a label its writer's policy denies.
pub const REJECTED_FOR_LABEL: &str = "recall.denied_labels";

/// The metadata keys that are the engine's own at admission: each is written by the engine
/// and read back by it to decide something, so a value a caller supplied would decide it
/// instead. With each, the one operation whose own metadata carries it (none: written only
/// after admission, by the worker). [`drop_engine_metadata`] removes them from what a write
/// brings. (The gate's marks on a held record, `held`, `signals`, `review`, `counted` and
/// `pref_key`, are not here: the gate removes them itself before it decides.)
pub(crate) const ENGINE_METADATA: &[(&str, Option<Op>)] = &[
    // The provenance of a promotion is written by `promote` only (MEM-05).
    ("promoted_from", Some(Op::Promote)),
    ("promoted_from_kinds", Some(Op::Promote)),
    ("promotion_reason", Some(Op::Promote)),
    // The worker's mark of a record it rejected for its size or a label: exact deduplication does not
    // answer with such a record, so a caller's own copy of the mark would undo
    // deduplication against a record a reviewer rejected.
    (REJECTED_FOR, None),
];

/// Remove from a write's metadata every key of [`ENGINE_METADATA`] that its operation does
/// not carry: at admission, before the metadata is hashed, compared or queued.
///
/// The ids it names as its sources are then written the way a deletion looks for them (GOV-09).
pub(crate) fn drop_engine_metadata(metadata: &mut serde_json::Value, op: Op) {
    if let Some(o) = metadata.as_object_mut() {
        for (key, by) in ENGINE_METADATA {
            if *by != Some(op) {
                o.remove(*key);
            }
        }
    }
    crate::format::canonical_links(metadata);
}

impl Proposal {
    pub fn record_ids(&self) -> Vec<Uuid> {
        self.records.iter().map(|r| r.memory.id).collect()
    }
}

/// A claimed proposal.
#[derive(Debug, Clone)]
pub struct IntakeJob {
    pub proposal: Proposal,
    /// Attempts so far, this one included.
    pub attempts: i32,
}

/// Whether two records carry the same set of labels: in any order, a label given twice
/// counting once.
pub fn same_labels(a: &[String], b: &[String]) -> bool {
    a.iter().all(|l| b.contains(l)) && b.iter().all(|l| a.contains(l))
}

/// A JSON value with every string run through the deterministic redaction rules.
pub(crate) fn sanitized(v: &serde_json::Value, rules: &[String]) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) => serde_json::Value::String(crate::gate::redact_text(s, rules).0),
        serde_json::Value::Array(a) => serde_json::Value::Array(a.iter().map(|x| sanitized(x, rules)).collect()),
        serde_json::Value::Object(o) => serde_json::Value::Object(o.iter().map(|(k, x)| (k.clone(), sanitized(x, rules))).collect()),
        v => v.clone(),
    }
}

#[cfg(test)]
mod sanitize_tests {
    /// GOV-05: what is set aside as poison is run through the rules of the policy in force,
    /// in every string of its metadata and structured attributes.
    #[test]
    fn every_string_of_a_value_is_sanitised() {
        let rules = vec!["secret".to_string(), "ssn".to_string(), "card:mask".to_string()];
        let v = serde_json::json!({ "note": "id 123-45-6789", "list": ["card 4111 1111 1111 1111", 7], "nested": { "ssn": "123-45-6789" }, "n": 3 });
        let out = super::sanitized(&v, &rules);
        let text = out.to_string();
        assert!(!text.contains("123-45-6789") && !text.contains("4111 1111"), "{text}");
        assert_eq!(out["list"][0], "card [MASKED:card:1111]");
        assert_eq!((out["list"][1].clone(), out["n"].clone()), (serde_json::json!(7), serde_json::json!(3)));
    }
}

/// The write gate's verdict on what the detector found: a category under the `reject` action
/// refuses the write (GOV-05). The error names the categories, never the values.
pub(crate) fn refuse_rejected(found: (String, Vec<String>)) -> anyhow::Result<(String, Vec<String>)> {
    let refused = crate::gate::rejected(&found.1);
    if !refused.is_empty() {
        return Err(error::invalid(format!(
            "the content holds {} data, which this deployment refuses to store (redaction action \"reject\"); remove it and write again",
            refused.join(", ")
        )));
    }
    Ok(found)
}

#[cfg(test)]
mod same_labels_tests {
    use super::same_labels;

    #[test]
    fn labels_are_compared_as_sets() {
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(same_labels(&l(&["code"]), &l(&["code", "code"])));
        assert!(same_labels(&l(&["a", "b"]), &l(&["b", "a"])));
        assert!(same_labels(&[], &[]));
        assert!(!same_labels(&l(&["a"]), &l(&["a", "b"])));
        assert!(!same_labels(&l(&["a"]), &[]));
    }
}

#[cfg(test)]
mod record_id_tests {
    use super::is_record_id;

    /// GOV-05: only a whole id of a record is kept from redaction, never text that holds one.
    #[test]
    fn a_record_id_is_told_from_digits() {
        assert!(is_record_id("01a29cc2-04b8-73c1-8293-989773815223") && is_record_id(&uuid::Uuid::now_v7().to_string()));
        for no in [
            "4111 1111 1111 1111",
            "id 01a29cc2-04b8-73c1-8293-989773815223",
            "01a29cc204b873c18293989773815223",
            "01a29cc2-04b8-43c1-8293-989773815223",
            "01a29cc2-04b8-73c1-4293-989773815223",
            "",
        ] {
            assert!(!is_record_id(no), "{no}");
        }
    }
}

/// One audit event written with an insert.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    pub actor: String,
    pub action: String,
    pub subject: Option<String>,
    pub memory_id: Option<Uuid>,
    pub detail: serde_json::Value,
}

/// What the insert stage writes, in one transaction (see [`crate::Store::apply_intake`]).
#[derive(Debug, Clone, Default)]
pub struct IntakeWrite {
    /// The proposal this completes (none for facts from enrichment, whose job is the unit).
    pub proposal: Option<Uuid>,
    pub tenant: String,
    pub records: Vec<NewMemory>,
    /// (old, new): `old` must still be committed, else nothing is written.
    pub supersede: Vec<(Uuid, Uuid)>,
    /// Held candidates a completed event confirms: committed, their expiry cleared, with the
    /// confirming record's id in `metadata.confirmed_by`.
    pub confirm: Vec<(Uuid, Uuid)>,
    /// Held signals seen again: (held record, the repeat, commit). The held record's count goes
    /// up by one, and with `commit` it is committed and its expiry cleared.
    pub signals: Vec<(Uuid, Uuid, bool)>,
    /// Records that must still be stored when this is written (a promotion's sources): checked
    /// and locked inside the insert's transaction, so an erasure can't be outrun.
    pub requires: Vec<Uuid>,
    /// If not empty, the one record is a summary of these, which are `requires` (MEM-06):
    /// written only if every one of them is still the version read here (committed, not expiring, the summary's own labels) and has no
    /// summary and no mark that keeps it out. Otherwise nothing is written, and the write
    /// answers false.
    pub consolidates: Vec<crate::consolidation::ReadEvent>,
    pub audit: Vec<AuditEntry>,
    /// Queue enrichment for these rounds: (subject, session id, round ids).
    pub enrich: Option<(String, String, Vec<Uuid>)>,
    /// With `enrich`: the rounds may join a job of their conversation that still waits
    /// ([`crate::enrich::Gather`]). A store that does not gather queues a job for them, as without it.
    pub gather: Option<crate::enrich::Gather>,
    /// The enrichment job these facts come from, and the attempt that holds it: nothing is
    /// written, and the write answers false, once another worker has claimed the job.
    pub enriches: Option<(i64, i32)>,
    /// Kept on the finished proposal for `outcome`.
    pub outcome: serde_json::Value,
    /// Set aside as poison with this error, its records stored as quarantined.
    pub dead: Option<String>,
}

/// A unit of background work the [`JobRunner`] repeats.
#[async_trait]
pub trait Job: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    /// Do one unit of work; false when there was none to do.
    async fn run_once(&self) -> anyhow::Result<bool>;
}

/// Runs background jobs (ADR 0004): in-process workers now, a workflow engine at Scale (G31).
pub trait JobRunner: Send + Sync {
    fn name(&self) -> &'static str;
    /// Start `workers` loops of `job`; they stop when the runner is stopped.
    fn spawn(&self, job: Arc<dyn Job>, workers: usize) -> Vec<tokio::task::JoinHandle<()>>;
}

/// In-process workers on the Tokio runtime: each loops `run_once`, sleeping `idle` when there is
/// nothing to do and a second after an error.
pub struct LocalRunner {
    pub stop: Arc<AtomicBool>,
    pub idle: Duration,
}

impl LocalRunner {
    pub fn new(stop: Arc<AtomicBool>) -> LocalRunner {
        LocalRunner { stop, idle: Duration::from_millis(150) }
    }
}

impl JobRunner for LocalRunner {
    fn name(&self) -> &'static str {
        "local"
    }
    fn spawn(&self, job: Arc<dyn Job>, workers: usize) -> Vec<tokio::task::JoinHandle<()>> {
        (0..workers)
            .map(|w| {
                let (job, stop, idle) = (job.clone(), self.stop.clone(), self.idle);
                tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        match job.run_once().await {
                            Ok(true) => {}
                            Ok(false) => tokio::time::sleep(idle).await,
                            Err(err) => {
                                tracing::warn!("{} worker {w}: {err:#}", job.name());
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        }
                    }
                })
            })
            .collect()
    }
}

/// The pipeline worker: claims one proposal at a time; prunes finished ones now and then.
pub struct IntakeWorker {
    pub engine: Engine,
    last_prune: std::sync::Mutex<Instant>,
}

impl IntakeWorker {
    pub fn new(engine: Engine) -> IntakeWorker {
        IntakeWorker { engine, last_prune: std::sync::Mutex::new(Instant::now()) }
    }
}

#[async_trait]
impl Job for IntakeWorker {
    fn name(&self) -> &'static str {
        "intake"
    }
    async fn run_once(&self) -> anyhow::Result<bool> {
        let due = { self.last_prune.lock().map(|t| t.elapsed() > Duration::from_secs(60)).unwrap_or(false) };
        if due {
            if let Ok(mut t) = self.last_prune.lock() {
                *t = Instant::now();
            }
            self.engine.intake.prune(self.engine.cfg.intake.keep_done_secs).await?;
        }
        let e = self.engine.now();
        let began = Instant::now();
        let Some(job) = e.intake.claim(1, e.cfg.intake.lease_secs, None).await?.pop() else { return Ok(false) };
        e.process_job(job, began).await?;
        Ok(true)
    }
}

/// The queue used when the store has none: every write is refused as retryable (PERF-07).
pub struct NoQueue;

#[async_trait]
impl IntakeQueue for NoQueue {
    fn name(&self) -> &'static str {
        "none"
    }
    async fn enqueue(&self, _p: &Proposal) -> anyhow::Result<()> {
        Err(error::unavailable("this store has no intake queue"))
    }
    async fn claim(&self, _l: usize, _s: u64, _sub: Option<(&str, &str)>) -> anyhow::Result<Vec<IntakeJob>> {
        Ok(vec![])
    }
    async fn finish(&self, _id: Uuid, _o: &serde_json::Value) -> anyhow::Result<()> {
        Ok(())
    }
    async fn fail(&self, _id: Uuid, _a: i32, _e: &str, _d: bool, _k: bool) -> anyhow::Result<()> {
        Ok(())
    }
    async fn pending(&self, _t: &str, _id: Uuid) -> anyhow::Result<Option<Memory>> {
        Ok(None)
    }
    async fn holds(&self, _p: &Proposal) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn pending_proposal(&self, _t: &str, _id: Uuid) -> anyhow::Result<Option<Uuid>> {
        Ok(None)
    }
    async fn pending_commitments(&self, _t: &str, _o: &crate::commitment::CommitmentRef, _s: Option<&str>) -> anyhow::Result<Vec<Memory>> {
        Ok(vec![])
    }
    async fn unfinished(&self, _id: Uuid) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn subject_unfinished(&self, _t: &str, _s: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn outcome(&self, _id: Uuid) -> anyhow::Result<Option<serde_json::Value>> {
        Ok(None)
    }
    async fn status(&self, _t: Option<&str>) -> anyhow::Result<IntakeStatus> {
        Ok(IntakeStatus::default())
    }
    async fn prune(&self, _s: u64) -> anyhow::Result<u64> {
        Ok(0)
    }
    async fn discard(&self, _t: &str, _s: ForgetScope, _v: &str) -> anyhow::Result<u64> {
        Ok(0)
    }
}

/// Writes are refused unless their metadata is an object (the pipeline adds its own keys); one
/// queued before that check keeps its value under a key, so no stage can fail on it, every
/// attempt, and block its subject.
fn object_metadata(m: &mut Memory) {
    if !m.metadata.is_object() {
        let old = std::mem::take(&mut m.metadata);
        m.metadata = if old.is_null() { json!({}) } else { json!({ "value": old }) };
    }
}

/// A record on its way through stages 4 to 7.
pub(crate) struct Item {
    pub rec: NewMemory,
    pub focus: Option<String>,
    pub redactions: Vec<String>,
    /// Extracted by enrichment (derived facts supersede only derived facts).
    pub derived: bool,
    /// The extractor's own reading, when it gave one.
    pub hint: Option<Statement>,
    pub class: Option<Classification>,
    pub route: Route,
    /// Audit actions, in order, with the actor of each.
    pub actions: Vec<(&'static str, String)>,
    pub note: Option<String>,
    pub duplicate_of: Option<Uuid>,
    pub superseded: Option<Uuid>,
    /// Further older versions a marked correction retired, besides `superseded`.
    pub also_superseded: Vec<(Uuid, &'static str)>,
    pub confirms: Vec<Uuid>,
    /// The held signal this record repeats, its new count, and whether that commits it.
    pub signal: Option<(Uuid, u32, bool)>,
    /// Queued under another policy than the one in force now: what its writer was allowed to
    /// commit then says nothing about a gate that has since been raised.
    pub policy_changed: bool,
    /// The setting this worker rejected it for, of the policy in force now ([`REJECTED_FOR`]).
    pub rejected_for: Option<&'static str>,
    /// The new wording of a commitment that was held until fulfilled: held too, whatever the
    /// policy in force says of new commitments.
    pub stays_held: bool,
    /// When that commitment was promised ([`crate::commitment::promised_at`]).
    pub promised_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Item {
    pub fn new(rec: NewMemory, focus: Option<String>, redactions: Vec<String>) -> Item {
        Item {
            rec,
            focus,
            redactions,
            derived: false,
            hint: None,
            class: None,
            route: Route::Fact,
            actions: vec![],
            note: None,
            duplicate_of: None,
            superseded: None,
            also_superseded: vec![],
            confirms: vec![],
            signal: None,
            policy_changed: false,
            rejected_for: None,
            stays_held: false,
            promised_at: None,
        }
    }
}

/// The key of a preference (MEM-04): `structured.attrs.key` of a `preference` record. The same
/// key at a narrower scope overrides it at a broader one; in the same scope a new value
/// supersedes the old.
pub fn preference_key(structured: Option<&Structured>) -> Option<String> {
    let st = structured.filter(|s| s.record_type == "preference")?;
    st.attrs.get("key").and_then(|k| k.as_str()).map(str::trim).filter(|k| !k.is_empty()).map(String::from)
}

/// What a promotion's text becomes when a source of it was erased before it was written.
pub const SOURCE_ERASED: &str = "(removed: a source of this promotion was deleted)";

/// The sources that must still be stored when these records are written: those of every
/// promotion that still carries its content, whatever its state (a rejected row is stored too).
fn required_sources<'a>(records: impl Iterator<Item = &'a NewMemory>) -> Vec<Uuid> {
    records.filter(|r| r.memory.content != SOURCE_ERASED).flat_map(|r| promoted_from(&r.memory)).collect()
}

/// The source records a promoted record names (`metadata.promoted_from`).
pub fn promoted_from(m: &Memory) -> Vec<Uuid> {
    promoted_from_in(&m.metadata)
}

/// The source ids in a record's metadata.
pub(crate) fn promoted_from_in(metadata: &serde_json::Value) -> Vec<Uuid> {
    metadata.get("promoted_from").and_then(|f| f.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().and_then(|s| Uuid::parse_str(s).ok())).collect()).unwrap_or_default()
}

/// Times a correction must be given before it becomes a procedure (MEM-02): the configured
/// number, and never fewer than two, so one occurrence never promotes.
pub(crate) fn correction_threshold(cfg: &crate::config::IntakeConfig) -> u32 {
    cfg.procedural_corrections.max(2)
}

/// The held signals a batch of records repeats (see [`IntakeWrite::signals`]).
pub(crate) fn signals_of(items: &[Item]) -> Vec<(Uuid, Uuid, bool)> {
    items.iter().filter_map(|i| i.signal.map(|(held, _, commit)| (held, i.rec.memory.id, commit))).collect()
}

/// The record ids a write produced, and their state (for `wait`).
fn outcome_json(items: &[Item]) -> serde_json::Value {
    json!({ "records": items.iter().map(|i| json!({
        "id": i.rec.memory.id,
        "status": i.rec.memory.status.as_str(),
        "statement": i.class.as_ref().map(|c| c.statement.as_str()),
        "route": i.route.as_str(),
        "superseded": i.superseded,
        "duplicate_of": i.duplicate_of,
        "note": i.note,
    })).collect::<Vec<_>>() })
}

/// Whether a text is, whole, an id as this server gives them (a UUID of version 7 in its usual
/// form). The digits of one can read as a card or a telephone number (one id in some 24,000
/// passes for a card), and metadata points at other records by id: the record a wording
/// replaces, the sources of a promotion. Redacted, such a link would be lost, and with it what
/// follows it, up to the deletion of what was made from a deleted record.
fn is_record_id(s: &str) -> bool {
    s.len() == 36 && Uuid::try_parse(s).is_ok_and(|id| id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122)
}

impl Engine {
    /// Stage 2: validate and redact a write's text under the policy (TR-IN-04).
    pub(crate) async fn redact(&self, policy: &CompiledPolicy, content: &str) -> anyhow::Result<(String, Vec<String>)> {
        let max = policy.policy.write_gate.max_content_chars;
        if content.trim().is_empty() {
            return Err(error::invalid("content is empty"));
        }
        if content.chars().count() > max {
            return Err(error::invalid(format!(
                "content is {} characters; the limit is {max} (write_gate.max_content_chars of policy {})",
                content.chars().count(),
                policy.version
            )));
        }
        // The compiler keeps "secret" in every policy (security baseline).
        refuse_rejected(self.pii.redact(content, &policy.policy.redaction.rules()).await?)
    }

    /// Stage 2 for a structured form: every string attribute is redacted like text.
    pub(crate) async fn redact_attrs(&self, policy: &CompiledPolicy, v: &serde_json::Value, found: &mut Vec<String>) -> anyhow::Result<serde_json::Value> {
        self.redact_value(policy, v, found, false).await
    }

    /// `redact_attrs`; with `keep_rejected` a category under the `reject` action does not raise:
    /// its match is taken out and the category is left in `found` with its reject mark, for a
    /// caller that decides what becomes of the record (a queued write under a policy that
    /// changed is stored rejected and sanitised, not retried into the poison path).
    async fn redact_value(&self, policy: &CompiledPolicy, v: &serde_json::Value, found: &mut Vec<String>, keep_rejected: bool) -> anyhow::Result<serde_json::Value> {
        Ok(match v {
            serde_json::Value::String(s) if is_record_id(s) => v.clone(),
            serde_json::Value::String(s) => {
                let redacted = self.pii.redact(s, &policy.policy.redaction.rules()).await?;
                let (t, r) = if keep_rejected { redacted } else { refuse_rejected(redacted)? };
                for c in r {
                    if !found.contains(&c) {
                        found.push(c);
                    }
                }
                serde_json::Value::String(t)
            }
            serde_json::Value::Array(a) => {
                let mut out = Vec::with_capacity(a.len());
                for x in a {
                    out.push(Box::pin(self.redact_value(policy, x, found, keep_rejected)).await?);
                }
                serde_json::Value::Array(out)
            }
            serde_json::Value::Object(o) => {
                let mut out = serde_json::Map::new();
                for (k, x) in o {
                    out.insert(k.clone(), Box::pin(self.redact_value(policy, x, found, keep_rejected)).await?);
                }
                serde_json::Value::Object(out)
            }
            v => v.clone(),
        })
    }

    /// Metadata, redacted like the content. The object a commitment names (`commitment.ref`)
    /// is an identifier of the connector's system: a ticket number of ten digits reads as a
    /// telephone number, and redacted it would name nothing. A reference in its strict form is
    /// kept as it is when the other categories find nothing in it; anything they do find (a
    /// card number, a credential, an address) is redacted there like everywhere (TR-TPL-05).
    pub(crate) async fn redact_metadata(
        &self,
        policy: &CompiledPolicy,
        kind: MemoryKind,
        v: &serde_json::Value,
        found: &mut Vec<String>,
        keep_rejected: bool,
    ) -> anyhow::Result<serde_json::Value> {
        let named = v.get("commitment").and_then(|c| c.get("ref")).filter(|_| kind == MemoryKind::Commitment);
        if let (Some(raw), Some(r)) = (named, named.and_then(crate::commitment::CommitmentRef::parse)) {
            let rules: Vec<String> = policy.policy.redaction.rules().into_iter().filter(|c| c.split(':').next() != Some("phone")).collect();
            let mut clean = true;
            for part in [&r.provider, &r.object, &r.id] {
                let (text, hits) = self.pii.redact(part, &rules).await?;
                clean &= hits.is_empty() && text == *part;
            }
            if clean {
                let mut rest = v.clone();
                rest["commitment"]["ref"] = serde_json::Value::Null;
                let mut out = self.redact_value(policy, &rest, found, keep_rejected).await?;
                out["commitment"]["ref"] = raw.clone();
                return Ok(out);
            }
        }
        self.redact_value(policy, v, found, keep_rejected).await
    }

    /// Stage 3: queue the proposal durably. A queue that is down refuses the write as retryable
    /// (PERF-07); nothing is written.
    pub(crate) async fn enqueue(&self, p: &Proposal) -> anyhow::Result<()> {
        let t = Instant::now();
        let mut r = self.now().intake.enqueue(p).instrument(tracing::info_span!("intake.enqueue", records = p.records.len())).await;
        // The database refuses what a process on the old model queues once it moved to the next.
        if r.is_err() {
            if let Some(next) = self.successor().await {
                r = next.intake.enqueue(p).await;
            }
        }
        metrics::observe("memhouse_intake_ack_seconds", &[], t.elapsed().as_secs_f64());
        r.map_err(|e| {
            metrics::inc("memhouse_intake_refused_total", &[], 1.0);
            if error::code_of(&e) != error::ErrorCode::Internal {
                e
            } else {
                error::unavailable(format!("the write could not be queued, so nothing was stored; retry: {e:#}"))
            }
        })
    }

    /// After the answer: run the rest of the pipeline for the subject's queue in this process, so
    /// a write is recallable in milliseconds without waiting for a worker (PERF-04). Workers pick
    /// up whatever this leaves (a crash, a timeout).
    pub(crate) fn nudge(&self, tenant: &str, subject: &str, id: Uuid) {
        if !self.inline_intake {
            return;
        }
        let (e, tenant, subject) = (self.clone(), tenant.to_string(), subject.to_string());
        let timeout = Duration::from_millis(self.cfg.intake.wait_timeout_ms.max(1000));
        tokio::spawn(async move {
            if let Err(err) = e.settle(&tenant, &subject, id, timeout).await {
                tracing::warn!("intake of {id} left to the workers: {err:#}");
            }
        });
    }

    /// Run the subject's queued proposals here until `id` is through the pipeline or `timeout`
    /// passes. Proposals of a subject run in order, so this also finishes earlier ones.
    pub async fn settle(&self, tenant: &str, subject: &str, id: Uuid, timeout: Duration) -> anyhow::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.intake.unfinished(id).await? {
                return Ok(true);
            }
            let began = Instant::now();
            match self.intake.claim(1, self.cfg.intake.lease_secs, Some((tenant, subject))).await?.pop() {
                Some(job) => {
                    let own = job.proposal.id == id;
                    // The job runs on its own task, so a slow model can't hold the answer past
                    // the deadline: the answer is then the candidate and the job finishes here.
                    let e = self.clone();
                    let run = tokio::spawn(async move { e.process_job(job, began).await });
                    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), run).await {
                        // This write's own attempt failed: answer now (still a candidate); the
                        // retries run in the background.
                        Ok(done) => {
                            if !done.map_err(|j| anyhow::anyhow!("the intake job stopped: {j}"))?? && own {
                                return Ok(false);
                            }
                        }
                        Err(_) => return Ok(false),
                    }
                }
                None => tokio::time::sleep(Duration::from_millis(20)).await,
            }
            if Instant::now() > deadline {
                return Ok(!self.intake.unfinished(id).await?);
            }
        }
    }

    /// Wait for every queued proposal of a subject (benchmarks, tests, `forget`).
    pub async fn settle_subject(&self, tenant: Option<String>, subject: &str, timeout: Duration) -> anyhow::Result<bool> {
        let tenant = self.tenant(&tenant);
        let deadline = Instant::now() + timeout;
        loop {
            let began = Instant::now();
            match self.intake.claim(1, self.cfg.intake.lease_secs, Some((&tenant, subject))).await?.pop() {
                Some(job) => {
                    self.process_job(job, began).await?;
                }
                // Nothing to claim: done once no proposal of this subject is unfinished (another
                // process may be running its head).
                None => {
                    if !self.intake.subject_unfinished(&tenant, subject).await? {
                        return Ok(true);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            if Instant::now() > deadline {
                return Ok(false);
            }
        }
    }

    /// Stages 4 to 7 for one claimed proposal, then its completion; a failure is retried after a
    /// backoff, and after `intake.max_attempts` the proposal is set aside as poison and its records
    /// stored as quarantined, so it never blocks its subject (TR-IN-07).
    /// `began` is from before the claim: what the work counts and spends is dated by it, so an
    /// erasure of the tenant at any time since is noticed.
    /// Returns whether the pipeline succeeded.
    pub async fn process_job(&self, job: IntakeJob, began: Instant) -> anyhow::Result<bool> {
        let this = self.now();
        let p = &job.proposal;
        let span = tracing::info_span!("memhouse.intake", memhouse.proposal = %p.id, memhouse.subject = %p.subject, memhouse.attempt = job.attempts, memhouse.records = p.records.len(), otel.status_code = tracing::field::Empty);
        let start = Instant::now();
        // Boxed: the pipeline is a large future, and this one would hold two of them.
        let mut r = Box::pin(this.run_pipeline(p, began)).instrument(span.clone()).await;
        // Also when the claim has run out meanwhile and another worker has taken it over: each
        // judges the proposal under the policy in force when it began, which is another one if a
        // policy was activated between the two, and the first to write it decides
        // (`apply_intake` writes a proposal once). A claim that is not the latest is not refused
        // there: a proposal whose models take longer than the lease would never be written.
        if r.is_err() {
            if let Some(next) = this.successor().await {
                // A record that was forgotten meanwhile is not sent to the next model. What is
                // left of the proposal is tried again as after any failure.
                r = Box::pin(next.run_pipeline(p, began)).instrument(span.clone()).await;
            }
        }
        match r {
            Ok(outcome) => {
                self.intake.finish(p.id, &outcome).await?;
                metrics::inc("memhouse_intake_total", &[("outcome", "ok")], 1.0);
                metrics::observe("memhouse_intake_duration_seconds", &[], start.elapsed().as_secs_f64());
                let lag = (Utc::now() - p.enqueued_at).num_milliseconds().max(0) as f64 / 1000.0;
                metrics::observe("memhouse_intake_freshness_seconds", &[], lag);
                Ok(true)
            }
            Err(e) => {
                span.record("otel.status_code", "ERROR");
                let msg = format!("{e:#}");
                let dead = job.attempts >= self.cfg.intake.max_attempts.max(1);
                // What is set aside is sanitised under the tenant's policy in force. If that
                // policy cannot be read now, nothing is stored under weaker rules: the
                // proposal stays queued and is tried again (GOV-05).
                let rules = if !dead {
                    None
                } else {
                    match self.policy_for_actor(&p.tenant, Some(&p.actor)).await {
                        Ok(policy) => Some(policy.policy.redaction.rules()),
                        Err(pe) => {
                            tracing::error!("poison proposal {} is not set aside yet: the tenant's policy could not be read ({pe:#}); it is tried again", p.id);
                            None
                        }
                    }
                };
                // Said and counted as what happens to it: set aside only when it is, tried
                // again otherwise (also at the attempt limit, when its policy cannot be read).
                // The error names the stage and the provider's status, never the content.
                let set_aside = dead && rules.is_some();
                tracing::error!("intake of {} failed (attempt {}{}): {msg}", p.id, job.attempts, if set_aside { ", set aside" } else { "" });
                metrics::inc("memhouse_intake_total", &[("outcome", if set_aside { "dead" } else { "retry" })], 1.0);
                if let (true, Some(rules)) = (dead, rules) {
                    // Once more if the insert lost a race (a promotion's source deleted meanwhile):
                    // the second pass sees the deletion and stores the record without its content.
                    let mut stored = self.quarantine_poison(p, &msg, &rules).await;
                    if stored.is_err() {
                        stored = self.quarantine_poison(p, &msg, &rules).await;
                    }
                    if let Err(qe) = &stored {
                        tracing::error!("poison proposal {} could not be stored as quarantined: {qe:#}", p.id);
                    }
                    if !matches!(stored, Ok(true)) {
                        self.intake.fail(p.id, job.attempts, &msg, true, true).await?;
                    }
                } else {
                    self.intake.fail(p.id, job.attempts, &msg, false, true).await?;
                }
                Ok(false)
            }
        }
    }

    /// A poison proposal's records, stored as quarantined without vectors, for a reviewer.
    async fn quarantine_poison(&self, p: &Proposal, error: &str, rules: &[String]) -> anyhow::Result<bool> {
        let mut records = vec![];
        let mut audit = vec![];
        // What is set aside is stored under the policy in force now, not the one it was queued
        // under: the deterministic rules are applied once more to the text, the metadata and
        // the structured attributes (a category now rejected is redacted), so a proposal that
        // failed for any reason never brings back what the policy forbids (GOV-05).
        let rules: Vec<String> = rules.iter().map(|c| c.strip_suffix(crate::gate::REJECT_MARK).map(String::from).unwrap_or(c.clone())).collect();
        for r in &p.records {
            let mut m = r.memory.clone();
            m.content = crate::gate::redact_text(&m.content, &rules).0;
            m.metadata = sanitized(&m.metadata, &rules);
            object_metadata(&mut m);
            m.status = MemoryStatus::Quarantined;
            m.metadata["quarantine_reasons"] = json!(["intake_failed"]);
            m.metadata["intake_error"] = json!(error.chars().take(500).collect::<String>());
            audit.push(AuditEntry {
                actor: "engine".into(),
                action: "memory.quarantine".into(),
                subject: Some(p.subject.clone()),
                memory_id: Some(m.id),
                detail: json!({ "reason": "intake_failed", "proposal": p.id }),
            });
            let mut rec = NewMemory::new(m, r.content_hash.clone());
            rec.structured = r.structured.as_ref().map(|st| Structured { record_type: st.record_type.clone(), attrs: sanitized(&st.attrs, &rules) });
            rec.code_refs = r.code_refs.clone();
            rec.refs_inherited = r.refs_inherited;
            rec.refs_from = r.refs_from;
            // The erasure guarantee of a promotion holds on this path too.
            self.without_erased_sources(&p.tenant, &mut rec).await?;
            records.push(rec);
        }
        let w = IntakeWrite {
            proposal: Some(p.id),
            tenant: p.tenant.clone(),
            requires: required_sources(records.iter()),
            records,
            audit,
            dead: Some(error.to_string()),
            outcome: json!({ "dead": true }),
            ..Default::default()
        };
        self.store.apply_intake(&w).await
    }

    /// A promotion whose source was erased is never stored with its content (MEM-05, GOV-07),
    /// whatever else happens to it (rejected by its gate or policy, or set aside as poison): the
    /// record is kept as `rejected` with nothing derived from the source. Returns whether it was.
    async fn without_erased_sources(&self, tenant: &str, rec: &mut NewMemory) -> anyhow::Result<bool> {
        let sources = promoted_from(&rec.memory);
        if sources.is_empty() || self.store.get_many(tenant, &sources).await?.len() == sources.len() {
            return Ok(false);
        }
        rec.memory.status = MemoryStatus::Rejected;
        rec.memory.content = SOURCE_ERASED.into();
        rec.structured = None;
        rec.code_refs = vec![];
        rec.embedding = None;
        rec.alt = None;
        Ok(true)
    }

    /// Stages 4 to 7 for one proposal. Returns the outcome kept on the finished proposal.
    /// `origin` is what is asked for again before the texts are embedded.
    pub(crate) async fn run_pipeline(&self, p: &Proposal, began: Instant) -> anyhow::Result<serde_json::Value> {
        // What was forgotten since the claim is not sent to a model, by either attempt.
        let origin = &Origin::Queued(p);
        // The policy of the writer (POL-06): the gate holds a queued write to what its author's
        // layers require, as the request was when it was accepted.
        let policy = self.policy_for_actor(&p.tenant, Some(&p.actor)).await?;
        let mut items: Vec<Item> = p
            .records
            .iter()
            .map(|r| {
                let mut m = r.memory.clone();
                object_metadata(&mut m);
                let mut rec = NewMemory::new(m, r.content_hash.clone());
                rec.structured = r.structured.clone();
                rec.code_refs = r.code_refs.clone();
                rec.refs_inherited = r.refs_inherited;
                rec.refs_from = r.refs_from;
                Item::new(rec, r.focus.clone(), r.redactions.clone())
            })
            .collect();
        // Queued under an older policy: its redaction rules are applied again, so a stricter
        // policy activated meanwhile holds for what is stored (and sent to the embedder).
        for it in items.iter_mut() {
            if it.rec.memory.provenance.policy_version.as_deref() != Some(policy.version.as_str()) {
                it.policy_changed = true;
                self.reredact(&policy, it).await?;
            }
        }
        // The policy in force now decides, not the one the write was queued under: a kind it no
        // longer allows is rejected before any model (classifier, embedder) sees the content.
        // So is a record longer than the limit is now, when the policy changed since it was
        // queued (a layer lowered `max_content_chars`, POL-06): what the request's admission
        // refuses, the worker does not embed and commit. The length is the one admission
        // measured, of the content before redaction (`PendingRecord::chars`), not of the
        // redacted text held here: the two checks then agree on every record. A record queued
        // without that count (before it was kept) is not checked again rather than measured
        // in another way. Rejected, with its audit event: the outcome is final, so the
        // proposal is not retried into the poison path; the record is marked
        // ([`REJECTED_FOR`]) so the same content can be written again under a limit that
        // allows it. A round of a conversation carries no count: it is not refused for its
        // length at admission either, but cut to it, and cutting it here would change the
        // content its hash is of. A label the policy has denied since then rejects a record of any
        // operation in the same way: admission refuses it, whatever the content is.
        let max = policy.policy.write_gate.max_content_chars;
        for (it, queued) in items.iter_mut().zip(&p.records) {
            let m = &mut it.rec.memory;
            if !policy.allows(m.kind) {
                m.status = MemoryStatus::Rejected;
                it.note = Some(format!("rejected: policy {} no longer allows {} memories", policy.version, m.kind.as_str()));
                continue;
            }
            if m.status == MemoryStatus::Rejected {
                continue;
            }
            if let Some(label) = m.labels.iter().find(|l| it.policy_changed && policy.policy.recall.denied_labels.contains(l)) {
                it.note = Some(format!("rejected: label {label} is denied by policy {}", policy.version));
                m.status = MemoryStatus::Rejected;
                m.metadata[REJECTED_FOR] = json!(REJECTED_FOR_LABEL);
                it.rejected_for = Some(REJECTED_FOR_LABEL);
                continue;
            }
            let Some(chars) = queued.chars.filter(|chars| it.policy_changed && p.op != Op::Ingest && *chars > max) else { continue };
            m.status = MemoryStatus::Rejected;
            m.metadata[REJECTED_FOR] = json!(REJECTED_FOR_SIZE);
            it.rejected_for = Some(REJECTED_FOR_SIZE);
            it.note = Some(format!("rejected: content is {chars} characters; the limit is now {max} (write_gate.max_content_chars of policy {})", policy.version));
        }
        // A promotion whose source was erased while it was queued is not written (MEM-05, GOV-07):
        // rejected here, before any model sees its content, and checked again inside the insert.
        // Also for one the policy has already rejected: a rejected row is stored too.
        for it in items.iter_mut() {
            if self.without_erased_sources(&p.tenant, &mut it.rec).await? {
                it.focus = None;
                it.note = Some("rejected: a source of the promotion was deleted before it was written".into());
            }
        }
        // A held commitment under a new wording (a reviewer's rephrasing) is held still, also
        // when the policy in force no longer holds new ones: like the record it replaces, it
        // carries its own mark, and only its connector says that it was done (TR-TPL-05).
        for it in items.iter_mut() {
            let m = &it.rec.memory;
            let from = m.metadata.get("rephrased_from").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok());
            if let Some(from) = from.filter(|_| m.kind == MemoryKind::Commitment) {
                let old = self.store.get(&p.tenant, from).await?.filter(|o| o.subject == p.subject && crate::commitment::is_held(o));
                it.stays_held = old.is_some();
                it.promised_at = old.as_ref().map(crate::commitment::promised_at);
            }
        }
        self.gate_stage(&policy, p.entry, &mut items, began, origin).instrument(tracing::info_span!("intake.gate")).await?;
        self.route_stage(&mut items);
        self.embed_stage(&mut items, origin).instrument(tracing::info_span!("intake.embed")).await?;
        let (supersede, confirm) = self.resolve_stage(&policy, &p.tenant, &p.subject, p.entry, &mut items).instrument(tracing::info_span!("intake.resolve")).await?;
        let mut audit = vec![];
        let mut enrich = None;
        if p.op == Op::Ingest {
            let quarantined = items.iter().filter(|i| i.rec.memory.status == MemoryStatus::Quarantined).count();
            let committed: Vec<Uuid> = items.iter().filter(|i| i.rec.memory.status == MemoryStatus::Committed).map(|i| i.rec.memory.id).collect();
            // Proposed rounds are admitted by the engine at once: a conversation is a record of
            // what was said, not a claim to review.
            if p.entry != Entry::Commit && !committed.is_empty() {
                audit.push(AuditEntry {
                    actor: p.actor.clone(),
                    action: "memory.propose".into(),
                    subject: Some(p.subject.clone()),
                    memory_id: None,
                    detail: json!({ "records": committed.len() }),
                });
                audit.push(AuditEntry {
                    actor: "engine".into(),
                    action: "memory.admit".into(),
                    subject: Some(p.subject.clone()),
                    memory_id: None,
                    detail: json!({ "records": committed.len() }),
                });
            }
            audit.push(AuditEntry {
                actor: p.actor.clone(),
                action: "memory.ingest".into(),
                subject: Some(p.subject.clone()),
                memory_id: None,
                detail: json!({ "session": p.session_id, "records": items.len(), "quarantined": quarantined }),
            });
            // A round the policy in force now refuses has its own event, as a single write has.
            for it in &items {
                let Some(setting) = it.rejected_for else { continue };
                audit.push(AuditEntry {
                    actor: "engine".into(),
                    action: "memory.reject".into(),
                    subject: Some(p.subject.clone()),
                    memory_id: Some(it.rec.memory.id),
                    detail: json!({ "reason": it.note, (REJECTED_FOR): setting }),
                });
            }
            if self.cfg.enrich.enabled && !committed.is_empty() {
                enrich = Some((p.subject.clone(), p.session_id.clone().unwrap_or_else(|| p.id.to_string()), committed));
            }
        } else {
            audit = self.record_audit(&items, &p.subject);
        }
        let outcome = outcome_json(&items);
        let generation = self.working.generation();
        let w = IntakeWrite {
            proposal: Some(p.id),
            tenant: p.tenant.clone(),
            signals: signals_of(&items),
            requires: required_sources(items.iter().map(|i| &i.rec)),
            consolidates: vec![],
            records: items.into_iter().map(|i| i.rec).collect(),
            supersede,
            confirm,
            audit,
            // An evaluation replays whole conversations and waits for their facts.
            gather: enrich.as_ref().and_then(|_| crate::enrich::Gather::of(&self.cfg.enrich)).filter(|_| !crate::economics::is_scratch(&p.tenant)),
            enrich,
            enriches: None,
            outcome: outcome.clone(),
            dead: None,
        };
        let applied = self.store.apply_intake(&w).instrument(tracing::info_span!("intake.insert", rows = w.records.len())).await?;
        if applied {
            for r in &w.records {
                metrics::inc("memhouse_writes_total", &[("status", r.memory.status.as_str())], 1.0);
                // Whichever task stored it (the request's own, or a worker after a slow gate),
                // the session cache follows: a new note goes in front, anything else (a
                // revision, a quarantined note) makes the session read from the store again.
                let m = &r.memory;
                if let Some(s) = m.scope.session.as_deref().filter(|_| m.kind == MemoryKind::Working) {
                    if m.status == MemoryStatus::Committed && m.supersedes.is_none() {
                        self.working.wrote(generation, m, s, None);
                    } else {
                        self.working.drop_session(&m.tenant, &m.subject, s);
                    }
                }
            }
        }
        Ok(outcome)
    }

    /// Stage 2 again, under the policy in force now: content, focus text, metadata and
    /// structured attributes. Redaction is idempotent, so text already redacted is unchanged.
    async fn reredact(&self, policy: &CompiledPolicy, it: &mut Item) -> anyhow::Result<()> {
        let cats = &policy.policy.redaction.rules();
        let mut found = it.redactions.clone();
        let m = &mut it.rec.memory;
        // A queued write the policy in force now refuses (a category set to `reject` since it
        // was queued) is stored redacted and rejected, never as written (GOV-05).
        // Everything is sanitised first and the verdict taken once, over the text, the focus,
        // the metadata and the structured attributes: a rejection found in any of them must not
        // raise here, or the proposal would be retried into the poison path with it.
        let (content, more) = self.pii.redact(&m.content, cats).await?;
        m.content = content;
        found.extend(more);
        if let Some(f) = &it.focus {
            let (f, more) = self.pii.redact(f, cats).await?;
            it.focus = Some(f);
            found.extend(more);
        }
        m.metadata = self.redact_metadata(policy, m.kind, &m.metadata, &mut found, true).await?;
        if let Some(st) = &it.rec.structured {
            let attrs = self.redact_value(policy, &st.attrs, &mut found, true).await?;
            it.rec.structured = Some(Structured { attrs, record_type: st.record_type.clone() });
        }
        let refused: Vec<String> = crate::gate::rejected(&found).into_iter().map(String::from).collect();
        if !refused.is_empty() {
            m.status = MemoryStatus::Rejected;
            it.note = Some(format!("rejected: holds {} data, which the policy refuses to store (GOV-05)", refused.join(", ")));
        }
        let mut found: Vec<String> = found.into_iter().map(|c| c.strip_suffix(crate::gate::REJECT_MARK).map(String::from).unwrap_or(c)).collect();
        found.sort();
        found.dedup();
        if found != it.redactions && m.kind == MemoryKind::Episodic {
            m.metadata["redactions"] = json!(found);
        }
        it.redactions = found;
        m.provenance.policy_version = Some(policy.version.clone());
        Ok(())
    }

    /// Stage 4: the injection check, then the gate of the record's type (MEM-01), then the state
    /// the record takes. Working memory is committed as written and episodic memory when its
    /// source is verified: both are a record of what was noted or said, screened for injection
    /// but not judged. The other types go through the statement classifier (QUAL-02).
    /// `began` is when the write or the extraction job began, for the usage meter.
    pub(crate) async fn gate_stage(&self, policy: &CompiledPolicy, entry: Entry, items: &mut [Item], began: std::time::Instant, origin: &Origin<'_>) -> anyhow::Result<()> {
        use crate::policy::TypeGate;
        let may = StillThere { engine: self, origin };
        for it in items.iter_mut() {
            let m = &mut it.rec.memory;
            if m.status == MemoryStatus::Rejected {
                continue;
            }
            let type_gate = policy.of(m.kind).gate;
            // The gate's own marks (a revision may carry its predecessor's metadata).
            if let Some(o) = m.metadata.as_object_mut() {
                o.remove("held");
                o.remove("signals");
                o.remove("review");
                o.remove("counted");
                o.remove("pref_key");
                // The mark of a summary is the consolidation job's to set (MEM-06).
                if !it.derived {
                    crate::consolidation::drop_mark(o);
                }
            }
            if m.kind == MemoryKind::Preference {
                if let Some(k) = preference_key(it.rec.structured.as_ref()) {
                    m.metadata["pref_key"] = json!(k);
                }
            }
            // The language, among those the tenant reads (G36). It picks the statement markers
            // and the text-search configuration; it never narrows the injection screen, which
            // applies the phrases of every enabled pack and the built-in English ones.
            let lang = self.languages.detect(&m.content, policy.policy.languages.as_deref());
            m.language = Some(lang.pack.code().to_string());
            let reasons = self.languages.injection(&m.content);
            if type_gate.judges_statements() {
                // A model the classifier asks is asked within the tenant's budget (ECON-06);
                // when the budget refuses, the rules read the statement: the gate is not skipped.
                let who = crate::economics::Spender { tenant: &m.tenant, principal: m.provenance.agent.as_deref().unwrap_or("api"), began, may: &may };
                let mut c = self.classifier.classify_within(&self.model_gate(), &who, &m.content, m.kind, &lang).await?;
                // The extractor's reading wins over a plain "fact" or "event" from the rules.
                if let Some(h) = it.hint.filter(|h| *h != c.statement && (matches!(c.statement, Statement::Fact | Statement::Event) || *h == Statement::Plan)) {
                    c = Classification { statement: h, confidence: c.confidence, reason: format!("extractor: {}", h.as_str()) };
                }
                if !self.preview {
                    metrics::inc("memhouse_gate_statements_total", &[("statement", c.statement.as_str())], 1.0);
                }
                m.metadata["statement"] = json!(c.statement.as_str());
                it.class = Some(c);
            }
            let statement = it.class.as_ref().map(|c| c.statement);
            // G38, the rules tier of event dating: a statement written directly ("I adopted a
            // cat last Friday") is given the date its own words resolve to, read with the time
            // phrases of its language against the time it was said. Only when exactly one
            // phrase resolves: which of two dates the statement is about would be a guess.
            // An extracted fact gets its date from the extractor (`enrich`), and a round is a
            // record of what was said, dated when it is read (`pack::render_context`).
            if type_gate.judges_statements() && !it.derived && m.metadata.get("event_date").is_none() {
                let said = m.occurred_at.unwrap_or(m.created_at);
                if let [d] = crate::query::event_dates(&lang.pack, &m.content, said).as_slice() {
                    m.metadata["event_date"] = json!(d.stamp());
                    m.metadata["observed_at"] = json!(said);
                }
            }
            // An open item the caller chose to track is a commitment, not a claim about now.
            let open_item = m.kind == MemoryKind::Commitment && !it.derived;
            // "Source verified": an authenticated writer and a source label are on the record.
            let unsourced = type_gate == TypeGate::Source && (m.provenance.agent.as_deref().is_none_or(|a| a.trim().is_empty()) || m.source.trim().is_empty());
            // An inferred preference is a signal, not a statement: held until it repeats.
            let signal = type_gate.holds_signals() && m.metadata.get("signal").and_then(|v| v.as_bool()) == Some(true) && self.cfg.intake.preference_signals > 1;
            // A proposal waits for its reviewer; and under a gate that always needs one, so does
            // anything that was not let through under the policy in force now: a proposal queued
            // as "admit at once", or any write queued before the policy changed.
            let reviewed = (entry == Entry::Propose && type_gate.judges_statements()) || (type_gate.needs_review() && (entry != Entry::Commit || it.policy_changed));
            // MEM-02: a procedure is promoted on explicit confirmation, or when the same
            // correction has been given often enough. Only under the confirmation gate: where
            // a tenant raised the type to approval, repeats never commit. The caller marks a
            // correction (`metadata.correction`), or the gate reads the statement as one.
            let correction = m.kind == MemoryKind::Procedural
                && type_gate == TypeGate::Confirmation
                && reviewed
                && self.cfg.intake.procedural_corrections > 0
                // A plan or a guess is not a correction, whatever mark it carries: repeating it
                // must not get it past the statement gate (PR-7).
                && !statement.is_some_and(|s| s.held())
                && (m.metadata.get("correction").and_then(|v| v.as_bool()) == Some(true) || statement == Some(Statement::Correction));
            // GOV-10: a write from a source the tenant does not trust is held for a reviewer,
            // whatever its type's gate would do with it. (Injection still quarantines first.)
            let untrusted = policy.policy.write_gate.untrusted_sources.iter().any(|p| crate::config::source_matches(p, &m.source));
            m.status = if !reasons.is_empty() {
                m.metadata["quarantine_reasons"] = json!(reasons);
                it.note = Some(format!("quarantined: looks like an instruction to the agent ({})", reasons.join(", ")));
                MemoryStatus::Quarantined
            } else if unsourced {
                it.note = Some(format!("rejected: {} memory needs a verified source (the writing principal and a source label)", m.kind.as_str()));
                MemoryStatus::Rejected
            } else if untrusted {
                m.metadata["held"] = json!("untrusted_source");
                m.metadata["review"] = json!(true);
                it.note = Some(format!("held as a candidate: the source {:?} is not trusted; a reviewer decides (GOV-10)", m.source));
                MemoryStatus::Candidate
            } else if correction {
                // Before the signal branch: a proposal that is both is counted as a
                // correction, or its repeats would only ever wait for a reviewer.
                // Counted like a signal, on one record; no expiry, since a reviewer may still
                // confirm it at any time.
                m.metadata["held"] = json!("signal");
                m.metadata["signals"] = json!(1);
                m.metadata["counted"] = json!("correction");
                it.note = Some(format!(
                    "held as a candidate: a correction becomes a procedure once it has been given {} times, or when a reviewer confirms it",
                    correction_threshold(&self.cfg.intake)
                ));
                MemoryStatus::Candidate
            } else if signal {
                if m.expires_at.is_none() {
                    m.expires_at = Some(m.created_at + chrono::Duration::days(self.cfg.intake.plan_ttl_days.max(1) as i64));
                }
                m.metadata["held"] = json!("signal");
                m.metadata["signals"] = json!(1);
                if reviewed {
                    // Counted like any signal, so repeats land on this record instead of piling
                    // up; but only a reviewer commits it, however often it is seen.
                    m.metadata["review"] = json!(true);
                    it.note = Some(format!("held as a candidate: an inferred {} that also waits for a reviewer; repeats are counted", m.kind.as_str()));
                } else {
                    it.note = Some(format!(
                        "held as a candidate: an inferred {} is committed once it has been seen {} times (or stated explicitly)",
                        m.kind.as_str(),
                        self.cfg.intake.preference_signals
                    ));
                }
                MemoryStatus::Candidate
            } else if reviewed {
                it.note = Some("waiting for a reviewer".into());
                MemoryStatus::Candidate
            } else if statement.is_some_and(|s| s.held()) && !open_item {
                let s = statement.expect("held");
                // Held until confirmed or expired (PR-7): by its own end date, else the TTL.
                if m.expires_at.is_none() {
                    let base = m.occurred_at.unwrap_or(m.created_at).max(m.created_at);
                    m.expires_at = Some(m.valid_to.unwrap_or(base + chrono::Duration::days(self.cfg.intake.plan_ttl_days.max(1) as i64)));
                }
                it.note = Some(format!("held as a candidate: reads as {} (QUAL-02); recalled only with include_candidates until confirmed", s.as_str()));
                // Only what the gate holds is confirmed by an event; a candidate waiting for a
                // reviewer is not (GOV-08).
                m.metadata["held"] = json!(s.as_str());
                MemoryStatus::Candidate
            } else {
                MemoryStatus::Committed
            };
            if m.kind == MemoryKind::Commitment {
                // What a commitment says of itself is its due date and the object that
                // settles it; that it was fulfilled or expired is never a writer's to say
                // (TR-TPL-05), whichever way the record came in.
                crate::commitment::clean(&mut m.metadata);
                // TPL-02: under the policy's hold a commitment is a candidate with a due date
                // whoever wrote it and whatever the statement gate read it as. Quarantine and
                // rejection stand. One that would also have waited for a reviewer (an
                // untrusted source, a proposal under review) still does, as a promise.
                let rules = policy.of(MemoryKind::Commitment).commitments.clone().or_else(|| it.stays_held.then(crate::policy::CommitmentRules::default));
                if let Some(rules) = rules.filter(|_| matches!(m.status, MemoryStatus::Committed | MemoryStatus::Candidate)) {
                    crate::commitment::hold(m, &rules, untrusted || reviewed);
                    if let Some(t) = it.promised_at {
                        m.metadata["commitment"]["promised_at"] = json!(t.to_rfc3339());
                    }
                    let due = crate::commitment::due_at(m).map(crate::commitment::stamp).unwrap_or_default();
                    it.note = Some(if untrusted || reviewed {
                        format!("held as an open commitment, due {due}; it waits for a reviewer to accept it as a promise, and is fulfilled only when its connector confirms it (TR-TPL-05)")
                    } else {
                        format!("held as an open commitment, due {due}: it is fulfilled only when its connector confirms it (TR-TPL-05)")
                    });
                }
            }
        }
        Ok(())
    }

    /// Stage 5: the representation of each record (HYB-01).
    pub(crate) fn route_stage(&self, items: &mut [Item]) {
        for it in items.iter_mut() {
            let m = &mut it.rec.memory;
            let pack = m.language.as_deref().and_then(|l| self.languages.pack(l)).unwrap_or(self.languages.default_pack());
            it.route = classify::route(pack, m.kind, &m.content, it.rec.structured.is_some(), !it.rec.code_refs.is_empty());
            if m.kind != MemoryKind::Episodic {
                m.metadata["route"] = json!(it.route.as_str());
            }
            // The names a term is found by (MEM-03): the server's to say, whatever was sent.
            if m.kind == MemoryKind::Taxonomic {
                let names = crate::terms::names(&m.content, it.rec.structured.as_ref(), pack, self.languages.values());
                match (names.is_empty(), m.metadata.as_object_mut()) {
                    (false, _) => m.metadata[crate::terms::KEY] = json!(names),
                    (true, Some(o)) => drop(o.remove(crate::terms::KEY)),
                    (true, None) => {}
                }
            }
            if it.route == Route::Code && !m.tags.iter().any(|t| t == "code") {
                m.tags.push("code".into());
            }
        }
    }

    /// Stage 6: vectors for every record, and the user-only vector of rounds that have one.
    pub(crate) async fn embed_stage(&self, items: &mut [Item], origin: &Origin<'_>) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        // A record already rejected (its kind no longer allowed) is stored without a vector:
        // its content is never sent to the embedder.
        let todo: Vec<usize> = (0..items.len()).filter(|i| items[*i].rec.memory.status != MemoryStatus::Rejected).collect();
        if todo.is_empty() {
            return Ok(());
        }
        let n = todo.len();
        // A round with a long reply is embedded by its first part (`engine::vector_text`).
        let mut texts: Vec<String> = todo.iter().map(|i| crate::engine::vector_text(&items[*i].rec.memory).to_string()).collect();
        let focus: Vec<(usize, String)> = todo.iter().filter_map(|i| items[*i].focus.clone().map(|f| (*i, f))).collect();
        texts.extend(focus.iter().map(|(_, f)| f.clone()));
        let mut vecs = self.embed_passages_of(&texts, origin).await?;
        let focus_vecs = vecs.split_off(n);
        for (i, v) in todo.into_iter().zip(vecs) {
            items[i].rec.embedding = Some(v);
        }
        let prefix = self.cfg.embedding.passage_prefix.clone().unwrap_or_default();
        for ((i, f), v) in focus.into_iter().zip(focus_vecs) {
            items[i].rec.alt = Some((content_hash(&format!("{prefix}{f}")), v));
        }
        Ok(())
    }

    /// Stage 7, first half: settle each record against what is stored: an explicit revision
    /// supersedes its predecessor (or is rejected when that is no longer current); a near-duplicate
    /// is rejected; a correction supersedes the closest record it corrects (QUAL-01: never a
    /// silent overwrite: the old version stays, superseded and linked); a completed event confirms
    /// the held plans it fulfils. Returns the supersessions and confirmations to write.
    pub(crate) async fn resolve_stage(
        &self,
        policy: &CompiledPolicy,
        tenant: &str,
        subject: &str,
        entry: Entry,
        items: &mut [Item],
    ) -> anyhow::Result<(Vec<(Uuid, Uuid)>, Vec<(Uuid, Uuid)>)> {
        let mut supersede = vec![];
        let mut confirm = vec![];
        let mut items_signalled: Vec<Uuid> = vec![];
        let icfg = &self.cfg.intake;
        for it in items.iter_mut() {
            let m = &mut it.rec.memory;
            let class = it.class.as_ref().map(|c| c.statement);
            let actor = m.provenance.agent.clone().unwrap_or_else(|| m.source.clone());
            // Working and episodic memory are not judged against what is stored (MEM-01).
            let judged = policy.of(m.kind).gate.judges_statements();
            // In one scope a preference has one value per key: a new one supersedes the old.
            let keyed: Vec<Uuid> = match m.metadata.get("pref_key").and_then(|k| k.as_str()) {
                Some(key) if judged && m.supersedes.is_none() && m.status == MemoryStatus::Committed => {
                    let ids: Vec<Uuid> = self.store.structured_query(tenant, subject, "preference", &json!({ "key": key })).await?.into_iter().map(|(id, _)| id).collect();
                    let mut same: Vec<Memory> = self.store.get_many(tenant, &ids).await?;
                    same.retain(|o| o.status == MemoryStatus::Committed && o.kind == m.kind && o.scope == m.scope && o.id != m.id);
                    same.sort_by_key(|o| std::cmp::Reverse((o.created_at, o.id)));
                    same.into_iter().map(|o| o.id).collect()
                }
                _ => vec![],
            };
            if let Some(newest) = keyed.first().copied() {
                m.supersedes = Some(newest);
                m.metadata["supersedes_because"] = json!("preference_key");
                supersede.extend(keyed.iter().map(|old| (*old, m.id)));
                it.superseded = Some(newest);
                it.note = Some(format!("replaces {newest}, the same preference in the same scope"));
            } else if let Some(old) = m.supersedes {
                // Explicit revision (CORE-04). A proposal waiting for review supersedes on admission.
                if m.status == MemoryStatus::Committed {
                    match self.store.get(tenant, old).await? {
                        Some(o) if o.status == MemoryStatus::Committed => {
                            supersede.push((old, m.id));
                            it.superseded = Some(old);
                            // TPL-04: the successor's references are judged against what
                            // was seen of the files since the revision was made by the
                            // store, in the transaction that inserts it
                            // (`staleness::successor_refs`).
                        }
                        _ => {
                            m.status = MemoryStatus::Rejected;
                            it.note = Some("rejected: the version it revises is no longer current".into());
                        }
                    }
                }
            } else if m.metadata.get("held").and_then(|h| h.as_str()) == Some("signal") {
                // The same signal again, in the same scope: the held one counts it; at the
                // threshold it is committed. The repeat itself is not stored twice.
                if let Some(emb) = it.rec.embedding.clone() {
                    // A correction repeats a correction, a signal a signal: asked of the
                    // store, so that nearer records of the other sort do not use up the limit.
                    let counted = m.metadata.get("counted").and_then(|c| c.as_str()).map(str::to_string);
                    for (held, sim) in self
                        .store
                        .nearest_held(
                            tenant,
                            subject,
                            &emb,
                            3,
                            &Held { reason: "signal", kind: Some(m.kind), scope: &m.scope, counted: Some(counted.as_deref()), labels: &m.labels },
                        )
                        .await?
                    {
                        let Some(h) = self.store.get(tenant, held).await? else { continue };
                        // The same preference: same scope and kind, and the same key if keyed
                        // (two keys with similar wording are two preferences).
                        // A correction repeats a correction, a signal a signal.
                        // And the same labels: a write that could not carry the held record's
                        // labels must not count on it, commit it or be told its id (GOV-02).
                        let same = h.scope == m.scope
                            && same_labels(&h.labels, &m.labels)
                            && h.kind == m.kind
                            && h.metadata.get("pref_key") == m.metadata.get("pref_key")
                            && h.metadata.get("counted") == m.metadata.get("counted");
                        let open = h.expires_at.is_none_or(|t| t > Utc::now()) && same;
                        if open && sim >= icfg.confirm_threshold && !items_signalled.contains(&held) {
                            let seen = h.metadata.get("signals").and_then(|n| n.as_u64()).unwrap_or(1) as u32 + 1;
                            // A held signal that also waits for a reviewer is counted, never
                            // committed by its repeats.
                            let commits = if h.metadata.get("counted").and_then(|c| c.as_str()) == Some("correction") {
                                // MEM-02: at the threshold, and only while the type's gate is
                                // still confirmation (a stricter gate leaves it to its approver).
                                seen >= correction_threshold(icfg) && policy.of(h.kind).gate == crate::policy::TypeGate::Confirmation
                            } else {
                                seen >= icfg.preference_signals && h.metadata.get("review").and_then(|r| r.as_bool()) != Some(true)
                            };
                            // Committed by this repeat, a keyed preference replaces the value
                            // its scope held, as a stated one would.
                            if let Some(key) = h.metadata.get("pref_key").and_then(|k| k.as_str()).filter(|_| commits) {
                                let ids: Vec<Uuid> =
                                    self.store.structured_query(tenant, subject, "preference", &json!({ "key": key })).await?.into_iter().map(|(id, _)| id).collect();
                                let old = self.store.get_many(tenant, &ids).await?;
                                supersede.extend(
                                    old.iter().filter(|o| o.status == MemoryStatus::Committed && o.kind == h.kind && o.scope == h.scope && o.id != held).map(|o| (o.id, held)),
                                );
                            }
                            m.status = MemoryStatus::Rejected;
                            m.metadata["duplicate_of"] = json!(held);
                            m.metadata.as_object_mut().map(|o| o.remove("held"));
                            it.duplicate_of = Some(held);
                            it.signal = Some((held, seen, commits));
                            it.note = Some(format!("the same signal as {held}, now seen {seen} times"));
                            items_signalled.push(held);
                            break;
                        }
                    }
                }
            } else if judged && m.status != MemoryStatus::Quarantined {
                if let Some(emb) = it.rec.embedding.clone() {
                    // The wider correction rule needs the text's own marker: a model that
                    // reads a statement as a correction does not lower the bar. And it is for
                    // what a caller states directly: an extractor also writes "now" and "no
                    // longer" into facts that are history, and on LoCoMo with extraction the
                    // lower bar cost retrieval with no measured gain (G14).
                    let pack = m.language.as_deref().and_then(|l| self.languages.pack(l)).unwrap_or(self.languages.default_pack());
                    let marked = class == Some(Statement::Correction) && pack.marker(&m.content, m.kind).is_some_and(|c| c.statement == Statement::Correction);
                    let wide = marked && !it.derived;
                    // The sweep looks further than the closest few: every older version counts.
                    let mut near = self.store.nearest_many(tenant, subject, m.kind, &emb, if wide { 20 } else { 5 }, &m.scope).await?;
                    // The same words about another ticket are another promise: it neither
                    // repeats nor corrects this one. Due at another time, it may be corrected
                    // by it, and is no duplicate.
                    let mut other_due = false;
                    if m.kind == MemoryKind::Commitment && crate::commitment::terms(&m.metadata, None).is_some() {
                        let mut alike = vec![];
                        for (id, sim) in near {
                            let Some(old) = self.store.get(tenant, id).await? else { continue };
                            if !crate::commitment::other_object(m, &old) {
                                other_due |= alike.is_empty() && crate::commitment::other_terms(m, &old);
                                alike.push((id, sim));
                            }
                        }
                        near = alike;
                    }
                    // A structured record is told apart by its attributes, not its wording.
                    let comparable = it.route != Route::Structured;
                    if let Some((dup, sim)) = near.first().copied().filter(|(_, s)| comparable && !other_due && *s >= policy.policy.write_gate.dedup_threshold) {
                        m.status = MemoryStatus::Rejected;
                        m.metadata["duplicate_of"] = json!(dup);
                        it.duplicate_of = Some(dup);
                        it.note = Some(format!("near-duplicate of an existing memory (similarity {sim:.3})"));
                    } else if comparable
                        && policy.policy.write_gate.corrections
                        && m.status == MemoryStatus::Committed
                        && class.is_some_and(|c| !matches!(c, Statement::Instruction))
                    {
                        // QUAL-01: a correction, or the same statement with a changed value,
                        // supersedes what it updates: the old version stays, superseded and linked.
                        // A marked correction needs less similarity than an unmarked value
                        // update, and replaces further older versions that are nearly as close
                        // (a fact restated twice leaves two records to retire), the closest one
                        // being its predecessor. Anything else replaces the closest only.
                        let floor = if wide { icfg.marked_correction_threshold.min(icfg.correction_threshold) } else { icfg.correction_threshold };
                        for (old, sim) in near.iter().copied().filter(|(_, s)| *s >= floor) {
                            let Some(o) = self.store.get(tenant, old).await? else { continue };
                            let older = o.occurred_at.unwrap_or(o.created_at) <= m.occurred_at.unwrap_or(m.created_at);
                            let derived_ok = !it.derived || o.metadata.get("derived").and_then(|d| d.as_bool()).unwrap_or(false);
                            let fresh = !supersede.iter().any(|(s, _)| *s == old);
                            if o.status != MemoryStatus::Committed || !older || !derived_ok || !fresh {
                                continue;
                            }
                            let values = self.languages.values();
                            // A further version must be closer than the first had to be: halfway
                            // to the plain threshold. At the marked threshold itself the sweep
                            // retired current facts about other things (1 to 3% on the suites).
                            // (A hair below it, so that a record at exactly 0.7 counts with the
                            // default thresholds, whose midpoint is 0.70000005 in single precision.)
                            if it.superseded.is_some() && sim + 1e-4 < (floor + icfg.correction_threshold) / 2.0 {
                                continue;
                            }
                            let corrects = class == Some(Statement::Correction)
                                && values.shares_content_word(&o.content, &m.content)
                                && (sim >= icfg.correction_threshold
                                    || (wide && values.same_topic(self.languages.without_leading_marker(&o.content), self.languages.without_leading_marker(&m.content))));
                            // An event is a new occurrence unless it restates the old one exactly.
                            let overlap = if class == Some(Statement::Event) { 0.9 } else { 0.6 };
                            let updates = !corrects && sim >= icfg.correction_threshold && values.value_update(&o.content, &m.content, overlap);
                            if corrects || updates {
                                let how = if corrects { "correction" } else { "value_update" };
                                supersede.push((old, m.id));
                                metrics::inc("memhouse_gate_corrections_total", &[("how", how)], 1.0);
                                if it.superseded.is_some() {
                                    it.also_superseded.push((old, how));
                                }
                                if it.superseded.is_none() {
                                    m.supersedes = Some(old);
                                    m.metadata["supersedes_because"] = json!(how);
                                    it.superseded = Some(old);
                                    it.note = Some(format!("{} {old} (similarity {sim:.3}), which it supersedes", if corrects { "corrects" } else { "updates the value of" }));
                                }
                                if !wide {
                                    break;
                                }
                            }
                        }
                    }
                    if class == Some(Statement::Event) && m.status == MemoryStatus::Committed {
                        // Held plans only (a guess is not "done" by a similar event), unexpired, in
                        // the event's own scope.
                        for (plan, sim) in
                            self.store.nearest_held(tenant, subject, &emb, 3, &Held { reason: "plan", kind: None, scope: &m.scope, counted: None, labels: &m.labels }).await?
                        {
                            let Some(pm) = self.store.get(tenant, plan).await? else { continue };
                            let open = pm.expires_at.is_none_or(|t| t > Utc::now()) && pm.scope == m.scope && same_labels(&pm.labels, &m.labels);
                            if open
                                && sim >= icfg.confirm_threshold
                                && self.languages.values().shares_content_word(&pm.content, &m.content)
                                && !confirm.iter().any(|(p, _)| *p == plan)
                            {
                                confirm.push((plan, m.id));
                                it.confirms.push(plan);
                            }
                        }
                    }
                }
            }
            // The audit trail of the record's way in.
            let proposed = entry != Entry::Commit || m.status == MemoryStatus::Candidate;
            if proposed {
                it.actions.push(("memory.propose", actor.clone()));
            }
            match m.status {
                MemoryStatus::Rejected => it.actions.push(("memory.reject", "engine".into())),
                MemoryStatus::Committed if it.superseded.is_some() => {
                    if entry != Entry::Commit {
                        it.actions.push(("memory.admit", "engine".into()));
                    }
                    it.actions.push(("memory.supersede", actor.clone()));
                }
                MemoryStatus::Committed if entry != Entry::Commit => it.actions.push(("memory.admit", "engine".into())),
                MemoryStatus::Committed | MemoryStatus::Quarantined => it.actions.push(("memory.write", actor.clone())),
                _ => {}
            }
        }
        Ok((supersede, confirm))
    }

    /// The audit events of single writes (remember, revise, enrichment facts).
    pub(crate) fn record_audit(&self, items: &[Item], subject: &str) -> Vec<AuditEntry> {
        let mut out = vec![];
        for it in items {
            let m = &it.rec.memory;
            for (action, actor) in &it.actions {
                let mut detail = json!({
                    "kind": m.kind.as_str(),
                    "status": m.status.as_str(),
                    "redactions": it.redactions,
                    "supersedes": it.superseded,
                    "embedder": self.embedder.id(),
                    "route": it.route.as_str(),
                });
                if let Some(c) = &it.class {
                    detail["statement"] = json!(c.statement.as_str());
                    detail["classifier"] = json!(c.reason);
                }
                if *action == "memory.supersede" && !it.also_superseded.is_empty() {
                    detail["also_supersedes"] = json!(it.also_superseded.iter().map(|(id, _)| id).collect::<Vec<_>>());
                }
                if *action == "memory.reject" {
                    detail["reason"] = json!(it.note.clone().unwrap_or_default());
                    if let Some(setting) = it.rejected_for {
                        detail[REJECTED_FOR] = json!(setting);
                    }
                    if let Some(d) = it.duplicate_of {
                        detail["duplicate_of"] = json!(d);
                    }
                }
                out.push(AuditEntry { actor: actor.clone(), action: (*action).into(), subject: Some(subject.to_string()), memory_id: Some(m.id), detail });
            }
            // Every record a correction retires has its own event (not only the predecessor).
            if it.actions.iter().any(|(a, _)| *a == "memory.supersede") {
                for (old, how) in &it.also_superseded {
                    out.push(AuditEntry {
                        actor: m.provenance.agent.clone().unwrap_or_else(|| m.source.clone()),
                        action: "memory.supersede".into(),
                        subject: Some(subject.to_string()),
                        memory_id: Some(*old),
                        detail: json!({ "superseded_by": m.id, "because": how, "kind": m.kind.as_str() }),
                    });
                }
            }
            // MEM-05: a promotion is its own event, naming the sources it keeps a link to.
            if let Some(from) = m.metadata.get("promoted_from").filter(|f| f.is_array()) {
                out.push(AuditEntry {
                    actor: m.provenance.agent.clone().unwrap_or_else(|| m.source.clone()),
                    action: "memory.promote".into(),
                    subject: Some(subject.to_string()),
                    memory_id: Some(m.id),
                    detail: json!({
                        "from": from,
                        "from_kinds": m.metadata.get("promoted_from_kinds"),
                        "to": m.kind.as_str(),
                        "status": m.status.as_str(),
                        "scope": m.scope,
                        "reason": m.metadata.get("promotion_reason"),
                    }),
                });
            }
            if let Some((held, seen, commit)) = it.signal {
                out.push(AuditEntry {
                    actor: "engine".into(),
                    action: if commit { "memory.admit" } else { "memory.signal" }.into(),
                    subject: Some(subject.to_string()),
                    memory_id: Some(held),
                    detail: if m.metadata.get("counted").and_then(|c| c.as_str()) == Some("correction") {
                        // MEM-02: the promotion names its reason and the count that reached the threshold.
                        json!({
                            "signals": seen,
                            "corrections": seen,
                            "threshold": correction_threshold(&self.cfg.intake),
                            "seen_in": m.id,
                            "reason": if commit { "repeated_correction: the same correction was given often enough to become a procedure" } else { "correction given again" },
                        })
                    } else {
                        json!({ "signals": seen, "seen_in": m.id, "reason": if commit { "a repeated signal confirms the preference" } else { "signal seen again" } })
                    },
                });
            }
            for plan in &it.confirms {
                out.push(AuditEntry {
                    actor: "engine".into(),
                    action: "memory.admit".into(),
                    subject: Some(subject.to_string()),
                    memory_id: Some(*plan),
                    detail: json!({ "confirmed_by": m.id, "reason": "a completed event confirms the plan" }),
                });
            }
        }
        out
    }

    /// The intake queue's backlog (TR-IN-06).
    pub async fn intake_status(&self, tenant: Option<&str>) -> anyhow::Result<IntakeStatus> {
        self.intake.status(tenant).await
    }

    /// Start `n` pipeline workers until `stop` is set.
    pub fn spawn_intake(&self, n: usize, stop: Arc<AtomicBool>) -> Vec<tokio::task::JoinHandle<()>> {
        LocalRunner::new(stop).spawn(Arc::new(IntakeWorker::new(self.clone())), n)
    }

    /// What a write became, for an answer with `wait`.
    pub(crate) async fn result_of(&self, tenant: &str, id: Uuid, redactions: Vec<String>) -> anyhow::Result<RememberResult> {
        let Some(m) = self.store.get(tenant, id).await? else {
            let status = self.intake.pending(tenant, id).await?.map(|m| m.status).unwrap_or(MemoryStatus::Candidate);
            return Ok(RememberResult {
                id,
                status,
                deduplicated: false,
                redactions,
                superseded: None,
                note: Some("still in the intake queue".into()),
                statement: None,
                route: None,
            });
        };
        let statement = m.metadata.get("statement").and_then(|s| s.as_str()).and_then(Statement::parse);
        let route = m.metadata.get("route").and_then(|s| serde_json::from_value(s.clone()).ok());
        let outcome = self.intake.outcome(id).await.ok().flatten();
        let note =
            outcome.as_ref().and_then(|o| o["records"].as_array().and_then(|rs| rs.iter().find(|r| r["id"] == json!(id)).and_then(|r| r["note"].as_str().map(String::from))));
        if let Some(dup) = m.metadata.get("duplicate_of").and_then(|d| serde_json::from_value::<Uuid>(d.clone()).ok()) {
            let status = self.store.get(tenant, dup).await?.map(|d| d.status).unwrap_or(MemoryStatus::Committed);
            return Ok(RememberResult { id: dup, status, deduplicated: true, redactions, superseded: None, note, statement, route });
        }
        let superseded = m.supersedes.filter(|_| m.status == MemoryStatus::Committed);
        let note = note.or_else(|| match m.status {
            MemoryStatus::Quarantined => m.metadata.get("quarantine_reasons").map(|r| {
                format!(
                    "quarantined: looks like an instruction to the agent ({})",
                    r.as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default()
                )
            }),
            _ => None,
        });
        Ok(RememberResult { id, status: m.status, deduplicated: false, redactions, superseded, note, statement, route })
    }
}
