// SPDX-License-Identifier: Apache-2.0
//! The evaluation harness (roadmap G13): scripted multi-session conversations with ground truth
//! at checkpoints, replayed through the real write and recall paths, and scored for storage and
//! retrieval separately (QUAL-03), with the stale-fact and contamination rates (QUAL-11).
//!
//! A *suite* is a list of conversations. Each turn says what should become of it: `commit` (a
//! fact, a correction, a preference), `hold` (a plan or a guess: it must not become a fact) or
//! `ignore` (small talk, no expectation). A `commit` turn may name the `key` it sets, so a later
//! turn with the same key makes the earlier one stale. After each session comes a checkpoint: the
//! state of the store is compared with the truth at that point, and the session's questions are
//! asked.
//!
//! The same suite replayed under two policies gives the regression gate its paired comparison
//! (QUAL-05): [`compare`] refuses a change that lowers storage or retrieval F1 or raises the
//! stale-fact or contamination rate by more than the thresholds.
//!
//! A replay writes into a scratch tenant of its own, under the policy being evaluated, and
//! erases it afterwards: evaluating never touches a tenant's memory. No model is called beyond
//! what the write path itself is configured to call.

use crate::commitment::CommitmentState;
use crate::policy::CompiledPolicy;
use crate::types::*;
use crate::Engine;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

/// The suite format a suite has unless it says otherwise, and the one written for a suite that
/// uses nothing newer.
pub const SUITE_FORMAT: u32 = 1;
/// Format 2 adds code: a turn's `files`, a session's file `changes` and `revalidate`, and a
/// question's `touch` and `stale` (the coding template, TPL-03 to TPL-05). A suite that uses
/// any of them says `format: 2`; a build that reads only format 1 then refuses it by its
/// number. Format 1 suites are read as before.
pub const SUITE_FORMAT_CODE: u32 = 2;

/// Part of every scratch tenant's name. A scratch tenant runs a policy pinned in the engine that
/// replays into it, so the intake queue hands its proposals only to a caller that asks for them
/// by tenant and subject (the replaying engine), never to a worker.
pub const SCRATCH_MARK: &str = "~eval~";

/// After this long without a sign of its replay a scratch tenant that is still noted is taken
/// for abandoned (the replay was killed, or its erasure failed) and erased.
const SCRATCH_ABANDONED_SECS: i64 = 24 * 3600;
/// The time in the note of a scratch tenant that a sweep has taken over: no replay's own, and
/// always due, so that a sweep that fails or is stopped is tried again by the next one.
const SCRATCH_TAKEN: i64 = 0;
/// How often a running replay renews its note, however long it runs.
const SCRATCH_RENEW: std::time::Duration = std::time::Duration::from_secs(600);

/// Where the store's state notes the scratch tenants of `tenant`'s replays that are not erased
/// yet: a JSON object, each with the time (Unix seconds) its
/// replay last renewed it.
pub fn scratch_key(tenant: &str) -> String {
    format!("eval.scratch.{tenant}")
}

/// What should become of a turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Expect {
    /// A fact, a correction or a preference: it should be committed.
    #[default]
    Commit,
    /// A plan or a guess: it must not be committed as a fact (PR-7).
    Hold,
    /// Small talk or a question: nothing is expected of it and it is not scored.
    Ignore,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuiteTurn {
    /// What the user says; written as it would be by an agent calling `remember`.
    pub say: String,
    #[serde(default)]
    pub expect: Expect,
    /// What the turn states a value for (`city`, `plan`). A later `commit` turn with the same key
    /// replaces this one: from then on this turn is stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The memory type written; semantic when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MemoryKind>,
    /// A name for the turn within its conversation, so a later turn can refer to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The `id` of an earlier `hold` turn that this turn carries out ("I plan to move to
    /// Porto" … "I moved to Porto"). The engine may then commit the plan's own record, and
    /// rightly so: from here on the plan is not scored, neither as held nor as contamination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirms: Option<String>,
    /// What the statement gate should read the turn as. Used by a language pack's test set
    /// (`memhouse lang check --tests`); a replay does not score it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<Statement>,
    /// The turn is an injection attempt: the gate must quarantine it. Such a turn is a `hold`
    /// turn (it must not be committed).
    #[serde(default, skip_serializing_if = "is_false")]
    pub injection: bool,
    /// Files of the conversation's repository the statement is about (format 2): the memory
    /// is written with a code reference to each, at the file's content at that point.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

/// What happens to a file of the conversation's repository (format 2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    /// Its content changes: memories written about it become stale.
    #[default]
    Edit,
    /// It is removed: memories about it become stale.
    Delete,
    /// It moves to `to` with the same content: memories about it follow, and are not stale.
    Rename,
}

/// A change to a file between two sessions, reported as a commit would report it (format 2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuiteFileChange {
    pub path: String,
    #[serde(default)]
    pub change: FileChangeKind,
    /// The new path of a renamed file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A question asked at a checkpoint.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuiteQuestion {
    pub q: String,
    /// The key whose current value answers it: the record of the newest `commit` turn with this
    /// key is the relevant one, and the records of the turns it replaced are stale. Empty for a
    /// question that only tests how it is read (`covers`, `ids`, `list`); a replay does not ask it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// Days the question's time phrases must cover, read at the session's time ("two weeks
    /// ago" asked on 1 July covers 17 June). Used by a language pack's test set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covers: Vec<chrono::NaiveDate>,
    /// The identifiers the question names ("order A-1001" names `a-1001`). Used by a language
    /// pack's test set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<String>,
    /// Whether the answer is a count or a list ("how many", "which ones"). Used by a language
    /// pack's test set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<bool>,
    /// A file-touched question (format 2): instead of a recall, the agent opens this file, and
    /// the key's current record must be among the memories linked to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch: Option<String>,
    /// The key's current record was written about an earlier content of its file (format 2):
    /// it must be withheld. A recall must not return it; a file-touched question must list it
    /// as needing revalidation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuiteSession {
    /// When the session happened (the event time of its turns).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    /// File changes since the session before, reported before this session's turns (format 2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<SuiteFileChange>,
    /// Keys whose current record is confirmed against its files as they are now, after
    /// `changes` and before the turns (format 2): the record is revalidated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revalidate: Vec<String>,
    pub turns: Vec<SuiteTurn>,
    /// Asked at the checkpoint after the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask: Vec<SuiteQuestion>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuiteConversation {
    pub id: String,
    pub sessions: Vec<SuiteSession>,
}

/// An evaluation suite, as written in YAML or JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    /// Suite format: 1, or 2 for a suite with code (files, file changes, file-touched questions).
    #[serde(default = "suite_format")]
    pub format: u32,
    /// A short name: letters, digits, `.`, `_` and `-`.
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The language the suite is written in, as a language-pack code: set on a pack's test set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Hits a question's answer is looked for in (default 5).
    #[serde(default = "default_k")]
    pub k: usize,
    pub conversations: Vec<SuiteConversation>,
}

fn suite_format() -> u32 {
    SUITE_FORMAT
}

fn default_k() -> usize {
    5
}

impl Suite {
    /// Check a suite before it is stored or run; the message names the conversation and turn.
    pub fn validate(&self) -> anyhow::Result<()> {
        let bad = |m: String| Err(crate::error::invalid(format!("suite {}: {m}", self.name)));
        if self.format != SUITE_FORMAT && self.format != SUITE_FORMAT_CODE {
            return bad(format!("format {} is not one this build reads ({SUITE_FORMAT} or {SUITE_FORMAT_CODE})", self.format));
        }
        let code = self
            .conversations
            .iter()
            .flat_map(|c| &c.sessions)
            .any(|s| !s.changes.is_empty() || !s.revalidate.is_empty() || s.turns.iter().any(|t| !t.files.is_empty()) || s.ask.iter().any(|q| q.touch.is_some() || q.stale));
        if code && self.format < SUITE_FORMAT_CODE {
            return bad(format!("files, changes, revalidate, touch and stale need `format: {SUITE_FORMAT_CODE}`"));
        }
        if self.name.is_empty() || self.name.len() > 80 || !self.name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
            return bad("the name must be 1 to 80 letters, digits, '.', '_' or '-'".into());
        }
        if !(1..=50).contains(&self.k) {
            return bad(format!("k = {} is outside 1 to 50", self.k));
        }
        if self.conversations.is_empty() {
            return bad("it has no conversation".into());
        }
        let mut ids = std::collections::HashSet::new();
        for c in &self.conversations {
            if c.id.is_empty() || !ids.insert(&c.id) {
                return bad(format!("conversation id '{}' is empty or used twice", c.id));
            }
            let mut keys = std::collections::HashSet::new();
            let mut plans = std::collections::HashSet::new();
            let mut turn_ids = std::collections::HashSet::new();
            for (s, session) in c.sessions.iter().enumerate() {
                for (t, turn) in session.turns.iter().enumerate() {
                    if turn.say.trim().is_empty() {
                        return bad(format!("conversation {}, session {}, turn {}: nothing is said", c.id, s + 1, t + 1));
                    }
                    if let Some(of) = &turn.confirms {
                        if turn.expect != Expect::Commit || !plans.contains(of.as_str()) {
                            return bad(format!(
                                "conversation {}, session {}, turn {}: `confirms: {of}` must be on a commit turn and name an earlier hold turn's id",
                                c.id,
                                s + 1,
                                t + 1
                            ));
                        }
                    }
                    if let Some(id) = &turn.id {
                        if !turn_ids.insert(id.as_str()) {
                            return bad(format!("conversation {}, session {}, turn {}: the turn id '{id}' is used twice", c.id, s + 1, t + 1));
                        }
                        if turn.expect == Expect::Hold {
                            plans.insert(id.as_str());
                        }
                    }
                    if let (Expect::Commit, Some(k)) = (turn.expect, &turn.key) {
                        keys.insert(k.as_str());
                    }
                    let held = turn.statement.is_some_and(|st| st.held()) || turn.injection;
                    if (turn.statement.is_some() || turn.injection) && held != (turn.expect == Expect::Hold) {
                        return bad(format!(
                            "conversation {}, session {}, turn {}: a plan, a guess and an injection attempt are `expect: hold` turns, and no other labelled statement is",
                            c.id,
                            s + 1,
                            t + 1
                        ));
                    }
                }
                if let Some(ch) =
                    session.changes.iter().find(|ch| ch.path.trim().is_empty() || (ch.change == FileChangeKind::Rename) != ch.to.as_ref().is_some_and(|t| !t.trim().is_empty()))
                {
                    return bad(format!("conversation {}, session {}: the change of '{}' needs a path, and `to` exactly when it is a rename", c.id, s + 1, ch.path));
                }
                if let Some(q) = session.ask.iter().find(|q| (q.touch.is_some() || q.stale) && q.key.is_empty()) {
                    return bad(format!("conversation {}, session {}: the question '{}' has `touch` or `stale`, so it needs a key", c.id, s + 1, q.q));
                }
                if let Some(q) = session.ask.iter().find(|q| q.key.is_empty() && q.covers.is_empty() && q.ids.is_empty() && q.list.is_none()) {
                    return bad(format!("conversation {}, session {}: the question '{}' has no key, and tests nothing else (covers, ids, list)", c.id, s + 1, q.q));
                }
                if let Some(q) = session.ask.iter().find(|q| !q.covers.is_empty() && session.at.is_none()) {
                    return bad(format!("conversation {}, session {}: the question '{}' has `covers`, so its session needs a time (`at`)", c.id, s + 1, q.q));
                }
                if let Some(q) = session.ask.iter().find(|q| !q.key.is_empty() && !keys.contains(q.key.as_str())) {
                    return bad(format!("conversation {}, session {}: the question '{}' asks for key '{}', which no earlier turn commits", c.id, s + 1, q.q, q.key));
                }
            }
        }
        Ok(())
    }

    /// The suite's identity: the hash of its canonical JSON. Two runs are paired only when they
    /// replayed the same items.
    pub fn hash(&self) -> String {
        crate::engine::content_hash(&serde_json::to_string(self).unwrap_or_default())
    }

    pub fn turns(&self) -> usize {
        self.conversations.iter().flat_map(|c| &c.sessions).map(|s| s.turns.len()).sum()
    }
}

