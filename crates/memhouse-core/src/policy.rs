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
use crate::template_install::PolicyBase;
use crate::types::MemoryKind;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod author;
mod dry_run;
mod layers;
pub use author::{
    schema_description, sentences as draft_sentences, DraftField, DraftOutcome, DraftReader, DraftRejected, DraftSentence, DraftStatus, DraftUsage, PolicyDraft,
    PolicyDraftRequest, SpecField, SPEC_FIELDS,
};
pub(crate) use dry_run::Reader as DryRunReader;
pub use dry_run::{
    DryRunCoverage, DryRunGate, DryRunOutcome, DryRunProbe, DryRunRecall, DryRunSample, DryRunWriteChange, DryRunWrites, PolicyDryRun, PolicyDryRunRequest, PolicyDryRunSummary,
};
pub(crate) use layers::{audit_conflicts, LayerCheck};
pub use layers::{layer_key_of, team_id};
pub use layers::{ConflictRule, EffectiveField, Layer, LayerRef, LayerStatus, PolicyConflict, PolicyConflictReport, PolicyEffective};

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

/// What the policy governs: a tenant, and within it one layer (POL-06). With neither `team`
/// nor `agent` the spec is the tenant-wide policy, the org layer; with one of them it is that
/// team's or that agent's layer, which may only tighten the layers above it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicySpecScope")]
pub struct SpecScope {
    pub tenant: String,
    /// The team the layer is for: the `team` attribute of a principal. Not with `agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// The agent the layer is for: a principal id, e.g. `agent:support-bot`. Not with `team`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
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
    /// At most 4 subjects, named exactly. In the tenant's policy only, not in a team's or an
    /// agent's layer.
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
    /// object it names confirms it; one that is not confirmed by its due date expires. In the
    /// tenant's policy only.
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
    fn of(&self, kind: MemoryKind) -> Option<&SpecType> {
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
}

fn one() -> f32 {
    1.0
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
    /// The team and agent layers merged over the tenant's policy (POL-06), in the order they
    /// were applied. Absent for the tenant-wide policy, whose hash is therefore what it was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<LayerRef>,
}

/// A compiled policy and the version records and traces are stamped with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CompiledPolicy {
    /// `gov-<hash>` for the default policy, `policy-v<n>-<hash>` for an approved spec,
    /// `draft-<hash>` for one only validated, `layers-<hash>` for a tenant's policy with a team
    /// or agent layer merged over it. The hash is of the body, so equal policies get equal
    /// versions on every node.
    pub version: String,
    pub policy: CompiledBody,
}

/// How the version of a policy merged for a team or an agent starts (`layers-<hash>`): what
/// tells a replay under such a policy from one under the tenant-wide policy.
pub const LAYERED_PREFIX: &str = "layers-";

