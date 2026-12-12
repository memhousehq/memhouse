// SPDX-License-Identifier: Apache-2.0
//! Importers (PROF-10, TR-MIG-05): Mem0 exports, Zep exports and chat logs, mapped to memory
//! and written through the normal pipeline.
//!
//! An import has two steps. **Mapping** ([`map`], and [`dry_run`] for its report alone) reads the file and turns every record it
//! can into an [`Item`]: a fact for `remember`, or a session of messages for `ingest`. A
//! record it cannot map is not dropped silently: it is listed in the report with its
//! position, its id and the reason. **Writing** ([`run`]) sends the items through
//! [`Caller`] as the operator of the configured tenant, so the write gate redacts and
//! screens imported text like any other, every record is audited, and nothing a file says
//! about tenants, organisations or projects can direct a write anywhere else.
//!
//! Imported records carry the source label `import:<format>`: `memhouse forget --source
//! import:mem0` takes an import back.

mod chatlog;
mod mem0;
mod zep;

/// The reference exports the importers are measured on (PROF-10: at least 99% of the records
/// of each map). They were constructed for this purpose from the formats' public
/// documentation; none is a real export, and every name in them is invented. See
/// `docs/importers.md`.
pub mod reference {
    /// Mem0, output format v1.1: 400 memories and 12 graph relations of 20 users.
    pub const MEM0: &str = include_str!("../../fixtures/mem0_export.json");
    /// Zep: 30 sessions of 12 messages, 200 facts and 60 entity nodes of 15 users.
    pub const ZEP: &str = include_str!("../../fixtures/zep_export.json");
    /// A chat log as JSON Lines: 20 conversations, 201 messages.
    pub const CHATLOG: &str = include_str!("../../fixtures/chatlog.jsonl");
    /// A chat log as a list of conversations: 4 conversations, 24 messages.
    pub const CONVERSATIONS: &str = include_str!("../../fixtures/chatlog_conversations.json");
}

use chrono::{DateTime, NaiveDate, Utc};
use memhouse_core::caller::Caller;
use memhouse_core::error;
use memhouse_core::identity::Identity;
use memhouse_core::types::*;
use memhouse_core::{Config, Engine};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use uuid::Uuid;

/// The formats `memhouse import --format` takes besides MemHouse's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Mem0,
    Zep,
    Chatlog,
}

impl Format {
    pub const ALL: [Format; 3] = [Format::Mem0, Format::Zep, Format::Chatlog];

    pub fn as_str(&self) -> &'static str {
        match self {
            Format::Mem0 => "mem0",
            Format::Zep => "zep",
            Format::Chatlog => "chatlog",
        }
    }

    pub fn parse(s: &str) -> Option<Format> {
        Self::ALL.into_iter().find(|f| f.as_str() == s)
    }

    /// The source label of what the import writes.
    pub fn source(&self) -> String {
        format!("import:{}", self.as_str())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The subject of records that name no owner (`--subject`). Without one they are unmapped.
    pub default_subject: Option<String>,
    /// Map and report, write nothing.
    pub dry_run: bool,
}

/// Where a mapped item came from, for the report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Origin {
    /// What kind of record it was in the source (`memory`, `relation`, `message`, `fact`, `node`).
    pub kind: &'static str,
    /// Its position among the records of that kind, from 0.
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// One fact for `remember`.
#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    pub subject: String,
    pub content: String,
    pub kind: MemoryKind,
    pub occurred_at: Option<DateTime<Utc>>,
    pub valid_to: Option<DateTime<Utc>>,
    pub tags: Vec<String>,
    /// What the source knew about the record and MemHouse has no field for.
    pub metadata: Value,
    pub origin: Origin,
}

/// One conversation for `ingest`.
#[derive(Debug, Clone)]
pub struct Session {
    pub subject: String,
    pub session_id: String,
    pub started_at: Option<DateTime<Utc>>,
    pub messages: Vec<Message>,
    /// Some speaker is neither `user` nor `assistant`: every message is stored as its own record.
    pub per_message: bool,
}

#[derive(Debug, Clone)]
pub enum Item {
    Fact(Fact),
    Session(Session),
}

