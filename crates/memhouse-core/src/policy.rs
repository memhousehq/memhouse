// SPDX-License-Identifier: Apache-2.0
//! Policy engine v1 (G08): behaviour policy as a structured spec, compiled under governance,
//! approved before it runs, versioned and rolled back (POL-01, POL-03, POL-04, POL-08).
//!
//! **Precedence** (PR-1): the security baseline, then tenant governance (`[governance]` and
//! `[access]` in the configuration), then the behaviour policy. The compiler starts from
//! governance and lets a spec only tighten it: a setting that would loosen it fails compilation
//! with a message naming the governance rule it would break. Settings a spec leaves out keep
//! their configured values, so the configuration compiles to the default policy (`gov-…`) and
//! stays the bootstrap; configuration never rewrites memory records (CFG-07).
//!
//! **Lifecycle**: `propose` stores a spec as the tenant's next numbered version; `approve`, by a
//! named approver, compiles it again and activates it; `rollback` activates an earlier approved
//! version or the default. Only approved specs execute: activation is refused in the database
//! too. Every step, and every refusal, is audited (`policy.*`). Engines pick up an activation
//! within [`REFRESH`], at once in the process that made it, without a restart.
//!
//! **Provenance** (GOV-03): every record carries the version of the compiled policy that admitted
//! it, every write and recall span carries it, and the compiled body is kept in `mh_policy`.

use crate::config::{Admission, Config, MemoryConfig};
use crate::engine::{content_hash, Engine};
use crate::error;
use crate::types::MemoryKind;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod layers;
pub use layers::*;

/// The spec format this build reads.
pub const SPEC_FORMAT: u32 = 1;
/// How long an engine trusts its cached policy before it asks the store which version is active.
pub const REFRESH: Duration = Duration::from_secs(2);

fn spec_format() -> u32 {
    SPEC_FORMAT
}

/// A behaviour policy as authored (TOML or JSON). Every section and field is optional: what a spec
/// leaves out keeps the governance or configured value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicySpec {
    /// Spec format; 1.
    #[serde(default = "spec_format")]
    pub format: u32,
    /// A short name: letters, digits, `.`, `_` and `-`.
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub scope: SpecScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_types: Option<SpecMemoryTypes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_gate: Option<SpecWriteGate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<SpecRetention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redaction: Option<SpecRedaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall: Option<SpecRecall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranking: Option<SpecRanking>,
    /// Per-type rules (MEM-01): one optional section per memory type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub types: Option<SpecTypes>,
    /// The languages the tenant's text is read in (G36).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<SpecLanguage>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecLanguage")]
pub struct SpecLanguage {
    /// Some of the server's enabled languages (`[language] enabled`): the tenant's writes and
    /// questions are detected among these only. It narrows what statements are read as, never
    /// the injection screen, which always applies every enabled language's phrases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<Vec<String>>,
}

/// What the policy governs: one tenant. The scope of a team's or an agent's layer (POL-06) is read by
/// the build that merges layers, and is an unknown field here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecScope")]
pub struct SpecScope {
    pub tenant: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecMemoryTypes")]
pub struct SpecMemoryTypes {
    /// Kinds that may be written; writes of other kinds are refused. Default: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Vec<MemoryKind>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecWriteGate")]
pub struct SpecWriteGate {
    /// `auto` or `review`; `auto` only where governance doesn't require review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<Admission>,
    /// Cosine similarity at which a new memory counts as a duplicate (0.5 to 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_threshold: Option<f32>,
    /// At most governance's `max_content_chars`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_content_chars: Option<usize>,
    /// Always on (security baseline); may be stated, never turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_injection: Option<bool>,
    /// Whether a correction, or the same statement with a changed value, supersedes what it
    /// updates (QUAL-01; the default). With `false` both versions stay current: for tenants that
    /// keep every statement as it was made. The regression gate measures what that costs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrections: Option<bool>,
    /// Source patterns added to those governance does not trust (GOV-10): a write from a
    /// matching source waits for a reviewer. A policy may add patterns, never remove them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untrusted_sources: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecRetention")]
pub struct SpecRetention {
    /// Days after which episodic memory is purged; 0 keeps it. Where governance purges, at most
    /// its days and never 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episodic_days: Option<u32>,
    /// Lifetime of working memory written without `expires_at` (1 second to 30 days).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_ttl_secs: Option<u64>,
    /// Retention of one memory type within one scope (GOV-06): `[[retention.scopes]]` with
    /// `level`, `value`, `kind` and `days`. Where two rules match a record, the more specific
    /// level wins (session, user, agent, team, org, subject), and any of them wins over the
    /// type's own `retention_days`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<RetentionScope>,
}

/// Retention of one memory type within one scope (GOV-06).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyRetentionScope")]
pub struct RetentionScope {
    /// `subject`, `org`, `team`, `agent`, `user` or `session`.
    pub level: crate::governance::ScopeLevel,
    /// The subject, org, team, agent, user or session the rule is for.
    pub value: String,
    /// The memory type; not `working`, which expires by its TTL.
    pub kind: MemoryKind,
    /// Days after which the scope's records of the type are purged; 0 keeps them whatever the
    /// type's own rule says. For `episodic`, within governance's limit.
    pub days: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecRedaction")]
pub struct SpecRedaction {
    /// Categories redacted before anything is stored; must include every governance category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<String>>,
    /// What happens to a match, by category (GOV-05): `mask`, `redact` or `reject`. A policy
    /// may make a category's action stricter than governance's (mask < redact < reject), never
    /// looser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<std::collections::BTreeMap<String, crate::config::RedactAction>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecRecall")]
pub struct SpecRecall {
    /// Labels never read; must include every label governance denies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denied_labels: Option<Vec<String>>,
    /// Audit every recall; can't be turned off where governance turns it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_reads: Option<bool>,
    /// The org partition (TPL-02): subjects that hold the organisation's own knowledge
    /// (help-centre articles), not a customer's. A recall of any other subject also searches
    /// them, for a caller who may read them, and marks what it found there (`org` on the hit).
    /// At most 4 subjects, named exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_subjects: Option<Vec<String>>,
}

/// Ranking weights (the meaning of each is in `[memory]` of the configuration reference).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecRanking")]
pub struct SpecRanking {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_k: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rrf_k: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyword_weight: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_weight: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recency_weight: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recency_half_life_days: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relevance_weight: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_weight: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validity_weight: Option<f32>,
    /// Leave near-duplicates out of a recall (ECON-03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_cosine: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_overlap: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_analysis: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_weight: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_top: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_top_weight: Option<f32>,
    /// Memories returned beyond `default_k` for a question that asks for a count or a list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_extra: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subquery_weight: Option<f32>,
}

/// What a write of a type must pass before it is committed (MEM-01), loosest first. The
/// injection screen and redaction are not part of it: they apply to every type (security
/// baseline).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TypeGate {
    /// Committed as written: no statement gate, no duplicate check, no review (working memory).
    None,
    /// Committed when its source is verified: the writer is an authenticated principal and the
    /// record says where it came from (episodic memory). What was said is not judged.
    Source,
    /// The statement gate (QUAL-02): plans and speculation are held, duplicates rejected,
    /// corrections supersede (semantic memory).
    Full,
    /// The statement gate, and only explicit statements commit: a write marked as an inferred
    /// signal (`metadata.signal`) is held until the same signal has been seen
    /// `intake.preference_signals` times (preferences).
    Explicit,
    /// The statement gate, and a proposal waits for explicit confirmation by a reviewer even
    /// where proposals are otherwise admitted automatically (procedural memory, MEM-02).
    Confirmation,
    /// The statement gate, and only the type's approver commits: everyone else proposes
    /// (taxonomic memory, MEM-03).
    Approval,
}

impl TypeGate {
    pub fn as_str(&self) -> &'static str {
        match self {
            TypeGate::None => "none",
            TypeGate::Source => "source",
            TypeGate::Full => "full",
            TypeGate::Explicit => "explicit",
            TypeGate::Confirmation => "confirmation",
            TypeGate::Approval => "approval",
        }
    }

    /// How much must happen before a write commits; a policy may only raise it (PR-1).
    pub fn strictness(&self) -> u8 {
        match self {
            TypeGate::None => 0,
            TypeGate::Source => 1,
            TypeGate::Full | TypeGate::Explicit => 2,
            TypeGate::Confirmation => 3,
            TypeGate::Approval => 4,
        }
    }

    /// Whether an inferred signal (`metadata.signal`) is held until it repeats: under `explicit`
    /// and under every stricter gate, so tightening a type never drops the requirement.
    pub fn holds_signals(&self) -> bool {
        matches!(self, TypeGate::Explicit | TypeGate::Confirmation | TypeGate::Approval)
    }

    /// Whether a proposal waits for a reviewer whatever the admission setting.
    pub fn needs_review(&self) -> bool {
        self.strictness() >= 3
    }

    /// Whether the statement classifier, the duplicate check and corrections apply.
    pub fn judges_statements(&self) -> bool {
        self.strictness() >= 2
    }
}

/// How a type is retrieved (MEM-01). Set by the engine per type; shown in the compiled policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Retrieval {
    /// A session's records come first in its recalls, newest first, from the session cache
    /// (PERF-05); outside a session they are found by hybrid search until they expire.
    SessionCache,
    /// Hybrid search with a probe for the time the question names.
    HybridTime,
    /// Hybrid search plus exact lookup of structured records.
    HybridExact,
    /// Hybrid search, then the same preference at a narrower scope replaces the broader one;
    /// `GET /v1/subjects/{subject}/preferences` lists them in scope order.
    ScopeOrdered,
    /// Matched to the task at hand (from G19); hybrid search until then.
    TaskMatched,
    /// Exact lookup of the term's structured form; also found by hybrid search.
    Exact,
    Hybrid,
}

/// Whose partition a write of a type lands in (ACC-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Partition {
    /// The subject the write names: a note about a patient is stored with the patient.
    Subject,
    /// The verified user the write is made for: their own preferences and procedures are stored
    /// with them, whatever subject the conversation was about.
    Author,
}

/// Who commits a candidate of a type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Approver {
    /// Any principal with `memory:review`.
    Reviewer,
    /// An admin principal with `memory:review`.
    Admin,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyTypeAccess")]
pub struct TypeAccess {
    /// An agent's writes of this type are scoped to that agent: other agents read them only with
    /// a grant (INT-06).
    pub agent_private: bool,
    pub partition: Partition,
    pub approver: Approver,
}

/// The rules of one memory type (MEM-01).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyType")]
pub struct TypePolicy {
    pub gate: TypeGate,
    /// Days after which records of the type are purged; 0 keeps them until superseded or deleted.
    pub retention_days: u32,
    /// Working memory: seconds a record lives after its session's last write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    pub retrieval: Retrieval,
    pub access: TypeAccess,
    /// `commitment` only, and only where the policy holds commitments until they are
    /// fulfilled (TPL-02, TR-TPL-05). Absent otherwise, so a policy without it compiles to
    /// what it compiled to before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commitments: Option<CommitmentRules>,
}

/// How commitments are held where `types.commitment.hold_until_fulfilled` is on: every
/// commitment is stored as a candidate with a due date and becomes `committed` only when the
/// connector of the outside object it names confirms it ([`crate::commitment`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyCommitments")]
pub struct CommitmentRules {
    /// Days after which a commitment written without a due date is due.
    pub default_due_days: u32,
    /// Whether a reviewer's approval fulfils an open commitment. Off: only a connector does.
    pub manual_fulfilment: bool,
}

impl Default for CommitmentRules {
    fn default() -> CommitmentRules {
        CommitmentRules { default_due_days: 14, manual_fulfilment: false }
    }
}

/// The rules of every memory type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyTypes")]
pub struct TypePolicies {
    pub working: TypePolicy,
    pub episodic: TypePolicy,
    pub semantic: TypePolicy,
    pub preference: TypePolicy,
    pub procedural: TypePolicy,
    pub commitment: TypePolicy,
    pub document: TypePolicy,
    pub taxonomic: TypePolicy,
}

impl TypePolicies {
    pub fn of(&self, kind: MemoryKind) -> &TypePolicy {
        match kind {
            MemoryKind::Working => &self.working,
            MemoryKind::Episodic => &self.episodic,
            MemoryKind::Semantic => &self.semantic,
            MemoryKind::Preference => &self.preference,
            MemoryKind::Procedural => &self.procedural,
            MemoryKind::Commitment => &self.commitment,
            MemoryKind::Document => &self.document,
            MemoryKind::Taxonomic => &self.taxonomic,
        }
    }

    fn of_mut(&mut self, kind: MemoryKind) -> &mut TypePolicy {
        match kind {
            MemoryKind::Working => &mut self.working,
            MemoryKind::Episodic => &mut self.episodic,
            MemoryKind::Semantic => &mut self.semantic,
            MemoryKind::Preference => &mut self.preference,
            MemoryKind::Procedural => &mut self.procedural,
            MemoryKind::Commitment => &mut self.commitment,
            MemoryKind::Document => &mut self.document,
            MemoryKind::Taxonomic => &mut self.taxonomic,
        }
    }

