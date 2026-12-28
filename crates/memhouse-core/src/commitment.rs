// SPDX-License-Identifier: Apache-2.0
//! Commitments held until they are fulfilled (TPL-02, TR-TPL-05; roadmap G24).
//!
//! Under `types.commitment.hold_until_fulfilled` a promise made to a subject ("we will refund
//! the March invoice by Friday") is not a fact once it is written: it is stored as a
//! `candidate` with a due date and stays one until something outside confirms it. Three things
//! end that state, each one store operation that changes the record and writes its audit event
//! together ([`crate::Store::commitments_apply`]):
//!
//! - a **connector event**: a context provider reports that the outside object the commitment
//!   names ([`CommitmentRef`]) reached a state that settles it ([`Settlement`]). `Fulfilled`
//!   commits the record, with what confirmed it; `Cancelled` expires it;
//! - the **due date**: the retention pass expires what is past due and was not confirmed;
//! - a **reviewer**, who may reject a mistaken commitment, and may fulfil one only where the
//!   policy says so (`manual_fulfilment`).
//!
//! What the record carries is in `metadata.commitment`: `held` (the mark that this record is
//! governed here), `due_at`, `ref`, and after the fact `fulfilled_at` / `fulfilled_by`,
//! `expired_at` / `expired_reason`, `reopened_at`; on a proposal no reviewer has accepted yet,
//! `confirmed_at` / `confirmed_by` (what its connector reported meanwhile) and, once it
//! expired unaccepted, `unaccepted`. A writer may state `due_at` and `ref` and
//! nothing else: everything else in that object is the server's, and is dropped from a write.
//!
//! The due date is not kept in `valid_to` or `expires_at`, the two indexed time columns a
//! record has: recall leaves out a record past either, so an overdue promise would vanish
//! from recall at the moment it matters, a fulfilled one at its due date; and the retention
//! pass moves everything past `expires_at` to `expired` in one statement, without the reason
//! and the event of each record. It is a normalised UTC text in `metadata.commitment.due_at`
//! ([`stamp`]), which the stores compare as text inside the statement.

use crate::error;
use crate::intake::AuditEntry;
use crate::policy::CommitmentRules;
use crate::types::{Memory, MemoryKind, MemoryStatus};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

/// `metadata.held` of a commitment held here (beside `plan`, `signal`, ...).
pub const HELD: &str = "commitment";
/// Days an overdue commitment is still recalled after it expired; later it is in lists and
/// the audit log only.
pub const OVERDUE_RECALL_DAYS: i64 = 30;
/// Open and overdue commitments one recall lists at most, soonest due first.
pub const RECALL_MAX: usize = 5;
/// Commitments one retention pass expires at most; the next pass goes on.
pub const EXPIRY_BATCH: usize = 500;
/// Commitments read at once, and changed in one transaction, for one connector event; the
/// rest follow in further batches of the same event.
pub const SETTLE_BATCH: usize = 200;
/// How often one report is planned anew for commitments that changed while it was written.
pub(crate) const SETTLE_ROUNDS: usize = 5;

/// What a commitment held here is, as a recall hit says it (`commitment`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommitmentState {
    /// A promise not yet confirmed: the record is a `candidate`. Not a fact.
    Open,
    /// Confirmed by its connector (or, where the policy allows, by a reviewer): `committed`.
    Fulfilled,
    /// Not confirmed by its due date, or cancelled by its connector: `expired`.
    Expired,
}

impl CommitmentState {
    pub fn as_str(&self) -> &'static str {
        match self {
            CommitmentState::Open => "open",
            CommitmentState::Fulfilled => "fulfilled",
            CommitmentState::Expired => "expired",
        }
    }
}

/// The outside object whose state settles a commitment: a provider of the tenant (by name),
/// an object type of it and the object's id there (`zendesk`, `ticket`, `3301`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct CommitmentRef {
    pub provider: String,
    pub object: String,
    pub id: String,
}

impl CommitmentRef {
    pub fn new(provider: &str, object: &str, id: &str) -> CommitmentRef {
        CommitmentRef { provider: provider.into(), object: object.into(), id: id.into() }
    }

    /// From what a writer gave: `{ "provider": .., "object": .., "id": .. }`, or the same as one
    /// text `provider:object:id`. Identifiers only: each part is short and without spaces.
    pub fn parse(v: &Value) -> Option<CommitmentRef> {
        let text = |v: &Value| match v {
            Value::String(s) => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        let r = match v {
            Value::String(s) => {
                let mut parts = s.trim().splitn(3, ':');
                CommitmentRef { provider: parts.next()?.into(), object: parts.next()?.into(), id: parts.next()?.into() }
            }
            Value::Object(o) => CommitmentRef { provider: text(o.get("provider")?)?, object: text(o.get("object")?)?, id: text(o.get("id")?)? },
            _ => return None,
        };
        let word = |s: &str, max: usize| !s.is_empty() && s.len() <= max && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:@".contains(c));
        (crate::provider::name_ok(&r.provider) && word(&r.object, 64) && !r.object.contains(':') && word(&r.id, 100)).then_some(r)
    }
}

/// How an outside object settles the commitments that name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// What was promised is done (a ticket solved): the commitment is committed.
    Fulfilled,
    /// It will not be done through this object (the object is gone): the commitment expires.
    Cancelled,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Fulfilled => "fulfilled",
            Outcome::Cancelled => "cancelled",
        }
    }
}

/// A state of an outside object that settles commitments, as its connector read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settlement {
    pub outcome: Outcome,
    /// When the object reached that state outside, where the system says.
    pub at: Option<DateTime<Utc>>,
}

/// A time as `metadata.commitment` holds it: UTC, whole seconds, always the same width, so
/// that two of them compare as text the way they compare as times.
pub fn stamp(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn time_in(c: &Value, key: &str) -> Option<DateTime<Utc>> {
    c.get(key)?.as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&Utc))
}

/// `metadata.commitment` of a record, when it is an object.
pub fn of(m: &Memory) -> Option<&Value> {
    m.metadata.get("commitment").filter(|c| c.is_object())
}