/// A record that was not mapped, and why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unmapped {
    #[serde(flatten)]
    pub origin: Origin,
    pub reason: String,
}

/// What mapping a file gave.
#[derive(Debug, Clone, Default)]
pub struct Mapped {
    pub items: Vec<Item>,
    /// Records the source held: mapped ones and unmapped ones.
    pub total: usize,
    pub unmapped: Vec<Unmapped>,
    /// Fields the source had that were kept only in metadata or not at all, with how often.
    pub fields: BTreeMap<String, u64>,
    pub notes: Vec<String>,
}

impl Mapped {
    fn skip(&mut self, kind: &'static str, index: usize, id: Option<String>, reason: impl Into<String>) {
        self.unmapped.push(Unmapped { origin: Origin { kind, index, id }, reason: reason.into() });
    }

    fn field(&mut self, name: &str) {
        *self.fields.entry(name.to_string()).or_default() += 1;
    }
}

/// What was written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Written {
    pub committed: u64,
    /// Held by the gate as candidates (a plan, a guess, an untrusted source).
    pub candidates: u64,
    /// Held back by the injection screen: stored, never recalled, waiting for review.
    pub quarantined: u64,
    /// Already stored: nothing written.
    pub deduplicated: u64,
    /// Refused by the policy or the gate: not stored.
    pub refused: u64,
    /// Accepted, and still in the intake queue when the import stopped waiting for them
    /// (`intake.wait_timeout_ms`): the workers store them later, in whatever state the gate
    /// gives them. Not counted as committed, because they are not yet.
    pub queued: u64,
    /// Conversations ingested.
    pub sessions: u64,
}

/// The mapping report of an import (PROF-10: every unmapped record with a reason).
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub format: Format,
    pub tenant: String,
    /// The source label of what was written.
    pub source: String,
    pub dry_run: bool,
    /// Records in the file.
    pub total: usize,
    pub mapped: usize,
    /// `mapped / total`; 1 for an empty file.
    pub mapped_ratio: f64,
    pub unmapped: Vec<Unmapped>,
    /// Unmapped records by reason.
    pub unmapped_by_reason: BTreeMap<String, u64>,
    pub fields: BTreeMap<String, u64>,
    pub notes: Vec<String>,
    pub written: Written,
}

/// A subject made from an id of the source: `<prefix>:<id>`, or nothing when the id cannot be
/// part of one (empty, over 150 characters, or with a control character).
pub(crate) fn subject_of(prefix: &str, id: &str) -> Option<String> {
    let id = id.trim();
    (!id.is_empty() && id.len() <= 150 && !id.chars().any(char::is_control)).then(|| format!("{prefix}:{id}"))
}

pub(crate) fn text_of(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| match v.get(*k) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}

/// A time as the sources write one: RFC 3339, a date, or seconds since the epoch.
pub(crate) fn time_of(v: &Value, keys: &[&str]) -> Option<DateTime<Utc>> {
    keys.iter().find_map(|k| match v.get(*k)? {
        Value::String(s) => DateTime::parse_from_rfc3339(s)
            .map(|t| t.with_timezone(&Utc))
            .ok()
            .or_else(|| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok().map(|t| t.and_utc()))
            .or_else(|| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|t| t.and_utc())),
        Value::Number(n) => n.as_f64().and_then(|s| DateTime::from_timestamp_micros((s * 1e6) as i64)),
        _ => None,
    })
}

/// Map a file's text. An error is a file that is not of the format at all; a record that
/// cannot be mapped is in `unmapped`, never an error.
pub fn map(format: Format, text: &str, opts: &Options) -> anyhow::Result<Mapped> {
    let default = match &opts.default_subject {
        Some(s) if s.trim().is_empty() || s.len() > 200 || s.chars().any(char::is_control) => {
            return Err(error::invalid("--subject is 1 to 200 characters without control characters"))
        }
        other => other.clone(),
    };
    match format {
        Format::Mem0 => mem0::map(text, default.as_deref()),
        Format::Zep => zep::map(text, default.as_deref()),
        Format::Chatlog => chatlog::map(text, default.as_deref()),
    }
}