impl CompiledPolicy {
    pub(crate) fn new(body: CompiledBody) -> CompiledPolicy {
        let hash = &content_hash(&serde_json::to_string(&body).unwrap_or_default())[..12];
        let version = match &body.spec {
            _ if !body.layers.is_empty() => format!("{LAYERED_PREFIX}{hash}"),
            None => format!("gov-{hash}"),
            Some(SpecRef { version: Some(n), .. }) => format!("policy-v{n}-{hash}"),
            Some(_) => format!("draft-{hash}"),
        };
        CompiledPolicy { version, policy: body }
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
    // POL-06: a spec is for one layer. What a team or agent layer may not set at all is refused
    // here, from the spec alone; what it sets is compared with the layers above it when it is
    // validated, proposed or approved (`layers`).
    if spec.scope.team.is_some() && spec.scope.agent.is_some() {
        err("scope", "scope", "names a team and an agent; a spec is for one layer: the tenant (neither), one team or one agent".into());
    }
    for (path, id) in [("scope.team", &spec.scope.team), ("scope.agent", &spec.scope.agent)] {
        if id.as_ref().is_some_and(|id| id.is_empty() || id.len() > 128 || id.chars().any(|c| c.is_control() || c.is_whitespace())) {
            err(path, "range", "an id is 1 to 128 characters without spaces".into());
        }
    }
    if spec.scope.team.is_some() || spec.scope.agent.is_some() {
        // Retention runs for the tenant, over records and their scopes, not for a caller: a
        // layer that set it would promise what the purge does not do.
        let by_scope = "retention is set in the tenant's policy; for one team's or agent's records use [[retention.scopes]] there";
        let r = spec.retention.as_ref();
        if r.is_some_and(|r| r.episodic_days.is_some() || r.working_ttl_secs.is_some() || !r.scopes.is_empty()) {
            err("retention", "layer", by_scope.into());
        }
        for kind in MemoryKind::ALL {
            let t = spec.types.as_ref().and_then(|t| t.of(kind));
            if t.is_some_and(|t| t.retention_days.is_some() || t.ttl_secs.is_some()) {
                err(&format!("types.{}", kind.as_str()), "layer", by_scope.into());
            }
            // How commitments are held is one rule per tenant: the pass that expires them
            // and the connector that confirms them act for the tenant, not for a caller.
            if t.is_some_and(|t| t.hold_until_fulfilled.is_some() || t.default_due_days.is_some() || t.manual_fulfilment.is_some()) {
                err(
                    &format!("types.{}", kind.as_str()),
                    "layer",
                    "how commitments are held (hold_until_fulfilled, default_due_days, manual_fulfilment) is set in the tenant's policy, not in a team's or an agent's layer"
                        .into(),
                );
            }
        }
        // Which subjects are the organisation's is the tenant's to say; who may read them is
        // the authorizer's (a principal's subjects), not a layer's.
        if spec.recall.as_ref().is_some_and(|r| r.org_subjects.is_some()) {
            err("recall.org_subjects", "layer", "the org partition is named in the tenant's policy, not in a team's or an agent's layer".into());
        }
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
                slot.commitments = Some(CommitmentRules { default_due_days: t.default_due_days.unwrap_or(14), manual_fulfilment: t.manual_fulfilment.unwrap_or(false) });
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

/// One changed setting between two compiled policies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyChange {
    /// e.g. `ranking.recency_weight`.
    pub path: String,
    pub from: Value,
    pub to: Value,
}

/// A JSON value as its leaves by dotted path; arrays and empty objects are leaves.
pub(crate) fn flatten(prefix: &str, v: &Value, out: &mut BTreeMap<String, Value>) {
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
    /// 1, 2, 3… per tenant, over all its layers: a number names one spec.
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
    /// Where the spec and another layer set one field differently when it was proposed, each
    /// with the rule that decides and the layer that wins (POL-06): what an approver reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PolicyConflict>,
    /// The newest dry run of this spec, if it has one (POL-05): its window and totals, for the
    /// approver to read beside the conflicts. Not stored with the version: it is the dry run's
    /// audit event, found by the spec's hash when the version is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<PolicyDryRunSummary>,
}

/// One activation: what ran from then on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyActivation {
    pub id: i64,
    pub tenant: String,
    /// The layer the activation is of (`team:<id>`, `agent:<id>`); absent for the tenant's policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// The spec version activated; absent for the default policy (for a layer: no policy).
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
    /// Set when the active spec no longer compiles under the current governance, so the default
    /// policy runs instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub specs: Vec<PolicySpecRecord>,
    /// Newest first.
    pub history: Vec<PolicyActivation>,
    /// The layer this status is of (`team:<id>`, `agent:<id>`); absent for the tenant's policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// With the tenant's policy: its team and agent layers that have an active version (POL-06).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<LayerStatus>,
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
    /// Where the spec and another layer set one field differently, with the rule that decides
    /// and the layer that wins (POL-06). A `refused` entry is also a violation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PolicyConflict>,
}

impl PolicyValidation {
    pub fn of(r: Result<CompiledPolicy, Vec<Violation>>) -> PolicyValidation {
        match r {
            Ok(c) => PolicyValidation { valid: true, compiled: Some(c), violations: vec![], conflicts: vec![] },
            Err(v) => PolicyValidation { valid: false, compiled: None, violations: v, conflicts: vec![] },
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
    /// Compare within a team's layer: `from` defaults to what runs for that team.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Compare within an agent's layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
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
    /// Roll back a team's layer instead of the tenant's policy; `default` then leaves the team
    /// without a layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Roll back an agent's layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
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

    fn of(v: Option<u32>) -> PolicyTarget {
        v.map(PolicyTarget::Version).unwrap_or(PolicyTarget::Default)
    }

    pub(crate) fn version(&self) -> Option<u32> {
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

/// A spec to store as a tenant's next version, `proposed`, with the audit events of the
/// proposal: one store transaction ([`crate::Store::policy_propose_commit`]), so a version is
/// never stored without its `policy.propose` event, and no event is written for a version
/// that was not stored.
#[derive(Debug, Clone)]
pub struct PolicyProposal {
    pub tenant: String,
    pub name: String,
    pub spec: Value,
    pub spec_hash: String,
    pub by: String,
    pub note: Option<String>,
    /// The conflicts with other layers found at the proposal (POL-06), kept with the version.
    pub conflicts: Option<Value>,
    /// The audit events of the proposal, in order. The number is given to the version inside
    /// the transaction, so the store writes each event with that number as `version` in its
    /// detail ([`PolicyProposal::audit_for`]).
    pub audit: Vec<crate::intake::AuditEntry>,
}

impl PolicyProposal {
    /// The audit events as written for the version the store gave the number `version`.
    pub fn audit_for(&self, version: u32) -> Vec<crate::intake::AuditEntry> {
        let mut out = self.audit.clone();
        for a in out.iter_mut() {
            if let Some(o) = a.detail.as_object_mut() {
                o.insert("version".into(), json!(version));
            }
        }
        out
    }
}

/// What a policy command changes in one layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerChange {
    /// Mark a `proposed` version approved and activate it.
    Approve { version: u32 },
    /// Activate an approved version again, or nothing (`None`: the default policy for the
    /// tenant-wide layer, no policy of its own for a team or an agent), as `action`
    /// (`rollback`).
    Activate { version: Option<u32>, action: String },
}

/// An approval or a rollback with what the tenant must still be for it to be written and the
/// audit events it is written with: one store transaction ([`crate::Store::policy_commit`]).
///
/// Under the tenant's lock the store checks `if_last` and `if_layers`, then that the version's
/// spec is for `layer` (its `scope`, [`layer_key_of`]), then writes `change` and `audit`. A
/// condition that does not hold is a conflict that says what changed; a version of another
/// layer is an error. Whenever the result is an error, or `false`, nothing was written.
#[derive(Debug, Clone)]
pub struct PolicyCommit {
    pub tenant: String,
    /// The layer the change is in, by its [`Layer::key`] (empty: the tenant-wide policy).
    pub layer: String,
    pub change: LayerChange,
    /// The approver, or who rolls back.
    pub by: String,
    /// The compiled policy version records are stamped with from then on.
    pub compiled: String,
    /// When set: the last activation of `layer` as the command read it (`Some(None)`: it had
    /// none). Both its id and its version must still be the layer's last. It is what a
    /// rollback goes back from, and what an approval's regression gate compared with.
    pub if_last: Option<Option<crate::template_install::PolicyBase>>,
    /// When set: the last activation (id and version) of every layer of the tenant that has
    /// a version active, the tenant-wide one included (the empty key), exactly: what the
    /// command's conflict and override check read ([`LayerCheck::layers`]). An approval
    /// whose check is no longer of the layers as they are is refused, not evaluated again
    /// without its approver. An activation, not only a version: a layer that was left and
    /// activated again meanwhile is not the layer the check and the gate's replay read.
    pub if_layers: Option<Vec<(String, PolicyBase)>>,
    /// When set (a command in an agent's layer): the agent's principal id and its team as
    /// the command read it, in its one form ([`team_id`]; `None`: no team, or no stored
    /// principal of the tenant). The team decides which layer is above the agent's: what
    /// its spec was compared with and what the regression gate's reference was merged from.
    /// The store reads the principal again inside the transaction; another team is the
    /// conflict [`team_changed`].
    pub if_team: Option<(String, Option<String>)>,
    /// The audit events of the command, in order.
    pub audit: Vec<crate::intake::AuditEntry>,
}

/// A layer as an error names it, from its key.
fn layer_named(key: &str) -> String {
    if key.is_empty() {
        "org".into()
    } else {
        key.to_string()
    }
}

/// The conflict of a [`PolicyCommit`] whose `if_layers` does not hold.
pub fn layers_changed() -> anyhow::Error {
    error::conflict(
        "the tenant's active policy layers changed since this command checked them (another policy was approved or rolled back meanwhile); nothing was changed by it: run the command again to check against the layers as they are now",
    )
}

/// The conflict of a [`PolicyCommit`] whose `if_team` does not hold.
pub fn team_changed(principal: &str) -> anyhow::Error {
    error::conflict(format!(
        "the team of {principal} changed since this command checked it (the principal was updated meanwhile), so the layers above its own are not the ones the command compared with; nothing was changed by it: run the command again"
    ))
}

/// Whether a principal's team, as a store reads it inside a commit, is the one a command
/// read (`PolicyCommit::if_team`): `stored` is the team of the principal with that id if it
/// is a principal of the commit's tenant, compared in its one form ([`team_id`]).
pub fn team_is(stored: Option<&str>, expected: Option<&str>) -> bool {
    team_id(stored) == team_id(expected)
}

/// The conflict of a [`PolicyCommit`] whose `if_last` does not hold: `now` is the layer's
/// last activation as the store found it.
pub fn activation_changed(layer: &str, now: Option<crate::template_install::PolicyBase>) -> anyhow::Error {
    let layer = layer_named(layer);
    let active = match now.and_then(|b| b.version) {
        Some(v) => format!("v{v} is active now"),
        None if layer == "org" => "the default policy is active now".to_string(),
        None => "it has no policy of its own now".to_string(),
    };
    error::conflict(format!(
        "the {layer} layer's active policy changed while this command was prepared ({active}); nothing was changed by it: look at `memhouse policy status` and run the command again if it is still wanted"
    ))
}

/// The error of comparing, within one layer, a policy that is of another.
fn other_layer(what: &str, of: &Layer, within: &Layer) -> anyhow::Error {
    error::invalid(format!(
        "{what} is of the {} layer and the comparison is within the {} layer: compare versions of one layer (`default` is that layer removed), or leave out the team or agent to compare within the policy's own layer",
        of.label(),
        within.label()
    ))
}

/// The error of approving or activating a version in a layer its spec is not for.
pub fn wrong_layer(version: u32, spec_layer: &str, layer: &str) -> anyhow::Error {
    error::invalid(format!("policy v{version} is a spec of the {} layer and is not activated in the {} layer; nothing was changed", layer_named(spec_layer), layer_named(layer)))
}

/// Where specs, their approval and their activations live: the `PolicySource` seam. The
/// database now ([`StorePolicies`]); the decision register replaces it in G28. Compiled policies
/// stay in the store (`mh_policy`), next to the records that name them.
#[async_trait::async_trait]
pub trait PolicySource: Send + Sync {
    /// Store a spec as the tenant's next version, `proposed`, with its audit events, or
    /// nothing.
    async fn propose(&self, proposal: &PolicyProposal) -> anyhow::Result<PolicySpecRecord>;
    async fn spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<PolicySpecRecord>>;
    /// Every version, of every layer, oldest first.
    async fn specs(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>>;
    /// Approve and activate a `proposed` version, or activate an approved one (or none), with
    /// the command's audit events, if its conditions hold: all of it or nothing. False,
    /// with nothing written, if an approval found the version not `proposed`. Must refuse a
    /// version that is not approved, and one whose spec is for another layer.
    async fn commit(&self, commit: &PolicyCommit) -> anyhow::Result<bool>;
    /// The tenant-wide spec activated last, if a spec (not the default policy) is active.
    async fn active(&self, tenant: &str) -> anyhow::Result<Option<PolicySpecRecord>>;
    /// The spec activated last in each layer that has one active, the tenant's own included.
    async fn active_layers(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>>;
    /// [`PolicySource::active_layers`] with the id of the activation each spec is active
    /// by, from one read where the source can give it ([`crate::Store::policy_active_layers_at`]).
    /// This default reads each layer's last activation after the specs and fails with a
    /// conflict if one is no longer of the spec read.
    async fn active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, PolicySpecRecord)>> {
        let mut out = vec![];
        for rec in self.active_layers(tenant).await? {
            match self.history_in(tenant, &layer_key_of(&rec.spec), 1).await?.first() {
                Some(a) if a.version == Some(rec.version) => out.push((a.id, rec)),
                _ => return Err(layers_changed()),
            }
        }
        Ok(out)
    }
    /// Activations of the tenant-wide policy, newest first.
    async fn history(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>> {
        self.history_in(tenant, "", limit).await
    }
    /// Activations of one layer, newest first.
    async fn history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<PolicyActivation>>;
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
    async fn active_layers(&self, tenant: &str) -> anyhow::Result<Vec<PolicySpecRecord>> {
        self.0.policy_active_layers(tenant).await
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
    /// Each tenant's active layers and the policies merged from them (POL-06).
    layered: Mutex<layers::LayeredCache>,
}

struct Cached {
    policy: Arc<CompiledPolicy>,
    active: Option<u32>,
    checked: Instant,
}

impl PolicyCache {
    fn fresh(&self, tenant: &str) -> Option<Arc<CompiledPolicy>> {
        let m = self.entries.lock().ok()?;
        m.get(tenant).filter(|c| c.checked.elapsed() < REFRESH).map(|c| c.policy.clone())
    }

    /// The cached policy if `active` is still the version it was compiled from.
    fn confirm(&self, tenant: &str, active: Option<u32>) -> Option<Arc<CompiledPolicy>> {
        let mut m = self.entries.lock().ok()?;
        let c = m.get_mut(tenant).filter(|c| c.active == active)?;
        c.checked = Instant::now();
        Some(c.policy.clone())
    }

    fn put(&self, tenant: &str, active: Option<u32>, policy: Arc<CompiledPolicy>) {
        if let Ok(mut m) = self.entries.lock() {
            m.insert(tenant.to_string(), Cached { policy, active, checked: Instant::now() });
        }
    }

    /// Forget a tenant's policy, so the next operation reads the active version again.
    pub fn invalidate(&self, tenant: &str) {
        if let Ok(mut m) = self.entries.lock() {
            m.remove(tenant);
        }
        // An activation in any layer changes what its callers run under. Counted, so a read
        // of the layers that is under way does not put back what it read before this.
        if let Ok(mut m) = self.layered.lock() {
            m.invalidate(tenant);
        }
    }
}

/// An audit event of a policy command, written in the command's own transaction.
fn policy_event(actor: &str, action: &str, detail: Value) -> crate::intake::AuditEntry {
    crate::intake::AuditEntry { actor: actor.to_string(), action: action.to_string(), subject: None, memory_id: None, detail }
}

/// A policy change that was refused, for its audit event.
struct Refusal<'a> {
    version: Option<u32>,
    reason: &'a str,
    violations: &'a [Violation],
    layer: &'a Layer,
    conflicts: &'a [PolicyConflict],
}

impl Engine {
    /// The policy a tenant's operations run under now. Compiled from the active spec, or the
    /// configuration when none is active or the active one no longer compiles under the current
    /// governance (logged as an error: governance always wins). Recorded in `mh_policy` before
    /// any record can carry its version.
    pub async fn policy_for(&self, tenant: &str) -> anyhow::Result<Arc<CompiledPolicy>> {
        if let Some((t, p)) = self.policy_pin.as_deref() {
            if t == tenant {
                return Ok(p.clone());
            }
        }
        // Names with the scratch mark belong to evaluation replays: the queue hands their
        // writes to the replaying engine only, so an ordinary tenant can't have one (its
        // writes would wait for a worker that never takes them).
        if tenant.contains(crate::eval::SCRATCH_MARK) {
            return Err(error::invalid(format!("tenant names containing '{}' are reserved for evaluation replays", crate::eval::SCRATCH_MARK)));
        }
        if let Some(p) = self.policies.fresh(tenant) {
            return Ok(p);
        }
        let active = self.policy_source.active(tenant).await?;
        let n = active.as_ref().map(|r| r.version);
        if let Some(p) = self.policies.confirm(tenant, n) {
            return Ok(p);
        }
        let compiled = self.policy_running(tenant, active.as_ref());
        self.store.policy_put(&compiled.line()).await?;
        let p = Arc::new(compiled);
        self.policies.put(tenant, n, p.clone());
        Ok(p)
    }

    /// The policy that runs for a tenant whose active spec is `active` (`None`: no spec is
    /// active): that spec compiled under the current governance, or the default policy when
    /// there is none or it no longer compiles (logged as an error: governance always wins).
    pub(crate) fn policy_running(&self, tenant: &str, active: Option<&PolicySpecRecord>) -> CompiledPolicy {
        match active {
            None => default_policy(&self.cfg, tenant),
            Some(r) => match self.compile_record(r) {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("tenant {tenant}: active policy v{} does not compile under the current governance, so the default policy runs: {e:#}", r.version);
                    default_policy(&self.cfg, tenant)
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
        let spec: PolicySpec = serde_json::from_value(r.spec.clone()).map_err(|e| error::invalid(format!("stored spec v{} can't be read: {e}", r.version)))?;
        compile(&spec, &self.cfg, &r.tenant, Some(r.version)).map_err(|v| violations_error(&v))
    }

    /// Compile a spec for a tenant without storing anything (`validate`), against the
    /// configuration alone. A team's or agent's spec is also compared with the layers above it
    /// by [`Engine::policy_check`], which reads them from the store.
    pub fn policy_validate(&self, tenant: &str, spec: &PolicySpec) -> Result<CompiledPolicy, Vec<Violation>> {
        compile(spec, &self.cfg, tenant, None)
    }

    /// Compile a spec for its layer as the layers stand now, without storing anything: what
    /// would run, every violation, and every conflict with another layer (POL-06).
    pub async fn policy_check(&self, tenant: &str, spec: &PolicySpec) -> anyhow::Result<PolicyValidation> {
        let c = self.layer_check(tenant, spec, None).await?;
        Ok(PolicyValidation { valid: c.violations.is_empty(), compiled: c.compiled.filter(|_| c.violations.is_empty()), violations: c.violations, conflicts: c.conflicts })
    }

    /// Audit and count a refused policy change (POL-03, POL-04).
    async fn policy_refused(&self, tenant: &str, by: &str, r: Refusal<'_>) {
        crate::metrics::inc("memhouse_refused_total", &[("kind", "policy"), ("reason", r.reason)], 1.0);
        let mut detail = json!({
            "version": r.version,
            "reason": r.reason,
            "layer": r.layer.label(),
            "violations": r.violations.iter().map(|v| json!({ "path": v.path, "rule": v.rule })).collect::<Vec<_>>(),
        });
        if !r.conflicts.is_empty() {
            detail["conflicts"] = layers::audit_conflicts(r.conflicts);
        }
        if let Err(e) = self.store.audit(by, "policy.reject", tenant, None, None, detail).await {
            tracing::error!("audit of a refused policy change failed: {e:#}");
        }
    }

    /// Store a spec as the tenant's next version, if it compiles in its layer. It runs only once
    /// approved. The conflicts with other layers found now are kept with it (POL-06).
    pub async fn policy_propose(&self, tenant: &str, spec: &PolicySpec, by: &str, note: Option<&str>) -> anyhow::Result<PolicySpecRecord> {
        self.policy_propose_from(tenant, spec, by, note, None).await
    }

    /// [`Engine::policy_propose`], with where the spec came from for the audit event: a spec
    /// drafted from plain language says so (`drafted_from`, POL-02).
    pub(crate) async fn policy_propose_from(&self, tenant: &str, spec: &PolicySpec, by: &str, note: Option<&str>, drafted_from: Option<Value>) -> anyhow::Result<PolicySpecRecord> {
        let layer = Layer::of(&spec.scope);
        // A spec that does not compile on its own is refused before anything is read.
        let check = match compile(spec, &self.cfg, tenant, None) {
            Err(v) => LayerCheck::failed(v),
            Ok(_) => self.layer_check(tenant, spec, None).await?,
        };
        if !check.violations.is_empty() {
            self.policy_refused(tenant, by, Refusal { version: None, reason: "does_not_compile", violations: &check.violations, layer: &layer, conflicts: &check.conflicts }).await;
            return Err(violations_error(&check.violations));
        }
        let value = serde_json::to_value(spec)?;
        let hash = content_hash(&value.to_string());
        let note = note.map(str::trim).filter(|n| !n.is_empty());
        let conflicts = (!check.conflicts.is_empty()).then(|| serde_json::to_value(&check.conflicts)).transpose()?;
        // The store numbers the version and writes it into the event, in one transaction.
        let mut detail = json!({ "version": null, "name": spec.name, "spec_hash": hash, "layer": layer.label() });
        if !check.conflicts.is_empty() {
            detail["conflicts"] = layers::audit_conflicts(&check.conflicts);
        }
        if let Some(origin) = drafted_from {
            detail["drafted_from"] = origin;
        }
        let proposal = PolicyProposal {
            tenant: tenant.to_string(),
            name: spec.name.clone(),
            spec: value,
            spec_hash: hash,
            by: by.to_string(),
            note: note.map(str::to_string),
            conflicts,
            audit: vec![policy_event(by, "policy.propose", detail)],
        };
        let mut rec = self.policy_source.propose(&proposal).await?;
        rec.dry_run = self.policy_dry_run_of(tenant, &rec.spec_hash).await?;
        Ok(rec)
    }

    /// A stored version with the newest dry run of its spec (POL-05).
    pub async fn policy_spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<PolicySpecRecord>> {
        let Some(mut rec) = self.policy_source.spec(tenant, version).await? else { return Ok(None) };
        rec.dry_run = self.policy_dry_run_of(tenant, &rec.spec_hash).await?;
        Ok(Some(rec))
    }

    /// Approve a proposed version and activate it. The approver is named in the record and the
    /// audit log; the spec is compiled again under the governance in force now.
    pub async fn policy_approve(&self, tenant: &str, version: u32, approver: &str) -> anyhow::Result<CompiledPolicy> {
        self.policy_approve_with(tenant, version, approver, false).await
    }

    /// [`Engine::policy_approve`], saying whether the approver accepts that the version overrides
    /// settings of layers below it (POL-06). Without that, such a version is not approved.
    pub async fn policy_approve_with(&self, tenant: &str, version: u32, approver: &str, accept_conflicts: bool) -> anyhow::Result<CompiledPolicy> {
        let approver = approver.trim();
        if approver.is_empty() || approver.len() > 120 || approver.chars().any(char::is_control) {
            return Err(error::invalid("approving a policy needs the approver's name (1 to 120 characters)"));
        }
        let rec = self.policy_source.spec(tenant, version).await?.ok_or_else(|| error::not_found(format!("policy v{version} not found")))?;
        if rec.status == SpecStatus::Approved {
            return Err(error::conflict(format!("policy v{version} is already approved; activate it again with a rollback to v{version}")));
        }
        let spec: PolicySpec = serde_json::from_value(rec.spec.clone())?;
        let layer = Layer::of(&spec.scope);
        // The layer's last activation, read before the check: what the approval is written
        // over. An activation in this layer after this read refuses the commit.
        let last = PolicyBase::of(self.policy_source.history_in(tenant, &layer.key(), 1).await?.first());
        // Compiled again now: under the governance in force, and against the layers as they are
        // active at this moment, which may not be what they were when it was proposed.
        let check = match compile(&spec, &self.cfg, tenant, Some(version)) {
            Err(v) => LayerCheck::failed(v),
            Ok(_) => self.layer_check(tenant, &spec, Some(version)).await?,
        };
        let overridden = check.overridden();
        let (compiled, running) = match (check.compiled, check.running) {
            (Some(c), Some(r)) if check.violations.is_empty() => (c, r),
            _ => {
                self.policy_refused(
                    tenant,
                    approver,
                    Refusal { version: Some(version), reason: "does_not_compile", violations: &check.violations, layer: &layer, conflicts: &check.conflicts },
                )
                .await;
                return Err(violations_error(&check.violations));
            }
        };
        // POL-06: a version that makes settings of lower layers void is approved only by someone
        // who was shown them and said so. The stricter value wins either way. That is asked
        // for the callers under both layers now; what a team's version would override in the
        // layer of an agent that is not a member (`potential`) is recorded with the approval
        // below, in `conflicts`, and needs no acknowledgement.
        if !overridden.is_empty() && !accept_conflicts {
            self.policy_refused(tenant, approver, Refusal { version: Some(version), reason: "overrides_lower_layers", violations: &[], layer: &layer, conflicts: &overridden })
                .await;
            let lines: Vec<String> = overridden.iter().map(|c| format!("  - {c}")).collect();
            return Err(error::conflict(format!(
                "policy v{version} is not approved: it overrides {} setting{} of lower layers:\n{}\nChange those layers, or approve with --accept-conflicts (`accept_conflicts=true`): the stricter value of the {} layer then wins and they are shown as overridden",
                overridden.len(),
                if overridden.len() == 1 { "" } else { "s" },
                lines.join("\n"),
                layer.label()
            )));
        }
        // POL-05: where the configuration asks for it, a version is approved only after a dry
        // run of the same spec that is recent enough to still describe the traffic.
        if self.cfg.policy.require_dry_run {
            let max = self.cfg.policy.dry_run_max_age_secs;
            let found = self.policy_dry_run_of(tenant, &rec.spec_hash).await?;
            if !found.as_ref().is_some_and(|d| d.age_secs() <= max) {
                self.policy_refused(tenant, approver, Refusal { version: Some(version), reason: "no_dry_run", violations: &[], layer: &layer, conflicts: &[] }).await;
                let why = match found {
                    Some(d) => format!("its dry run is {} s old, and [policy] dry_run_max_age_secs is {max}", d.age_secs()),
                    None => "it has no dry run".into(),
                };
                return Err(error::conflict(format!(
                    "policy v{version} is not approved: {why}. Run `memhouse policy dry-run` on the same spec (`POST /v1/policies/dry-run`), read its report and approve again ([policy] require_dry_run)"
                )));
            }
        }
        // Recorded before a replay can stamp a record with either version (GOV-03).
        self.store.policy_put(&compiled.line()).await?;
        self.store.policy_put(&running.line()).await?;
        let mut audit = vec![];
        // QUAL-05: a policy that degrades the tenant's suites is not promoted. The candidate
        // is compared with what runs now for the same callers: the tenant's policy for the
        // org layer, the tenant's policy with the layer's active version merged over it for
        // a team or an agent (not the tenant's policy alone, which the layer may have improved
        // on). That reference is of the check's own read, and the commit below holds the
        // tenant to it.
        let suites = if self.cfg.eval.gate { self.store.eval_suites(tenant).await? } else { vec![] };
        if let Some(report) = self.eval_gate_between(tenant, Arc::new(running), Arc::new(compiled.clone()), &suites).await? {
            let detail = json!({ "version": version, "layer": layer.label(), "compiled": compiled.version, "against": report.before_policy, "passed": report.passed, "findings": report.findings });
            if !report.passed {
                self.store.audit(approver, "policy.refuse", tenant, None, None, json!({ "version": version, "reason": "regression_gate", "gate": detail })).await?;
                return Err(error::conflict(format!("policy v{version} is not approved: {}", report.text(false))));
            }
            audit.push(policy_event(approver, "policy.gate", detail));
        }
        let mut detail = json!({ "version": version, "compiled": compiled.version, "proposed_by": rec.proposed_by, "layer": layer.label() });
        if !check.conflicts.is_empty() {
            detail["conflicts"] = layers::audit_conflicts(&check.conflicts);
        }
        if !overridden.is_empty() {
            detail["accepted_conflicts"] = layers::audit_conflicts(&overridden);
        }
        audit.push(policy_event(approver, "policy.approve", detail));
        // The approval, the activation and their audit events, or nothing: written only while
        // the layers are what the check above read, each by the activation it was read
        // under (its conflicts are the ones that apply, and its acknowledgement is of them),
        // this layer's activation is the one the gate compared with, and, for an agent's
        // layer, the agent is in the team the check found it in (the layer above it, and so
        // the gate's reference, are that team's). If any changed, the approver runs the
        // command again.
        let commit = PolicyCommit {
            tenant: tenant.to_string(),
            layer: layer.key(),
            change: LayerChange::Approve { version },
            by: approver.to_string(),
            compiled: compiled.version.clone(),
            if_last: Some(last),
            if_layers: Some(check.layers),
            if_team: check.member,
            audit,
        };
        let done = self.policy_source.commit(&commit).await;
        // Whatever the answer, this node reads the layers again.
        self.policies.invalidate(tenant);
        match done {
            Ok(true) => Ok(compiled),
            Ok(false) => Err(error::conflict(format!("policy v{version} was approved meanwhile"))),
            Err(e) if error::coded(&e) == Some(error::ErrorCode::Conflict) => Err(error::conflict(format!("policy v{version} is not approved: {e:#}"))),
            Err(e) => Err(e),
        }
    }

    /// Activate an earlier policy: `to`, or the one active before the current one. Only an
    /// approved version (or the default) can be activated, and only if it compiles under the
    /// governance in force now.
    pub async fn policy_rollback(&self, tenant: &str, to: Option<PolicyTarget>, by: &str) -> anyhow::Result<CompiledPolicy> {
        self.policy_rollback_layer(tenant, &Layer::Org, to, by).await
    }

    /// [`Engine::policy_rollback`] for one layer. For a team or an agent, `default` leaves it
    /// without a layer, and a version is activated only if it still tightens the layers above
    /// it as they are now (POL-06).
    pub async fn policy_rollback_layer(&self, tenant: &str, layer: &Layer, to: Option<PolicyTarget>, by: &str) -> anyhow::Result<CompiledPolicy> {
        let history = self.policy_source.history_in(tenant, &layer.key(), 1000).await?;
        let current = history.first().and_then(|a| a.version);
        // What the rollback goes back from: the commit is written only over this activation.
        let last = PolicyBase::of(history.first());
        let target = match to {
            Some(t) => t,
            None => match history.iter().skip(1).find(|a| a.version != current) {
                Some(a) => PolicyTarget::of(a.version),
                // Before the first activation the default policy ran.
                None if current.is_some() => PolicyTarget::Default,
                None => return Err(error::invalid("there is no earlier policy to roll back to")),
            },
        };
        let (compiled, conflicts, read, member) = match target {
            // The tenant's default is the configuration's: it depends on no layer.
            PolicyTarget::Default if *layer == Layer::Org => (default_policy(&self.cfg, tenant), vec![], None, None),
            // What the layer's callers run under without it: the layers above, as read here.
            // The commit is held to that read, so the policy answered and audited is the one
            // that runs once it is written.
            PolicyTarget::Default => {
                let inherited = self.layer_without(tenant, layer).await?;
                (inherited.policy, vec![], Some(inherited.layers), inherited.member)
            }
            PolicyTarget::Version(n) => {
                let rec = self.policy_source.spec(tenant, n).await?.filter(|r| layers::layer_of(r) == *layer).ok_or_else(|| match layer {
                    Layer::Org => error::not_found(format!("policy v{n} not found")),
                    l => error::not_found(format!("policy v{n} not found in the {} layer", l.label())),
                })?;
                if rec.status != SpecStatus::Approved {
                    self.policy_refused(tenant, by, Refusal { version: Some(n), reason: "not_approved", violations: &[], layer, conflicts: &[] }).await;
                    return Err(error::forbidden(format!("policy v{n} is not approved, and only approved policies execute (POL-03); approve it first")));
                }
                let spec: PolicySpec = serde_json::from_value(rec.spec.clone()).map_err(|e| error::invalid(format!("stored spec v{n} can't be read: {e}")))?;
                let check = match compile(&spec, &self.cfg, tenant, Some(n)) {
                    Err(v) => LayerCheck::failed(v),
                    Ok(_) => self.layer_check(tenant, &spec, Some(n)).await?,
                };
                match check.compiled {
                    Some(c) if check.violations.is_empty() => (c, check.conflicts, Some(check.layers), check.member),
                    _ => {
                        self.policy_refused(
                            tenant,
                            by,
                            Refusal { version: Some(n), reason: "does_not_compile", violations: &check.violations, layer, conflicts: &check.conflicts },
                        )
                        .await;
                        let under = if *layer == Layer::Org { "the current governance" } else { "the current governance and the layers above it" };
                        return Err(error::invalid(format!("policy v{n} no longer compiles under {under}: {:#}", violations_error(&check.violations))));
                    }
                }
            }
        };
        self.store.policy_put(&compiled.line()).await?;
        let mut detail = json!({ "from": current, "to": target.version(), "compiled": compiled.version, "layer": layer.label() });
        // A rollback is not held up by what it overrides below it: the stricter value wins, and
        // the audit event says which settings of lower layers that makes void.
        // (Entries marked `potential` are of agents outside the team; they are recorded too.)
        let overridden: Vec<PolicyConflict> = conflicts.into_iter().filter(|c| c.rule == ConflictRule::Overridden).collect();
        if !overridden.is_empty() {
            detail["overridden"] = layers::audit_conflicts(&overridden);
        }
        // The activation and its audit event, or nothing, and only over the activation this
        // command read as the layer's current one: a second rollback that was prepared from
        // the same state (two operators, or a retry racing the first attempt) is refused and
        // told what is active now, instead of going back from what the first one activated.
        // A version is also held to the layers its check read, which its `overridden` is of;
        // a team's or agent's reset to `default`, to the layers the inherited policy was
        // read from; an agent's layer, to the team the agent was found in.
        let commit = PolicyCommit {
            tenant: tenant.to_string(),
            layer: layer.key(),
            change: LayerChange::Activate { version: target.version(), action: "rollback".into() },
            by: by.to_string(),
            compiled: compiled.version.clone(),
            if_last: Some(last),
            if_layers: read,
            if_team: member,
            audit: vec![policy_event(by, "policy.rollback", detail)],
        };
        let done = self.policy_source.commit(&commit).await;
        self.policies.invalidate(tenant);
        done?;
        Ok(compiled)
    }

    /// A stored version or the default, compiled under the governance in force now. A team's or
    /// agent's version is compiled over the layers above it as they are active now.
    pub async fn policy_resolve(&self, tenant: &str, target: PolicyTarget) -> anyhow::Result<CompiledPolicy> {
        match target {
            PolicyTarget::Default => Ok(default_policy(&self.cfg, tenant)),
            PolicyTarget::Version(n) => {
                let rec = self.policy_source.spec(tenant, n).await?.ok_or_else(|| error::not_found(format!("policy v{n} not found")))?;
                if layers::layer_of(&rec) == Layer::Org {
                    return self.compile_record(&rec);
                }
                let spec: PolicySpec = serde_json::from_value(rec.spec.clone()).map_err(|e| error::invalid(format!("stored spec v{n} can't be read: {e}")))?;
                self.layer_compiled(tenant, &spec, Some(n)).await
            }
        }
    }

    /// [`Engine::policy_resolve`] within a layer: for a team or an agent, `default` is the
    /// layer removed (what its callers run under without it), not the configuration. A
    /// version of another layer is an invalid request that names both layers: comparing
    /// across layers would answer a question nobody asked.
    async fn policy_resolve_in(&self, tenant: &str, layer: &Layer, target: PolicyTarget) -> anyhow::Result<CompiledPolicy> {
        match target {
            PolicyTarget::Default if *layer != Layer::Org => Ok(self.layer_without(tenant, layer).await?.policy),
            PolicyTarget::Default => self.policy_resolve(tenant, target).await,
            PolicyTarget::Version(n) => {
                let rec = self.policy_source.spec(tenant, n).await?.ok_or_else(|| error::not_found(format!("policy v{n} not found")))?;
                let of = layers::layer_of(&rec);
                if of != *layer {
                    return Err(other_layer(&format!("policy v{n}"), &of, layer));
                }
                self.policy_resolve(tenant, target).await
            }
        }
    }

    /// The changed settings between two policies, each compiled under the governance in force
    /// now. The comparison is within one layer: the one the request names, else the one the
    /// spec or the `to` version is for. There `default` on either side is the layer removed;
    /// for the tenant's policy it is the configured default. A version, or a spec, of
    /// another layer than the one compared within is an invalid request.
    pub async fn policy_diff(&self, tenant: &str, req: &PolicyDiffRequest) -> anyhow::Result<PolicyDiff> {
        let to_target = req.to.as_deref().map(PolicyTarget::parse).transpose()?;
        // Without a selector the layer is the spec's or the `to` version's own.
        let layer = match Layer::new(req.team.as_deref(), req.agent.as_deref())? {
            Layer::Org if req.team.is_none() && req.agent.is_none() => match (&req.spec, to_target) {
                (Some(s), _) => Layer::of(&s.scope),
                (None, Some(PolicyTarget::Version(n))) => self.policy_source.spec(tenant, n).await?.map(|r| layers::layer_of(&r)).unwrap_or(Layer::Org),
                _ => Layer::Org,
            },
            l => l,
        };
        let to = match (to_target, &req.spec) {
            (Some(t), None) => self.policy_resolve_in(tenant, &layer, t).await?,
            (None, Some(s)) if Layer::of(&s.scope) != layer => return Err(other_layer("the spec", &Layer::of(&s.scope), &layer)),
            (None, Some(s)) if layer == Layer::Org => compile(s, &self.cfg, tenant, None).map_err(|v| violations_error(&v))?,
            (None, Some(s)) => self.layer_compiled(tenant, s, None).await?,
            _ => return Err(error::invalid("name exactly one of `to` and `spec`")),
        };
        let from = match &req.from {
            Some(f) => self.policy_resolve_in(tenant, &layer, PolicyTarget::parse(f)?).await?,
            None => self.policy_status_layer(tenant, &layer).await?.running,
        };
        Ok(PolicyDiff { from: from.version, to: to.version, changes: diff(&from.policy, &to.policy) })
    }

    /// The tenant's running policy (read from the store now, not the cache), specs and history,
    /// and its team and agent layers.
    pub async fn policy_status(&self, tenant: &str) -> anyhow::Result<PolicyStatus> {
        self.policy_status_layer(tenant, &Layer::Org).await
    }

    /// [`Engine::policy_status`] of one layer: what runs for its callers, its versions and its
    /// activations.
    pub async fn policy_status_layer(&self, tenant: &str, layer: &Layer) -> anyhow::Result<PolicyStatus> {
        self.policies.invalidate(tenant);
        let org = (*self.policy_for(tenant).await?).clone();
        let history = self.policy_source.history_in(tenant, &layer.key(), 50).await?;
        let active = history.first().and_then(|a| a.version);
        let mut specs: Vec<PolicySpecRecord> = self.policy_source.specs(tenant).await?.into_iter().filter(|r| layers::layer_of(r) == *layer).collect();
        // Each version with the newest dry run of its spec (POL-05).
        let dry_runs = self.policy_dry_runs(tenant).await?;
        for r in specs.iter_mut() {
            r.dry_run = dry_runs.get(&r.spec_hash).cloned();
        }
        if *layer != Layer::Org {
            let (running, warning) = self.layer_running(tenant, layer).await?;
            return Ok(PolicyStatus { tenant: tenant.to_string(), active, running, warning, specs, history, layer: Some(layer.label()), layers: vec![] });
        }
        let warning = active
            .filter(|n| org.policy.spec.as_ref().and_then(|s| s.version) != Some(*n))
            .map(|n| format!("v{n} is active but no longer compiles under the current governance, so the default policy runs; roll back or propose a new version"));
        Ok(PolicyStatus { tenant: tenant.to_string(), active, running: org, warning, specs, history, layer: None, layers: self.layer_statuses(tenant).await? })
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
        assert_eq!(p.policy.memory_types.allowed, vec![MemoryKind::Working, MemoryKind::Semantic]);
        assert!(p.version.starts_with("draft-") && !p.allows(MemoryKind::Episodic));
        // Equal policies get equal versions; the default's version names the configuration.
        assert_eq!(default_policy(&cfg, "acme").version, default_policy(&cfg, "acme").version);
        assert!(default_policy(&cfg, "acme").version.starts_with("gov-"));
        assert_ne!(default_policy(&cfg, "acme").version, default_policy(&cfg, "other").version);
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