/// Whether the record is a commitment governed here: its kind, and the server's own mark.
pub fn is_held(m: &Memory) -> bool {
    m.kind == MemoryKind::Commitment && of(m).is_some_and(|c| c.get("held") == Some(&Value::Bool(true)))
}

/// What a held commitment is now; `None` for every other record, and for a held commitment
/// that was rejected, quarantined or superseded.
pub fn state(m: &Memory) -> Option<CommitmentState> {
    if !is_held(m) {
        return None;
    }
    let c = of(m)?;
    match m.status {
        MemoryStatus::Candidate => Some(CommitmentState::Open),
        // Committed without a confirmation is not a state this module writes: it is not
        // called fulfilled.
        MemoryStatus::Committed if c.get("fulfilled_at").is_some_and(Value::is_string) => Some(CommitmentState::Fulfilled),
        MemoryStatus::Expired => Some(CommitmentState::Expired),
        _ => None,
    }
}

pub fn due_at(m: &Memory) -> Option<DateTime<Utc>> {
    time_in(of(m)?, "due_at")
}

pub fn reference(m: &Memory) -> Option<CommitmentRef> {
    CommitmentRef::parse(of(m)?.get("ref")?)
}

/// A held commitment in words, for a rendered recall block: a reader (a model) must not take
/// an open or an overdue promise for something that was done. `None` for every other record.
pub fn words(m: &Memory) -> Option<String> {
    let c = of(m)?;
    let day = |key: &str| time_in(c, key).map(|t| t.format("%Y-%m-%d").to_string()).unwrap_or_else(|| "an unknown date".into());
    Some(match state(m)? {
        CommitmentState::Open => format!("open commitment, due {}, not yet fulfilled", day("due_at")),
        CommitmentState::Fulfilled => match c.get("reopened_at") {
            Some(_) => format!("fulfilled commitment, confirmed {}; what confirmed it was opened again {}", day("fulfilled_at"), day("reopened_at")),
            None => format!("fulfilled commitment, confirmed {}", day("fulfilled_at")),
        },
        CommitmentState::Expired => match c.get("expired_reason").and_then(Value::as_str) {
            Some("due") | None => format!("overdue commitment, was due {}, never confirmed as fulfilled", day("due_at")),
            Some(why) => format!("cancelled commitment ({why}), was due {}, not fulfilled", day("due_at")),
        },
    })
}

/// Whether an expired commitment is still listed in a recall: one that ran past its due date
/// (not one its connector cancelled), for [`OVERDUE_RECALL_DAYS`] after it expired. A
/// proposal no reviewer had accepted is not: it was never a promise (GOV-08).
pub fn overdue_in_recall(m: &Memory, now: DateTime<Utc>) -> bool {
    state(m) == Some(CommitmentState::Expired)
        && of(m).is_some_and(|c| {
            c.get("expired_reason").and_then(Value::as_str) == Some("due")
                && c.get("unaccepted") != Some(&Value::Bool(true))
                && time_in(c, "expired_at").is_some_and(|t| now - t <= chrono::Duration::days(OVERDUE_RECALL_DAYS))
        })
}

/// A promise that is not (or not yet) known to be done: open, or expired. Recall never takes
/// one for a duplicate of another record, or the other way round.
pub fn is_unconfirmed(m: &Memory) -> bool {
    matches!(state(m), Some(CommitmentState::Open | CommitmentState::Expired))
}

/// What a connector reported about a commitment that still waited for a reviewer: the object
/// and when. It is fulfilled with this when a reviewer accepts it.
pub fn confirmation(m: &Memory) -> Option<(Value, DateTime<Utc>)> {
    let c = of(m)?;
    Some((c.get("confirmed_by")?.clone(), time_in(c, "confirmed_at")?))
}

/// When the promise was made: the record's creation, or, for a reviewer's rewording, that of
/// the record it replaces (`metadata.commitment.promised_at`, the server's). Another wording
/// changes neither which account can confirm the promise nor what can have fulfilled it.
pub fn promised_at(m: &Memory) -> DateTime<Utc> {
    of(m).and_then(|c| time_in(c, "promised_at")).unwrap_or(m.created_at)
}

/// Whether two records are one promise in other words, so that what was confirmed of one may
/// be said of the other: about the same object, or both about none, and due at the same time.
/// `a` may be a record the injection screen stopped before it got a due date.
pub fn same_promise(a: &Memory, b: &Memory) -> bool {
    reference(a) == reference(b) && due_at(a).is_none_or(|due| Some(due) == due_at(b))
}

/// Whether two commitments name different outside objects: then they are different promises,
/// however alike their words. One that names none may be the same as any.
pub fn other_object(a: &Memory, b: &Memory) -> bool {
    matches!((reference(a), reference(b)), (Some(a), Some(b)) if a != b)
}

/// Whether two commitments state different due dates (or name different objects): neither is
/// a duplicate of the other.
pub fn other_terms(a: &Memory, b: &Memory) -> bool {
    other_object(a, b) || matches!((due_at(a), due_at(b)), (Some(a), Some(b)) if a != b)
}

/// What a commitment written with `metadata` (after [`clean`]) promises beside its words, as
/// one text for the deduplication key: its due date (else `valid_to`, which becomes it under
/// the hold) and the object it names. The same sentence about another ticket, or due at
/// another time, is another promise. `None` when it states neither: words alone are its key.
pub fn terms(metadata: &Value, valid_to: Option<DateTime<Utc>>) -> Option<String> {
    let c = metadata.get("commitment");
    let due = c.and_then(|c| time_in(c, "due_at")).or(valid_to).map(stamp);
    let of = c.and_then(|c| c.get("ref")).and_then(CommitmentRef::parse).map(|r| format!("{}:{}:{}", r.provider, r.object, r.id));
    (due.is_some() || of.is_some()).then(|| format!("due\u{1f}{}\u{1f}ref\u{1f}{}", due.unwrap_or_default(), of.unwrap_or_default()))
}

/// Where a record stands in the order of [`crate::Store::commitments`] (due date, then id):
/// the `after` of the next page.
pub fn position(m: &Memory) -> (String, Uuid) {
    (of(m).and_then(|c| c.get("due_at")).and_then(Value::as_str).unwrap_or_default().to_string(), m.id)
}