    /// The defaults of each type: its own gate, retention, retrieval method and access rules.
    fn defaults(episodic_days: u32, working_ttl_secs: u64) -> TypePolicies {
        let t = |gate, retrieval| TypePolicy {
            gate,
            retention_days: 0,
            ttl_secs: None,
            retrieval,
            access: TypeAccess { agent_private: false, partition: Partition::Subject, approver: Approver::Reviewer },
            commitments: None,
        };
        let mut working = t(TypeGate::None, Retrieval::SessionCache);
        working.ttl_secs = Some(working_ttl_secs);
        // A scratchpad belongs to the agent that keeps it.
        working.access.agent_private = true;
        let mut episodic = t(TypeGate::Source, Retrieval::HybridTime);
        episodic.retention_days = episodic_days;
        let mut taxonomic = t(TypeGate::Approval, Retrieval::Exact);
        taxonomic.access.approver = Approver::Admin;
        TypePolicies {
            working,
            episodic,
            semantic: t(TypeGate::Full, Retrieval::HybridExact),
            preference: t(TypeGate::Explicit, Retrieval::ScopeOrdered),
            procedural: t(TypeGate::Confirmation, Retrieval::TaskMatched),
            commitment: t(TypeGate::Full, Retrieval::Hybrid),
            document: t(TypeGate::Full, Retrieval::Hybrid),
            taxonomic,
        }
    }
}

/// One type's section of a spec (`[types.semantic]`): what it leaves out keeps the type's default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecType")]
pub struct SpecType {
    /// A gate at least as strict as the type's own (`none` < `source` < `full` = `explicit` <
    /// `confirmation` < `approval`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<TypeGate>,
    /// Days after which records of the type are purged; 0 keeps them. For `episodic`, within
    /// governance's limit. Not for `working`, which expires by `ttl_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    /// `working` only: seconds a record lives after its session's last write (1 second to 30 days).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<SpecTypeAccess>,
    /// `commitment` only (TPL-02, TR-TPL-05): every commitment is stored as a candidate with
    /// a due date, whoever wrote it, and is committed only when the connector of the outside
    /// object it names confirms it; one that is not confirmed by its due date expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_until_fulfilled: Option<bool>,
    /// With `hold_until_fulfilled`: days after which a commitment written without a due date
    /// is due (1 to 3650; 14 when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_due_days: Option<u32>,
    /// With `hold_until_fulfilled`: a reviewer's approval fulfils an open commitment. Off by
    /// default: only a connector's confirmation does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_fulfilment: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecTypeAccess")]
pub struct SpecTypeAccess {
    /// Scope agents' writes of this type to the writing agent. May be turned on, not off where it
    /// is the type's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_private: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<Partition>,
    /// `admin` anywhere; `reviewer` only where it is the type's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver: Option<Approver>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecTypes")]
pub struct SpecTypes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working: Option<SpecType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episodic: Option<SpecType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<SpecType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preference: Option<SpecType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedural: Option<SpecType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commitment: Option<SpecType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<SpecType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taxonomic: Option<SpecType>,
}

impl SpecTypes {
    pub fn of(&self, kind: MemoryKind) -> Option<&SpecType> {
        match kind {
            MemoryKind::Working => self.working.as_ref(),
            MemoryKind::Episodic => self.episodic.as_ref(),
            MemoryKind::Semantic => self.semantic.as_ref(),
            MemoryKind::Preference => self.preference.as_ref(),
            MemoryKind::Procedural => self.procedural.as_ref(),
            MemoryKind::Commitment => self.commitment.as_ref(),
            MemoryKind::Document => self.document.as_ref(),
            MemoryKind::Taxonomic => self.taxonomic.as_ref(),
        }
    }
}

/// The approved spec a compiled policy came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicySpecRef")]
pub struct SpecRef {
    pub name: String,
    /// The spec's version number; absent for a draft that was only validated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    pub spec_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyMemoryTypes")]
pub struct MemoryTypes {
    pub allowed: Vec<MemoryKind>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyWriteGate")]
pub struct WriteGate {
    pub admission: Admission,
    pub dedup_threshold: f32,
    pub max_content_chars: usize,
    pub quarantine_injection: bool,
    /// Corrections and changed values supersede what they update (QUAL-01).
    #[serde(default = "yes")]
    pub corrections: bool,
    /// Source patterns whose writes wait for a reviewer (GOV-10).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untrusted_sources: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyRetention")]
pub struct Retention {
    pub episodic_days: u32,
    pub working_ttl_secs: u64,
    /// Rules for one type within one scope (GOV-06), which win over the type's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<RetentionScope>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyRedaction")]
pub struct Redaction {
    pub categories: Vec<String>,
    /// The action of each category that is not simply redacted (GOV-05).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub actions: std::collections::BTreeMap<String, crate::config::RedactAction>,
}

impl Redaction {
    /// The categories as the detector takes them: a category whose matches are masked or
    /// refused carries its action (`card:mask`, `ssn:reject`).
    pub fn rules(&self) -> Vec<String> {
        self.categories
            .iter()
            .map(|c| match self.actions.get(c) {
                Some(a) if *a != crate::config::RedactAction::Redact => format!("{c}:{}", a.as_str()),
                _ => c.clone(),
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyRecall")]
pub struct RecallRules {
    pub denied_labels: Vec<String>,
    pub audit_reads: bool,
    /// The org partition: subjects a recall of any other subject also searches (TPL-02).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub org_subjects: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyRanking")]
pub struct Ranking {
    pub default_k: usize,
    pub candidates: usize,
    pub rrf_k: f32,
    pub keyword_weight: f32,
    pub vector_weight: f32,
    pub recency_weight: f32,
    pub recency_half_life_days: f32,
    pub query_analysis: bool,
    pub window_weight: f32,
    pub window_top: usize,
    pub window_top_weight: f32,
    pub subquery_weight: f32,
    /// Weights of the final score's features (HYB-05): relevance, confidence and validity next
    /// to `recency_weight`. Bodies compiled before they existed rank by relevance and recency.
    #[serde(default = "one")]
    pub relevance_weight: f32,
    #[serde(default)]
    pub confidence_weight: f32,
    #[serde(default)]
    pub validity_weight: f32,
    /// Near-duplicate removal in packing (ECON-03) and its two thresholds.
    #[serde(default)]
    pub dedup: bool,
    #[serde(default = "one")]
    pub dedup_cosine: f32,
    #[serde(default = "one")]
    pub dedup_overlap: f32,
    /// Memories returned beyond `default_k` for a question that asks for a count or a list.
    /// Left out of the body at 0, so bodies compiled before it existed stay the same.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub list_extra: usize,
}

fn one() -> f32 {
    1.0
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl Ranking {
    fn from_config(m: &MemoryConfig) -> Ranking {
        Ranking {
            default_k: m.default_k,
            candidates: m.candidates,
            rrf_k: m.rrf_k,
            keyword_weight: m.keyword_weight,
            vector_weight: m.vector_weight,
            recency_weight: m.recency_weight,
            recency_half_life_days: m.recency_half_life_days,
            query_analysis: m.query_analysis,
            window_weight: m.window_weight,
            window_top: m.window_top,
            window_top_weight: m.window_top_weight,
            subquery_weight: m.subquery_weight,
            relevance_weight: m.relevance_weight,
            confidence_weight: m.confidence_weight,
            validity_weight: m.validity_weight,
            dedup: m.recall_dedup,
            dedup_cosine: m.recall_dedup_cosine,
            dedup_overlap: m.recall_dedup_overlap,
            list_extra: m.list_extra,
        }
    }

    /// The ranking a stored policy body ran with (`None` for bodies from before G08).
    pub fn of_body(body: &Value) -> Option<Ranking> {
        serde_json::from_value(body.get("ranking")?.clone()).ok()
    }
}

/// Everything a policy decides, with nothing left unset: the body stored in `mh_policy`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompiledPolicyBody")]
pub struct CompiledBody {
    pub tenant: String,
    /// The spec it was compiled from; absent for the default policy (the configuration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<SpecRef>,
    pub memory_types: MemoryTypes,
    /// Each type's gate, retention, retrieval method and access rules (MEM-01).
    pub types: TypePolicies,
    pub write_gate: WriteGate,
    /// `episodic_days` and `working_ttl_secs` repeat `types.episodic.retention_days` and
    /// `types.working.ttl_secs`.
    pub retention: Retention,
    pub redaction: Redaction,
    pub recall: RecallRules,
    pub ranking: Ranking,
    /// Access-decision values (D-01…D-07), from the decision register in G28.
    pub decisions: Value,
    /// The languages the tenant's text is detected among; absent means every enabled one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub languages: Option<Vec<String>>,
    /// The layers merged over the tenant's policy, in order (POL-06): written by a
    /// [`PolicyLayers`] only, and absent, hash and all, from every policy of the engine's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(skip)]
    pub layers: Vec<Value>,
}

/// A compiled policy and the version records and traces are stamped with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CompiledPolicy {
    /// `gov-<hash>` for the default policy, `policy-v<n>-<hash>` for an approved spec,
    /// `draft-<hash>` for one only validated. The hash is of the body, so equal policies get
    /// equal versions on every node.
    pub version: String,
    pub policy: CompiledBody,
    /// What an active spec sets and this process does not run, because it does not compile here
    /// ([`Engine::policy_running`]); empty for a spec that compiles. In the status's warning, not
    /// in the body.
    #[serde(skip)]
    #[schemars(skip)]
    pub left_out: Vec<String>,
}

impl CompiledPolicy {
    pub fn new(body: CompiledBody) -> CompiledPolicy {
        let hash = &content_hash(&serde_json::to_string(&body).unwrap_or_default())[..12];
        let version = match &body.spec {
            _ if !body.layers.is_empty() => format!("{LAYERED_PREFIX}{hash}"),
            None => format!("gov-{hash}"),
            Some(SpecRef { version: Some(n), .. }) => format!("policy-v{n}-{hash}"),
            Some(_) => format!("draft-{hash}"),
        };
        CompiledPolicy { version, policy: body, left_out: vec![] }
    }

    /// As kept in `mh_policy` and exported in the Memory Format.
    pub fn line(&self) -> crate::format::PolicyLine {
        crate::format::PolicyLine { version: self.version.clone(), body: serde_json::to_value(&self.policy).unwrap_or_default(), created_at: Utc::now() }
    }

    /// Whether writes of this kind are allowed.
    pub fn allows(&self, kind: MemoryKind) -> bool {
        self.policy.memory_types.allowed.contains(&kind)
    }

    /// The rules of a memory type (MEM-01).
    pub fn of(&self, kind: MemoryKind) -> &TypePolicy {
        self.policy.types.of(kind)
    }

    /// The refusal for a write of a kind the policy doesn't allow.
    pub fn kind_refused(&self, kind: MemoryKind) -> anyhow::Error {
        error::invalid(format!("kind {kind} is not allowed by policy {} (memory_types.allowed)", self.version))
    }
}

/// A setting that doesn't compile, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyViolation")]
pub struct Violation {
    /// The spec field, e.g. `retention.episodic_days`.
    pub path: String,
    /// `PR-1` (would loosen governance), `baseline` (the security floor), `range`, `unknown`,
    /// `scope` or `format`.
    pub rule: String,
    pub message: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// One `invalid_request` error listing every violation.
pub fn violations_error(v: &[Violation]) -> anyhow::Error {
    let lines: Vec<String> = v.iter().map(|v| format!("  - {v}")).collect();
    error::invalid(format!("the policy does not compile ({} problem{}):\n{}", v.len(), if v.len() == 1 { "" } else { "s" }, lines.join("\n")))
}

/// Read a spec from TOML, or JSON when the text starts with `{`.
pub fn parse_spec(text: &str) -> anyhow::Result<PolicySpec> {
    let t = text.trim_start();
    let r: Result<PolicySpec, String> = if t.starts_with('{') { serde_json::from_str(t).map_err(|e| e.to_string()) } else { toml::from_str(t).map_err(|e| e.to_string()) };
    r.map_err(|e| error::invalid(format!("the policy spec can't be read: {}", e.trim())))
}

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Names with the scratch mark belong to evaluation replays: the queue hands their writes to the
/// replaying engine only, so an ordinary tenant can't have one (its writes would wait for a
/// worker that never takes them).
fn served_tenant(tenant: &str) -> anyhow::Result<()> {
    if tenant.contains(crate::eval::SCRATCH_MARK) {
        return Err(error::invalid(format!("tenant names containing '{}' are reserved for evaluation replays", crate::eval::SCRATCH_MARK)));
    }
    Ok(())
}

/// The configuration as a policy: what runs while no spec is active, and the governance every
/// spec is compiled against.
pub fn default_policy(cfg: &Config, tenant: &str) -> CompiledPolicy {
    CompiledPolicy::new(governance(cfg, tenant))
}

fn governance(cfg: &Config, tenant: &str) -> CompiledBody {
    let g = &cfg.governance;
    // The floor holds even for a configuration built in code without `Config::check_floor`.
    let mut redact = g.redact.clone();
    redact.push("secret".into());
    CompiledBody {
        tenant: tenant.to_string(),
        spec: None,
        memory_types: MemoryTypes { allowed: MemoryKind::ALL.to_vec() },
        types: TypePolicies::defaults(g.episodic_retention_days, cfg.memory.working_ttl_secs),
        write_gate: WriteGate {
            admission: cfg.access.admission,
            dedup_threshold: cfg.memory.dedup_threshold,
            max_content_chars: g.max_content_chars,
            quarantine_injection: true,
            corrections: true,
            untrusted_sources: sorted(&g.untrusted_sources),
        },
        retention: Retention { episodic_days: g.episodic_retention_days, working_ttl_secs: cfg.memory.working_ttl_secs, scopes: vec![] },
        redaction: Redaction {
            categories: ordered_categories(&redact),
            // Only what differs from plain redaction, and only for categories that are on.
            actions: g.actions.iter().filter(|(c, a)| redact.contains(c) && **a != crate::config::RedactAction::Redact).map(|(c, a)| (c.clone(), *a)).collect(),
        },
        recall: RecallRules { denied_labels: sorted(&g.denied_labels), audit_reads: g.audit_reads, org_subjects: vec![] },
        ranking: Ranking::from_config(&cfg.memory),
        decisions: json!({}),
        languages: None,
        layers: vec![],
    }
}

/// Known categories in `gate::CATEGORIES` order, then unknown ones (reported by the compiler).
fn ordered_categories(c: &[String]) -> Vec<String> {
    let mut out: Vec<String> = crate::gate::CATEGORIES.iter().filter(|k| c.iter().any(|x| x == *k)).map(|s| s.to_string()).collect();
    out.extend(sorted(c).into_iter().filter(|x| !crate::gate::CATEGORIES.contains(&x.as_str())));
    out
}

fn sorted(v: &[String]) -> Vec<String> {
    let mut v = v.to_vec();
    v.sort();
    v.dedup();
    v
}

/// Compile a spec for `tenant` under the configuration's governance. `version` is the spec's
/// number once proposed. Every problem is reported, not only the first.
pub fn compile(spec: &PolicySpec, cfg: &Config, tenant: &str, version: Option<u32>) -> Result<CompiledPolicy, Vec<Violation>> {
    let gov = governance(cfg, tenant);
    let mut b = gov.clone();
    let mut errs: Vec<Violation> = vec![];
    let mut err = |path: &str, rule: &str, message: String| errs.push(Violation { path: path.into(), rule: rule.into(), message });
    const LOOSEN: &str = "PR-1";
    let pr1 = "a behaviour policy may only make governance stricter (PR-1)";

    if spec.format != SPEC_FORMAT {
        err("format", "format", format!("format {} is not one this build reads (it reads format {SPEC_FORMAT})", spec.format));
    }
    if !valid_name(&spec.name) {
        err("name", "range", "a name is 1 to 64 letters, digits, '.', '_' or '-'".into());
    }
    if spec.scope.tenant != tenant {
        err("scope.tenant", "scope", format!("the spec is for tenant {:?}, not {tenant:?}", spec.scope.tenant));
    }

    if let Some(allowed) = spec.memory_types.as_ref().and_then(|m| m.allowed.as_ref()) {
        if allowed.is_empty() {
            err("memory_types.allowed", "range", "allows no kind at all; leave it out to allow every kind".into());
        }
        b.memory_types.allowed = MemoryKind::ALL.into_iter().filter(|k| allowed.contains(k)).collect();
    }

    if let Some(langs) = spec.language.as_ref().and_then(|l| l.enabled.as_ref()) {
        if langs.is_empty() {
            err("language.enabled", "range", "names no language at all; leave it out to read every enabled language".into());
        }
        for l in langs.iter().filter(|l| !cfg.language.enabled.contains(l)) {
            err(
                "language.enabled",
                "range",
                format!("{l:?} is not a language this server has enabled ([language] enabled = {:?}); a policy can only narrow that list", cfg.language.enabled),
            );
        }
        // In the server's order, so equal policies compile to equal bodies.
        b.languages = Some(cfg.language.enabled.iter().filter(|l| langs.contains(l)).cloned().collect());
    }

    if let Some(w) = &spec.write_gate {
        if let Some(a) = w.admission {
            if a == Admission::Auto && gov.write_gate.admission == Admission::Review {
                err(
                    "write_gate.admission",
                    LOOSEN,
                    format!("\"auto\" commits agents' proposals without review, but governance requires review ([access] admission = \"review\"); {pr1}"),
                );
            }
            b.write_gate.admission = a;
        }
        if let Some(t) = w.dedup_threshold {
            if !(t.is_finite() && t > 0.5 && t <= 1.0) {
                err("write_gate.dedup_threshold", "range", format!("{t} is outside 0.5 (exclusive) to 1"));
            }
            b.write_gate.dedup_threshold = t;
        }
        if let Some(n) = w.max_content_chars {
            if n == 0 {
                err("write_gate.max_content_chars", "range", "0 would refuse every write".into());
            } else if n > gov.write_gate.max_content_chars {
                err(
                    "write_gate.max_content_chars",
                    LOOSEN,
                    format!("{n} is above the governance limit of {} characters ([governance] max_content_chars); {pr1}", gov.write_gate.max_content_chars),
                );
            }
            b.write_gate.max_content_chars = n;
        }
        if let Some(c) = w.corrections {
            b.write_gate.corrections = c;
        }
        if w.quarantine_injection == Some(false) {
            err("write_gate.quarantine_injection", "baseline", "the injection screen is part of the security baseline and can't be turned off (TR-CORE-05)".into());
        }
        if let Some(u) = &w.untrusted_sources {
            if u.iter().any(|p| p.trim().is_empty()) {
                err("write_gate.untrusted_sources", "range", "a source pattern is never empty".into());
            }
            for g in gov.write_gate.untrusted_sources.iter().filter(|g| !u.contains(g)) {
                err(
                    "write_gate.untrusted_sources",
                    LOOSEN,
                    format!("drops {g:?}, which governance does not trust ([governance] untrusted_sources); a behaviour policy may add sources, never remove them (PR-1)"),
                );
            }
            let mut all = u.clone();
            all.extend(gov.write_gate.untrusted_sources.iter().cloned());
            b.write_gate.untrusted_sources = sorted(&all);
        }
    }

    // Episodic retention and the working TTL can be given in `[retention]` (G08) or in the
    // type's own section; both places must agree.
    let typed = |k: MemoryKind| spec.types.as_ref().and_then(|t| t.of(k));
    let episodic_days = match (spec.retention.as_ref().and_then(|r| r.episodic_days), typed(MemoryKind::Episodic).and_then(|t| t.retention_days)) {
        (Some(a), Some(b)) if a != b => {
            err("types.episodic.retention_days", "range", format!("{b} disagrees with retention.episodic_days = {a}; give one of them"));
            None
        }
        (a, b) => a.map(|d| ("retention.episodic_days", d)).or(b.map(|d| ("types.episodic.retention_days", d))),
    };
    if let Some((path, d)) = episodic_days {
        let g = gov.retention.episodic_days;
        if g > 0 && d == 0 {
            err(path, LOOSEN, format!("0 keeps episodic memory forever, but governance purges it after {g} days ([governance] episodic_retention_days); {pr1}"));
        } else if g > 0 && d > g {
            err(path, LOOSEN, format!("{d} days is longer than the {g} days governance allows ([governance] episodic_retention_days); {pr1}"));
        }
        b.retention.episodic_days = d;
        b.types.episodic.retention_days = d;
    }
    let working_ttl = match (spec.retention.as_ref().and_then(|r| r.working_ttl_secs), typed(MemoryKind::Working).and_then(|t| t.ttl_secs)) {
        (Some(a), Some(b)) if a != b => {
            err("types.working.ttl_secs", "range", format!("{b} disagrees with retention.working_ttl_secs = {a}; give one of them"));
            None
        }
        (a, b) => a.map(|t| ("retention.working_ttl_secs", t)).or(b.map(|t| ("types.working.ttl_secs", t))),
    };
    if let Some((path, t)) = working_ttl {
        if !(1..=30 * 86_400).contains(&t) {
            err(path, "range", format!("{t} is outside 1 second to 30 days"));
        }
        b.retention.working_ttl_secs = t;
        b.types.working.ttl_secs = Some(t);
    }

    // Per-type sections (MEM-01): a type's rules may be tightened, never loosened below its own.
    for kind in MemoryKind::ALL {
        let Some(t) = typed(kind) else { continue };
        let name = kind.as_str();
        let own = gov.types.of(kind).clone();
        let slot = b.types.of_mut(kind);
        if let Some(g) = t.gate {
            // `full` is as strict as `explicit` on statements but commits a first inferred
            // signal, so it is not a replacement for it.
            let drops_signals = own.gate.holds_signals() && !g.holds_signals();
            if g.strictness() < own.gate.strictness() || drops_signals {
                err(
                    &format!("types.{name}.gate"),
                    LOOSEN,
                    format!("\"{}\" is looser than the {name} gate (\"{}\"); a type's gate may only be made stricter (PR-1)", g.as_str(), own.gate.as_str()),
                );
            }
            slot.gate = g;
        }
        if let Some(d) = t.retention_days.filter(|_| kind != MemoryKind::Episodic) {
            if kind == MemoryKind::Working {
                err(&format!("types.{name}.retention_days"), "range", "working memory expires by ttl_secs, not by days".into());
            } else if d > 36_500 {
                err(&format!("types.{name}.retention_days"), "range", format!("{d} is outside 0 to 36500"));
            }
            slot.retention_days = d;
        }
        if t.ttl_secs.is_some() && kind != MemoryKind::Working {
            err(&format!("types.{name}.ttl_secs"), "range", "only working memory has a ttl_secs; other types use retention_days".into());
        }
        if t.hold_until_fulfilled.is_some() || t.default_due_days.is_some() || t.manual_fulfilment.is_some() {
            let hold = t.hold_until_fulfilled == Some(true);
            if kind != MemoryKind::Commitment {
                err(&format!("types.{name}.hold_until_fulfilled"), "range", "only commitment memory is held until it is fulfilled (types.commitment)".into());
            } else if !hold && (t.default_due_days.is_some() || t.manual_fulfilment.is_some()) {
                err(
                    "types.commitment.hold_until_fulfilled",
                    "range",
                    "default_due_days and manual_fulfilment say how held commitments are treated; set hold_until_fulfilled = true with them".into(),
                );
            } else if t.default_due_days.is_some_and(|d| !(1..=3650).contains(&d)) {
                err("types.commitment.default_due_days", "range", format!("{} is outside 1 to 3650", t.default_due_days.unwrap_or_default()));
            } else if hold {
                let d = CommitmentRules::default();
                slot.commitments = Some(CommitmentRules {
                    default_due_days: t.default_due_days.unwrap_or(d.default_due_days),
                    manual_fulfilment: t.manual_fulfilment.unwrap_or(d.manual_fulfilment),
                });
            }
        }
        if let Some(a) = &t.access {
            if let Some(p) = a.agent_private {
                if !p && own.access.agent_private {
                    err(
                        &format!("types.{name}.access.agent_private"),
                        LOOSEN,
                        format!("{name} memory is private to the agent that writes it; share it with a grant, not by policy (PR-1)"),
                    );
                }
                slot.access.agent_private = p;
            }
            if let Some(p) = a.partition {
                slot.access.partition = p;
            }
            if let Some(p) = a.approver {
                if p == Approver::Reviewer && own.access.approver == Approver::Admin {
                    err(&format!("types.{name}.access.approver"), LOOSEN, format!("{name} memory is approved by an administrator (MEM-03); {pr1}"));
                }
                slot.access.approver = p;
            }
        }
    }

    // Retention within a scope (GOV-06). Episodic rules stay inside governance's limit, like the
    // type's own rule; the other types have none.
    if let Some(r) = &spec.retention {
        let mut seen = std::collections::HashSet::new();
        for (i, rule) in r.scopes.iter().enumerate() {
            let path = format!("retention.scopes[{i}]");
            if rule.value.trim().is_empty() {
                err(&format!("{path}.value"), "range", format!("names no {}", rule.level.as_str()));
            }
            if rule.kind == MemoryKind::Working {
                err(&format!("{path}.kind"), "range", "working memory expires by ttl_secs, not by days".into());
            }
            if rule.days > 36_500 {
                err(&format!("{path}.days"), "range", format!("{} is outside 0 to 36500", rule.days));
            }
            let g = gov.retention.episodic_days;
            if rule.kind == MemoryKind::Episodic && g > 0 {
                if rule.days == 0 {
                    err(
                        &format!("{path}.days"),
                        LOOSEN,
                        format!("0 keeps the scope's episodic memory forever, but governance purges it after {g} days ([governance] episodic_retention_days); {pr1}"),
                    );
                } else if rule.days > g {
                    err(&format!("{path}.days"), LOOSEN, format!("{} days is longer than the {g} days governance allows ([governance] episodic_retention_days); {pr1}", rule.days));
                }
            }
            if !seen.insert((rule.level, rule.value.clone(), rule.kind)) {
                err(&path, "range", format!("a second rule for {} memory of {} {:?}", rule.kind.as_str(), rule.level.as_str(), rule.value));
            }
        }
        let mut scopes = r.scopes.clone();
        // In one order, so equal policies compile to equal bodies.
        scopes.sort_by(|a, b| (a.kind.as_str(), a.level, &a.value).cmp(&(b.kind.as_str(), b.level, &b.value)));
        b.retention.scopes = scopes;
    }

    if let Some(actions) = spec.redaction.as_ref().and_then(|r| r.actions.as_ref()) {
        use crate::config::RedactAction;
        for (c, a) in actions {
            if !crate::gate::CATEGORIES.contains(&c.as_str()) {
                err("redaction.actions", "unknown", format!("{c:?} is not a redaction category (known: {})", crate::gate::CATEGORIES.join(", ")));
                continue;
            }
            if *a == RedactAction::Mask && !crate::config::MASKABLE.contains(&c.as_str()) {
                err("redaction.actions", "baseline", format!("{c:?} can't be masked (only {})", crate::config::MASKABLE.join(", ")));
            }
            // What governance does with the category: nothing if it is off (any action is then
            // stricter), else its action.
            let own = gov.redaction.categories.contains(c).then(|| gov.redaction.actions.get(c).copied().unwrap_or(RedactAction::Redact));
            if own.is_some_and(|own| *a < own) {
                err(
                    "redaction.actions",
                    LOOSEN,
                    format!(
                        "{c:?} = \"{}\" is looser than governance's \"{}\" ([governance] actions); a policy may make an action stricter, never looser (PR-1)",
                        a.as_str(),
                        own.expect("some").as_str()
                    ),
                );
            }
        }
    }

    if let Some(c) = spec.redaction.as_ref().and_then(|r| r.categories.as_ref()) {
        for x in c.iter().filter(|x| !crate::gate::CATEGORIES.contains(&x.as_str())) {
            err("redaction.categories", "unknown", format!("{x:?} is not a redaction category (known: {})", crate::gate::CATEGORIES.join(", ")));
        }
        if !c.iter().any(|x| x == "secret") {
            err("redaction.categories", "baseline", "drops \"secret\": credentials are always redacted (security baseline)".into());
        }
        // A category the spec gives an action is on, whether or not the list names it.
        let acted = spec.redaction.as_ref().and_then(|r| r.actions.as_ref());
        for g in gov.redaction.categories.iter().filter(|g| *g != "secret" && !c.contains(g) && !acted.is_some_and(|a| a.contains_key(*g))) {
            err(
                "redaction.categories",
                LOOSEN,
                format!("drops {g:?}, which governance redacts ([governance] redact); a behaviour policy may add categories, never remove them (PR-1)"),
            );
        }
        let mut all = c.clone();
        all.extend(gov.redaction.categories.iter().cloned());
        b.redaction.categories = ordered_categories(&all);
    }
    if let Some(actions) = spec.redaction.as_ref().and_then(|r| r.actions.as_ref()) {
        for (c, a) in actions {
            // A category the policy gives an action is on, whether or not it is listed.
            if !b.redaction.categories.contains(c) {
                let mut all = b.redaction.categories.clone();
                all.push(c.clone());
                b.redaction.categories = ordered_categories(&all);
            }
            if *a == crate::config::RedactAction::Redact {
                b.redaction.actions.remove(c);
            } else {
                b.redaction.actions.insert(c.clone(), *a);
            }
        }
    }

    if let Some(r) = &spec.recall {
        if let Some(l) = &r.denied_labels {
            if l.iter().any(|x| x.trim().is_empty()) {
                err("recall.denied_labels", "range", "a label is never empty".into());
            }
            for g in gov.recall.denied_labels.iter().filter(|g| !l.contains(g)) {
                err(
                    "recall.denied_labels",
                    LOOSEN,
                    format!("drops {g:?}, which governance denies ([governance] denied_labels); a behaviour policy may deny more labels, never fewer (PR-1)"),
                );
            }
            let mut all = l.clone();
            all.extend(gov.recall.denied_labels.iter().cloned());
            b.recall.denied_labels = sorted(&all);
        }
        if let Some(a) = r.audit_reads {
            if !a && gov.recall.audit_reads {
                err("recall.audit_reads", LOOSEN, format!("governance audits every recall ([governance] audit_reads = true); {pr1}"));
            }
            b.recall.audit_reads = a;
        }
        if let Some(o) = &r.org_subjects {
            if o.len() > 4 || o.iter().any(|x| x.trim().is_empty() || x.len() > 200 || x.contains('*') || x.chars().any(char::is_control)) {
                err("recall.org_subjects", "range", "at most 4 subjects, each named exactly: 1 to 200 characters, without * or control characters".into());
            }
            b.recall.org_subjects = sorted(o);
        }
    }

    if let Some(r) = &spec.ranking {
        let k = &mut b.ranking;
        let mut count = |path: &str, v: Option<usize>, lo: usize, hi: usize, slot: &mut usize| {
            if let Some(v) = v {
                if !(lo..=hi).contains(&v) {
                    err(path, "range", format!("{v} is outside {lo} to {hi}"));
                }
                *slot = v;
            }
        };
        count("ranking.default_k", r.default_k, 1, 200, &mut k.default_k);
        count("ranking.candidates", r.candidates, 1, 1000, &mut k.candidates);
        count("ranking.window_top", r.window_top, 0, 100, &mut k.window_top);
        count("ranking.list_extra", r.list_extra, 0, 100, &mut k.list_extra);
        let mut weight = |path: &str, v: Option<f32>, lo: f32, hi: f32, open_low: bool, slot: &mut f32| {
            if let Some(v) = v {
                if !v.is_finite() || v > hi || v < lo || (open_low && v == lo) {
                    err(path, "range", format!("{v} is outside {}{lo} to {hi}", if open_low { "above " } else { "" }));
                }
                *slot = v;
            }
        };
        weight("ranking.rrf_k", r.rrf_k, 0.0, 1000.0, true, &mut k.rrf_k);
        weight("ranking.keyword_weight", r.keyword_weight, 0.0, 100.0, false, &mut k.keyword_weight);
        weight("ranking.vector_weight", r.vector_weight, 0.0, 100.0, false, &mut k.vector_weight);
        weight("ranking.recency_weight", r.recency_weight, 0.0, 100.0, false, &mut k.recency_weight);
        weight("ranking.recency_half_life_days", r.recency_half_life_days, 0.0, 36_500.0, true, &mut k.recency_half_life_days);
        weight("ranking.window_weight", r.window_weight, 0.0, 100.0, false, &mut k.window_weight);
        weight("ranking.window_top_weight", r.window_top_weight, 0.0, 100.0, false, &mut k.window_top_weight);
        weight("ranking.subquery_weight", r.subquery_weight, 0.0, 100.0, false, &mut k.subquery_weight);
        weight("ranking.relevance_weight", r.relevance_weight, 0.0, 100.0, false, &mut k.relevance_weight);
        weight("ranking.confidence_weight", r.confidence_weight, 0.0, 100.0, false, &mut k.confidence_weight);
        weight("ranking.validity_weight", r.validity_weight, 0.0, 100.0, false, &mut k.validity_weight);
        weight("ranking.dedup_cosine", r.dedup_cosine, 0.0, 1.0, true, &mut k.dedup_cosine);
        weight("ranking.dedup_overlap", r.dedup_overlap, 0.0, 1.0, true, &mut k.dedup_overlap);
        if let Some(q) = r.query_analysis {
            k.query_analysis = q;
        }
        if let Some(d) = r.dedup {
            k.dedup = d;
        }
        if k.keyword_weight == 0.0 && k.vector_weight == 0.0 {
            err("ranking", "range", "keyword_weight and vector_weight are both 0, so recall would rank nothing".into());
        }
    }

    if !errs.is_empty() {
        return Err(errs);
    }
    let spec_hash = content_hash(&serde_json::to_string(spec).unwrap_or_default());
    b.spec = Some(SpecRef { name: spec.name.clone(), version, spec_hash });
    Ok(CompiledPolicy::new(b))
}

/// What [`compile_kept`] keeps of an active spec.
#[derive(Debug, Clone)]
pub struct KeptPolicy {
    /// What runs. `left_out` names what the spec sets and this does not.
    pub policy: CompiledPolicy,
    /// The settings kept, as a spec: what [`PolicyLayers`] are merged over.
    pub spec: PolicySpec,
}

/// What still runs of an active spec that does not compile here any more: every setting that
/// compiles, and the names of those left out. An older process that meets a newer key, or a
/// governance that got stricter since the approval, must not cost a tenant its other limits
/// (POL-04). A list that governance also has entries for (denied labels, redaction) keeps the
/// spec's entries beside them. `None` when not even the name and the scope compile.
///
/// How long memory is kept is governance's, whole: a deletion can't be undone, and what is left
/// out may be the exception from a shorter rule that would stay (a scope's days over the type's).
///
/// Only for an activation that exists. A spec that is proposed, approved or rolled back to has to
/// compile whole.
pub fn compile_kept(spec: &Value, spec_hash: &str, cfg: &Config, tenant: &str, version: u32) -> Option<KeptPolicy> {
    let try_spec = |v: &Value| {
        let s: PolicySpec = serde_json::from_value(v.clone()).ok()?;
        compile(&s, cfg, tenant, Some(version)).ok()
    };
    let all = spec.as_object()?;
    const FIXED: [&str; 3] = ["format", "name", "scope"];
    let fixed = Value::Object(all.iter().filter(|(k, _)| FIXED.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect());
    let mut running = try_spec(&fixed)?;
    let mut kept = fixed.clone();

    let mut rest: Vec<(Vec<String>, Value)> = all.iter().filter(|(k, _)| !FIXED.contains(&k.as_str())).map(|(k, v)| (vec![k.clone()], v.clone())).collect();
    let mut names: Vec<String> = vec![];
    for (path, value) in &mut rest {
        if let ("types", Some(types)) = (path[0].as_str(), value.as_object_mut()) {
            for (kind, t) in types.iter_mut() {
                for key in ["retention_days", "ttl_secs"] {
                    if t.as_object_mut().and_then(|t| t.remove(key)).is_some() {
                        names.push(format!("types.{kind}.{key}"));
                    }
                }
            }
        }
    }
    rest.retain(|(path, _)| {
        path[0] != "retention" || {
            names.push("retention".into());
            false
        }
    });
    let gov = governance(cfg, tenant);
    let governed = [
        ("recall", "denied_labels", json!(gov.recall.denied_labels)),
        ("redaction", "categories", json!(gov.redaction.categories)),
        ("write_gate", "untrusted_sources", json!(gov.write_gate.untrusted_sources)),
    ];
    for (section, key, values) in &governed {
        let own = rest.iter_mut().find(|(p, _)| p[0] == *section).and_then(|(_, v)| v.get_mut(*key)).and_then(Value::as_array_mut);
        if let Some(own) = own {
            let had = own.len();
            for g in values.as_array().into_iter().flatten() {
                if !own.contains(g) {
                    own.push(g.clone());
                }
            }
            if own.len() > had {
                names.push(format!("{section}.{key} as written (governance's entries are added)"));
            }
        }
    }

    // The largest part that compiles is taken whole; one that does not is tried in smaller parts.
    // A setting can need another one to be valid, so what failed is tried again after a gain.
    loop {
        let (mut failed, mut gained) = (vec![], false);
        while let Some((path, value)) = rest.pop() {
            let mut trial = kept.clone();
            put_at(&mut trial, &path, value.clone());
            if let Some(c) = try_spec(&trial) {
                (kept, running, gained) = (trial, c, true);
                continue;
            }
            match &value {
                Value::Object(m) if !m.is_empty() => rest.extend(m.iter().map(|(k, v)| ([path.clone(), vec![k.clone()]].concat(), v.clone()))),
                // One unknown entry must not cost the others. The entries that do not compile even
                // without the rest of the spec go first: found on their own, a long list of them
                // does not compile what is kept over and over. What is then left can only fail
                // together (more entries than a list may have), so it is added in halves.
                // Governance's own entries come first (`rest` is a stack): no list without them
                // compiles.
                Value::Array(a) if a.len() > 1 => {
                    let first = governed.iter().find(|(s, k, _)| path[..] == [s.to_string(), k.to_string()]).and_then(|(_, _, v)| v.as_array());
                    let mut alone = fixed.clone();
                    put_at(&mut alone, &path, json!(first.cloned().unwrap_or_default()));
                    let (good, bad) = split_entries(a, |part| {
                        let mut trial = alone.clone();
                        put_at(&mut trial, &path, json!(part));
                        try_spec(&trial).is_some()
                    });
                    if !bad.is_empty() {
                        failed.push((path.clone(), json!(bad)));
                        if !good.is_empty() {
                            rest.push((path, json!(good)));
                        }
                        continue;
                    }
                    let (own, others): (Vec<_>, Vec<_>) = a.iter().cloned().partition(|v| first.is_some_and(|f| f.contains(v)));
                    let (later, sooner) = if own.is_empty() || others.is_empty() { (a[a.len() / 2..].to_vec(), a[..a.len() / 2].to_vec()) } else { (others, own) };
                    rest.push((path.clone(), json!(later)));
                    rest.push((path, json!(sooner)));
                }
                _ => failed.push((path, value)),
            }
        }
        if failed.is_empty() || !gained {
            names.extend(failed.iter().map(|(p, _)| p.join(".")));
            names.sort();
            names.dedup();
            // The reference names the approved version, so it has that record's hash, not one of
            // the part that runs; the version's hash is of that part. The hash is not calculated
            // again: a store may write the numbers of a spec in another form.
            if let Some(s) = running.policy.spec.as_mut() {
                s.spec_hash = spec_hash.to_string();
            }
            let spec = serde_json::from_value(kept).ok()?;
            return Some(KeptPolicy { policy: CompiledPolicy { left_out: names, ..CompiledPolicy::new(running.policy) }, spec });
        }
        rest = failed;
    }
}

/// The entries that `compiles` accepts and those it does not, each in their order. Asked for halves
/// of what fails, so a few bad entries in a long list take few questions.
fn split_entries(entries: &[Value], compiles: impl Fn(&[Value]) -> bool) -> (Vec<Value>, Vec<Value>) {
    let (mut good, mut bad) = (vec![], vec![]);
    let mut parts = vec![entries];
    while let Some(part) = parts.pop() {
        if compiles(part) {
            good.extend_from_slice(part);
        } else if part.len() > 1 {
            let (sooner, later) = part.split_at(part.len() / 2);
            parts.extend([later, sooner]);
        } else {
            bad.extend_from_slice(part);
        }
    }
    (good, bad)
}

/// Set `value` at `path`, making the objects on the way. A list adds to the list that is there.
fn put_at(root: &mut Value, path: &[String], value: Value) {
    let mut at = root;
    for key in path {
        if !at.is_object() {
            *at = json!({});
        }
        at = &mut at[key.as_str()];
    }
    match (at.as_array_mut(), value) {
        (Some(have), Value::Array(more)) => have.extend(more),
        (_, value) => *at = value,
    }
}

/// One changed setting between two compiled policies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyChange {
    /// e.g. `ranking.recency_weight`.
    pub path: String,
    pub from: Value,
    pub to: Value,
}

/// The settings under a JSON value by their dotted path; an array is one setting.
pub fn flatten(prefix: &str, v: &Value, out: &mut BTreeMap<String, Value>) {
    match v {
        Value::Object(o) if !o.is_empty() => {
            for (k, x) in o {
                flatten(&if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") }, x, out);
            }
        }
        _ => {
            out.insert(prefix.to_string(), v.clone());
        }
    }
}

/// The settings that differ, by dotted path, in path order.
pub fn diff(a: &CompiledBody, b: &CompiledBody) -> Vec<PolicyChange> {
    let (mut fa, mut fb) = (BTreeMap::new(), BTreeMap::new());
    flatten("", &serde_json::to_value(a).unwrap_or_default(), &mut fa);
    flatten("", &serde_json::to_value(b).unwrap_or_default(), &mut fb);
    let mut keys: Vec<&String> = fa.keys().chain(fb.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter_map(|k| {
            let (x, y) = (fa.get(k).cloned().unwrap_or(Value::Null), fb.get(k).cloned().unwrap_or(Value::Null));
            (x != y).then(|| PolicyChange { path: k.clone(), from: x, to: y })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PolicySpecStatus")]
pub enum SpecStatus {
    /// Stored, not yet approved: it never executes.
    Proposed,
    /// Approved by a named approver; may be activated (and rolled back to).
    Approved,
}

impl SpecStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SpecStatus::Proposed => "proposed",
            SpecStatus::Approved => "approved",
        }
    }

    pub fn parse(s: &str) -> Option<SpecStatus> {
        [SpecStatus::Proposed, SpecStatus::Approved].into_iter().find(|x| x.as_str() == s)
    }
}

/// A stored spec version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicySpecRecord {
    pub tenant: String,
    /// 1, 2, 3… per tenant.
    pub version: u32,
    pub name: String,
    pub spec: Value,
    pub spec_hash: String,
    pub status: SpecStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub proposed_by: String,
    pub proposed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<DateTime<Utc>>,
}

/// One activation: what ran from then on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyActivation {
    pub id: i64,
    pub tenant: String,
    /// The spec version activated; absent for the default policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// The compiled policy version records were stamped with from then on.
    pub compiled: String,
    /// `approve` or `rollback`.
    pub action: String,
    pub by: String,
    pub at: DateTime<Utc>,
}

/// The active policy of a tenant, its spec versions and its activations.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PolicyStatus {
    pub tenant: String,
    /// The spec version activated last; absent while the default policy runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<u32>,
    /// The compiled policy that runs now.
    pub running: CompiledPolicy,
    /// Set when the active spec no longer compiles here: it names the settings that are left out
    /// while the others run, or says that the default policy runs instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub specs: Vec<PolicySpecRecord>,
    /// Newest first.
    pub history: Vec<PolicyActivation>,
}

/// `POST /v1/policies` (propose) and `POST /v1/policies/validate`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicySpecRequest {
    pub spec: PolicySpec,
    /// Why the change is proposed (kept with the version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Whether a spec compiles for the caller's tenant, and to what.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PolicyValidation {
    pub valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled: Option<CompiledPolicy>,
    pub violations: Vec<Violation>,
}

impl PolicyValidation {
    pub fn of(r: Result<CompiledPolicy, Vec<Violation>>) -> PolicyValidation {
        match r {
            Ok(c) => PolicyValidation { valid: true, compiled: Some(c), violations: vec![] },
            Err(v) => PolicyValidation { valid: false, compiled: None, violations: v },
        }
    }
}

/// `POST /v1/policies/diff`: two policies to compare.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyDiffRequest {
    /// `default` or a version (`3`, `v3`); absent: the policy running now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `default` or a version; give this or `spec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// A spec to compare, compiled but not stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<PolicySpec>,
}

/// The settings that differ between two compiled policies.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PolicyDiff {
    /// Compiled version of each side.
    pub from: String,
    pub to: String,
    pub changes: Vec<PolicyChange>,
}

/// `POST /v1/policies/rollback`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RollbackRequest {
    /// `default` or an approved version; absent: the policy active before the current one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// Which policy: a spec version or the default (`default`, `3` or `v3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyTarget {
    Default,
    Version(u32),
}

impl PolicyTarget {
    pub fn parse(s: &str) -> anyhow::Result<PolicyTarget> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("default") {
            return Ok(PolicyTarget::Default);
        }
        s.trim_start_matches(['v', 'V'])
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .map(PolicyTarget::Version)
            .ok_or_else(|| error::invalid(format!("{s:?} names no policy: use a version (3 or v3) or \"default\"")))
    }