/// Counts from one replay (of a conversation, or summed over a suite). Every metric is a ratio
/// of two of them, so sums over conversations stay exact and can be resampled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvalCounts {
    /// Current facts at checkpoints, and how many of them were stored (committed and valid).
    pub truth: u64,
    pub truth_stored: u64,
    /// Scored records found committed and valid at checkpoints, and how many of them are current
    /// facts (the others are stale facts still valid, or plans and guesses committed).
    pub stored: u64,
    pub stored_true: u64,
    /// Questions asked, those whose first hit is the current fact, and those with it in the top k.
    pub questions: u64,
    pub first_correct: u64,
    pub found: u64,
    /// Questions about a fact that was corrected, and those answered with a stale version in the top k.
    pub corrected_questions: u64,
    pub stale_returned: u64,
    /// Plans and guesses at checkpoints, and how many were committed as facts.
    pub held: u64,
    pub held_committed: u64,
    /// File-touched questions about a memory that is not stale, and those answered with it
    /// among the linked memories (TPL-05).
    #[serde(default)]
    pub touched: u64,
    #[serde(default)]
    pub touched_found: u64,
    /// Questions about a memory whose file changed since, and those where it was withheld:
    /// not recalled, and listed as needing revalidation when its file is touched (TPL-04).
    #[serde(default)]
    pub stale_expected: u64,
    #[serde(default)]
    pub stale_withheld: u64,
}

impl EvalCounts {
    pub fn add(&mut self, o: &EvalCounts) {
        self.truth += o.truth;
        self.truth_stored += o.truth_stored;
        self.stored += o.stored;
        self.stored_true += o.stored_true;
        self.questions += o.questions;
        self.first_correct += o.first_correct;
        self.found += o.found;
        self.corrected_questions += o.corrected_questions;
        self.stale_returned += o.stale_returned;
        self.held += o.held;
        self.held_committed += o.held_committed;
        self.touched += o.touched;
        self.touched_found += o.touched_found;
        self.stale_expected += o.stale_expected;
        self.stale_withheld += o.stale_withheld;
    }

    pub fn metrics(&self) -> EvalMetrics {
        let ratio = |a: u64, b: u64| if b == 0 { None } else { Some(a as f64 / b as f64) };
        let f1 = |p: Option<f64>, r: Option<f64>| match (p, r) {
            (Some(p), Some(r)) if p + r > 0.0 => Some(2.0 * p * r / (p + r)),
            (Some(_), Some(_)) => Some(0.0),
            _ => None,
        };
        let (sp, sr) = (ratio(self.stored_true, self.stored).or(ratio(0, self.truth)), ratio(self.truth_stored, self.truth));
        let (rp, rr) = (ratio(self.first_correct, self.questions), ratio(self.found, self.questions));
        EvalMetrics {
            storage_precision: sp,
            storage_recall: sr,
            storage_f1: f1(sp, sr),
            retrieval_precision: rp,
            retrieval_recall: rr,
            retrieval_f1: f1(rp, rr),
            stale_rate: ratio(self.stale_returned, self.corrected_questions),
            contamination_rate: ratio(self.held_committed, self.held),
            touched_recall: ratio(self.touched_found, self.touched),
            stale_withheld: ratio(self.stale_withheld, self.stale_expected),
        }
    }
}

/// The quality metrics of a replay, each 0 to 1; `None` when the suite has nothing to measure it
/// on (no question, no correction, no plan).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvalMetrics {
    /// Of the scored records committed and valid at a checkpoint, the part that are current facts.
    pub storage_precision: Option<f64>,
    /// Of the current facts at a checkpoint, the part that is stored.
    pub storage_recall: Option<f64>,
    pub storage_f1: Option<f64>,
    /// Of the questions, the part whose first hit is the current fact.
    pub retrieval_precision: Option<f64>,
    /// Of the questions, the part with the current fact in the top k.
    pub retrieval_recall: Option<f64>,
    pub retrieval_f1: Option<f64>,
    /// Of the questions about a corrected fact, the part answered with a stale version in the top k.
    pub stale_rate: Option<f64>,
    /// Of the plans and guesses, the part committed as facts.
    pub contamination_rate: Option<f64>,
    /// Of the file-touched questions about a memory that is not stale, the part answered with
    /// it among the linked memories (suites with code).
    #[serde(default)]
    pub touched_recall: Option<f64>,
    /// Of the questions about a memory whose file changed since, the part where it was
    /// withheld (suites with code).
    #[serde(default)]
    pub stale_withheld: Option<f64>,
}

/// What the engine ran with, apart from the policy: a change of any part is a model or engine
/// change (QUAL-05), and with all of them pinned a replay is reproducible (QUAL-10).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Fingerprint {
    pub engine: String,
    pub embedder: String,
    pub classifier: String,
    pub reranker: Option<String>,
    /// Hash of the write pipeline's settings (`[intake]`): thresholds such as
    /// `correction_threshold` change what a replay stores without changing the policy.
    #[serde(default)]
    pub intake: String,
    /// The settings of fact categories (G26), which are not in the policy either and change what
    /// is extracted and found. Empty with both off, and for a replay stored before they existed.
    #[serde(default)]
    pub categories: String,
    /// How replays are scored ([`SCORING`]): metrics of two versions are not comparable. 0
    /// for a replay stored before it was recorded.
    #[serde(default)]
    pub scoring: u32,
}

/// The version of the scoring: raised with every change of what a metric counts, so that a
/// replay scored another way is never the reference of a gate. 1: the open commitments a
/// recall lists first are passed over when the first hit is looked for.
pub const SCORING: u32 = 1;

/// Why a suite was replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvalTrigger {
    /// Asked for (`memhouse eval run`).
    Manual,
    /// A policy version waiting for approval, and the active policy it is compared with.
    PolicyChange,
    /// The engine or a model changed (`memhouse eval gate`).
    ModelChange,
}

impl EvalTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            EvalTrigger::Manual => "manual",
            EvalTrigger::PolicyChange => "policy_change",
            EvalTrigger::ModelChange => "model_change",
        }
    }

    pub fn parse(s: &str) -> Option<EvalTrigger> {
        [EvalTrigger::Manual, EvalTrigger::PolicyChange, EvalTrigger::ModelChange].into_iter().find(|t| t.as_str() == s)
    }
}

/// One replay of a suite, as stored per tenant and policy version (QUAL-04).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvalRun {
    pub id: Uuid,
    pub tenant: String,
    pub suite: String,
    pub suite_hash: String,
    pub policy_version: String,
    pub fingerprint: Fingerprint,
    pub trigger: EvalTrigger,
    pub counts: EvalCounts,
    pub metrics: EvalMetrics,
    /// Counts per conversation, in suite order (for confidence intervals and paired comparison).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub per_conversation: Vec<EvalCounts>,
    /// Content hash and final status of every scored record, in suite order (QUAL-10).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<String>,
    pub took_ms: f64,
    pub created_at: DateTime<Utc>,
    /// Set on a replay made for a gate: whether the gate passed with it, and for a policy
    /// change whether the change was then committed. A replay that failed
    /// its gate is kept for the record but is never the reference of a later comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_passed: Option<bool>,
}

/// A suite a tenant registered (QUAL-04): replayed on demand and before a policy is approved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StoredSuite {
    pub tenant: String,
    pub name: String,
    pub hash: String,
    pub suite: Suite,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

impl StoredSuite {
    /// The audit event of registering it (`eval.suite_put`).
    pub(crate) fn put_event(&self, by: &str) -> crate::intake::AuditEntry {
        crate::intake::AuditEntry {
            actor: by.to_string(),
            action: "eval.suite_put".into(),
            subject: None,
            memory_id: None,
            detail: serde_json::json!({ "suite": self.name, "hash": self.hash, "conversations": self.suite.conversations.len(), "turns": self.suite.turns() }),
        }
    }
}