/// Whether an open commitment still waits for a reviewer (an untrusted source, a proposal
/// under review admission): it is not recalled until a reviewer accepts it.
pub fn waits_for_review(m: &Memory) -> bool {
    under_review(&m.metadata)
}

fn under_review(metadata: &Value) -> bool {
    metadata.get("review") == Some(&Value::Bool(true))
}

/// What a writer's `metadata.commitment` may hold, checked for a request: an error names
/// what is wrong with `due_at` or `ref`. Keys that are the server's are not an error here;
/// [`clean`] drops them.
pub fn check(metadata: &Value) -> anyhow::Result<()> {
    let Some(c) = metadata.get("commitment") else { return Ok(()) };
    if !c.is_object() {
        return Err(error::invalid("metadata.commitment is an object with due_at and ref; it is not one"));
    }
    if c.get("due_at").is_some_and(|d| !d.is_null()) && time_in(c, "due_at").is_none() {
        return Err(error::invalid("metadata.commitment.due_at is an RFC 3339 time, for example 2027-01-15T17:00:00Z; it could not be read as one"));
    }
    if c.get("ref").is_some_and(|r| !r.is_null() && CommitmentRef::parse(r).is_none()) {
        return Err(error::invalid(
            "metadata.commitment.ref names the outside object that settles the commitment: { provider, object, id } or \"provider:object:id\" (identifiers without spaces); it could not be read as one",
        ));
    }
    Ok(())
}

/// Reduce `metadata.commitment` of a write to what a writer may state: `due_at` (normalised)
/// and `ref`. Everything else (`held`, `fulfilled_at`, `fulfilled_by`, `expired_at`, ...)
/// is the server's and is dropped, so no write, revision or extracted fact can say of itself
/// that it was confirmed. What cannot be read is dropped too.
pub fn clean(metadata: &mut Value) {
    let Some(o) = metadata.as_object_mut() else { return };
    let Some(given) = o.remove("commitment") else { return };
    let mut kept = serde_json::Map::new();
    if let Some(t) = time_in(&given, "due_at") {
        kept.insert("due_at".into(), json!(stamp(t)));
    }
    if let Some(r) = given.get("ref").and_then(CommitmentRef::parse) {
        kept.insert("ref".into(), json!(r));
    }
    if !kept.is_empty() {
        o.insert("commitment".into(), Value::Object(kept));
    }
}

/// The gate's decision for a commitment under `hold_until_fulfilled`: a candidate with a due
/// date, whoever wrote it and whatever the statement gate read it as. `review` says that it
/// also waits for a reviewer (GOV-08, GOV-10), who accepts or rejects it as a promise.
///
/// The due date is the writer's (`metadata.commitment.due_at`), else the write's `valid_to`,
/// else the record's creation plus the policy's `default_due_days`. `valid_to` and
/// `expires_at` are cleared: the module's note says why neither carries the due date.
pub fn hold(m: &mut Memory, rules: &CommitmentRules, review: bool) {
    clean(&mut m.metadata);
    let due = due_at(m).or(m.valid_to).unwrap_or(m.created_at + chrono::Duration::days(rules.default_due_days.max(1) as i64));
    let mut c = of(m).and_then(Value::as_object).cloned().unwrap_or_default();
    c.insert("held".into(), json!(true));
    c.insert("due_at".into(), json!(stamp(due)));
    if let Some(o) = m.metadata.as_object_mut() {
        // Marks under which something else would commit it: a repeated signal, a counted
        // correction, a plan confirmed by an event.
        for k in ["signals", "counted", "signal", "correction"] {
            o.remove(k);
        }
        o.insert("commitment".into(), Value::Object(c));
        o.insert("held".into(), json!(HELD));
        if review {
            o.insert("review".into(), json!(true));
        } else {
            o.remove("review");
        }
    }
    m.valid_to = None;
    m.expires_at = None;
    m.status = MemoryStatus::Candidate;
}

/// One change of a held commitment, applied by [`crate::Store::commitments_apply`] together
/// with its audit event, or not at all.
#[derive(Debug, Clone)]
pub struct CommitmentChange {
    pub id: Uuid,
    /// The status the change was planned on.
    pub from: MemoryStatus,
    pub to: MemoryStatus,
    /// The record's labels when the change was planned and authorized: under other labels it
    /// may be another's to change.
    pub labels: Vec<String>,
    /// `metadata.commitment` as it was read when the change was planned. The store compares
    /// it with the record inside the transaction that writes: a record that was settled,
    /// expired or accepted in between is left as it is.
    pub expect: Value,
    /// `metadata.commitment` after the change.
    pub commitment: Value,
    /// Whether the record waited for a reviewer when the change was planned. Compared like
    /// `expect`: a reviewer's acceptance changes nothing else, and decides what a
    /// confirmation or a passed due date means.
    pub expect_review: bool,
    /// The record no longer waits for a reviewer (`metadata.review` is removed).
    pub accept: bool,
    /// All or none: made only if every change of the same call that is marked so still
    /// applies (a reworded promise and the one it replaces).
    pub together: bool,
    pub audit: AuditEntry,
}

impl CommitmentChange {
    /// Whether the change still applies to the record as it is stored now.
    pub fn applies(&self, kind: MemoryKind, status: MemoryStatus, labels: &[String], metadata: &Value) -> bool {
        let as_planned = metadata.get("commitment").unwrap_or(&Value::Null) == &self.expect && under_review(metadata) == self.expect_review && labels == self.labels;
        kind == MemoryKind::Commitment && status == self.from && as_planned && (self.from == self.to || self.from.can_become(self.to))
    }

    /// The record's metadata after the change.
    pub fn metadata(&self, mut metadata: Value) -> Value {
        if let Some(o) = metadata.as_object_mut() {
            if !self.commitment.is_null() {
                o.insert("commitment".into(), self.commitment.clone());
            }
            if self.accept {
                o.remove("review");
            }
            if self.to != MemoryStatus::Candidate {
                // No longer held back by anything.
                o.remove("held");
                o.remove("review");
            }
        }
        metadata
    }
}