fn report(format: Format, tenant: &str, m: &Mapped, written: Written, dry_run: bool) -> Report {
    let mapped = m.total.saturating_sub(m.unmapped.len());
    let mut by_reason: BTreeMap<String, u64> = BTreeMap::new();
    for u in &m.unmapped {
        *by_reason.entry(u.reason.clone()).or_default() += 1;
    }
    Report {
        format,
        tenant: tenant.to_string(),
        source: format.source(),
        dry_run,
        total: m.total,
        mapped,
        mapped_ratio: if m.total == 0 { 1.0 } else { mapped as f64 / m.total as f64 },
        unmapped: m.unmapped.clone(),
        unmapped_by_reason: by_reason,
        fields: m.fields.clone(),
        notes: m.notes.clone(),
        written,
    }
}

/// Map a file and report, writing nothing (`--dry-run`). It needs no engine, so no database is
/// opened or migrated and no model is loaded: the configuration only says which tenant a real
/// run would write into.
pub fn dry_run(cfg: &Config, format: Format, text: &str, opts: &Options, actor: &str) -> anyhow::Result<Report> {
    let m = map(format, text, opts)?;
    Ok(report(format, &Identity::operator(cfg, actor).principal.tenant, &m, Written::default(), true))
}

/// Whether the policy or the gate refused this one item (a category set to `reject`, a kind the
/// tenant does not take): it is counted and the import goes on. Anything else (the database,
/// a model, the queue) stops the import, to be run again.
fn refused(e: &anyhow::Error) -> bool {
    matches!(error::code_of(e), error::ErrorCode::InvalidRequest | error::ErrorCode::Forbidden)
}

/// Map a file and write what was mapped, as the operator `admin:<actor>` of the configured
/// tenant. The file cannot name another tenant: nothing in it is read as one.
///
/// An import that stops at an error has usually written before it stopped. That is not lost
/// with the error: the `import.complete` audit event is written all the same, with the counts
/// so far and the error, and the error says the counts.
pub async fn run(engine: &Engine, format: Format, text: &str, opts: &Options, actor: &str) -> anyhow::Result<Report> {
    if opts.dry_run {
        return dry_run(&engine.cfg, format, text, opts, actor);
    }
    let m = map(format, text, opts)?;
    let who = Identity::operator(&engine.cfg, actor);
    let tenant = who.principal.tenant.clone();
    let caller: Caller = engine.caller(who);
    let source = format.source();
    let mut w = Written::default();
    let mut pending: Vec<Uuid> = vec![];
    let mut done = write(engine, &caller, &tenant, format, &m, &mut w, &mut pending).await;
    // What was still queued may be stored by now (a worker, or a drain that then failed).
    let recounted = recount(engine, &tenant, &mut pending, &mut w).await;
    let unread = recounted.is_err();
    if unread {
        // What became of them could not be read: they are reported as accepted and not known
        // to be stored, rather than left out. `queued` is where such records are counted; the
        // error says that their state is not known, since some may be stored by now.
        w.queued = pending.len() as u64;
    }
    if done.is_ok() {
        done = recounted;
    }
    let out = report(format, &tenant, &m, w, false);
    let mut detail = json!({ "format": format.as_str(), "source": source, "total": out.total, "mapped": out.mapped, "unmapped": out.unmapped.len(), "written": w });
    match done {
        Ok(()) => {
            engine.store.audit(caller.who.id(), "import.complete", &tenant, None, None, detail).await?;
            Ok(out)
        }
        Err(e) => {
            detail["error"] = json!(format!("{e:#}").chars().take(500).collect::<String>());
            let audited = engine.store.audit(caller.who.id(), "import.complete", &tenant, None, None, detail).await;
            let so_far = format!(
                "the import stopped; before that this run wrote {} committed, {} candidates, {} quarantined and {} ({} already present, {} refused){}",
                w.committed,
                w.candidates,
                w.quarantined,
                if unread {
                    format!("had {} more accepted whose state could not be read (stored or still in the intake queue)", w.queued)
                } else {
                    format!("left {} in the intake queue", w.queued)
                },
                w.deduplicated,
                w.refused,
                if audited.is_ok() { "" } else { "; the import.complete audit event could not be written either" }
            );
            Err(e.context(so_far))
        }
    }
}