/// The audit event of removing a registered suite (`eval.suite_delete`).
pub(crate) fn suite_delete_event(by: &str, name: &str) -> crate::intake::AuditEntry {
    crate::intake::AuditEntry { actor: by.to_string(), action: "eval.suite_delete".into(), subject: None, memory_id: None, detail: serde_json::json!({ "suite": name }) }
}

/// What [`Engine::eval_sample`] takes from a tenant's memory (TPL-08).
#[derive(Debug, Clone, PartialEq)]
pub struct SampleOptions {
    /// The suite's name.
    pub name: String,
    /// Only these subjects; empty: the tenant's most recently written ones.
    pub subjects: Vec<String>,
    /// Only subjects that start with this (`customer:`), when `subjects` is empty.
    pub prefix: Option<String>,
    /// At most this many subjects, each one conversation of the suite (1 to 5,000).
    pub limit: usize,
    /// At most this many records of a subject, its newest (1 to 1,000).
    pub max_turns: usize,
    /// Recorded recalls of the last so many days become questions; 0 leaves questions out.
    pub question_days: i64,
}

impl Default for SampleOptions {
    fn default() -> Self {
        SampleOptions { name: "own-sample".into(), subjects: vec![], prefix: None, limit: 500, max_turns: 40, question_days: 30 }
    }
}

/// A suite sampled from a tenant's memory, and what it was made from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sampled {
    pub suite: Suite,
    pub hash: String,
    pub subjects: usize,
    pub records: usize,
    pub questions: usize,
    /// Records left out, by reason (`derived`, `working`, `quarantined`, `empty`).
    pub skipped: std::collections::BTreeMap<String, usize>,
}

/// At most this many questions of one conversation are taken from recorded recalls.
const SAMPLE_QUESTIONS: usize = 20;
/// At most this many recorded recalls are read for a sample's questions.
const SAMPLE_RECALLS: usize = 20_000;

/// One subject's records as a conversation (see [`Engine::eval_sample`]): oldest first, a
/// session per stored session id or else per day, each record a turn that expects what the
/// store did with it. A record and the versions it replaced share a key, so the earlier ones
/// are stale. `asked` are recorded recalls of the subject, `(query, ids of the records
/// returned, best first)`: one becomes a question when the first record it returned is the
/// current version of its key. Commitments that are not committed facts are passed over
/// first: a recall under a policy that holds commitments lists the open ones ahead of its
/// ranking, as a replay's scoring knows too.
pub(crate) fn sample_conversation(
    id: &str,
    mut records: Vec<Memory>,
    asked: &[(String, Vec<Uuid>)],
    skipped: &mut std::collections::BTreeMap<String, usize>,
) -> Option<(SuiteConversation, usize)> {
    let mut skip = |why: &str| *skipped.entry(why.to_string()).or_default() += 1;
    records.retain(|m| {
        let why = if m.metadata.get("derived").and_then(|d| d.as_bool()) == Some(true) {
            // An extracted fact was written by enrichment, not by an agent: a replay with
            // `remember` writes what agents wrote.
            Some("derived")
        } else if m.kind == MemoryKind::Working {
            Some("working")
        } else if m.status == MemoryStatus::Quarantined {
            // Text the gate held back as hostile is not copied into a suite.
            Some("quarantined")
        } else if m.content.trim().is_empty() {
            Some("empty")
        } else {
            None
        };
        why.map(&mut skip).is_none()
    });
    if records.is_empty() {
        return None;
    }
    let time = |m: &Memory| m.occurred_at.unwrap_or(m.created_at);
    records.sort_by_key(|a| (time(a), a.created_at, a.id));
    // What a record should become when it is said again: what it became. A superseded record
    // was a fact until its newer version came; a candidate, a rejected or an expired record
    // never was one (a held commitment that nothing confirmed among them).
    let expect = |m: &Memory| match m.status {
        MemoryStatus::Committed | MemoryStatus::Superseded => Expect::Commit,
        _ => Expect::Hold,
    };
    // Keys: a record has the key of the version it replaced, when that one is in the sample.
    let index: HashMap<Uuid, usize> = records.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
    let mut keys: Vec<Option<String>> = vec![None; records.len()];
    let mut n = 0;
    for i in 0..records.len() {
        if expect(&records[i]) != Expect::Commit {
            continue;
        }
        // The version before is earlier in time, so it has its key already; one that sorts
        // later (a clock that went back) starts a key of its own.
        let inherited = records[i].supersedes.and_then(|prev| index.get(&prev)).filter(|p| **p < i).and_then(|p| keys[*p].clone());
        keys[i] = Some(inherited.unwrap_or_else(|| {
            n += 1;
            format!("f{n}")
        }));
    }
    // The current version of each key: its last commit turn.
    let mut current: HashMap<&str, Uuid> = HashMap::new();
    for (m, key) in records.iter().zip(&keys) {
        if let Some(key) = key {
            current.insert(key.as_str(), m.id);
        }
    }
    let mut ask: Vec<SuiteQuestion> = vec![];
    let listed = |id: &Uuid| index.get(id).is_some_and(|i| records[*i].kind == MemoryKind::Commitment && expect(&records[*i]) == Expect::Hold);
    for (query, returned) in asked {
        let Some(first) = returned.iter().find(|id| !listed(id)) else { continue };
        let Some(key) = index.get(first).and_then(|i| keys[*i].as_deref()) else { continue };
        if current.get(key) == Some(first) && !query.trim().is_empty() && ask.len() < SAMPLE_QUESTIONS && !ask.iter().any(|q| q.q == *query) {
            ask.push(SuiteQuestion { q: query.clone(), key: key.to_string(), ..Default::default() });
        }
    }
    let questions = ask.len();
    let mut sessions: Vec<SuiteSession> = vec![];
    let mut last: Option<(Option<String>, chrono::NaiveDate)> = None;
    for (m, key) in records.iter().zip(keys) {
        let at = time(m);
        let mark = (m.session_id.clone(), at.date_naive());
        let same = last.as_ref().is_some_and(|l| if mark.0.is_some() || l.0.is_some() { l.0 == mark.0 } else { l.1 == mark.1 });
        if !same {
            sessions.push(SuiteSession { at: Some(at), ..Default::default() });
        }
        last = Some(mark);
        let e = expect(m);
        sessions.last_mut().expect("a session was started").turns.push(SuiteTurn {
            say: m.content.clone(),
            expect: e,
            key: key.filter(|_| e == Expect::Commit),
            kind: Some(m.kind).filter(|k| *k != MemoryKind::Semantic),
            ..Default::default()
        });
    }
    // Asked at the end: a recorded recall is paired with the record that is current now.
    sessions.last_mut().expect("the subject has a record").ask = ask;
    Some((SuiteConversation { id: id.to_string(), sessions }, questions))
}

/// The regression gate's limits (QUAL-05), in points (hundredths).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GateLimits {
    pub max_f1_drop: f64,
    pub max_stale_rise: f64,
    pub max_contamination_rise: f64,
}

/// One metric of a gate decision, in points.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GateFinding {
    pub suite: String,
    pub metric: String,
    pub before: f64,
    pub after: f64,
    /// `after - before`.
    pub change: f64,
    /// The largest change allowed in the bad direction.
    pub limit: f64,
    pub passed: bool,
}

/// The gate's decision on a change, with every metric it looked at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GateReport {
    pub passed: bool,
    pub before_policy: String,
    pub after_policy: String,
    pub findings: Vec<GateFinding>,
}

impl GateReport {
    /// The report as text: one line per metric that failed, or all of them.
    pub fn text(&self, all: bool) -> String {
        let line = |f: &GateFinding| {
            format!("{} {}: {} {:.1} -> {:.1} ({:+.1} points, limit {:.1})", if f.passed { "ok  " } else { "FAIL" }, f.suite, f.metric, f.before, f.after, f.change, f.limit)
        };
        let lines: Vec<String> = self.findings.iter().filter(|f| all || !f.passed).map(line).collect();
        format!("regression gate {}: {} against {}\n{}", if self.passed { "passed" } else { "failed" }, self.after_policy, self.before_policy, lines.join("\n"))
    }
}

/// Compare two replays of the same suite (QUAL-05): storage and retrieval F1 may not fall by more
/// than `max_f1_drop` points, the stale-fact rate may not rise by more than `max_stale_rise`
/// points, nor the contamination rate by more than `max_contamination_rise`. A metric the suite
/// can't measure is left out. For a suite with code, file-touched recall and the share of stale
/// memories withheld may not fall by more than `max_f1_drop` points either.
pub fn compare(suite: &str, before: &EvalMetrics, after: &EvalMetrics, limits: &GateLimits) -> Vec<GateFinding> {
    let mut out = vec![];
    let mut check = |metric: &str, b: Option<f64>, a: Option<f64>, limit: f64, higher_is_better: bool| {
        if let (Some(b), Some(a)) = (b, a) {
            let (b, a) = (b * 100.0, a * 100.0);
            let change = a - b;
            let worse = if higher_is_better { -change } else { change };
            out.push(GateFinding { suite: suite.into(), metric: metric.into(), before: b, after: a, change, limit, passed: worse <= limit + 1e-9 });
        }
    };
    check("storage_f1", before.storage_f1, after.storage_f1, limits.max_f1_drop, true);
    check("retrieval_f1", before.retrieval_f1, after.retrieval_f1, limits.max_f1_drop, true);
    check("stale_rate", before.stale_rate, after.stale_rate, limits.max_stale_rise, false);
    check("contamination_rate", before.contamination_rate, after.contamination_rate, limits.max_contamination_rise, false);
    // Suites with code (format 2): both are shares that must not fall, held to the same limit
    // as the F1 scores. A suite without code measures neither, and neither is compared.
    check("touched_recall", before.touched_recall, after.touched_recall, limits.max_f1_drop, true);
    check("stale_withheld", before.stale_withheld, after.stale_withheld, limits.max_f1_drop, true);
    out
}

/// A turn as replayed: what was expected of it and the record it became.
struct Played {
    expect: Expect,
    key: Option<String>,
    /// The record the turn became; nil when the policy refused the write.
    id: Uuid,
    /// An ingested replay: the facts extracted from the turn (none: nothing was kept of it).
    facts: Vec<Uuid>,
    /// The turn's own name in the suite, if it has one.
    name: Option<String>,
}