/// Which held commitments to read ([`crate::Store::commitments`]): every condition given
/// must hold. Soonest due first.
#[derive(Debug, Clone, Default)]
pub struct CommitmentQuery {
    pub tenant: String,
    pub subject: Option<String>,
    pub statuses: Vec<MemoryStatus>,
    /// `metadata.commitment.ref` is this object.
    pub reference: Option<CommitmentRef>,
    /// `metadata.commitment.fulfilled_by` is this object.
    pub fulfilled_by: Option<CommitmentRef>,
    /// No `metadata.commitment.ref` at all.
    pub unlinked: bool,
    /// Due before this time.
    pub due_before: Option<DateTime<Utc>>,
    /// Of the expired records only those a recall may still list ([`overdue_in_recall`]):
    /// expired as due at or after this time, and accepted. Records of other statuses are not
    /// narrowed by it.
    pub overdue_since: Option<DateTime<Utc>>,
    /// Whose event time is in this `[start, end)` range.
    pub occurred: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// Only what comes after this [`position`] in the order: the next page.
    pub after: Option<(String, Uuid)>,
    pub limit: usize,
}

/// A sync's lease on its provider: a change made for a connector event is written only while
/// the provider's row still carries it, checked in the transaction that writes (TPL-07).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFence {
    pub provider: String,
    pub lease: DateTime<Utc>,
}

/// What a connector reports about one outside object, for the commitments that name it.
#[derive(Debug, Clone)]
pub struct SettleRequest {
    pub reference: CommitmentRef,
    /// The subject the object itself stands for, when it has one: open commitments written
    /// in that subject without a `ref` are about this object and are settled with it.
    pub own_subject: Option<String>,
    /// The subject the object's facts are kept in (its owner's): where a reopening is noted.
    pub home_subject: String,
    /// The settling state the object is in now; `None` when it is in none (still open, or
    /// open again).
    pub settlement: Option<Settlement>,
    /// Why, for a cancellation (`deleted`).
    pub reason: Option<String>,
    /// Only commitments promised since then ([`promised_at`]): when the connector was added.
    /// A `ref` names a connector by its name, and the name may have been another account's
    /// before.
    pub since: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SettleReport {
    pub fulfilled: u64,
    pub cancelled: u64,
    /// Fulfilled commitments whose object is open again: noted, not reverted.
    pub reopened: u64,
    /// Commitments that wait for a reviewer: the confirmation is kept on the record, and
    /// fulfils it when the reviewer accepts it.
    pub kept: u64,
    /// Commitments that name the object and were left alone: the one who settles may not
    /// write in their subject.
    pub refused: u64,
    /// Commitments that changed between the read and the write: nothing was written on them.
    pub lost: u64,
}

impl std::ops::AddAssign for SettleReport {
    /// The counts of a further round: what was written adds up; what was refused or lost is
    /// what the last round found.
    fn add_assign(&mut self, next: SettleReport) {
        self.fulfilled += next.fulfilled;
        self.cancelled += next.cancelled;
        self.reopened += next.reopened;
        self.kept += next.kept;
        self.refused = next.refused;
        self.lost = next.lost;
    }
}

impl SettleReport {
    /// The counts of a further batch of the same round: all of them add up.
    pub(crate) fn add_batch(&mut self, b: SettleReport) {
        let (refused, lost) = (self.refused + b.refused, self.lost + b.lost);
        *self += b;
        (self.refused, self.lost) = (refused, lost);
    }

    pub fn changed(&self) -> u64 {
        self.fulfilled + self.cancelled + self.reopened
    }