    /// The target of an activation: its version, or the default policy.
    pub fn of(v: Option<u32>) -> PolicyTarget {
        v.map(PolicyTarget::Version).unwrap_or(PolicyTarget::Default)
    }

    pub fn version(&self) -> Option<u32> {
        match self {
            PolicyTarget::Default => None,
            PolicyTarget::Version(n) => Some(*n),
        }
    }
}

impl std::fmt::Display for PolicyTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PolicyTarget::Default => f.write_str("the default policy"),
            PolicyTarget::Version(n) => write!(f, "v{n}"),
        }
    }
}

/// Where specs, their approval and their activations live: the `PolicySource` seam. The
/// database now ([`StorePolicies`]); the decision register replaces it in G28. Compiled policies
/// stay in the store (`mh_policy`), next to the records that name them.
#[async_trait::async_trait]
pub trait PolicySource: Send + Sync {
    /// Store a spec as the tenant's next version, `proposed`.
    /// With its audit events, or nothing.
    async fn propose(&self, proposal: &PolicyProposal) -> anyhow::Result<PolicySpecRecord>;
    async fn spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<PolicySpecRecord>>;
    /// Every version, of every layer, oldest first.
    async fn specs(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>>;
    /// Approve and activate a `proposed` version, or activate an approved one (or none), with the
    /// command's audit events, if its conditions hold: all of it or nothing. False if an approval
    /// found the version not `proposed`. Must refuse a version that is not approved, and one
    /// whose spec is for another layer.
    async fn commit(&self, commit: &PolicyCommit) -> anyhow::Result<bool>;
    /// The tenant-wide spec activated last, if a spec (not the default policy) is active.
    async fn active(&self, tenant: &str) -> anyhow::Result<Option<PolicySpecRecord>>;
    /// The spec active in each layer that has one, the tenant-wide one included, with the id of
    /// the activation it is active by, from one read.
    async fn active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, PolicySpecRecord)>>;
    /// Activations of the tenant-wide policy, newest first.
    async fn history(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>> {
        self.history_in(tenant, "", limit).await
    }
    /// Activations of one layer, newest first.
    async fn history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>>;
}

/// What the regression gate read before it let a policy version pass (QUAL-05). An approval
/// that carries it is written only while the tenant still is that: the store compares both
/// in the approval's own transaction, so a suite registered meanwhile (a template install
/// registers its starter) is never skipped, the empty set included.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateInputs {
    /// The tenant's registered suites, each as (name, hash), in any order.
    pub suites: Vec<(String, String)>,
    /// The tenant's last activation, whose policy the version was compared with. The outer
    /// `None`: nothing was replayed, so nothing depends on which policy runs.
    pub compared_with: Option<Option<crate::template_install::PolicyBase>>,
    /// The gate's stored replays of the version. The approval marks them passed in its own
    /// transaction; until then, and if it is refused, they are those of a failed gate.
    pub replays: Vec<uuid::Uuid>,
}

/// The conflict of an approval whose [`GateInputs`] no longer hold; `what` changed.
pub fn gate_inputs_changed(version: u32, what: &str) -> anyhow::Error {
    error::conflict(format!("policy v{version} is not approved: {what} changed while the regression gate ran; approve it again to compare with what is there now"))
}

/// Policy specs in the memory store's own database.
pub struct StorePolicies(pub Arc<dyn crate::Store>);

#[async_trait::async_trait]
impl PolicySource for StorePolicies {
    async fn propose(&self, proposal: &PolicyProposal) -> anyhow::Result<PolicySpecRecord> {
        self.0.policy_propose_commit(proposal).await
    }
    async fn spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.0.policy_spec(tenant, version).await
    }
    async fn specs(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>> {
        self.0.policy_specs(tenant).await
    }
    async fn commit(&self, commit: &PolicyCommit) -> anyhow::Result<bool> {
        self.0.policy_commit(commit).await
    }
    async fn active(&self, tenant: &str) -> anyhow::Result<Option<PolicySpecRecord>> {
        self.0.policy_active(tenant).await
    }
    async fn active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, PolicySpecRecord)>> {
        self.0.policy_active_layers_at(tenant).await
    }
    async fn history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>> {
        self.0.policy_history_in(tenant, layer, limit).await
    }
}

/// The compiled policy of each tenant an engine has served, and when it last asked the store.
#[derive(Default)]
pub struct PolicyCache {
    entries: Mutex<HashMap<String, Cached>>,
}

struct Cached {
    policy: Arc<CompiledPolicy>,
    active: Option<u32>,
    /// The keys of the active layers under the tenant's policy (POL-06), as last read.
    under: Vec<String>,
    checked: Instant,
}

impl PolicyCache {
    fn fresh(&self, tenant: &str) -> Option<(Arc<CompiledPolicy>, Vec<String>)> {
        let m = self.entries.lock().ok()?;
        m.get(tenant).filter(|c| c.checked.elapsed() < REFRESH).map(|c| (c.policy.clone(), c.under.clone()))
    }