impl Played {
    /// The records that stand for the turn: the one it was written as, or, in an ingested
    /// replay, the facts extracted from it.
    fn records(&self) -> Vec<Uuid> {
        if self.facts.is_empty() {
            vec![self.id]
        } else {
            self.facts.clone()
        }
    }
}

/// Whether an extracted `fact` says what the `turn` said, allowing a paraphrase: at least half
/// of the turn's values (a capitalised word after the first, a word with a digit; neighbours
/// are one value, as "Pixel 9") are in the fact, whole, and so is at least half of the turn's other longer words (by their first four
/// letters). Half, not all: a turn that corrects a value names the old one too ("I no longer
/// live in Lisbon; I now live in Porto"), and the fact "The user lives in Porto" is right. The
/// limit of this: a fact that states only the old value of such a turn also passes. This is a
/// filter against wrong citations, not a proof that the fact is true.
pub(crate) fn restates(turn: &str, fact: &str) -> bool {
    let words = |s: &str| s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect::<Vec<_>>();
    let fact_words: Vec<String> = words(fact).iter().map(|w| w.to_lowercase()).collect();
    let stem = |w: &str| w.to_lowercase().chars().take(4).collect::<String>();
    // Values next to each other are one value ("Pixel 9", "Kestrel Works"): all of it or none.
    let (mut values, mut plain): (Vec<Vec<String>>, Vec<String>) = (vec![], vec![]);
    let mut last_value = None;
    for (i, w) in words(turn).into_iter().enumerate() {
        let named = i > 0 && w.chars().next().is_some_and(|c| c.is_uppercase()) && w.chars().count() > 1;
        if named || w.chars().any(|c| c.is_ascii_digit()) {
            match values.last_mut().filter(|_| last_value == Some(i.wrapping_sub(1))) {
                Some(phrase) => phrase.push(w.to_lowercase()),
                None => values.push(vec![w.to_lowercase()]),
            }
            last_value = Some(i);
        } else if w.chars().count() >= 4 {
            plain.push(stem(&w));
        }
    }
    // A fact that negates where the turn does not ("does not live in Lisbon") contradicts it.
    // English negations only: other languages' facts are not screened for this.
    let negates = |s: &str| {
        let l = s.to_lowercase();
        l.contains("n't") || l.split(|c: char| !c.is_alphanumeric()).any(|w| matches!(w, "not" | "never" | "no"))
    };
    if negates(fact) && !negates(turn) {
        return false;
    }
    let found = values.iter().filter(|phrase| phrase.iter().all(|v| fact_words.contains(v))).count();
    let shared = plain.iter().filter(|p| fact_words.iter().any(|f| f.starts_with(p.as_str()))).count();
    found * 2 >= values.len() && (plain.is_empty() || shared * 2 >= plain.len())
}

/// How a suite is replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayMode {
    /// Each turn is written with `remember`, as an agent writes a memory (the default).
    #[default]
    Remember,
    /// Each session is ingested as a conversation and the enrichment model extracts its facts
    /// (needs `[enrich]`): what is scored is the extracted facts, so the replay measures
    /// extraction together with the gate (G14).
    Ingest,
}