    /// Count one written change by its audit action.
    fn count(&mut self, action: &str) {
        match action {
            "commitment.fulfil" => self.fulfilled += 1,
            "commitment.expire" => self.cancelled += 1,
            "commitment.reopen" => self.reopened += 1,
            "commitment.confirm" => self.kept += 1,
            _ => {}
        }
    }
}

/// Whether `m` is a reviewer's wording (`metadata.rephrased_from`) that no review has put in
/// use: written, but not yet in the place of the reviewed record, or never, when that review
/// was refused or cut off. The mark that it is in use (`metadata.commitment.adopted_at`) is set
/// by the change that puts it there and by a reviewer who accepts the wording itself. That the
/// reviewed record is `rejected` says nothing: another review may have rejected it, or
/// replaced it with another wording.
pub fn is_unadopted(m: &Memory) -> bool {
    let id = m.id.to_string();
    m.metadata.get("rephrased_from").and_then(Value::as_str).is_some_and(|from| from != id) && of(m).is_none_or(|c| c.get("adopted_at").is_none())
}

fn with(c: &Value, add: Value) -> Value {
    let mut out = c.as_object().cloned().unwrap_or_default();
    for (k, v) in add.as_object().cloned().unwrap_or_default() {
        out.insert(k, v);
    }
    Value::Object(out)
}

fn change(m: &Memory, to: MemoryStatus, add: Value, accept: bool, by: &str, action: &str, detail: Value) -> CommitmentChange {
    let expect = of(m).cloned().unwrap_or(Value::Null);
    CommitmentChange {
        id: m.id,
        from: m.status,
        to,
        commitment: with(&expect, add),
        expect,
        expect_review: under_review(&m.metadata),
        labels: m.labels.clone(),
        accept,
        together: false,
        audit: AuditEntry { actor: by.into(), action: action.into(), subject: Some(m.subject.clone()), memory_id: Some(m.id), detail },
    }
}

/// An open commitment confirmed: `committed`, with when and by what.
pub fn fulfil(m: &Memory, by: &str, confirmed_by: Value, at: DateTime<Utc>) -> CommitmentChange {
    let add = json!({ "fulfilled_at": stamp(at), "fulfilled_by": confirmed_by });
    let detail = json!({ "fulfilled_by": confirmed_by, "fulfilled_at": stamp(at), "due_at": of(m).and_then(|c| c.get("due_at")) });
    change(m, MemoryStatus::Committed, add, false, by, "commitment.fulfil", detail)
}

/// An open commitment that will not be confirmed: `expired`, with the reason (`due`, or what
/// a connector reported).
pub fn expire(m: &Memory, by: &str, reason: &str, cancelled_by: Option<Value>, at: DateTime<Utc>) -> CommitmentChange {
    let mut add = json!({ "expired_at": stamp(at), "expired_reason": reason });
    if waits_for_review(m) || is_unadopted(m) {
        // The mark `review` goes with the status: that nobody accepted it is kept here.
        add["unaccepted"] = json!(true);
    }
    let mut detail = json!({ "reason": reason, "expired_at": stamp(at), "due_at": of(m).and_then(|c| c.get("due_at")) });
    if let Some(c) = cancelled_by {
        add["cancelled_by"] = c.clone();
        detail["cancelled_by"] = c;
    }
    change(m, MemoryStatus::Expired, add, false, by, "commitment.expire", detail)
}

/// A connector confirmed a commitment no reviewer has accepted yet: it stays a candidate that
/// waits for its reviewer, with the confirmation on it ([`confirmation`]).
pub fn keep_confirmation(m: &Memory, by: &str, object: Value, at: DateTime<Utc>) -> CommitmentChange {
    let add = json!({ "confirmed_at": stamp(at), "confirmed_by": object });
    let detail = json!({ "confirmed_by": object, "confirmed_at": stamp(at), "waits_for": "review" });
    change(m, MemoryStatus::Candidate, add, false, by, "commitment.confirm", detail)
}

/// The object that confirmed a waiting commitment is open again: the confirmation is gone.
pub fn drop_confirmation(m: &Memory, by: &str, object: &CommitmentRef) -> CommitmentChange {
    let mut c = change(m, MemoryStatus::Candidate, json!({}), false, by, "commitment.unconfirm", json!({ "object": object }));
    if let Some(o) = c.commitment.as_object_mut() {
        o.remove("confirmed_at");
        o.remove("confirmed_by");
    }
    c
}

/// A fulfilled commitment whose object is open again: it stays fulfilled, and says so.
pub fn reopened(m: &Memory, by: &str, object: &CommitmentRef, at: DateTime<Utc>) -> CommitmentChange {
    change(m, MemoryStatus::Committed, json!({ "reopened_at": stamp(at) }), false, by, "commitment.reopen", json!({ "object": object, "reopened_at": stamp(at) }))
}

/// A reviewer accepts an open commitment that waited for one: it stays open, and is recalled.
pub fn accept(m: &Memory, by: &str) -> CommitmentChange {
    change(m, MemoryStatus::Candidate, json!({}), true, by, "commitment.accept", json!({ "due_at": of(m).and_then(|c| c.get("due_at")) }))
}

/// A reviewer's new wording that did not take the place of the record under review is taken
/// back, only as it was when the review looked at it.
pub fn withdraw(m: &Memory, by: &str, reason: &str) -> CommitmentChange {
    change(m, MemoryStatus::Rejected, json!({}), false, by, "memory.reject", json!({ "reason": reason }))
}

/// Whether a promise was made after what a report calls done. That is not the promise kept: a
/// page applied a second time, or late, does not reach what was recorded since. Whole
/// seconds, as outside systems count them. A deletion ends a promise whenever it was made.
fn promised_after(m: &Memory, s: &Settlement, now: DateTime<Utc>) -> bool {
    s.outcome == Outcome::Fulfilled && promised_at(m).timestamp() > s.at.filter(|t| *t <= now).unwrap_or(now).timestamp()
}

/// What a report about an outside object changes on one commitment linked to it, if anything.
fn settling(m: &Memory, req: &SettleRequest, by: &str, now: DateTime<Utc>) -> Option<CommitmentChange> {
    let object = json!(req.reference);
    let confirmed_by_it = || confirmation(m).is_some_and(|(by, _)| by == object);
    match (state(m)?, req.settlement) {
        (CommitmentState::Open, Some(s)) => {
            // Never later than now: a confirmation is not dated into the future.
            let at = s.at.filter(|t| *t <= now).unwrap_or(now);
            match s.outcome {
                _ if promised_after(m, &s, now) => None,
                Outcome::Fulfilled if waits_for_review(m) => (!confirmed_by_it()).then(|| keep_confirmation(m, by, object.clone(), at)),
                Outcome::Fulfilled => Some(fulfil(m, by, object, at)),
                Outcome::Cancelled => Some(expire(m, by, req.reason.as_deref().unwrap_or("cancelled"), Some(object), at)),
            }
        }
        (CommitmentState::Fulfilled, None) => {
            let by_it = of(m).is_some_and(|c| c.get("fulfilled_by") == Some(&object) && c.get("reopened_at").is_none());
            by_it.then(|| reopened(m, by, &req.reference, now))
        }
        (CommitmentState::Open, None) => confirmed_by_it().then(|| drop_confirmation(m, by, &req.reference)),
        _ => None,
    }
}

/// What a reviewer's acceptance makes of a commitment that waited for one: an open promise,
/// or, when its connector confirmed it while it waited, a fulfilled one.
fn accepted(m: &Memory, confirmed: Option<(Value, DateTime<Utc>)>, by: &str) -> CommitmentChange {
    adopting(
        m,
        match confirmed {
            Some((object, at)) => fulfil(m, by, object, at),
            None => accept(m, by),
        },
    )
}

/// A reviewer's decision for `m` also puts it in use, when it is a wording that was not yet
/// ([`is_unadopted`]).
fn adopting(m: &Memory, mut c: CommitmentChange) -> CommitmentChange {
    if is_unadopted(m) {
        c.commitment = with(&c.commitment, json!({ "adopted_at": stamp(Utc::now()) }));
    }
    c
}

/// A reviewer's rewording: `new` takes the place of `old`, which is rejected with a pointer to
/// it. The two changes are made together or not at all, so a confirmation that reached or
/// left `old` in the meantime is neither lost nor carried over: the review is refused and
/// made again on what is there then.
///
/// The two are one promise, made when the earlier of them was: `new` may be a record that
/// was there before, promised later than `old`, and what fulfilled the promise in between
/// must still count.
pub fn reword(old: &Memory, new: &Memory, by: &str, detail: Value) -> Vec<CommitmentChange> {
    let made = promised_at(old).min(promised_at(new));
    let confirmed = confirmation(old).filter(|_| waits_for_review(old));
    // `new` is always among the changes, also when nothing but its place is new: the store then
    // compares its labels with those the review was made for, in the same transaction.
    let mut taken = if new.status == MemoryStatus::Candidate && (confirmed.is_some() || waits_for_review(new)) {
        accepted(new, confirmed.or_else(|| confirmation(new)), by)
    } else {
        adopting(new, change(new, new.status, json!({}), false, by, "commitment.reword", json!({ "replaces": old.id, "promised_at": made.to_rfc3339() })))
    };
    if new.status == MemoryStatus::Candidate && made < promised_at(new) {
        taken.commitment = with(&taken.commitment, json!({ "promised_at": made.to_rfc3339() }));
    }
    let mut changes = vec![taken];
    let mut retired = change(old, MemoryStatus::Rejected, json!({}), false, by, "memory.rephrase", detail);
    if of(old).is_none() {
        retired.commitment = Value::Null;
    }
    changes.push(retired);
    for c in &mut changes {
        c.together = true;
    }
    changes
}

impl crate::Engine {
    /// Apply what a connector reported about one outside object (TR-TPL-05), as `by`: any
    /// provider, any kind of object.
    ///
    /// - `Fulfilled`: the open commitments that name the object (`metadata.commitment.ref`),
    ///   and those written without a `ref` in the object's own subject, are committed, with
    ///   the object in `fulfilled_by`. One that still waits for a reviewer is not: what a
    ///   connector confirms is that the thing was done, not that the promise was ours to
    ///   make. The confirmation is kept on it, and fulfils it once a reviewer accepts it.
    /// - `Cancelled`: the same commitments expire, with the reason.
    /// - No settlement (the object is open): a commitment this object fulfilled earlier, kept
    ///   in the object's home subject, gets `reopened_at`. It stays fulfilled: the record says
    ///   what was confirmed when, the lifecycle has no way back from `committed` to
    ///   `candidate`, and what is promised after a reopening is a new commitment. A
    ///   confirmation kept for a reviewer is dropped: it no longer holds.
    ///
    /// `found` is what [`Self::commitments_linked`] read, `allowed` those of them the one who
    /// settles may change (the caller asked the authorizer, which audits a refusal): the
    /// others are not touched and are counted. The changes are written [`SETTLE_BATCH`] to a
    /// store transaction, with one audit event each, only while `fence` holds. Applying the
    /// same report again (after a failure between two batches, too) changes only what is
    /// left: what was settled is no longer open. A commitment that changed after it was read
    /// (a reviewer accepted or reworded it, an administrator relabelled it) is left as it is
    /// and counted in `lost`: the caller reads and authorizes again, and applies the report
    /// once more ([`crate::caller::Caller::commitments_settle`]).
    pub async fn commitments_settle(
        &self,
        tenant: &str,
        req: &SettleRequest,
        by: &str,
        fence: Option<&ProviderFence>,
        allowed: &[Uuid],
        found: &[Memory],
    ) -> anyhow::Result<SettleReport> {
        let mut report = SettleReport { refused: found.iter().filter(|m| !allowed.contains(&m.id)).count() as u64, ..Default::default() };
        let now = Utc::now();
        let changes: Vec<CommitmentChange> = found.iter().filter(|m| allowed.contains(&m.id)).filter_map(|m| settling(m, req, by, now)).collect();
        for batch in changes.chunks(SETTLE_BATCH) {
            let done = self.store.commitments_apply(tenant, batch, fence).await?;
            for c in batch {
                if done.contains(&c.id) {
                    report.count(&c.audit.action);
                } else {
                    report.lost += 1;
                }
            }
        }
        if report.fulfilled + report.cancelled > 0 {
            // A session cache may hold nothing of these, but recall's own caches are per
            // subject: what was open is no longer.
            self.working.clear();
        }
        Ok(report)
    }