fn count(w: &mut Written, record: &Memory) {
    // Stored as the repeat of another record (rejected, and naming it): a duplicate, as it is
    // counted when the write answers at once, not something the gate refused.
    if record.metadata.get("duplicate_of").is_some_and(|d| !d.is_null()) {
        w.deduplicated += 1;
        return;
    }
    match record.status {
        MemoryStatus::Committed => w.committed += 1,
        MemoryStatus::Quarantined => w.quarantined += 1,
        MemoryStatus::Rejected => w.refused += 1,
        _ => w.candidates += 1,
    }
}

/// Count the records that were queued when they were last looked at and are stored now, as
/// what they are stored as; `pending` keeps the ones that are not stored yet, and
/// `w.queued` is their number.
async fn recount(engine: &Engine, tenant: &str, pending: &mut Vec<Uuid>, w: &mut Written) -> anyhow::Result<()> {
    if !pending.is_empty() {
        let stored = engine.store.get_many(tenant, pending).await?;
        for record in &stored {
            count(w, record);
        }
        pending.retain(|id| !stored.iter().any(|record| record.id == *id));
    }
    w.queued = pending.len() as u64;
    Ok(())
}

/// Write the items in order. `w` and `pending` (the ids accepted and not stored yet) are the
/// caller's, so they say what was written also when this returns an error.
async fn write(engine: &Engine, caller: &Caller, tenant: &str, format: Format, m: &Mapped, w: &mut Written, pending: &mut Vec<Uuid>) -> anyhow::Result<()> {
    let source = format.source();
    let mut settled: BTreeSet<&str> = BTreeSet::new();
    for item in &m.items {
        // A record is known as already stored only once it is stored: one that an earlier run
        // of this import left in the intake queue is not seen, and would be written again
        // beside it. So before the first write to a subject its queued writes are run to their
        // end here; if they do not end in time, the import stops rather than risk the copy.
        let subject = match item {
            Item::Fact(f) => f.subject.as_str(),
            Item::Session(s) => s.subject.as_str(),
        };
        if settled.insert(subject) {
            if !drained(engine, tenant, subject).await? {
                return Err(error::unavailable(format!(
                    "{subject} still has earlier writes in the intake queue after {} ms (an earlier run of this import, or other traffic); \
                     writing now could store them twice. Run the import again when the queue has drained: what is stored is not written twice",
                    engine.cfg.intake.wait_timeout_ms
                )));
            }
            // The queue of this subject ran to its end: a write of this run that was left in
            // it is stored now, and is counted as what it became, not as queued.
            recount(engine, tenant, pending, w).await?;
        }
        // The ids this item was accepted under, to see afterwards whether any is still queued.
        let mut mine: Vec<Uuid> = vec![];
        match item {
            Item::Fact(f) => {
                let req = RememberRequest {
                    subject: Some(f.subject.clone()),
                    content: f.content.clone(),
                    kind: Some(f.kind),
                    tags: f.tags.clone(),
                    occurred_at: f.occurred_at,
                    valid_to: f.valid_to,
                    source: Some(source.clone()),
                    metadata: Some(json!({ "import": { "format": format.as_str(), "kind": f.origin.kind, "id": f.origin.id }, format.as_str(): f.metadata })),
                    wait: true,
                    ..Default::default()
                };
                match caller.remember(req).await {
                    Ok(r) if r.deduplicated => w.deduplicated += 1,
                    Ok(r) => match r.status {
                        MemoryStatus::Committed => w.committed += 1,
                        MemoryStatus::Quarantined => w.quarantined += 1,
                        MemoryStatus::Rejected => w.refused += 1,
                        // The answer of a write that outlasted the wait is `candidate` too, and
                        // the write may have been made since: what is stored now is counted.
                        // Noted as accepted before it is looked up: should the lookup fail,
                        // the run still knows of it when it says what it wrote.
                        _ => {
                            pending.push(r.id);
                            mine.push(r.id);
                            recount(engine, tenant, pending, w).await?;
                        }
                    },
                    Err(e) if refused(&e) => w.refused += 1,
                    Err(e) => return Err(e.context(format!("writing {} {} of the import", f.origin.kind, f.origin.index))),
                }
            }
            Item::Session(s) => {
                let req = IngestRequest {
                    subject: Some(s.subject.clone()),
                    session_id: Some(s.session_id.clone()),
                    session_time: s.started_at,
                    messages: s.messages.clone(),
                    per_message: s.per_message,
                    source: Some(source.clone()),
                    wait: true,
                    ..Default::default()
                };
                let r = match caller.ingest(req).await {
                    Ok(r) => r,
                    // The whole conversation refused (the tenant takes no episodic memory):
                    // its rounds are counted, as the engine would have made them, and the
                    // import goes on to the records the policy does take.
                    Err(e) if refused(&e) => {
                        let rounds = if s.per_message { s.messages.len() } else { memhouse_core::engine::build_rounds(&s.messages, engine.cfg.memory.assistant_chars).len() };
                        w.refused += rounds as u64;
                        continue;
                    }
                    Err(e) => return Err(e.context(format!("ingesting session {} of the import", s.session_id))),
                };
                w.sessions += 1;
                w.deduplicated += r.deduplicated as u64;
                w.refused += r.refused as u64;
                // Counted from the records as they are stored, not from the answer's totals:
                // there `stored` already leaves the quarantined rounds out, and while rounds
                // are still queued it counts what was accepted, not what was committed.
                // Noted as accepted before they are looked up, for the same reason as a fact.
                pending.extend(r.ids.iter().copied());
                mine.extend(r.ids.iter().copied());
                recount(engine, tenant, pending, w).await?;
            }
        }
        w.queued = pending.len() as u64;
        // A write of this item is still in the queue: the subject is not settled any more,
        // and its queue is run to its end again before the next write to it. Otherwise the
        // same conversation a second time in the file would not see the first as stored.
        // By this item's own ids, not by how many are queued in all: a record of another
        // subject that was stored in the meantime would hide one of this subject left queued.
        if mine.iter().any(|id| pending.contains(id)) {
            settled.remove(subject);
        }
    }
    Ok(())
}