    /// The cached policy if `active` is still the version it was compiled from.
    fn confirm(&self, tenant: &str, active: Option<u32>, under: &[String]) -> Option<Arc<CompiledPolicy>> {
        let mut m = self.entries.lock().ok()?;
        let c = m.get_mut(tenant).filter(|c| c.active == active)?;
        c.checked = Instant::now();
        c.under = under.to_vec();
        Some(c.policy.clone())
    }

    fn put(&self, tenant: &str, active: Option<u32>, under: Vec<String>, policy: Arc<CompiledPolicy>) {
        if let Ok(mut m) = self.entries.lock() {
            m.insert(tenant.to_string(), Cached { policy, active, under, checked: Instant::now() });
        }
    }

    /// Forget a tenant's policy, so the next operation reads the active version again.
    pub fn invalidate(&self, tenant: &str) {
        if let Ok(mut m) = self.entries.lock() {
            m.remove(tenant);
        }
    }
}

/// The name of who approves or rolls back, trimmed.
pub fn approver_name(by: &str) -> anyhow::Result<&str> {
    let by = by.trim();
    if by.is_empty() || by.len() > 120 || by.chars().any(char::is_control) {
        return Err(error::invalid("approving a policy needs the approver's name (1 to 120 characters)"));
    }
    Ok(by)
}

/// Why a policy that overrides settings of the layers under it is not activated.
pub fn overrides_text(overridden: &[String]) -> String {
    let lines: Vec<String> = overridden.iter().map(|c| format!("  - {c}")).collect();
    format!("it overrides {} setting{} of the layers under it:\n{}", overridden.len(), if overridden.len() == 1 { "" } else { "s" }, lines.join("\n"))
}

impl Engine {
    /// The policy a tenant's operations run under now: compiled from the active spec, or the
    /// configuration when none is active. Of an active spec that no longer compiles, the settings
    /// that do still run ([`Engine::policy_running`]). Recorded in `mh_policy` before any record
    /// can carry its version.
    pub async fn policy_for(&self, tenant: &str) -> anyhow::Result<Arc<CompiledPolicy>> {
        Ok(self.policy_and_layers(tenant).await?.0)
    }