    /// The commitments a report about an outside object concerns: what [`Self::commitments_settle`]
    /// may change, before anyone is asked whether they may. Only what is stored:
    /// [`crate::caller::Caller::commitments_linked`] takes them out of the intake queue first.
    /// All of them, read in pages of
    /// [`SETTLE_BATCH`]: the sync goes on to the next event after this one, so what were left
    /// out here would stay open although its object is done.
    pub async fn commitments_linked(&self, tenant: &str, req: &SettleRequest) -> anyhow::Result<Vec<Memory>> {
        let mut found: Vec<Memory> = vec![];
        let q = |statuses: &[MemoryStatus]| CommitmentQuery { tenant: tenant.to_string(), statuses: statuses.to_vec(), ..Default::default() };
        let own = req.own_subject.as_ref().map(|own| CommitmentQuery { subject: Some(own.clone()), unlinked: true, ..q(&[MemoryStatus::Candidate]) });
        let named = CommitmentQuery { reference: Some(req.reference.clone()), ..q(&[MemoryStatus::Candidate]) };
        if req.settlement.is_some() {
            found.extend(self.commitments_all(named).await?);
            if let Some(own) = own {
                found.extend(self.commitments_all(own).await?);
            }
        } else {
            let done = CommitmentQuery { subject: Some(req.home_subject.clone()), fulfilled_by: Some(req.reference.clone()), ..q(&[MemoryStatus::Committed]) };
            found.extend(self.commitments_all(done).await?.into_iter().filter(|m| of(m).is_some_and(|c| c.get("reopened_at").is_none())));
            // Confirmed by this object while they waited for a reviewer.
            for q in std::iter::once(named).chain(own) {
                found.extend(self.commitments_all(q).await?.into_iter().filter(|m| confirmation(m).is_some()));
            }
        }
        let concerned = |m: &Memory| is_held(m) && req.since.is_none_or(|t| promised_at(m) >= t);
        let mut seen = std::collections::HashSet::new();
        found.retain(|m| concerned(m) && seen.insert(m.id));
        // A reviewer's wording that is not in use is no promise: the reviewed record is, and is
        // the one to settle. Settled too, the wording could not be taken back when the review is
        // refused, and one promise would be fulfilled twice. It is read again, after all of the
        // pages: put in use between two of them, it is settled here, since the record it
        // replaced may have been gone when its page was read. Put in use after this, it is found
        // when the change planned on that record does not apply and the report is planned again.
        let mut own = vec![];
        for m in found {
            if !is_unadopted(&m) {
                own.push(m);
            } else if let Some(now) = self.store.get(tenant, m.id).await?.filter(|now| !is_unadopted(now) && concerned(now)) {
                own.push(now);
            }
        }
        Ok(own)
    }