/// Whether the subject's queued writes ran to their end within `intake.wait_timeout_ms`.
///
/// The engine looks at that deadline between jobs: a job that is running is waited for to its
/// end, however long it takes, so the wait can run over by the length of one job. That is
/// kept on purpose. A command that stopped waiting in the middle of a job would end with the
/// job (nothing else runs the queue of a command-line import), and the next run would find
/// the same job and stop at it again: a slow job would never get done. Waiting it out is what
/// lets a second run get further.
async fn drained(engine: &Engine, tenant: &str, subject: &str) -> anyhow::Result<bool> {
    engine.settle_subject(Some(tenant.to_string()), subject, Duration::from_millis(engine.cfg.intake.wait_timeout_ms)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_in_the_forms_the_sources_write() {
        let v = json!({ "a": "2024-07-20T01:30:36.275141-07:00", "b": "2026-12-31", "c": 1_700_000_000.5, "d": "soon", "e": "2026-01-02T03:04:05" });
        assert_eq!(time_of(&v, &["a"]).unwrap().to_rfc3339(), "2024-07-20T08:30:36.275141+00:00");
        assert_eq!(time_of(&v, &["b"]).unwrap().to_rfc3339(), "2026-12-31T00:00:00+00:00");
        assert_eq!(time_of(&v, &["c"]).unwrap().timestamp_millis(), 1_700_000_000_500);
        assert_eq!(time_of(&v, &["e"]).unwrap().to_rfc3339(), "2026-01-02T03:04:05+00:00");
        assert_eq!(time_of(&v, &["d", "missing"]), None);
        assert_eq!(time_of(&v, &["missing", "b"]).unwrap().to_rfc3339(), "2026-12-31T00:00:00+00:00");
    }

    #[test]
    fn a_subject_is_not_made_from_an_unusable_id() {
        assert_eq!(subject_of("user", " ana ").as_deref(), Some("user:ana"));
        assert_eq!(subject_of("user", ""), None);
        assert_eq!(subject_of("user", "a\nb"), None);
        assert_eq!(subject_of("user", &"x".repeat(151)), None);
    }
}