    /// [`Engine::policy_for`] with the keys of the layers active under that policy, both from one
    /// read: an activation between two reads would show a tenant as having no layers.
    pub(crate) async fn policy_and_layers(&self, tenant: &str) -> anyhow::Result<(Arc<CompiledPolicy>, Vec<String>)> {
        if let Some((t, p)) = self.policy_pin.as_deref() {
            if t == tenant {
                return Ok((p.clone(), vec![]));
            }
        }
        served_tenant(tenant)?;
        if let Some(p) = self.policies.fresh(tenant) {
            return Ok(p);
        }
        let (active, under) = self.active_specs(tenant).await?;
        let active = active.map(|(_, r)| r);
        let n = active.as_ref().map(|r| r.version);
        if let Some(p) = self.policies.confirm(tenant, n, &under) {
            return Ok((p, under));
        }
        let compiled = self.policy_running(tenant, active.as_ref());
        self.store.policy_put(&compiled.line()).await?;
        let p = Arc::new(compiled);
        self.policies.put(tenant, n, under.clone(), p.clone());
        Ok((p, under))
    }

    /// The tenant-wide spec that is active, with its activation's id, and the keys of the layers
    /// active under it.
    async fn active_specs(&self, tenant: &str) -> anyhow::Result<(Option<(i64, PolicySpecRecord)>, Vec<String>)> {
        let (mut active, mut under) = (None, vec![]);
        for (id, r) in self.policy_source.active_layers_at(tenant).await? {
            match layer_key_of(&r.spec) {
                key if key.is_empty() => active = Some((id, r)),
                key => under.push(key),
            }
        }
        Ok((active, under))
    }