    /// The commitments a report about an outside object concerns that are still in the intake
    /// queue: accepted, and not stored yet. Not those it would not change anyway, promised
    /// before `since` or after what it reports.
    pub(crate) async fn commitments_queued(&self, tenant: &str, req: &SettleRequest) -> anyhow::Result<Vec<Memory>> {
        let Some(settlement) = req.settlement else { return Ok(vec![]) };
        let mut queued = self.intake.pending_commitments(tenant, &req.reference, req.own_subject.as_deref()).await?;
        queued.retain(|m| req.since.is_none_or(|t| promised_at(m) >= t) && !promised_after(m, &settlement, Utc::now()));
        Ok(queued)
    }

    /// Take these queued commitments through the pipeline, or wait until a worker has. When
    /// that takes longer than `intake.wait_timeout_ms` it is an error, and the sync applies the
    /// report again; a proposal that keeps failing is set aside after `intake.max_attempts`,
    /// so it holds a sync back only that long.
    pub(crate) async fn commitments_store(&self, tenant: &str, queued: &[Memory]) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(self.cfg.intake.wait_timeout_ms);
        for m in queued {
            let Some(proposal) = self.intake.pending_proposal(tenant, m.id).await? else { continue };
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if !self.settle(tenant, &m.subject, proposal, left).await? {
                return Err(error::unavailable(format!("commitment {} is still in the intake queue: what was reported about its object is applied again later", m.id)));
            }
        }
        Ok(())
    }

    /// Everything a query matches, page by page.
    async fn commitments_all(&self, mut q: CommitmentQuery) -> anyhow::Result<Vec<Memory>> {
        q.limit = SETTLE_BATCH;
        let mut all = vec![];
        loop {
            let page = self.store.commitments(&q).await?;
            q.after = page.last().map(position);
            let last = page.len() < q.limit;
            all.extend(page);
            if last {
                return Ok(all);
            }
        }
    }

    /// Expire the tenant's held commitments whose due date passed without a confirmation
    /// (TR-TPL-05): `expired`, with `expired_at` and the reason `due`, one `commitment.expire`
    /// event each, all in one store transaction. At most `limit` a call, soonest due first;
    /// the next call goes on with what is left. A record's own mark and due date
    /// decide, not the policy of the moment: a commitment held under a policy that was
    /// replaced since still ends.
    pub async fn commitments_expire_due(&self, tenant: &str, now: DateTime<Utc>, limit: usize) -> anyhow::Result<u64> {
        let q = CommitmentQuery { tenant: tenant.to_string(), statuses: vec![MemoryStatus::Candidate], due_before: Some(now), limit: limit.max(1), ..Default::default() };
        let due = self.store.commitments(&q).await?;
        let changes: Vec<CommitmentChange> =
            due.iter().filter(|m| state(m) == Some(CommitmentState::Open) && due_at(m).is_some_and(|d| d < now)).map(|m| expire(m, "system", "due", None, now)).collect();
        if changes.is_empty() {
            return Ok(0);
        }
        let done = self.store.commitments_apply(tenant, &changes, None).await?;
        if !done.is_empty() {
            self.working.clear();
        }
        Ok(done.len() as u64)
    }