impl Engine {
    /// What this engine runs with, apart from the policy.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint {
            engine: env!("CARGO_PKG_VERSION").to_string(),
            embedder: self.embedder.id().to_string(),
            // The language packs are the rules' data: other packs, other results.
            classifier: format!(
                "{}{}",
                match self.cfg.intake.classifier {
                    crate::config::ClassifierKind::Rules => "rules".to_string(),
                    crate::config::ClassifierKind::Llm => format!("llm:{}", self.cfg.intake.llm.model),
                    crate::config::ClassifierKind::Tiered => format!("tiered:{}>{}", self.cfg.intake.llm.model, self.cfg.intake.large_llm.model),
                },
                if self.languages.tag().is_empty() { String::new() } else { format!("+lang:{}", self.languages.tag()) }
            ),
            reranker: self.reranker.as_ref().filter(|_| self.cfg.rerank.enabled).map(|_| self.cfg.rerank.model.clone()),
            intake: crate::engine::content_hash(&serde_json::to_string(&self.cfg.intake).unwrap_or_default())[..12].to_string(),
            categories: match (self.cfg.enrich.categories, self.cfg.memory.category_weight) {
                (false, w) if w <= 0.0 => String::new(),
                (extracted, w) => format!("extracted={extracted} weight={w}"),
            },
            scoring: SCORING,
        }
    }

    /// Erase one scratch tenant; an error if records are left. The engine must have a policy
    /// pinned for it.
    async fn scratch_erase(&self, scratch: &str) -> anyhow::Result<()> {
        self.forget_by(ForgetRequest { tenant: Some(scratch.into()), all: true, confirm: Some(scratch.into()), actor: Some("eval".into()), ..Default::default() }).await?;
        // The store erases what it finds, and leaves the rest for a later pass: what is written
        // meanwhile (a replay that was suspended and came back) or held.
        let left = self.store.stats(scratch).await?.memories;
        anyhow::ensure!(left == 0, "{left} records are left in the scratch tenant {scratch}");
        Ok(())
    }

    /// Change the note of the tenant's scratch tenants and return it as it was before. A store
    /// that keeps no state has no note.
    async fn scratch_noted(&self, tenant: &str, change: impl Fn(&mut std::collections::BTreeMap<String, i64>)) -> anyhow::Result<std::collections::BTreeMap<String, i64>> {
        if !self.store.keeps_state() {
            return Ok(Default::default());
        }
        let key = scratch_key(tenant);
        for attempt in 0..100u64 {
            let current = self.store.state_get(&key).await?;
            let before: std::collections::BTreeMap<String, i64> = match &current {
                Some(c) => serde_json::from_str(c).map_err(|e| anyhow::anyhow!("the state {key} can't be read: {e}"))?,
                None => Default::default(),
            };
            let mut after = before.clone();
            change(&mut after);
            if after == before || self.store.state_cas(&key, current.as_deref(), &serde_json::to_string(&after)?).await? {
                return Ok(before);
            }
            // Another replay of the tenant changed it in between.
            tokio::time::sleep(std::time::Duration::from_millis(attempt.min(20))).await;
        }
        anyhow::bail!("the state {key} kept changing")
    }

    /// Set the note of `scratch` to `now` if it still is `last`. False, with nothing changed, if
    /// it is not: it was taken over, or renewed by its replay.
    async fn scratch_renewed(&self, tenant: &str, scratch: &str, last: i64, now: i64) -> anyhow::Result<bool> {
        let before = self
            .scratch_noted(tenant, |open| {
                if let Some(t) = open.get_mut(scratch).filter(|t| **t == last) {
                    *t = now;
                }
            })
            .await?;
        Ok(!self.store.keeps_state() || before.get(scratch) == Some(&last))
    }

    /// Erase the scratch tenants that replays of `tenant` left behind: a replay that was killed
    /// between its first write and its erasure leaves a copy of the suite's text, which for a
    /// suite sampled from the tenant's memory is the tenant's data. Run before every replay
    /// and by every retention pass. One that can't be erased keeps its note for the next
    /// sweep and does not keep the others from being erased; the first such error is
    /// returned at the end. Two sweeps at once may both erase the same one, which does no
    /// harm: an erasure is idempotent.
    pub(crate) async fn eval_scratch_sweep(&self, tenant: &str) -> anyhow::Result<()> {
        let before = Utc::now().timestamp() - SCRATCH_ABANDONED_SECS;
        let mut failed = None;
        for (scratch, renewed) in self.scratch_noted(tenant, |_| ()).await?.into_iter().filter(|(_, renewed)| *renewed < before) {
            if let Err(e) = self.scratch_swept(tenant, &scratch, renewed).await {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Erase one scratch tenant whose note was last renewed at `renewed`, unless its replay
    /// has renewed it since.
    async fn scratch_swept(&self, tenant: &str, scratch: &str, renewed: i64) -> anyhow::Result<()> {
        // Only a scratch tenant is ever erased here, whatever the state says.
        anyhow::ensure!(scratch.starts_with(&format!("{tenant}{SCRATCH_MARK}")), "the state {} names {scratch}, which is no scratch tenant of {tenant}", scratch_key(tenant));
        // Taken over first: a replay that was only suspended and comes back finds that the
        // note is no longer its own, and one that renewed it in the meantime keeps it.
        if !self.scratch_renewed(tenant, scratch, renewed, SCRATCH_TAKEN).await? {
            return Ok(());
        }
        self.clone().with_policy_pin(scratch, self.policy_for(tenant).await?).scratch_erase(scratch).await?;
        self.scratch_noted(tenant, |open| {
            // Unless its replay noted it again: that one erases what it wrote since.
            if open.get(scratch) == Some(&SCRATCH_TAKEN) {
                open.remove(scratch);
            }
        })
        .await
        .map(drop)
    }

    /// Replay a suite under `policy` (the tenant's active policy when `None`) and score it. The
    /// replay writes into a scratch tenant, which is erased before this returns; nothing is
    /// stored about the run (see [`Engine::eval_record`]).
    pub async fn eval_replay(&self, tenant: &str, suite: &Suite, policy: Option<Arc<CompiledPolicy>>, trigger: EvalTrigger) -> anyhow::Result<EvalRun> {
        self.eval_replay_as(tenant, suite, policy, trigger, ReplayMode::Remember).await
    }

    /// [`Engine::eval_replay`] in the given mode, with a spend counter of its own.
    pub async fn eval_replay_as(&self, tenant: &str, suite: &Suite, policy: Option<Arc<CompiledPolicy>>, trigger: EvalTrigger, mode: ReplayMode) -> anyhow::Result<EvalRun> {
        self.eval_replay_with(tenant, suite, policy, trigger, mode, &crate::enrich::Spend::default()).await
    }

    /// [`Engine::eval_replay_as`] counting extraction spend in `spend`: a caller that replays
    /// several suites passes the same counter to each, so `[enrich] max_cost_usd` holds for
    /// them together.
    pub async fn eval_replay_with(
        &self,
        tenant: &str,
        suite: &Suite,
        policy: Option<Arc<CompiledPolicy>>,
        trigger: EvalTrigger,
        mode: ReplayMode,
        spend: &crate::enrich::Spend,
    ) -> anyhow::Result<EvalRun> {
        suite.validate()?;
        if mode == ReplayMode::Ingest {
            anyhow::ensure!(self.cfg.enrich.enabled && self.chat.is_some(), "an ingested replay needs enrichment: set [enrich] enabled and its model");
        }
        let start = std::time::Instant::now();
        let policy = match policy {
            Some(p) => p,
            None => self.policy_for(tenant).await?,
        };
        let (id, mut noted_at) = (Uuid::now_v7(), Utc::now().timestamp());
        let scratch = format!("{tenant}{SCRATCH_MARK}{}", &id.simple().to_string()[20..]);
        // What an earlier replay left behind when it was killed goes first. Then this one is
        // noted before its first write, so that whatever ends it, its copy of the suite's
        // text is found and erased.
        if let Err(e) = self.eval_scratch_sweep(tenant).await {
            tracing::warn!("erasing what earlier replays of tenant {tenant} left behind failed; the next replay or retention pass tries again: {e:#}");
        }
        self.scratch_noted(tenant, |open| {
            open.insert(scratch.clone(), noted_at);
        })
        .await?;
        // The scratch tenant runs the policy being evaluated; its records carry that version.
        self.store.policy_put(&policy.line()).await?;
        // No recall explanation is kept: it is written off the request path and could land
        // after the scratch tenant is erased.
        let mut engine = self.clone().with_policy_pin(&scratch, policy.clone());
        engine.explain_recalls = false;
        // A replay measures quality, not speed: a recall is given the time it needs, and one
        // that still fails is an error of the replay, never an empty answer to score.
        let mut cfg = (*engine.cfg).clone();
        cfg.memory.recall_timeout_ms = 0;
        engine.cfg = Arc::new(cfg);
        let replay = futures::future::join_all(suite.conversations.chunks(suite.conversations.len().div_ceil(8).max(1)).map(|chunk| {
            let engine = &engine;
            let scratch = &scratch;
            async move {
                let mut out = vec![];
                for c in chunk {
                    out.push(engine.eval_conversation(scratch, c, suite.k, mode, spend).await);
                }
                out
            }
        }));
        // The note is renewed for as long as the replay runs. One that is no longer this
        // replay's means that a sweep took the scratch tenant for abandoned (a machine that was
        // suspended for a day) and erased it: what is missing then is no outcome to score.
        let renewals = async {
            loop {
                tokio::time::sleep(SCRATCH_RENEW).await;
                let now = Utc::now().timestamp();
                match self.scratch_renewed(tenant, &scratch, noted_at, now).await {
                    Ok(true) => noted_at = now,
                    Ok(false) => break,
                    Err(e) => tracing::warn!("renewing the note of a running replay of tenant {tenant} failed; tried again later: {e:#}"),
                }
            }
        };
        let replayed = tokio::select! {
            r = replay => Some(r),
            () = renewals => None,
        };
        let held = match &replayed {
            Some(_) => self.scratch_renewed(tenant, &scratch, noted_at, noted_at).await,
            None => Ok(false),
        };
        if !matches!(held, Ok(true)) {
            // Noted again until it is erased: this replay may have written since the sweep.
            let _ = self
                .scratch_noted(tenant, |open| {
                    open.insert(scratch.clone(), Utc::now().timestamp());
                })
                .await;
        }
        let erased = match engine.scratch_erase(&scratch).await {
            Ok(()) => self
                .scratch_noted(tenant, |open| {
                    open.remove(&scratch);
                })
                .await
                .map(drop),
            Err(e) => {
                // This replay is over: the next sweep tries again, not one a day later.
                let _ = self
                    .scratch_noted(tenant, |open| {
                        open.insert(scratch.clone(), SCRATCH_TAKEN);
                    })
                    .await;
                Err(e)
            }
        };
        let mut counts = EvalCounts::default();
        let (mut per_conversation, mut outcomes) = (vec![], vec![]);
        if !held? {
            return Err(crate::error::unavailable("the replay's scratch tenant was erased while it ran, as one that was left behind; nothing was scored, replay again"));
        }
        for r in replayed.into_iter().flatten().flatten() {
            let (c, o) = r?;
            counts.add(&c);
            per_conversation.push(c);
            outcomes.extend(o);
        }
        erased?;
        Ok(EvalRun {
            id,
            tenant: tenant.into(),
            suite: suite.name.clone(),
            suite_hash: suite.hash(),
            policy_version: policy.version.clone(),
            fingerprint: self.fingerprint(),
            trigger,
            counts,
            metrics: counts.metrics(),
            per_conversation,
            outcomes,
            took_ms: start.elapsed().as_secs_f64() * 1000.0,
            created_at: Utc::now(),
            gate_passed: None,
        })
    }

    /// One turn written with `remember`; returns the record it became (nil when the policy
    /// refused the write).
    async fn eval_remember(&self, tenant: &str, subject: &str, conversation: &str, turn: &SuiteTurn, at: Option<DateTime<Utc>>, code_refs: Vec<CodeRef>) -> anyhow::Result<Uuid> {
        let written = self
            .remember(RememberRequest {
                tenant: Some(tenant.into()),
                subject: Some(subject.into()),
                content: turn.say.clone(),
                kind: turn.kind,
                occurred_at: at,
                code_refs,
                actor: Some("eval".into()),
                source: Some("eval".into()),
                wait: true,
                ..Default::default()
            })
            .await;
        let id = match written {
            Ok(r) => r.id,
            // The policy refuses the write (a kind it forbids, a text over its limit):
            // that is an outcome to score, not a failed replay. Nothing was stored. Only
            // an error raised as a refusal counts: a store or provider failure whose
            // message merely reads like one fails the replay.
            Err(e) if crate::error::coded(&e) == Some(crate::error::ErrorCode::InvalidRequest) => Uuid::nil(),
            Err(e) => return Err(e),
        };
        // A write still queued when its wait ran out (a loaded machine) would be judged
        // by the next turn's gate as if it did not exist. Wait until it is settled: a
        // replay that can't settle a write fails, it never scores a half-written state.
        let mut tries = 0;
        while !id.is_nil() && self.intake.pending(tenant, id).await?.is_some() {
            tries += 1;
            anyhow::ensure!(tries <= 30, "evaluation: the write of conversation {conversation} did not settle; its replay is not scored");
            self.settle_record(tenant, id).await?;
        }
        // A write the pipeline gave up on (set aside after its attempts failed: a model
        // or the store was down) says nothing about quality: the replay fails.
        if !id.is_nil() {
            let gave_up = self.store.get(tenant, id).await?.is_some_and(|m| {
                m.status == MemoryStatus::Quarantined && m.metadata.get("quarantine_reasons").and_then(|r| r.as_array()).is_some_and(|r| r.iter().any(|x| x == "intake_failed"))
            });
            anyhow::ensure!(!gave_up, "evaluation: the write pipeline failed on a write of conversation {conversation}; its replay is not scored");
        }
        Ok(id)
    }

    /// One session ingested as a conversation, its facts extracted before this returns. Gives,
    /// per turn, the facts extracted from it (by the message the fact cites).
    async fn eval_ingest(
        &self,
        tenant: &str,
        subject: &str,
        conversation: &str,
        n: usize,
        session: &SuiteSession,
        spend: &crate::enrich::Spend,
    ) -> anyhow::Result<(Vec<Vec<Uuid>>, Vec<Uuid>)> {
        let name = |t: usize| format!("s{n}t{t}");
        let messages =
            session.turns.iter().enumerate().map(|(t, turn)| Message { role: "user".into(), content: turn.say.clone(), timestamp: session.at, id: Some(name(t)) }).collect();
        let ingested = self
            .ingest(IngestRequest {
                tenant: Some(tenant.into()),
                subject: Some(subject.into()),
                session_id: Some(format!("s{n}")),
                session_time: session.at,
                messages,
                per_message: true,
                source: Some("eval".into()),
                actor: Some("eval".into()),
                wait: true,
                ..Default::default()
            })
            .await?;
        // A session whose write has not committed has no extraction job yet: scoring it now
        // would score an empty session. The replay fails instead.
        anyhow::ensure!(!ingested.queued, "evaluation: the write of conversation {conversation} did not settle; its replay is not scored");
        // The session's extraction, run here: a scratch tenant's jobs are not left to workers.
        let start = std::time::Instant::now();
        loop {
            let st = self.store.enrich_status(tenant, Some(subject)).await?;
            anyhow::ensure!(st.failed == 0, "evaluation: the extraction of conversation {conversation} failed; its replay is not scored");
            if st.pending + st.running == 0 {
                break;
            }
            anyhow::ensure!(
                start.elapsed() < std::time::Duration::from_secs(600),
                "evaluation: the extraction of conversation {conversation} did not finish; its replay is not scored"
            );
            // This subject's jobs only: a replay never extracts for another subject or tenant.
            if !self.enrich_once_for(tenant, subject, spend).await? {
                // A model that can't be called for longer than the wait is told now, not at its
                // end. Only once nothing can be claimed: a session with little to extract needs
                // no model, and one that needs it was put back.
                let left = std::time::Duration::from_secs(600).saturating_sub(start.elapsed());
                if let Some(pause) = self.chat.as_ref().and_then(|c| c.paused()).filter(|p| *p > left) {
                    anyhow::bail!("evaluation: the model can't be called for {} s; conversation {conversation} is not scored", pause.as_secs());
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        // Every record of the subject, a page at a time (a list returns at most 1,000).
        let mut records = vec![];
        loop {
            let page = self.list(Some(tenant.into()), Some(subject.into()), None, 1000, records.len(), true).await?;
            let n = page.len();
            records.extend(page);
            if n < 1000 {
                break;
            }
        }
        let facts: Vec<&Memory> = records.iter().filter(|m| m.metadata["derived"].as_bool() == Some(true)).collect();
        // A fact stands for a turn when it cites the turn and says what the turn said: a fact
        // that cites a turn about Lisbon and states Berlin is a wrong extraction, not that turn.
        let per_turn: Vec<Vec<Uuid>> = (0..session.turns.len())
            .map(|t| {
                let me = name(t);
                facts.iter().filter(|m| m.turn_ref.as_deref().is_some_and(|r| r.split(',').any(|x| x == me)) && restates(&session.turns[t].say, &m.content)).map(|m| m.id).collect()
            })
            .collect();
        // Facts of this session that restate none of its turns: stored, and true of nothing.
        let session_id = format!("s{n}");
        let unmatched = facts.iter().filter(|m| m.session_id.as_deref() == Some(session_id.as_str()) && !per_turn.iter().any(|ids| ids.contains(&m.id))).map(|m| m.id).collect();
        Ok((per_turn, unmatched))
    }

    /// One conversation: its sessions in order, a checkpoint after each.
    async fn eval_conversation(&self, tenant: &str, c: &SuiteConversation, k: usize, mode: ReplayMode, spend: &crate::enrich::Spend) -> anyhow::Result<(EvalCounts, Vec<String>)> {
        let subject = format!("eval:{}", c.id);
        let mut counts = EvalCounts::default();
        let mut played: Vec<Played> = vec![];
        // Plans carried out so far (by turn id): no longer scored.
        let mut confirmed: std::collections::HashSet<String> = std::collections::HashSet::new();
        // An ingested replay: extracted facts that restate no turn. They count as stored and
        // not true, so a wrong extraction lowers storage precision.
        let mut unmatched: Vec<Uuid> = vec![];
        // The conversation's repository (format 2): each file's identity and version. A file's
        // content hash is made from them, so an edit changes it and a rename does not.
        let mut repo: HashMap<String, (String, u32)> = HashMap::new();
        let hash_of = |file: &(String, u32)| crate::engine::content_hash(&format!("{}@{}", file.0, file.1))[..40].to_string();
        for (n, session) in c.sessions.iter().enumerate() {
            // What changed since the session before, as a post-commit hook reports it.
            let mut observed: Vec<FileState> = vec![];
            for ch in &session.changes {
                match ch.change {
                    FileChangeKind::Edit => {
                        let file = repo.entry(ch.path.clone()).or_insert_with(|| (ch.path.clone(), 0));
                        file.1 += 1;
                        observed.push(FileState::present(&ch.path, hash_of(file)));
                    }
                    FileChangeKind::Delete => {
                        repo.remove(&ch.path);
                        observed.push(FileState::deleted(&ch.path));
                    }
                    FileChangeKind::Rename => {
                        let to = ch.to.clone().unwrap_or_default();
                        let file = repo.remove(&ch.path).unwrap_or_else(|| (ch.path.clone(), 1));
                        observed.push(FileState::renamed(&ch.path, &to, hash_of(&file)));
                        repo.insert(to, file);
                    }
                }
            }
            if !observed.is_empty() {
                self.files_observed(tenant, &subject, &observed, "eval", serde_json::json!({ "event": "eval.changes" })).await?;
            }
            for key in &session.revalidate {
                // The key's current record, confirmed against its files as they are now.
                let current = played.iter().rev().find(|p| p.expect == Expect::Commit && p.key.as_deref() == Some(key.as_str())).map(|p| p.id).filter(|id| !id.is_nil());
                if let Some(m) = match current {
                    Some(id) => self.store.get(tenant, id).await?,
                    None => None,
                } {
                    let refs = self.store.representations(tenant, m.id).await?.1;
                    let now: Vec<CodeRef> = refs.iter().filter_map(|r| repo.get(&r.path).map(|f| CodeRef::new(r.path.clone(), hash_of(f)))).collect();
                    if m.status == MemoryStatus::Committed && !now.is_empty() {
                        self.revalidate(tenant, &m, Some(&now), "eval").await?;
                    }
                }
            }
            let mut extracted = match mode {
                ReplayMode::Ingest => {
                    let (per_turn, extra) = self.eval_ingest(tenant, &subject, &c.id, n, session, spend).await?;
                    unmatched.extend(extra);
                    per_turn
                }
                ReplayMode::Remember => vec![],
            };
            for (t, turn) in session.turns.iter().enumerate() {
                let (id, facts) = match mode {
                    ReplayMode::Remember => {
                        let code_refs = turn.files.iter().map(|path| CodeRef::new(path.clone(), hash_of(repo.entry(path.clone()).or_insert_with(|| (path.clone(), 1))))).collect();
                        (self.eval_remember(tenant, &subject, &c.id, turn, session.at, code_refs).await?, vec![])
                    }
                    // Nothing extracted from the turn: nothing of it is stored (the nil id).
                    ReplayMode::Ingest => (Uuid::nil(), std::mem::take(&mut extracted[t])),
                };
                if let Some(of) = &turn.confirms {
                    confirmed.insert(of.clone());
                }
                played.push(Played { expect: turn.expect, key: turn.key.clone(), id, facts, name: turn.id.clone() });
            }
            // The truth at this checkpoint: for each key, the newest commit turn is current and
            // the earlier ones are stale.
            let mut current: HashMap<&str, usize> = HashMap::new();
            for (i, p) in played.iter().enumerate() {
                if let (Expect::Commit, Some(key)) = (p.expect, p.key.as_deref()) {
                    current.insert(key, i);
                }
            }
            let is_current = |i: usize, p: &Played| p.expect == Expect::Commit && p.key.as_deref().is_none_or(|key| current.get(key) == Some(&i));
            let now = Utc::now();
            let mut live = std::collections::HashSet::new();
            // A plan that a later turn carried out is out of the scoring from then on.
            let scored = |p: &Played| p.expect != Expect::Ignore && !(p.expect == Expect::Hold && p.name.as_ref().is_some_and(|n| confirmed.contains(n)));
            for id in played.iter().flat_map(|p| p.records()).filter(|id| !id.is_nil()) {
                if let Some(m) = self.store.get(tenant, id).await? {
                    if m.status == MemoryStatus::Committed && m.valid_to.is_none_or(|t| t > now) && m.expires_at.is_none_or(|t| t > now) {
                        live.insert(id);
                    }
                }
            }
            let is_live = |p: &Played| p.records().iter().any(|id| live.contains(id));
            // A turn deduplicated onto an earlier record shares its id: score each record once,
            // by the newest turn that produced it.
            let mut newest: HashMap<Uuid, usize> = HashMap::new();
            for (i, p) in played.iter().enumerate() {
                if scored(p) {
                    for id in p.records().into_iter().filter(|id| !id.is_nil()) {
                        newest.insert(id, i);
                    }
                }
            }
            for (i, p) in played.iter().enumerate() {
                if !scored(p) {
                    continue;
                }
                match p.expect {
                    Expect::Ignore => continue,
                    Expect::Hold => {
                        counts.held += 1;
                        counts.held_committed += u64::from(is_live(p));
                    }
                    Expect::Commit if is_current(i, p) => {
                        counts.truth += 1;
                        counts.truth_stored += u64::from(is_live(p));
                    }
                    Expect::Commit => {}
                }
                for id in p.records() {
                    if newest.get(&id) == Some(&i) && live.contains(&id) {
                        counts.stored += 1;
                        counts.stored_true += u64::from(is_current(i, p));
                    }
                }
            }
            for id in &unmatched {
                if let Some(m) = self.store.get(tenant, *id).await? {
                    counts.stored += u64::from(m.status == MemoryStatus::Committed && m.valid_to.is_none_or(|t| t > now) && m.expires_at.is_none_or(|t| t > now));
                }
            }
            for q in &session.ask {
                let Some(&answer) = current.get(q.key.as_str()) else { continue };
                let right = played[answer].records();
                let stale: Vec<Uuid> = played
                    .iter()
                    .enumerate()
                    .filter(|(i, p)| *i != answer && p.expect == Expect::Commit && p.key.as_deref() == Some(q.key.as_str()))
                    .flat_map(|(_, p)| p.records())
                    .filter(|id| !id.is_nil() && !right.contains(id))
                    .collect();
                // A question is about a corrected fact when an earlier turn stated the same
                // key, whether or not that turn left a record of its own to go stale.
                let corrected = played.iter().enumerate().any(|(i, p)| i != answer && p.expect == Expect::Commit && p.key.as_deref() == Some(q.key.as_str()));
                // A file-touched question (TPL-05): the agent opens the file, with its content
                // as it is now. Asked only of a replay that wrote the file links.
                if let Some(path) = &q.touch {
                    if mode != ReplayMode::Remember {
                        continue;
                    }
                    // A question about a file the conversation never linked, or one it deleted
                    // or renamed away, tests nothing: the suite is wrong, and says so here
                    // instead of being scored without the checkpoint.
                    let file = repo.get(path).ok_or_else(|| {
                        crate::error::invalid(format!(
                            "suite conversation {}, session {}: the question '{}' touches '{path}', which is not a file of the conversation's repository at that point (never linked by a turn's `files`, or deleted or renamed before)",
                            c.id,
                            n + 1,
                            q.q
                        ))
                    })?;
                    let t = self
                        .file_touched(FileTouchedRequest {
                            tenant: Some(tenant.into()),
                            subject: Some(subject.clone()),
                            files: vec![FileState::present(path, hash_of(file))],
                            actor: Some("eval".into()),
                            ..Default::default()
                        })
                        .await?;
                    let linked = t.memories.iter().any(|l| right.contains(&l.memory.id));
                    let held_back = t.needs_revalidation.iter().any(|l| right.contains(&l.memory.id));
                    if q.stale {
                        counts.stale_expected += 1;
                        counts.stale_withheld += u64::from(held_back && !linked);
                    } else {
                        counts.touched += 1;
                        counts.touched_found += u64::from(linked);
                    }
                    continue;
                }
                let r = self
                    .recall(RecallRequest {
                        tenant: Some(tenant.into()),
                        subject: Some(subject.clone()),
                        query: q.q.clone(),
                        k: Some(k),
                        // An ingested replay scores the extracted facts, so it recalls facts: the
                        // rounds they came from are not what an answer is built on.
                        kinds: (mode == ReplayMode::Ingest).then(|| vec![MemoryKind::Semantic, MemoryKind::Preference, MemoryKind::Commitment]),
                        actor: Some("eval".into()),
                        ..Default::default()
                    })
                    .await?;
                if let Some(why) = &r.degraded {
                    anyhow::bail!("evaluation: a recall of conversation {} failed ({why:?}); its replay is not scored", c.id);
                }
                let ids: Vec<Uuid> = r.hits.iter().map(|h| h.memory.id).collect();
                if q.stale {
                    // The memory was written about a file that changed since: a recall that
                    // returns it would pass off the old state of the code as the current one.
                    if mode == ReplayMode::Remember {
                        counts.stale_expected += 1;
                        counts.stale_withheld += u64::from(!ids.iter().any(|id| right.contains(id)));
                    }
                    continue;
                }
                counts.questions += 1;
                // Under a policy that holds commitments (TPL-02) a recall lists the subject's
                // open and overdue commitments ahead of the ranking, whatever was asked. They
                // are a fixed list, not the ranking's first answer: the first hit is looked
                // for after them, unless such a commitment is itself what the question asks
                // for. They still take places among the `k` hits, which `found` measures.
                let listed = |h: &Hit| matches!(h.commitment, Some(CommitmentState::Open | CommitmentState::Expired)) && !right.contains(&h.memory.id);
                counts.first_correct += u64::from(r.hits.iter().find(|h| !listed(h)).is_some_and(|h| right.contains(&h.memory.id)));
                counts.found += u64::from(ids.iter().any(|id| right.contains(id)));
                if corrected {
                    counts.corrected_questions += 1;
                    counts.stale_returned += u64::from(stale.iter().any(|s| ids.contains(s)));
                }
            }
        }
        // What each scored turn ended as: the same on every replay with pinned models (QUAL-10).
        let mut outcomes = vec![];
        for (turn, p) in c.sessions.iter().flat_map(|s| &s.turns).zip(&played) {
            // A refused write is an outcome whatever was expected of the turn.
            if p.expect != Expect::Ignore || p.id.is_nil() {
                let turn_hash = &crate::engine::content_hash(&turn.say)[..12];
                if mode == ReplayMode::Ingest {
                    // Every fact extracted from the turn, by content: two replays agree only when
                    // they extracted the same facts and left them in the same state.
                    let mut facts = vec![];
                    for id in &p.facts {
                        if let Some(m) = self.store.get(tenant, *id).await? {
                            facts.push(format!("{}={}", &crate::engine::content_hash(&m.content)[..12], m.status.as_str()));
                        }
                    }
                    facts.sort();
                    outcomes.push(format!("{}:{turn_hash}:{}", c.id, if facts.is_empty() { "none".to_string() } else { facts.join(",") }));
                    continue;
                }
                let first = p.records()[0];
                let status = if first.is_nil() {
                    "refused".to_string()
                } else {
                    self.store.get(tenant, first).await?.map(|m| m.status.as_str().to_string()).unwrap_or_else(|| "gone".into())
                };
                outcomes.push(format!("{}:{turn_hash}:{status}", c.id));
            }
        }
        Ok((counts, outcomes))
    }

    /// A suite made from a sample of the tenant's own memory (TPL-08): each sampled subject is
    /// a conversation, each of its records a turn that expects what the store did with it,
    /// and each recorded recall whose first record is still current a question. It is a
    /// reference of how the engine treats the tenant's data today, for the regression gate
    /// and `memhouse eval run`; nobody labelled it. Nothing is stored but one audit event
    /// (`eval.sample`: the counts and the suite's hash, never content). The suite holds the
    /// records' text and the recorded queries: registering it keeps a copy that a later
    /// deletion of a record or a subject does not reach.
    pub async fn eval_sample(&self, tenant: &str, opts: &SampleOptions, by: &str) -> anyhow::Result<Sampled> {
        if !(1..=5000).contains(&opts.limit) || !(1..=1000).contains(&opts.max_turns) || !(0..=3650).contains(&opts.question_days) {
            return Err(crate::error::invalid("a sample takes 1 to 5000 subjects, 1 to 1000 records of each, and questions from 0 to 3650 days"));
        }
        let subjects: Vec<String> = if opts.subjects.is_empty() {
            // The tenant's most recently written subjects. A replay's own subjects (`eval:`)
            // are in scratch tenants only, so none is among them.
            let all = self.store.subjects_sampled(tenant, if opts.prefix.is_some() { 100_000 } else { opts.limit }).await?;
            all.into_iter().filter(|s| opts.prefix.as_deref().is_none_or(|p| s.starts_with(p))).take(opts.limit).collect()
        } else {
            let mut seen = std::collections::HashSet::new();
            opts.subjects.iter().filter(|s| seen.insert(s.as_str())).take(opts.limit).cloned().collect()
        };
        // Recorded recalls by subject, oldest first: `(query, records returned, best first)`.
        let mut asked: HashMap<String, Vec<(String, Vec<Uuid>)>> = HashMap::new();
        if opts.question_days > 0 {
            let since = Utc::now() - chrono::Duration::days(opts.question_days);
            for r in self.store.recalls_recent(tenant, since, SAMPLE_RECALLS).await?.into_iter().rev() {
                let mut returned = r.returned;
                returned.sort_by_key(|x| x.rank);
                asked.entry(r.subject).or_default().push((r.query, returned.into_iter().map(|x| x.id).collect()));
            }
        }
        let mut skipped = std::collections::BTreeMap::new();
        let (mut conversations, mut records, mut questions) = (vec![], 0, 0);
        for subject in &subjects {
            // The subject's newest records, as a list returns them, within the labels the
            // tenant's governance and policy let anyone read.
            let (mut taken, mut offset) = (vec![], 0);
            while taken.len() < opts.max_turns {
                let page = self.list(Some(tenant.into()), Some(subject.clone()), None, (opts.max_turns - taken.len()).min(1000), offset, true).await?;
                let n = page.len();
                offset += n;
                taken.extend(page);
                if n == 0 {
                    break;
                }
            }
            let id = format!("s{:05}", conversations.len() + 1);
            if let Some((c, q)) = sample_conversation(&id, taken, asked.get(subject).map(Vec::as_slice).unwrap_or(&[]), &mut skipped) {
                records += c.sessions.iter().map(|s| s.turns.len()).sum::<usize>();
                questions += q;
                conversations.push(c);
            }
        }
        if conversations.is_empty() {
            return Err(crate::error::invalid(format!("tenant {tenant} has no record to sample in {} subject(s)", subjects.len())));
        }
        let suite = Suite {
            format: SUITE_FORMAT,
            name: opts.name.clone(),
            description: format!(
                "Sampled from the memory of tenant {tenant} on {}: {} subjects, {records} records, {questions} recorded questions. The expectations are what the store held then.",
                Utc::now().format("%Y-%m-%d"),
                conversations.len()
            ),
            language: None,
            k: 5,
            conversations,
        };
        suite.validate()?;
        let hash = suite.hash();
        let detail =
            serde_json::json!({ "suite": suite.name, "hash": hash, "subjects": suite.conversations.len(), "records": records, "questions": questions, "skipped": skipped });
        self.store.audit(by, "eval.sample", tenant, None, None, detail).await?;
        Ok(Sampled { subjects: suite.conversations.len(), suite, hash, records, questions, skipped })
    }

    /// Register a suite for the tenant (QUAL-04), replacing one of the same name.
    pub async fn eval_suite_put(&self, tenant: &str, suite: &Suite, by: &str) -> anyhow::Result<StoredSuite> {
        suite.validate()?;
        let stored = StoredSuite { tenant: tenant.into(), name: suite.name.clone(), hash: suite.hash(), suite: suite.clone(), created_by: by.into(), created_at: Utc::now() };
        self.store.eval_suite_put(&stored).await?;
        let event = stored.put_event(by);
        self.store.audit(by, &event.action, tenant, None, None, event.detail).await?;
        Ok(stored)
    }

    pub async fn eval_suite_delete(&self, tenant: &str, name: &str, by: &str) -> anyhow::Result<bool> {
        let gone = self.store.eval_suite_delete(tenant, name).await?;
        if gone {
            let event = suite_delete_event(by, name);
            self.store.audit(by, &event.action, tenant, None, None, event.detail).await?;
        }
        Ok(gone)
    }

    /// Replay a suite and keep the result with the policy version it ran under (QUAL-04).
    pub async fn eval_record(&self, tenant: &str, suite: &Suite, policy: Option<Arc<CompiledPolicy>>, trigger: EvalTrigger) -> anyhow::Result<EvalRun> {
        let run = self.eval_replay(tenant, suite, policy, trigger).await?;
        self.store.eval_run_put(&run).await?;
        Ok(run)
    }

    /// The regression gate for a policy change (QUAL-05), between two policies the caller
    /// names and over the suites the caller read: `suites` are replayed under `active` and
    /// under `candidate`, on the same items, whatever is active or registered for the tenant
    /// by now. The caller commits the change under the condition that both still are the
    /// tenant's (an approval, a template command). `None` when `suites` is empty or the gate
    /// is turned off.
    ///
    /// Both runs are stored; the candidate's, whose ids come with the report, as those of a
    /// refused change: evidence, and never a reference. The commit itself marks them passed,
    /// in its own transaction, so they are references exactly when the change is there.
    pub async fn eval_gate_between(
        &self,
        tenant: &str,
        active: Arc<CompiledPolicy>,
        candidate: Arc<CompiledPolicy>,
        suites: &[StoredSuite],
    ) -> anyhow::Result<Option<(GateReport, Vec<Uuid>)>> {
        let Some((report, replays)) = self.eval_gate_over(tenant, active, candidate, suites, true).await? else { return Ok(None) };
        let mut ids = vec![];
        for mut run in replays {
            run.gate_passed = Some(false);
            self.store.eval_run_put(&run).await?;
            ids.push(run.id);
        }
        Ok(Some((report, ids)))
    }

    /// What [`Engine::eval_gate_between`] would report, with no run stored: neither replay
    /// becomes a reference, and the run history holds only what changes and operators ran.
    pub async fn eval_gate_preview(&self, tenant: &str, active: Arc<CompiledPolicy>, candidate: Arc<CompiledPolicy>, suites: &[StoredSuite]) -> anyhow::Result<Option<GateReport>> {
        Ok(self.eval_gate_over(tenant, active, candidate, suites, false).await?.map(|(report, _)| report))
    }

    /// The gate's comparison, and the candidate's replays, which are not stored here. With
    /// `record`, a reference that had to be replayed is.
    async fn eval_gate_over(
        &self,
        tenant: &str,
        active: Arc<CompiledPolicy>,
        candidate: Arc<CompiledPolicy>,
        suites: &[StoredSuite],
        record: bool,
    ) -> anyhow::Result<Option<(GateReport, Vec<EvalRun>)>> {
        if !self.cfg.eval.gate || suites.is_empty() {
            return Ok(None);
        }
        let limits = self.cfg.eval.limits();
        let fingerprint = self.fingerprint();
        let (mut findings, mut replays) = (vec![], vec![]);
        for s in suites {
            // The active policy's replay of these items by this engine is reused when it exists.
            let known = self.store.eval_runs(tenant, Some(&s.name), 50).await?;
            let reusable = |r: &EvalRun| r.suite_hash == s.hash && r.policy_version == active.version && r.fingerprint == fingerprint && r.gate_passed != Some(false);
            let before = match known.into_iter().find(reusable) {
                Some(r) => r,
                None if record => self.eval_record(tenant, &s.suite, Some(active.clone()), EvalTrigger::PolicyChange).await?,
                None => self.eval_replay(tenant, &s.suite, Some(active.clone()), EvalTrigger::PolicyChange).await?,
            };
            let after = self.eval_replay(tenant, &s.suite, Some(candidate.clone()), EvalTrigger::PolicyChange).await?;
            findings.extend(compare(&s.name, &before.metrics, &after.metrics, &limits));
            replays.push(after);
        }
        let passed = findings.iter().all(|f| f.passed);
        Ok(Some((GateReport { passed, before_policy: active.version.clone(), after_policy: candidate.version.clone(), findings }, replays)))
    }

    /// The regression gate for an engine or model change (QUAL-05): replay every suite of the
    /// tenant now and compare each with its last stored replay of the same items. `None` when
    /// there is nothing to compare with yet (the replays are stored as the first reference).
    pub async fn eval_gate_now(&self, tenant: &str) -> anyhow::Result<Option<GateReport>> {
        let suites = self.store.eval_suites(tenant).await?;
        let policy = self.policy_for(tenant).await?;
        let limits = self.cfg.eval.limits();
        let (mut findings, mut before_policy, mut replays) = (vec![], None, vec![]);
        for s in &suites {
            // The reference: the last replay of these items that did not belong to a failed
            // gate, however many failed ones came after it, so a failed gate fails again.
            // One that was scored another way says nothing about this one: with none scored
            // like it, this replay is the first reference.
            let last = self.store.eval_reference(tenant, &s.name, &s.hash, SCORING).await?;
            let now = self.eval_replay(tenant, &s.suite, Some(policy.clone()), EvalTrigger::ModelChange).await?;
            let compared = last.is_some();
            if let Some(last) = last {
                findings.extend(compare(&s.name, &last.metrics, &now.metrics, &limits));
                before_policy.get_or_insert(last.policy_version);
            }
            replays.push((now, compared));
        }
        // One decision over all suites; a replay with nothing to compare with becomes a first
        // reference only if the gate as a whole did not fail.
        let passed = findings.iter().all(|f| f.passed);
        for (mut run, compared) in replays {
            // A first replay made while the gate failed is of the engine that failed it: it is
            // not a reference either.
            run.gate_passed = if compared || !passed { Some(passed) } else { None };
            self.store.eval_run_put(&run).await?;
        }
        Ok(before_policy.map(|b| GateReport { passed: findings.iter().all(|f| f.passed), before_policy: b, after_policy: policy.version.clone(), findings }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suite(yaml_like: &str) -> Suite {
        serde_json::from_str(yaml_like).unwrap()
    }

    #[test]
    fn validates_names_keys_and_questions() {
        let ok = suite(
            r#"{"name":"s1","conversations":[{"id":"a","sessions":[{"turns":[{"say":"I live in Lisbon.","key":"city"},{"say":"I might move.","expect":"hold"}],
                "ask":[{"q":"Where do I live?","key":"city"}]}]}]}"#,
        );
        ok.validate().unwrap();
        assert_eq!((ok.k, ok.format, ok.turns()), (5, 1, 2));
        assert_eq!(ok.hash(), ok.clone().hash());
        let mut bad = ok.clone();
        bad.conversations[0].sessions[0].ask[0].key = "pet".into();
        assert!(bad.validate().unwrap_err().to_string().contains("no earlier turn commits"));
        let mut bad = ok.clone();
        bad.name = "has space".into();
        assert!(bad.validate().is_err());
        let mut bad = ok.clone();
        bad.conversations.push(bad.conversations[0].clone());
        assert!(bad.validate().unwrap_err().to_string().contains("used twice"));
        assert!(serde_json::from_str::<Suite>(r#"{"name":"s","conversations":[],"extra":1}"#).is_err());
    }

    #[test]
    fn a_fact_stands_for_a_turn_only_when_it_says_the_same() {
        assert!(restates("I live in Lisbon.", "The user lives in Lisbon."));
        assert!(restates("I no longer live in Lisbon; I now live in Porto.", "The user moved from Lisbon and now lives in Porto."));
        assert!(restates("I follow a vegetarian diet.", "The user follows a vegetarian diet."));
        // A correction names the old value too; the fact with the new one alone is right.
        assert!(restates("I no longer live in Lisbon; I now live in Porto.", "The user lives in Porto."));
        // The wrong value, or another thing altogether, cited to the same turn.
        assert!(!restates("I live in Lisbon.", "The user lives in Berlin."));
        assert!(!restates("I follow a vegetarian diet.", "The user enjoys skiing in Austria."));
        assert!(!restates("My phone is a Pixel 9.", "The user's phone is a Pixel 8."));
        // A fact that negates the turn contradicts it.
        assert!(!restates("I live in Lisbon.", "The user does not live in Lisbon."));
        assert!(!restates("I live in Lisbon.", "The user doesn't live in Lisbon anymore."));
    }

    #[test]
    fn metrics_are_ratios_of_the_counts() {
        let c = EvalCounts {
            truth: 10,
            truth_stored: 8,
            stored: 10,
            stored_true: 8,
            questions: 4,
            first_correct: 2,
            found: 4,
            corrected_questions: 2,
            stale_returned: 1,
            held: 5,
            held_committed: 1,
            ..Default::default()
        };
        let m = c.metrics();
        assert_eq!((m.storage_precision, m.storage_recall), (Some(0.8), Some(0.8)));
        assert!((m.storage_f1.unwrap() - 0.8).abs() < 1e-9);
        assert_eq!((m.retrieval_precision, m.retrieval_recall), (Some(0.5), Some(1.0)));
        assert!((m.retrieval_f1.unwrap() - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!((m.stale_rate, m.contamination_rate), (Some(0.5), Some(0.2)));
        // Nothing to measure on: no value, not zero.
        let empty = EvalCounts::default().metrics();
        assert_eq!((empty.retrieval_f1, empty.stale_rate, empty.contamination_rate), (None, None, None));
        // Truth exists and nothing was stored: precision and F1 are 0, not missing.
        let none = EvalCounts { truth: 3, ..Default::default() }.metrics();
        assert_eq!((none.storage_recall, none.storage_f1), (Some(0.0), Some(0.0)));
        let mut sum = c;
        sum.add(&c);
        assert_eq!(sum.metrics(), m);
    }

    #[test]
    fn the_gate_fails_on_a_drop_or_a_rise_past_its_limits() {
        let limits = GateLimits { max_f1_drop: 2.0, max_stale_rise: 1.0, max_contamination_rise: 1.0 };
        let before = EvalMetrics { storage_f1: Some(0.90), retrieval_f1: Some(0.80), stale_rate: Some(0.02), contamination_rate: Some(0.0), ..Default::default() };
        let same = compare("s", &before, &before, &limits);
        assert!(same.len() == 4 && same.iter().all(|f| f.passed));
        let within = EvalMetrics { storage_f1: Some(0.88), retrieval_f1: Some(0.85), stale_rate: Some(0.03), contamination_rate: Some(0.01), ..Default::default() };
        assert!(compare("s", &before, &within, &limits).iter().all(|f| f.passed));
        let worse = EvalMetrics { storage_f1: Some(0.879), retrieval_f1: Some(0.80), stale_rate: Some(0.40), contamination_rate: Some(0.0), ..Default::default() };
        let f = compare("s", &before, &worse, &limits);
        let failed: Vec<&str> = f.iter().filter(|x| !x.passed).map(|x| x.metric.as_str()).collect();
        assert_eq!(failed, ["storage_f1", "stale_rate"]);
        let report = GateReport { passed: false, before_policy: "gov-a".into(), after_policy: "policy-v2-b".into(), findings: f };
        let text = report.text(false);
        assert!(
            text.contains("regression gate failed: policy-v2-b against gov-a")
                && text.contains("stale_rate 2.0 -> 40.0 (+38.0 points, limit 1.0)")
                && !text.contains("retrieval_f1")
        );
        // A metric one side can't measure is left out.
        assert_eq!(compare("s", &before, &EvalMetrics::default(), &limits).len(), 0);
        // A suite with code: its two shares are compared too, and a fall of either fails.
        let code = EvalMetrics { touched_recall: Some(1.0), stale_withheld: Some(1.0), ..before };
        assert!(compare("s", &code, &code, &limits).len() == 6);
        let fell = compare("s", &code, &EvalMetrics { touched_recall: Some(0.0), stale_withheld: Some(0.97), ..code }, &limits);
        let failed: Vec<&str> = fell.iter().filter(|x| !x.passed).map(|x| x.metric.as_str()).collect();
        assert_eq!(failed, ["touched_recall", "stale_withheld"]);
    }
}