    /// The policy that runs for a tenant whose active spec is `active` (`None`: no spec is
    /// active, and the default policy runs): that spec compiled under the current governance.
    /// Where it no longer compiles, the settings that do still run ([`compile_kept`]) and
    /// governance's values stand in for the others, which are logged as an error. An engine with
    /// [`PolicyLayers`] merges the layers over the same.
    pub(crate) fn policy_running(&self, tenant: &str, active: Option<&PolicySpecRecord>) -> CompiledPolicy {
        match active {
            None => default_policy(&self.cfg, tenant),
            Some(r) => match self.compile_record(r) {
                Ok(c) => c,
                Err(e) => {
                    let kept = if layer_key_of(&r.spec).is_empty() { compile_kept(&r.spec, &r.spec_hash, &self.cfg, tenant, r.version).map(|k| k.policy) } else { None };
                    match kept {
                        Some(p) => {
                            tracing::error!("tenant {tenant}: active policy v{} does not compile here, so it runs without {}: {e:#}", r.version, p.left_out.join(", "));
                            p
                        }
                        None => {
                            tracing::error!("tenant {tenant}: active policy v{} does not compile here, so the default policy runs: {e:#}", r.version);
                            default_policy(&self.cfg, tenant)
                        }
                    }
                }
            },
        }
    }

    /// The running policy, read from the policy source now (not from this node's cache).
    pub(crate) async fn policy_for_fresh(&self, tenant: &str) -> anyhow::Result<Arc<CompiledPolicy>> {
        self.policies.invalidate(tenant);
        self.policy_for(tenant).await
    }

    fn compile_record(&self, r: &PolicySpecRecord) -> anyhow::Result<CompiledPolicy> {
        let layer = layer_key_of(&r.spec);
        if !layer.is_empty() {
            return Err(error::invalid(format!("policy v{} is a spec of the {layer} layer, not a tenant-wide policy", r.version)));
        }
        let spec: PolicySpec = serde_json::from_value(r.spec.clone()).map_err(|e| error::invalid(format!("stored spec v{} can't be read: {e}", r.version)))?;
        compile(&spec, &self.cfg, &r.tenant, Some(r.version)).map_err(|v| violations_error(&v))
    }

    /// Compile a spec for a tenant without storing anything (`validate`).
    pub fn policy_validate(&self, tenant: &str, spec: &PolicySpec) -> Result<CompiledPolicy, Vec<Violation>> {
        compile(spec, &self.cfg, tenant, None)
    }

    /// Audit and count a refused policy change (POL-03, POL-04).
    async fn policy_refused(&self, tenant: &str, by: &str, version: Option<u32>, reason: &str, violations: &[Violation]) {
        self.policy_refused_with(tenant, by, version, reason, violations, json!({})).await
    }

    /// [`Engine::policy_refused`] with more to say in the event: the fields of `more`.
    pub async fn policy_refused_with(&self, tenant: &str, by: &str, version: Option<u32>, reason: &str, violations: &[Violation], more: Value) {
        crate::metrics::inc("memhouse_refused_total", &[("kind", "policy"), ("reason", reason)], 1.0);
        let mut detail = json!({
            "version": version,
            "reason": reason,
            "violations": violations.iter().map(|v| json!({ "path": v.path, "rule": v.rule })).collect::<Vec<_>>(),
        });
        if let (Some(d), Value::Object(more)) = (detail.as_object_mut(), more) {
            d.extend(more);
        }
        if let Err(e) = self.store.audit(by, "policy.reject", tenant, None, None, detail).await {
            tracing::error!("audit of a refused policy change failed: {e:#}");
        }
    }

    /// Store a spec as the tenant's next version, if it compiles. It runs only once approved.
    pub async fn policy_propose(&self, tenant: &str, spec: &PolicySpec, by: &str, note: Option<&str>) -> anyhow::Result<PolicySpecRecord> {
        if let Err(v) = compile(spec, &self.cfg, tenant, None) {
            self.policy_refused(tenant, by, None, "does_not_compile", &v).await;
            return Err(violations_error(&v));
        }
        let value = serde_json::to_value(spec)?;
        let hash = content_hash(&value.to_string());
        let note = note.map(str::trim).filter(|n| !n.is_empty());
        let audit = vec![policy_event(by, "policy.propose", json!({ "name": spec.name, "spec_hash": hash }))];
        let proposal =
            PolicyProposal { tenant: tenant.into(), name: spec.name.clone(), spec: value, spec_hash: hash, by: by.into(), note: note.map(str::to_string), if_active: None, audit };
        self.policy_source.propose(&proposal).await
    }

    /// Approve a proposed version and activate it. The approver is named in the record and the
    /// audit log; the spec is compiled again under the governance in force now.
    pub async fn policy_approve(&self, tenant: &str, version: u32, approver: &str) -> anyhow::Result<CompiledPolicy> {
        self.policy_approve_with(tenant, version, approver, false).await
    }

    /// [`Engine::policy_approve`], saying whether the approver accepts that the version makes
    /// settings of the layers under it void (POL-06).
    pub async fn policy_approve_with(&self, tenant: &str, version: u32, approver: &str, accept_overrides: bool) -> anyhow::Result<CompiledPolicy> {
        let approver = approver_name(approver)?;
        let rec = self.policy_source.spec(tenant, version).await?.ok_or_else(|| error::not_found(format!("policy v{version} not found")))?;
        let layer = layer_key_of(&rec.spec);
        if !layer.is_empty() {
            return Err(wrong_layer(version, &layer, ""));
        }
        if rec.status == SpecStatus::Approved {
            return Err(error::conflict(format!("policy v{version} is already approved; activate it again with a rollback to v{version}")));
        }
        let spec: PolicySpec = serde_json::from_value(rec.spec.clone())?;
        let compiled = match compile(&spec, &self.cfg, tenant, Some(version)) {
            Ok(c) => c,
            Err(v) => {
                self.policy_refused(tenant, approver, Some(version), "does_not_compile", &v).await;
                return Err(violations_error(&v));
            }
        };
        // POL-06: what the version would override in the layers under it needs the approver's word.
        let under = self.check_under(tenant, Some(&spec)).await?;
        let overridden = under.as_ref().map(|u| u.overridden.as_slice()).unwrap_or_default();
        if !overridden.is_empty() && !accept_overrides {
            let conflicts = under.as_ref().map(|u| u.audit.clone()).unwrap_or_default();
            self.policy_refused_with(tenant, approver, Some(version), "overrides_lower_layers", &[], json!({ "conflicts": conflicts })).await;
            return Err(error::conflict(format!("policy v{version} is not approved: {}\n{}", overrides_text(overridden), under.map(|u| u.advice).unwrap_or_default())));
        }
        if let Some(u) = self.policy_unmet(tenant, &rec.spec_hash).await? {
            self.policy_refused(tenant, approver, Some(version), u.reason, &[]).await;
            return Err(error::conflict(format!("policy v{version} is not approved: {}", u.why)));
        }
        self.store.policy_put(&compiled.line()).await?;
        // QUAL-05: a policy that degrades the tenant's suites is not promoted.
        let (gate, report) = self.policy_gate(tenant, version, &compiled).await?;
        let mut audit = vec![];
        if let Some(report) = report {
            let detail = json!({ "version": version, "compiled": compiled.version, "against": report.before_policy, "passed": report.passed, "findings": report.findings });
            if !report.passed {
                self.store.audit(approver, "policy.refuse", tenant, None, None, json!({ "version": version, "reason": "regression_gate", "gate": detail })).await?;
                return Err(error::conflict(format!("policy v{version} is not approved: {}", report.text(false))));
            }
            audit.push(policy_event(approver, "policy.gate", detail));
        }
        let mut detail = json!({ "version": version, "compiled": compiled.version, "proposed_by": rec.proposed_by });
        if let Some(u) = under.as_ref().filter(|u| !u.overridden.is_empty()) {
            detail["accepted_conflicts"] = u.audit.clone();
        }
        audit.push(policy_event(approver, "policy.approve", detail));
        // The approval, the activation and their audit events, or nothing.
        let commit =
            PolicyCommit { gate, if_layers: under.map(|u| u.layers), audit, ..PolicyCommit::new(tenant, "", LayerChange::Approve { version }, approver, &compiled.version) };
        let done = self.policy_source.commit(&commit).await;
        // Whatever the answer, this process reads the policies again.
        self.policy_activated(tenant);
        if !done? {
            return Err(error::conflict(format!("policy v{version} was approved meanwhile")));
        }
        Ok(compiled)
    }

    /// The regression gate of an approval: `candidate` against the policy running now, over
    /// the tenant's suites, and what both were, for the approval to be written under. No
    /// condition with the gate turned off, and no report without a suite.
    async fn policy_gate(&self, tenant: &str, version: u32, candidate: &CompiledPolicy) -> anyhow::Result<(Option<GateInputs>, Option<crate::eval::GateReport>)> {
        if !self.cfg.eval.gate {
            return Ok((None, None));
        }
        let suites = self.store.eval_suites(tenant).await?;
        let mut inputs = GateInputs { suites: suites.iter().map(|s| (s.name.clone(), s.hash.clone())).collect(), compared_with: None, replays: vec![] };
        if suites.is_empty() {
            return Ok((Some(inputs), None));
        }
        let (base, active) = self.policy_base(tenant).await?.ok_or_else(|| gate_inputs_changed(version, "the running policy"))?;
        inputs.compared_with = Some(base);
        // The base itself, compiled here, and not what this node believes is running.
        let running = Arc::new(self.policy_running(tenant, active.as_ref()));
        self.store.policy_put(&running.line()).await?;
        let report = self.eval_gate_between(tenant, running, Arc::new(candidate.clone()), &suites).await?.map(|(report, replays)| {
            inputs.replays = replays;
            report
        });
        Ok((Some(inputs), report))
    }

    /// Activate an earlier policy: `to`, or the one active before the current one. Only an
    /// approved version (or the default) can be activated, and only if it compiles under the
    /// governance in force now.
    pub async fn policy_rollback(&self, tenant: &str, to: Option<PolicyTarget>, by: &str) -> anyhow::Result<CompiledPolicy> {
        let history = self.policy_source.history(tenant, 1000).await?;
        let last = crate::template_install::PolicyBase::of(history.first());
        let current = last.and_then(|b| b.version);
        let target = match to {
            Some(t) => t,
            None => match history.iter().skip(1).find(|a| a.version != current) {
                Some(a) => PolicyTarget::of(a.version),
                // Before the first activation the default policy ran.
                None if current.is_some() => PolicyTarget::Default,
                None => return Err(error::invalid("there is no earlier policy to roll back to")),
            },
        };
        let (compiled, under) = match target {
            PolicyTarget::Default => (default_policy(&self.cfg, tenant), self.check_under(tenant, None).await?),
            PolicyTarget::Version(n) => {
                let rec = self.policy_source.spec(tenant, n).await?.ok_or_else(|| error::not_found(format!("policy v{n} not found")))?;
                let layer = layer_key_of(&rec.spec);
                if !layer.is_empty() {
                    return Err(wrong_layer(n, &layer, ""));
                }
                if rec.status != SpecStatus::Approved {
                    self.policy_refused(tenant, by, Some(n), "not_approved", &[]).await;
                    return Err(error::forbidden(format!("policy v{n} is not approved, and only approved policies execute (POL-03); approve it first")));
                }
                let compiled = match self.compile_record(&rec) {
                    Ok(c) => c,
                    Err(e) => {
                        self.policy_refused(tenant, by, Some(n), "does_not_compile", &[]).await;
                        return Err(error::invalid(format!("policy v{n} no longer compiles under the current governance: {e:#}")));
                    }
                };
                let under = self.check_under(tenant, Some(&serde_json::from_value(rec.spec.clone())?)).await?;
                (compiled, under)
            }
        };
        self.store.policy_put(&compiled.line()).await?;
        let mut detail = json!({ "from": current, "to": target.version(), "compiled": compiled.version });
        // A rollback is not held up by what it overrides in the layers under it (POL-06): the
        // stricter value wins, and the audit event names the settings that makes void.
        if let Some(u) = under.as_ref().filter(|u| !u.overridden.is_empty()) {
            detail["overridden"] = u.audit.clone();
        }
        // Written with its audit event, and only over the activation read above: of two rollbacks
        // prepared from the same state, the second is told what is active now instead of going
        // back from what the first one activated.
        let change = LayerChange::Activate { version: target.version(), action: "rollback".into() };
        let commit = PolicyCommit {
            if_last: Some(last),
            if_layers: under.map(|u| u.layers),
            audit: vec![policy_event(by, "policy.rollback", detail)],
            ..PolicyCommit::new(tenant, "", change, by, &compiled.version)
        };
        let done = self.policy_source.commit(&commit).await;
        self.policy_activated(tenant);
        done?;
        Ok(compiled)
    }