    /// A reviewer's approval of a held commitment (`POST /v1/review`, action `commit`).
    ///
    /// - One that waits for a reviewer is accepted as a promise: it stays an open commitment
    ///   and is recalled as one from now on. If its connector confirmed it while it waited
    ///   ([`confirmation`]), accepting it fulfils it, with that confirmation.
    /// - So is a wording of a review that was cut off ([`is_unadopted`]): it is in use as a
    ///   promise of its own from then on.
    /// - One that is open already is fulfilled only where the policy allows a person to say
    ///   so (`types.commitment.manual_fulfilment`); otherwise the approval is refused, with
    ///   a `commitment.refuse` event: its connector confirms it.
    pub(crate) async fn commitment_approve(&self, tenant: &str, m: &Memory, by: &str) -> anyhow::Result<MemoryStatus> {
        let policy = self.policy_for(tenant).await?;
        let manual = policy.of(MemoryKind::Commitment).commitments.as_ref().is_some_and(|r| r.manual_fulfilment);
        let (change, status) = if waits_for_review(m) || is_unadopted(m) {
            let c = accepted(m, confirmation(m), by);
            let to = c.to;
            (c, to)
        } else if manual {
            (fulfil(m, by, json!({ "reviewer": by }), Utc::now()), MemoryStatus::Committed)
        } else {
            self.store.audit(by, "commitment.refuse", tenant, Some(&m.subject), Some(m.id), json!({ "reason": "manual_fulfilment", "action": "commit" })).await?;
            return Err(error::conflict(format!(
                "memory {} is an open commitment: it is fulfilled when the connector of its ticket confirms it, not by a reviewer (types.commitment.manual_fulfilment is off); reject it if it was a mistake",
                m.id
            )));
        };
        if self.store.commitments_apply(tenant, &[change], None).await?.is_empty() {
            return Err(error::conflict(format!("memory {} changed while it was reviewed; read it again", m.id)));
        }
        self.working.clear();
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(metadata: Value) -> Memory {
        let now = Utc::now();
        Memory {
            id: Uuid::now_v7(),
            tenant: "t".into(),
            subject: "customer:1".into(),
            kind: MemoryKind::Commitment,
            status: MemoryStatus::Committed,
            content: "We will refund the March invoice.".into(),
            session_id: None,
            turn_ref: None,
            occurred_at: None,
            valid_from: now,
            valid_to: None,
            supersedes: None,
            labels: vec![],
            tags: vec![],
            source: "api".into(),
            confidence: 1.0,
            metadata,
            created_at: now,
            expires_at: Some(now),
            scope: Default::default(),
            provenance: Default::default(),
            language: None,
            stale_since: None,
        }
    }

    const RULES: CommitmentRules = CommitmentRules { default_due_days: 14, manual_fulfilment: false };

    #[test]
    fn a_write_cannot_say_of_itself_that_it_was_confirmed() {
        let mut metadata = json!({
            "commitment": { "held": true, "due_at": "2027-01-15T18:00:00+01:00", "ref": "zendesk:ticket:3301", "fulfilled_at": "2026-01-01T00:00:00Z",
                            "fulfilled_by": { "provider": "zendesk", "object": "ticket", "id": "1" }, "expired_at": "2026-01-01T00:00:00Z" },
            "other": 1
        });
        clean(&mut metadata);
        assert_eq!(metadata, json!({ "commitment": { "due_at": "2027-01-15T17:00:00Z", "ref": { "provider": "zendesk", "object": "ticket", "id": "3301" } }, "other": 1 }));
        // Nothing readable: the key goes.
        let mut metadata = json!({ "commitment": { "fulfilled_at": "2026-01-01T00:00:00Z", "due_at": "soon", "ref": "a b" } });
        clean(&mut metadata);
        assert_eq!(metadata, json!({}));
        assert!(check(&json!({ "commitment": { "due_at": "soon" } })).is_err());
        assert!(check(&json!({ "commitment": { "ref": { "provider": "Zendesk", "object": "ticket", "id": "1" } } })).is_err());
        assert!(check(&json!({ "commitment": "x" })).is_err());
        assert!(check(&json!({ "commitment": { "due_at": "2027-01-15T17:00:00Z", "ref": { "provider": "zendesk", "object": "ticket", "id": 3301 } } })).is_ok());
    }

    #[test]
    fn a_held_commitment_is_a_candidate_with_a_due_date_and_no_other_way_to_commit() {
        let mut m = record(json!({ "commitment": { "fulfilled_at": "2026-01-01T00:00:00Z" }, "signal": true, "signals": 3, "counted": "correction", "review": true }));
        m.valid_to = Some(m.created_at + chrono::Duration::days(3));
        hold(&mut m, &RULES, false);
        assert_eq!((m.status, m.valid_to, m.expires_at), (MemoryStatus::Candidate, None, None));
        assert_eq!(due_at(&m), DateTime::parse_from_rfc3339(&stamp(m.created_at + chrono::Duration::days(3))).ok().map(|t| t.with_timezone(&Utc)));
        assert_eq!(m.metadata["held"], HELD);
        for gone in ["signal", "signals", "counted", "review"] {
            assert!(m.metadata.get(gone).is_none(), "{gone}");
        }
        assert!(of(&m).unwrap().get("fulfilled_at").is_none());
        assert_eq!(state(&m), Some(CommitmentState::Open));
        // The default, and a reviewer first.
        let mut m = record(json!({}));
        hold(&mut m, &RULES, true);
        assert_eq!(due_at(&m).map(stamp), Some(stamp(m.created_at + chrono::Duration::days(14))));
        assert!(waits_for_review(&m));
    }

    #[test]
    fn only_a_confirmed_record_is_called_fulfilled() {
        // Committed without a confirmation, or with one it gave itself outside this module.
        let plain = record(json!({}));
        assert_eq!(state(&plain), None);
        let unconfirmed = record(json!({ "commitment": { "held": true, "due_at": "2027-01-01T00:00:00Z" } }));
        assert_eq!(state(&unconfirmed), None);
        let mut other_kind = record(json!({ "commitment": { "held": true, "fulfilled_at": "2026-01-01T00:00:00Z" } }));
        other_kind.kind = MemoryKind::Semantic;
        assert_eq!(state(&other_kind), None);
        let mut open = record(json!({}));
        hold(&mut open, &RULES, false);
        let object = CommitmentRef::new("zendesk", "ticket", "3301");
        let c = fulfil(&open, "agent:provider-zendesk", json!(object), Utc::now());
        assert!(c.applies(open.kind, open.status, &open.labels, &open.metadata));
        let mut done = open.clone();
        done.metadata = c.metadata(open.metadata.clone());
        done.status = c.to;
        assert_eq!(state(&done), Some(CommitmentState::Fulfilled));
        assert!(done.metadata.get("held").is_none());
        // The same change does not apply twice, nor to a record that moved on.
        assert!(!c.applies(done.kind, done.status, &done.labels, &done.metadata));
        let x = expire(&open, "system", "due", None, Utc::now());
        assert!(!x.applies(done.kind, done.status, &done.labels, &done.metadata) && x.applies(open.kind, open.status, &open.labels, &open.metadata));
        // A reopening keeps it fulfilled.
        let r = reopened(&done, "agent:provider-zendesk", &object, Utc::now());
        assert!(r.applies(done.kind, done.status, &done.labels, &done.metadata));
        done.metadata = r.metadata(done.metadata.clone());
        assert_eq!(state(&done), Some(CommitmentState::Fulfilled));
        assert!(of(&done).unwrap().get("reopened_at").is_some());
    }

    #[test]
    fn stamps_compare_as_text_the_way_they_compare_as_times() {
        let a = DateTime::parse_from_rfc3339("2026-12-31T23:59:59.900+00:00").unwrap().with_timezone(&Utc);
        let b = DateTime::parse_from_rfc3339("2027-01-01T01:00:00+02:00").unwrap().with_timezone(&Utc);
        assert!(a > b && stamp(a) > stamp(b), "{} {}", stamp(a), stamp(b));
        assert_eq!(stamp(b), "2026-12-31T23:00:00Z");
    }

    #[test]
    fn a_reference_is_identifiers_only() {
        assert_eq!(CommitmentRef::parse(&json!("zendesk:ticket:3301")), Some(CommitmentRef::new("zendesk", "ticket", "3301")));
        assert_eq!(CommitmentRef::parse(&json!({ "provider": "crm-eu", "object": "case", "id": "500:A" })), Some(CommitmentRef::new("crm-eu", "case", "500:A")));
        for bad in [json!("zendesk:ticket"), json!("zendesk::1"), json!({ "provider": "zendesk", "object": "ticket" }), json!(7), json!("zendesk:ticket:1 OR 1=1")] {
            assert_eq!(CommitmentRef::parse(&bad), None, "{bad}");
        }
    }
}