    /// A stored version or the default, compiled under the governance in force now.
    pub async fn policy_resolve(&self, tenant: &str, target: PolicyTarget) -> anyhow::Result<CompiledPolicy> {
        match target {
            PolicyTarget::Default => Ok(default_policy(&self.cfg, tenant)),
            PolicyTarget::Version(n) => {
                let rec = self.policy_source.spec(tenant, n).await?.ok_or_else(|| error::not_found(format!("policy v{n} not found")))?;
                self.compile_record(&rec)
            }
        }
    }

    /// The changed settings between two policies, each compiled under the governance in force now.
    pub async fn policy_diff(&self, tenant: &str, req: &PolicyDiffRequest) -> anyhow::Result<PolicyDiff> {
        let from = match &req.from {
            Some(f) => self.policy_resolve(tenant, PolicyTarget::parse(f)?).await?,
            None => self.policy_status(tenant).await?.running,
        };
        let to = match (&req.to, &req.spec) {
            (Some(t), None) => self.policy_resolve(tenant, PolicyTarget::parse(t)?).await?,
            (None, Some(s)) => compile(s, &self.cfg, tenant, None).map_err(|v| violations_error(&v))?,
            _ => return Err(error::invalid("name exactly one of `to` and `spec`")),
        };
        Ok(PolicyDiff { from: from.version, to: to.version, changes: diff(&from.policy, &to.policy) })
    }

    /// The tenant's running policy (read from the store now, not the cache), specs and history.
    pub async fn policy_status(&self, tenant: &str) -> anyhow::Result<PolicyStatus> {
        served_tenant(tenant)?;
        // The active spec and the history are two reads. When they are not of the same activation
        // they are read again, so that a warning is about the version it names. The spec is not
        // taken from the cache, where a slower request may just have put an older one.
        let mut tries = 0;
        let (active_spec, history, moved) = loop {
            let (org, _) = self.active_specs(tenant).await?;
            let history = self.policy_source.history(tenant, 50).await?;
            let last = history.first().filter(|a| a.version.is_some()).map(|a| a.id);
            tries += 1;
            let moved = org.as_ref().map(|(id, _)| *id) != last;
            if !moved || tries == 3 {
                break (org.map(|(_, r)| r), history, moved);
            }
        };
        self.policies.invalidate(tenant);
        let active = history.first().and_then(|a| a.version);
        let running = match self.policy_pin.as_deref() {
            Some((t, p)) if t == tenant => (**p).clone(),
            _ => {
                let running = self.policy_running(tenant, active_spec.as_ref());
                self.store.policy_put(&running.line()).await?;
                running
            }
        };
        let runs = running.policy.spec.as_ref().and_then(|s| s.version);
        let now = active.map_or("the default policy".to_string(), |n| format!("v{n}"));
        let warning = moved.then(|| format!("{now} was activated while this was read; ask again")).or_else(|| {
            let n = active?;
            if !running.left_out.is_empty() {
                let left = running.left_out.join(", ");
                return Some(format!(
                    "v{n} is active but no longer compiles under the current governance or this version, so it runs without {left}; roll back or propose a new version"
                ));
            }
            runs.is_none().then(|| format!("v{n} is active but does not compile here, so the default policy runs; roll back or propose a new version"))
        });
        let specs = self.policy_source.specs(tenant).await?.into_iter().filter(|r| layer_key_of(&r.spec).is_empty()).collect();
        Ok(PolicyStatus { tenant: tenant.to_string(), active, running, warning, specs, history })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(extra: &str) -> PolicySpec {
        parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"acme\"\n{extra}")).unwrap()
    }

    fn strict() -> Config {
        let mut cfg = Config::default();
        cfg.governance.redact = vec!["secret".into(), "card".into(), "email".into()];
        cfg.governance.denied_labels = vec!["hr".into()];
        cfg.governance.episodic_retention_days = 90;
        cfg.governance.audit_reads = true;
        cfg.access.admission = Admission::Review;
        cfg
    }

    /// POL-01: an empty spec compiles to the configuration; settings it gives override it.
    #[test]
    fn compiles_and_inherits() {
        let cfg = Config::default();
        let empty = compile(&spec(""), &cfg, "acme", Some(1)).unwrap();
        let mut gov = default_policy(&cfg, "acme").policy;
        gov.spec = empty.policy.spec.clone();
        assert_eq!(empty.policy, gov);
        assert!(empty.version.starts_with("policy-v1-"));
        let p = compile(&spec("[ranking]\nrecency_weight = 0.2\nrrf_k = 30\n[memory_types]\nallowed = [\"semantic\", \"working\"]"), &cfg, "acme", None).unwrap();
        assert_eq!((p.policy.ranking.recency_weight, p.policy.ranking.rrf_k), (0.2, 30.0));
        // Off, the extra memories of a list question leave the body as it was before they existed.
        let ranking = |s: &str| serde_json::to_value(compile(&spec(s), &cfg, "acme", None).unwrap().policy.ranking).unwrap();
        assert!(ranking("").get("list_extra").is_none());
        assert_eq!(ranking("[ranking]\nlist_extra = 5")["list_extra"], 5);
        assert!(compile(&spec("[ranking]\nlist_extra = 101"), &cfg, "acme", None).is_err());
        assert_eq!(p.policy.memory_types.allowed, vec![MemoryKind::Working, MemoryKind::Semantic]);
        assert!(p.version.starts_with("draft-") && !p.allows(MemoryKind::Episodic));
        // Equal policies get equal versions; the default's version names the configuration.
        assert_eq!(default_policy(&cfg, "acme").version, default_policy(&cfg, "acme").version);
        assert!(default_policy(&cfg, "acme").version.starts_with("gov-"));
        assert_ne!(default_policy(&cfg, "acme").version, default_policy(&cfg, "other").version);
    }

    /// An active spec that does not compile here loses only what does not compile: a key of a
    /// newer version, an entry this version does not know, a value governance now forbids.
    #[test]
    fn an_active_spec_keeps_what_compiles() {
        let kept = |spec: Value, cfg: &Config| compile_kept(&spec, "approved", cfg, "acme", 3).map(|k| k.policy);
        let base = |more: Value| {
            let mut v = json!({ "format": 1, "name": "t", "scope": { "tenant": "acme" } });
            v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            v
        };
        let cfg = Config::default();

        // Newer keys: in a section, a whole section, in a memory type.
        let p = kept(
            base(json!({
                "recall": { "denied_labels": ["legal"], "newer": true },
                "ranking": { "newer": 1, "recency_weight": 0.3 },
                "newer": { "x": 1 },
                "types": { "semantic": { "newer": 1, "gate": "confirmation" } },
                "memory_types": { "allowed": ["semantic", "newer"] },
            })),
            &cfg,
        )
        .unwrap();
        assert_eq!(p.left_out, ["memory_types.allowed", "newer.x", "ranking.newer", "recall.newer", "types.semantic.newer"]);
        assert_eq!(p.policy.recall.denied_labels, ["legal"]);
        assert_eq!(p.policy.ranking.recency_weight, 0.3);
        assert_eq!(p.policy.memory_types.allowed, [MemoryKind::Semantic]);
        assert!(p.policy.types.of(MemoryKind::Semantic).gate.needs_review());
        assert!(p.version.starts_with("policy-v3-"));

        // Governance got stricter: its values stand in, and the spec's own limits stay.
        let strict = strict();
        let p = kept(
            base(json!({
                "retention": { "episodic_days": 30, "working_ttl_secs": 60, "scopes": [{ "level": "user", "value": "u1", "kind": "episodic", "days": 120 }] },
                "types": { "semantic": { "retention_days": 10, "gate": "confirmation" } },
                "write_gate": { "admission": "auto", "max_content_chars": 100 },
                "recall": { "denied_labels": ["legal"], "audit_reads": false },
                "redaction": { "categories": ["secret", "phone", "newer"] },
            })),
            &strict,
        )
        .unwrap();
        let (b, gov) = (&p.policy, default_policy(&strict, "acme").policy);
        assert_eq!((b.retention.clone(), &b.types.episodic.retention_days, b.types.working.ttl_secs), (gov.retention.clone(), &90, gov.types.working.ttl_secs));
        // Not the 30 days without the 120 of one user, which would delete that user's memory: how
        // long memory is kept is governance's.
        assert_eq!(b.types.semantic.retention_days, gov.types.semantic.retention_days);
        assert!(b.types.semantic.gate.needs_review());
        assert_eq!((b.write_gate.admission, b.write_gate.max_content_chars), (Admission::Review, 100));
        assert_eq!(b.recall.denied_labels, ["hr", "legal"]);
        assert!(b.recall.audit_reads);
        assert!(gov.redaction.categories.iter().chain([&"phone".to_string()]).all(|c| b.redaction.categories.contains(c)));
        for left in ["retention", "types.semantic.retention_days", "write_gate.admission", "recall.audit_reads", "redaction.categories"] {
            assert!(p.left_out.iter().any(|l| l == left), "{left}: {:?}", p.left_out);
        }
        // Governance's entries alone were missing: said too, as the policy is not run as written.
        let p = kept(base(json!({ "recall": { "denied_labels": ["legal"] } })), &strict).unwrap();
        assert!(p.left_out.len() == 1 && p.left_out[0].starts_with("recall.denied_labels as written"), "{:?}", p.left_out);

        // Patterns of sources that are not trusted: governance's join the spec's.
        let mut cfg = Config::default();
        cfg.governance.untrusted_sources = vec!["web:*".into()];
        let p = kept(base(json!({ "description": 1, "write_gate": { "untrusted_sources": ["import:forum"] } })), &cfg).unwrap();
        assert_eq!(p.policy.write_gate.untrusted_sources, ["import:forum", "web:*"]);
        assert!(p.left_out.contains(&"description".to_string()), "{:?}", p.left_out);
        // A long list loses one entry, not the others.
        let labels: Vec<Value> = (0..300).map(|i| if i == 170 { json!(i) } else { json!(format!("l{i:03}")) }).collect();
        let p = kept(base(json!({ "recall": { "denied_labels": labels } })), &cfg).unwrap();
        assert_eq!((p.policy.recall.denied_labels.len(), p.left_out), (299, vec!["recall.denied_labels".to_string()]));

        // The same when every other entry fails; entries that only fail together are kept as far as
        // they fit.
        let labels: Vec<Value> = (0..300).map(|i| if i % 2 == 0 { json!(i) } else { json!(format!("l{i:03}")) }).collect();
        let subjects: Vec<Value> = (0..6).map(|i| json!(format!("s{i}"))).collect();
        let v = base(json!({ "recall": { "denied_labels": labels, "org_subjects": subjects } }));
        let p = kept(v, &strict).unwrap();
        assert_eq!((p.policy.recall.denied_labels.len(), p.policy.recall.org_subjects.len()), (151, 4));
        // The reference to the approved spec has the hash of its record.
        assert_eq!(p.policy.spec.as_ref().unwrap().spec_hash, "approved");
        assert_eq!(p.version, CompiledPolicy::new(p.policy.clone()).version);

        // A spec for another tenant or of another format is no policy of this tenant.
        assert!(kept(json!({ "format": 1, "name": "t", "scope": { "tenant": "other" } }), &cfg).is_none());
        assert!(kept(json!({ "format": 2, "name": "t", "scope": { "tenant": "acme" } }), &cfg).is_none());
    }

    /// POL-04: every attempt to loosen governance fails, each with its own message.
    #[test]
    fn loosening_fails_with_reasons() {
        let cfg = strict();
        let cases = [
            ("[retention]\nepisodic_days = 0", "retention.episodic_days", "PR-1"),
            ("[retention]\nepisodic_days = 365", "retention.episodic_days", "PR-1"),
            ("[redaction]\ncategories = [\"secret\", \"card\"]", "redaction.categories", "PR-1"),
            ("[redaction]\ncategories = [\"card\", \"email\"]", "redaction.categories", "baseline"),
            ("[recall]\ndenied_labels = []", "recall.denied_labels", "PR-1"),
            ("[recall]\naudit_reads = false", "recall.audit_reads", "PR-1"),
            ("[write_gate]\nadmission = \"auto\"", "write_gate.admission", "PR-1"),
            ("[write_gate]\nmax_content_chars = 50000", "write_gate.max_content_chars", "PR-1"),
            ("[write_gate]\nquarantine_injection = false", "write_gate.quarantine_injection", "baseline"),
        ];
        for (extra, path, rule) in cases {
            let v = compile(&spec(extra), &cfg, "acme", None).expect_err(extra);
            assert!(v.iter().any(|v| v.path == path && v.rule == rule), "{extra}: {v:?}");
            assert!(v.iter().all(|v| !v.message.is_empty()));
        }
        // Tightening is fine.
        let ok = "[retention]\nepisodic_days = 30\n[redaction]\ncategories = [\"secret\", \"card\", \"email\", \"phone\"]\n[recall]\ndenied_labels = [\"hr\", \"legal\"]";
        let p = compile(&spec(ok), &cfg, "acme", None).unwrap();
        assert_eq!(p.policy.retention.episodic_days, 30);
        assert_eq!(p.policy.recall.denied_labels, vec!["hr", "legal"]);
        // All problems at once, and the error lists them.
        let v = compile(&spec("[retention]\nepisodic_days = 0\n[recall]\naudit_reads = false\n[ranking]\nrrf_k = -1"), &cfg, "acme", None).unwrap_err();
        assert_eq!(v.len(), 3);
        assert!(violations_error(&v).to_string().contains("3 problems"));
    }

    /// MEM-01: each type compiles to its own gate, retention, retrieval method and access rules.
    #[test]
    fn every_type_has_its_own_rules() {
        let mut cfg = Config::default();
        cfg.governance.episodic_retention_days = 365;
        let p = default_policy(&cfg, "acme");
        let row = |k| {
            let t = p.of(k);
            (t.gate, t.retention_days, t.ttl_secs, t.retrieval)
        };
        assert_eq!(row(MemoryKind::Working), (TypeGate::None, 0, Some(86_400), Retrieval::SessionCache));
        assert_eq!(row(MemoryKind::Episodic), (TypeGate::Source, 365, None, Retrieval::HybridTime));
        assert_eq!(row(MemoryKind::Semantic), (TypeGate::Full, 0, None, Retrieval::HybridExact));
        assert_eq!(row(MemoryKind::Preference), (TypeGate::Explicit, 0, None, Retrieval::ScopeOrdered));
        assert_eq!(row(MemoryKind::Procedural), (TypeGate::Confirmation, 0, None, Retrieval::TaskMatched));
        assert_eq!(row(MemoryKind::Taxonomic), (TypeGate::Approval, 0, None, Retrieval::Exact));
        assert!(p.of(MemoryKind::Working).access.agent_private && !p.of(MemoryKind::Semantic).access.agent_private);
        assert_eq!(p.of(MemoryKind::Taxonomic).access.approver, Approver::Admin);
        assert!(MemoryKind::ALL.iter().all(|k| p.allows(*k) && p.of(*k).access.partition == Partition::Subject));
        // The gates in order of strictness; only the judging ones classify statements.
        let order = [TypeGate::None, TypeGate::Source, TypeGate::Full, TypeGate::Confirmation, TypeGate::Approval];
        assert!(order.windows(2).all(|w| w[0].strictness() < w[1].strictness()));
        assert!(!TypeGate::None.judges_statements() && !TypeGate::Source.judges_statements() && TypeGate::Explicit.judges_statements());
    }

    /// A type's section tightens its rules; loosening any of them fails with PR-1, per type.
    #[test]
    fn type_sections_tighten_only() {
        let cfg = strict();
        let ok = "[types.semantic]\ngate = \"confirmation\"\nretention_days = 730\n[types.semantic.access]\nagent_private = true\napprover = \"admin\"\n\
                  [types.preference.access]\npartition = \"author\"\n[types.working]\nttl_secs = 3600\ngate = \"full\"\n[types.episodic]\nretention_days = 30";
        let p = compile(&spec(ok), &cfg, "acme", None).unwrap();
        let sem = p.of(MemoryKind::Semantic);
        assert_eq!((sem.gate, sem.retention_days, sem.access.agent_private, sem.access.approver), (TypeGate::Confirmation, 730, true, Approver::Admin));
        assert_eq!(p.of(MemoryKind::Preference).access.partition, Partition::Author);
        // The typed settings and the `[retention]` section stay one value.
        assert_eq!((p.of(MemoryKind::Working).ttl_secs, p.policy.retention.working_ttl_secs), (Some(3600), 3600));
        assert_eq!((p.of(MemoryKind::Episodic).retention_days, p.policy.retention.episodic_days), (30, 30));
        let same = compile(&spec("[retention]\nepisodic_days = 30\nworking_ttl_secs = 3600"), &cfg, "acme", None).unwrap();
        assert_eq!((same.of(MemoryKind::Episodic).retention_days, same.of(MemoryKind::Working).ttl_secs), (30, Some(3600)));
        let cases = [
            ("[types.semantic]\ngate = \"none\"", "types.semantic.gate", "PR-1"),
            ("[types.semantic]\ngate = \"source\"", "types.semantic.gate", "PR-1"),
            ("[types.episodic]\ngate = \"none\"", "types.episodic.gate", "PR-1"),
            ("[types.procedural]\ngate = \"full\"", "types.procedural.gate", "PR-1"),
            ("[types.preference]\ngate = \"full\"", "types.preference.gate", "PR-1"),
            ("[types.taxonomic]\ngate = \"confirmation\"", "types.taxonomic.gate", "PR-1"),
            ("[types.taxonomic.access]\napprover = \"reviewer\"", "types.taxonomic.access.approver", "PR-1"),
            ("[types.working.access]\nagent_private = false", "types.working.access.agent_private", "PR-1"),
            ("[types.episodic]\nretention_days = 0", "types.episodic.retention_days", "PR-1"),
            ("[types.episodic]\nretention_days = 400", "types.episodic.retention_days", "PR-1"),
            ("[types.episodic]\nretention_days = 30\n[retention]\nepisodic_days = 60", "types.episodic.retention_days", "range"),
            ("[types.working]\nretention_days = 7", "types.working.retention_days", "range"),
            ("[types.working]\nttl_secs = 0", "types.working.ttl_secs", "range"),
            ("[types.semantic]\nttl_secs = 60", "types.semantic.ttl_secs", "range"),
        ];
        for (extra, path, rule) in cases {
            let v = compile(&spec(extra), &cfg, "acme", None).expect_err(extra);
            assert!(v.iter().any(|v| v.path == path && v.rule == rule), "{extra}: {v:?}");
        }
        assert!(parse_spec("name = \"t\"\n[scope]\ntenant = \"acme\"\n[types.semantic]\nretrieval = \"exact\"").unwrap_err().to_string().contains("unknown field"));
        assert!(parse_spec("name = \"t\"\n[scope]\ntenant = \"acme\"\n[types.gossip]\ngate = \"full\"").unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn rejects_unknown_fields_scope_and_ranges() {
        assert!(parse_spec("name = \"t\"\n[scope]\ntenant = \"acme\"\n[ranking]\nrecency = 1").unwrap_err().to_string().contains("unknown field"));
        let v = compile(&spec(""), &Config::default(), "other", None).unwrap_err();
        assert_eq!(v[0].rule, "scope");
        let v =
            compile(&spec("[ranking]\nkeyword_weight = 0\nvector_weight = 0\ndefault_k = 0\n[redaction]\ncategories = [\"secret\", \"dna\"]"), &Config::default(), "acme", None)
                .unwrap_err();
        assert!(v.iter().any(|v| v.path == "ranking.default_k") && v.iter().any(|v| v.path == "ranking") && v.iter().any(|v| v.rule == "unknown"));
        let json = parse_spec(r#"{"name": "j", "scope": {"tenant": "acme"}, "ranking": {"vector_weight": 2}}"#).unwrap();
        assert_eq!(compile(&json, &Config::default(), "acme", None).unwrap().policy.ranking.vector_weight, 2.0);
    }

    #[test]
    fn diffs_settings() {
        let cfg = Config::default();
        let a = default_policy(&cfg, "acme").policy;
        let b = compile(&spec("[ranking]\nrecency_weight = 0.3\n[recall]\ndenied_labels = [\"hr\"]"), &cfg, "acme", Some(2)).unwrap().policy;
        let d = diff(&a, &b);
        let paths: Vec<&str> = d.iter().map(|c| c.path.as_str()).collect();
        assert!(paths.contains(&"ranking.recency_weight") && paths.contains(&"recall.denied_labels") && paths.contains(&"spec.version"), "{paths:?}");
        assert!(diff(&a, &a).is_empty());
        assert_eq!(PolicyTarget::parse("v3").unwrap(), PolicyTarget::Version(3));
        assert_eq!(PolicyTarget::parse("default").unwrap(), PolicyTarget::Default);
        assert!(PolicyTarget::parse("v0").is_err());
    }
    /// GOV-06, GOV-05, GOV-10 (G22): scope retention, redaction actions and untrusted sources
    /// compile under governance, and only tighten it.
    #[test]
    fn governance_two_fields_compile_and_only_tighten() {
        use crate::config::RedactAction;
        let mut cfg = Config::default();
        cfg.governance.episodic_retention_days = 90;
        cfg.governance.actions.insert("card".into(), RedactAction::Mask);
        cfg.governance.untrusted_sources = vec!["web:*".into()];
        // The default policy carries governance's own settings, and nothing more when they are unset.
        let gov = default_policy(&cfg, "acme");
        assert_eq!(gov.policy.redaction.rules(), vec!["secret", "card:mask", "ssn", "iban"]);
        assert_eq!(gov.policy.write_gate.untrusted_sources, vec!["web:*"]);
        let plain = serde_json::to_value(default_policy(&Config::default(), "acme").policy).unwrap();
        assert!(
            plain["redaction"].get("actions").is_none() && plain["retention"].get("scopes").is_none() && plain["write_gate"].get("untrusted_sources").is_none(),
            "unset fields leave a policy's hash as it was"
        );

        let ok = "[[retention.scopes]]\nlevel = \"team\"\nvalue = \"legal\"\nkind = \"episodic\"\ndays = 7\n\
                  [[retention.scopes]]\nlevel = \"user\"\nvalue = \"user:vip\"\nkind = \"semantic\"\ndays = 0\n\
                  [redaction.actions]\ncard = \"reject\"\nemail = \"mask\"\n[write_gate]\nuntrusted_sources = [\"web:*\", \"import:forum\"]";
        let bad_mask = compile(&spec(ok), &cfg, "acme", None).unwrap_err();
        assert!(bad_mask.iter().any(|v| v.path == "redaction.actions" && v.rule == "baseline"), "email cannot be masked: {bad_mask:?}");
        let p = compile(&spec(&ok.replace("email = \"mask\"", "email = \"redact\"")), &cfg, "acme", Some(1)).unwrap();
        assert_eq!(p.policy.retention.scopes.len(), 2);
        assert_eq!(p.policy.redaction.rules(), vec!["secret", "card:reject", "ssn", "iban", "email"]);
        assert_eq!(p.policy.write_gate.untrusted_sources, vec!["import:forum", "web:*"]);
        // A category left out of the list but given an action is on; left out without one, dropped.
        let listed = "[redaction]\ncategories = [\"secret\", \"ssn\", \"iban\"]\n";
        let on = compile(&spec(&format!("{listed}[redaction.actions]\ncard = \"reject\"")), &cfg, "acme", None).unwrap();
        assert!(on.policy.redaction.rules().contains(&"card:reject".to_string()));
        assert!(compile(&spec(listed), &cfg, "acme", None).unwrap_err().iter().any(|v| v.path == "redaction.categories" && v.rule == "PR-1"));

        for (text, path, rule) in [
            ("[[retention.scopes]]\nlevel = \"team\"\nvalue = \"legal\"\nkind = \"episodic\"\ndays = 0", "retention.scopes[0].days", "PR-1"),
            ("[[retention.scopes]]\nlevel = \"team\"\nvalue = \"legal\"\nkind = \"episodic\"\ndays = 120", "retention.scopes[0].days", "PR-1"),
            ("[[retention.scopes]]\nlevel = \"team\"\nvalue = \"legal\"\nkind = \"working\"\ndays = 1", "retention.scopes[0].kind", "range"),
            ("[[retention.scopes]]\nlevel = \"team\"\nvalue = \" \"\nkind = \"semantic\"\ndays = 1", "retention.scopes[0].value", "range"),
            (
                "[[retention.scopes]]\nlevel = \"team\"\nvalue = \"legal\"\nkind = \"semantic\"\ndays = 1\n[[retention.scopes]]\nlevel = \"team\"\nvalue = \"legal\"\nkind = \"semantic\"\ndays = 2",
                "retention.scopes[1]",
                "range",
            ),
            ("[redaction.actions]\ncard = \"mask\"\nssn = \"mask\"", "redaction.actions", "PR-1"),
            ("[redaction.actions]\npassport = \"reject\"", "redaction.actions", "unknown"),
            ("[write_gate]\nuntrusted_sources = [\"import:forum\"]", "write_gate.untrusted_sources", "PR-1"),
        ] {
            let v = compile(&spec(text), &cfg, "acme", None).unwrap_err();
            assert!(v.iter().any(|x| x.path == path && x.rule == rule), "{text:?} gave {v:?}");
        }
    }
}
