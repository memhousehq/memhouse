// SPDX-License-Identifier: Apache-2.0
//! Configuration: one TOML file (`~/.memhouse/config.toml` by default), every field
//! overridable by environment variables so agents and containers can configure it too.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub database: DatabaseConfig,
    pub embedding: EmbeddingConfig,
    pub rerank: RerankConfig,
    pub llm: Option<LlmConfig>,
    /// Asynchronous LLM enrichment: facts extracted from stored conversations.
    pub enrich: EnrichConfig,
    pub server: ServerConfig,
    pub memory: MemoryConfig,
    pub governance: GovernanceConfig,
    /// Principals, credentials and authorization (G06).
    pub access: AccessConfig,
    /// Traces, metrics and recall explanations (G07).
    pub telemetry: TelemetryConfig,
    /// The write pipeline: intake queue, workers and the statement gate (G10).
    pub intake: IntakeConfig,
    /// Evaluation suites and the regression gate (G13).
    pub eval: EvalConfig,
    /// The enabled languages and the operator's own language packs (G36).
    pub language: LanguageConfig,
    /// The profile advisor (PROF-11).
    pub advisor: AdvisorConfig,
    /// Export of audit events to a SIEM (GOV-15).
    pub siem: SiemConfig,
    /// Context providers: scheduling and limits of their syncs (G23).
    pub providers: ProvidersConfig,
    /// Template packages: the keys whose signatures are trusted, and the registry (G24).
    pub templates: TemplatesConfig,
    /// The cost and value meter (ECON-01).
    pub usage: UsageConfig,
    /// Budgets and quotas of tenants: the defaults (ECON-06).
    pub budgets: BudgetsConfig,
    /// Summaries of old episodic memory, written by a scheduled job (MEM-06).
    pub consolidation: ConsolidationConfig,
    /// Settings of features another build adds, a table for each: `[extensions.<name>]`. This
    /// build reads none of them.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub extensions: serde_json::Map<String, serde_json::Value>,
    /// Variables that hold credentials of the configuration this one was made from
    /// ([`Config::next_embedding`]) and that it no longer names itself. Not a setting.
    #[serde(skip)]
    pub other_credential_env: Vec<String>,
}

/// Consolidation of old episodic memory (G25; MEM-06, ECON-05): a scheduled job summarises
/// events in batches; the events stay, and every summary names its own
/// (`docs/consolidation.md`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConsolidationConfig {
    /// Run the scheduled job in this process (`memhouse serve`). Off by default: it sends
    /// stored content to `llm`.
    pub enabled: bool,
    /// The hours the job may run in, in UTC: `01:00-05:00`, also over midnight; empty for any
    /// time.
    pub window: String,
    /// Seconds between two passes while the window is open.
    pub interval_secs: u64,
    /// How many days after it was stored an event is summarised.
    pub min_age_days: u32,
    /// The fewest events one summary is written for.
    pub min_records: usize,
    /// The most events one summary is written for (one model call).
    pub batch_records: usize,
    /// The most characters of events sent in one call. When even `min_records` events are
    /// longer than this, each is cut to its share.
    pub max_input_chars: usize,
    /// The length a summary is asked to stay under, in characters. An answer more than twice
    /// as long is not stored.
    pub max_summary_chars: usize,
    /// The model that writes the summaries. Keys left out of the table keep its defaults,
    /// except where the events go and with which key, which have none: `base_url` must be
    /// named to enable the job, and no key is sent unless `api_key_env` names one.
    #[serde(deserialize_with = "consolidation_llm")]
    pub llm: LlmConfig,
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        ConsolidationConfig {
            enabled: false,
            window: String::new(),
            interval_secs: 900,
            min_age_days: 90,
            min_records: 5,
            batch_records: 20,
            max_input_chars: 24_000,
            max_summary_chars: 1200,
            llm: LlmConfig {
                base_url: String::new(),
                model: "qwen/qwen3.7-flash".into(),
                api_key_env: None,
                max_tokens: 1000,
                extra: Some(serde_json::json!({ "reasoning": { "enabled": false } })),
                ..LlmConfig::default()
            },
        }
    }
}

/// The cost and value meter (G25, ECON-01): operations, model spend, recall tokens and the
/// estimates, per tenant and principal, counted in memory and written to the store on an
/// interval (`docs/economics.md`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageConfig {
    /// Count operations, recall tokens and the estimates. Model spend is always counted,
    /// and a tenant's budget is enforced either way.
    pub enabled: bool,
    /// Seconds between two flushes of a process's counts to the store. A process that dies
    /// loses at most what it counted since its last flush.
    pub flush_secs: u64,
    /// The most distinct counters a process holds between two flushes. Past it (a store that
    /// refuses flushes) new counters are dropped and counted in `memhouse_usage_dropped_total`.
    pub max_pending: usize,
    /// The most tokens one recall is estimated to have avoided.
    pub avoided_tokens_cap: u64,
    /// For a recall that names no session: how old a returned memory must be to count as
    /// one the user would otherwise have had to state again, in seconds.
    pub turn_min_age_secs: u64,
}

impl Default for UsageConfig {
    fn default() -> Self {
        UsageConfig { enabled: true, flush_secs: 10, max_pending: 20_000, avoided_tokens_cap: 4000, turn_min_age_secs: 1800 }
    }
}

/// Budgets and quotas (G25, ECON-06): what applies to a tenant that has no budget of its own
/// (`memhouse budget set` gives it one). At a cap the service defers consolidation, then
/// stops using the large model, then calls no model; it never skips a governance step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BudgetsConfig {
    /// Model spend a tenant may have per period, in USD; 0 = no limit.
    pub spend_usd: f64,
    /// The period: `month` (calendar month), `week` (Monday to Sunday) or `day`, in UTC.
    pub period: crate::economics::PeriodKind,
    /// The share of the budget, in percent, at which a warning is audited once per period
    /// and deferrable work (consolidation, the calls of an extension) waits for the next period.
    pub soft_pct: u32,
    /// The share of the budget, in percent, at which the large model is no longer used.
    /// Read as `soft_pct` when it is lower.
    pub lower_tier_pct: u32,
    /// Records a tenant may store; 0 = no limit.
    pub max_records: u64,
    /// Bytes of record content a tenant may store; 0 = no limit.
    pub max_bytes: u64,
    /// What is reserved for a model call whose price is not configured, in USD, and what
    /// the budget charges for a call that reports tokens and no cost.
    pub unpriced_call_usd: f64,
    /// Seconds after which a reservation that was never settled (its process died) is
    /// charged in full and removed.
    pub reservation_timeout_secs: u64,
}

impl Default for BudgetsConfig {
    fn default() -> Self {
        BudgetsConfig {
            spend_usd: 0.0,
            period: Default::default(),
            soft_pct: 80,
            lower_tier_pct: 90,
            max_records: 0,
            max_bytes: 0,
            unpriced_call_usd: 0.01,
            reservation_timeout_secs: 900,
        }
    }
}

/// Template packages (G24; TPL-01, TR-TPL-01, PK-06): whose signatures this installation
/// trusts, and where its registry is. Only public keys are ever configured: a signing key is
/// read from a file the operator names to `memhouse template sign`, and from nowhere else.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TemplatesConfig {
    /// Public keys whose signature makes a package installable without `--allow-unsigned`,
    /// each written `ed25519:<64 hex characters>` (as `memhouse template keygen` prints it).
    /// Empty by default: only the built-in templates are trusted.
    pub trusted_keys: Vec<String>,
    /// The directory of the local template registry (`<registry_dir>/<name>/<version>/`).
    /// Empty (the default) means `templates` under the MemHouse home.
    pub registry_dir: String,
}

impl TemplatesConfig {
    /// The registry directory in force.
    pub fn registry(&self) -> PathBuf {
        if self.registry_dir.trim().is_empty() {
            home_dir().join("templates")
        } else {
            PathBuf::from(self.registry_dir.trim())
        }
    }

    /// The trusted keys, parsed. A key that does not read is an error, never a key left out:
    /// an operator must not believe a key is trusted (or not) when it is not.
    pub fn keys(&self) -> anyhow::Result<Vec<crate::template_pkg::PublicKey>> {
        // The entry is named by its place, never by its value ([`PublicKey::parse`] says why).
        self.trusted_keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                crate::template_pkg::PublicKey::parse(k)
                    .map_err(|e| anyhow::anyhow!("templates.trusted_keys[{i}] (entry {} of MEMHOUSE_TEMPLATE_KEYS, when that variable sets the list): {e}", i + 1))
            })
            .collect()
    }
}

/// Context providers (G23; TPL-07, TR-TPL-06): how `memhouse serve` schedules the connectors
/// added with `memhouse provider add`, and the limits of one sync. A provider's own settings
/// (its base URL, the name of its credential's environment variable) are stored with it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    /// Whether `memhouse serve` runs scheduled syncs. `memhouse provider sync` works either way.
    pub enabled: bool,
    /// Sync workers of `memhouse serve`; each runs one provider at a time.
    pub workers: usize,
    /// Seconds between two syncs of a provider that does not set its own interval.
    pub interval_secs: u64,
    /// Changes asked of the outside system per request (each API caps it lower where it must).
    pub page_size: usize,
    /// Pages one scheduled run pulls before it yields; the next run continues from the cursor.
    pub max_pages_per_run: usize,
    /// Seconds one HTTP request to an outside system may take.
    pub http_timeout_secs: u64,
    /// The longest wait after failures in a row (the wait doubles from `interval_secs / 4`,
    /// and a `Retry-After` the system sends is honoured up to this).
    pub max_backoff_secs: u64,
    /// For providers that learn of deletions by comparing ids: the largest share of a
    /// provider's mapped objects one comparison may delete. A larger share is refused and
    /// reported (an incomplete listing must not erase an account). A fraction from 0 to 1.
    pub max_delete_fraction: f32,
    /// Seconds between two such comparisons for one provider (each lists every id outside);
    /// 0 compares at the end of every sync.
    pub reconcile_interval_secs: u64,
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        ProvidersConfig {
            enabled: true,
            workers: 1,
            interval_secs: 900,
            page_size: 100,
            max_pages_per_run: 50,
            http_timeout_secs: 30,
            max_backoff_secs: 3600,
            max_delete_fraction: 0.2,
            reconcile_interval_secs: 3600,
        }
    }
}

/// SIEM export (GOV-15): `memhouse serve` sends every audit event, in order, to a syslog
/// receiver as CEF and/or to an OpenTelemetry collector as OTLP logs, within `interval_secs`
/// of its being written. Events hold identifiers and hashes, never memory content (PR-3).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SiemConfig {
    /// Where CEF messages go, framed as RFC 5424 syslog: `tcp://host:port` or `udp://host:port`.
    /// Empty: no syslog export.
    pub syslog: String,
    /// The base URL of an OTLP/HTTP collector (`http://collector:4318`); events are posted to
    /// its `/v1/logs` as JSON. Empty: no OTLP export.
    pub otlp_endpoint: String,
    /// Environment variables holding header values for the OTLP endpoint, by header name
    /// (`authorization = "SIEM_TOKEN"`). The values are never in the file.
    pub otlp_headers_env: std::collections::BTreeMap<String, String>,
    /// Seconds between two reads of the audit log (1 to 30). The export delay of an event is
    /// at most this plus the time to send a batch.
    pub interval_secs: u64,
    /// Events sent per batch (1 to 5000).
    pub batch: usize,
}

impl Default for SiemConfig {
    fn default() -> Self {
        SiemConfig { syslog: String::new(), otlp_endpoint: String::new(), otlp_headers_env: Default::default(), interval_secs: 5, batch: 500 }
    }
}

impl SiemConfig {
    pub fn enabled(&self) -> bool {
        !self.syslog.trim().is_empty() || !self.otlp_endpoint.trim().is_empty()
    }
}

/// Languages (G36): which language packs the server reads statements, questions and injection
/// attempts with. The packs hold every word list and phrase pattern; see `docs/languages.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LanguageConfig {
    /// The languages the server reads, as pack codes (`["en", "de", "fr"]`). With more than
    /// one, the language of each write and question is detected among them.
    pub enabled: Vec<String>,
    /// The language of text whose language cannot be told; empty means the first of `enabled`.
    pub default: String,
    /// A folder of the operator's own packs (`*.toml`): each adds a language or replaces the
    /// built-in pack of the same code. Empty means built-in packs only.
    pub packs_dir: String,
}

impl Default for LanguageConfig {
    fn default() -> Self {
        LanguageConfig { enabled: vec!["en".into()], default: String::new(), packs_dir: String::new() }
    }
}

/// Evaluation (QUAL-04, QUAL-05): a tenant's suites are replayed before a policy is approved,
/// and the approval is refused when quality falls past these limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EvalConfig {
    /// Run the regression gate before a policy is approved, for tenants that have suites.
    pub gate: bool,
    /// Points (hundredths) storage F1 or retrieval F1 may fall by on a suite.
    pub max_f1_drop: f64,
    /// Points the stale-fact rate may rise by.
    pub max_stale_rise: f64,
    /// Points the contamination rate (plans and guesses committed as facts) may rise by.
    pub max_contamination_rise: f64,
}

impl Default for EvalConfig {
    fn default() -> Self {
        EvalConfig { gate: true, max_f1_drop: 2.0, max_stale_rise: 1.0, max_contamination_rise: 1.0 }
    }
}

impl EvalConfig {
    pub fn limits(&self) -> crate::eval::GateLimits {
        crate::eval::GateLimits { max_f1_drop: self.max_f1_drop, max_stale_rise: self.max_stale_rise, max_contamination_rise: self.max_contamination_rise }
    }
}

/// Which statement classifier the write gate uses (QUAL-02, TR-MS-01).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassifierKind {
    /// Deterministic rules: no model, no cost (the default).
    #[default]
    Rules,
    /// A small chat model (`intake.llm`) behind the same interface; the rules answer when it
    /// fails.
    Llm,
    /// Tiers (ECON-04, TR-MS-05): the rules first; the small model (`intake.llm`) when the
    /// rules are less sure than `small_below`; the large model (`intake.large_llm`) only when
    /// the small one is less sure than `large_below`, and within the tenant's cap.
    Tiered,
}

/// The write pipeline (TR-IN-04): a write is authorized and redacted in the request, durably
/// queued, and answered with `candidate`; workers then classify and gate it, route, embed and
/// insert it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IntakeConfig {
    /// Pipeline workers in `memhouse serve` (and one in `memhouse mcp`). Every request also
    /// finishes its own write right after answering, so workers mainly pick up writes left
    /// behind by a restart or a failure.
    pub workers: usize,
    /// Seconds a worker holds a claimed proposal before another may take it over (a crashed
    /// worker's proposals resume after this, TR-LT-05).
    pub lease_secs: u64,
    /// Attempts before a proposal that keeps failing is set aside as poison and its records
    /// quarantined (TR-IN-07).
    pub max_attempts: i32,
    /// Seconds finished proposals are kept (without their content) before they are pruned.
    pub keep_done_secs: u64,
    /// Longest a request with `wait` waits for the gate, in milliseconds; after it the request
    /// answers with the record's state then (usually `candidate`).
    pub wait_timeout_ms: u64,
    /// Statement classifier of the write gate.
    pub classifier: ClassifierKind,
    /// Chat model of the `llm` classifier.
    pub llm: LlmConfig,
    /// Large chat model of the `tiered` classifier: the last tier. Keys left out of the table
    /// keep this tier's defaults.
    #[serde(deserialize_with = "intake_large_llm")]
    pub large_llm: LlmConfig,
    /// `tiered`: the small model reads a statement when the rules' confidence is below this
    /// (the rules give 0.8 on a marker and 0.6 without one).
    pub small_below: f32,
    /// `tiered`: the large model reads a statement when the small model's confidence is below this.
    pub large_below: f32,
    /// `tiered`: the largest share of a tenant's classified writes that may reach the large
    /// model (ECON-04: 0.3). Past it the small model's reading stands.
    pub large_max_share: f32,
    /// `tiered`: the most large-model calls per tenant and day (UTC); 0 = no daily cap.
    pub large_max_per_day: u32,
    /// A held plan or speculation with no end date expires after this many days unconfirmed.
    pub plan_ttl_days: u32,
    /// Cosine similarity at or above which a correction supersedes the closest record of its
    /// kind (QUAL-01). The two must also share a content word.
    pub correction_threshold: f32,
    /// Cosine similarity at or above which a statement with a correction marker ("no longer",
    /// "actually", "correction:") supersedes the records it corrects. Lower than
    /// `correction_threshold`, which stays the bar for an unmarked value update: the marker and
    /// the shared content word carry part of the evidence (found by the synthetic suites, G14).
    pub marked_correction_threshold: f32,
    /// Cosine similarity at or above which a completed event confirms a held plan (they must
    /// also share a content word and the scope; speculation is never confirmed).
    pub confirm_threshold: f32,
    /// Times an inferred preference (a write with `metadata.signal`) must be seen before it is
    /// committed (MEM-01: "explicit statement or repeated signal"). A repeat is the same signal
    /// in the same scope, at or above `confirm_threshold`.
    pub preference_signals: u32,
    /// Times the same correction must be given before an agent's procedural proposal is
    /// committed without a reviewer (MEM-02: "promoted only on repeated or explicit
    /// confirmation"). A correction is a procedural write marked `metadata.correction`, or one
    /// the gate reads as a correction; a repeat is the same one in the same scope, at or above
    /// `confirm_threshold`. One occurrence never promotes: 1 is read as 2. 0 turns promotion
    /// by repetition off, so only a reviewer commits a procedure.
    pub procedural_corrections: u32,
}

impl Default for IntakeConfig {
    fn default() -> Self {
        IntakeConfig {
            workers: 2,
            lease_secs: 60,
            max_attempts: 5,
            keep_done_secs: 3600,
            wait_timeout_ms: 10_000,
            classifier: ClassifierKind::Rules,
            llm: LlmConfig { model: "gpt-4o-mini".into(), max_tokens: 60, ..LlmConfig::default() },
            large_llm: LlmConfig { model: "gpt-4o".into(), max_tokens: 60, ..LlmConfig::default() },
            small_below: 0.7,
            large_below: 0.6,
            large_max_share: 0.3,
            large_max_per_day: 0,
            plan_ttl_days: 90,
            correction_threshold: 0.8,
            marked_correction_threshold: 0.6,
            confirm_threshold: 0.9,
            preference_signals: 2,
            procedural_corrections: 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryConfig {
    /// OTLP/HTTP endpoint for traces, e.g. `http://localhost:4318` (an OpenTelemetry collector,
    /// Jaeger, Tempo) or `https://cloud.langfuse.com/api/public/otel`. Empty: tracing export off.
    pub otlp_endpoint: String,
    /// Extra headers for the exporter (non-secret ones; put credentials in
    /// `OTEL_EXPORTER_OTLP_HEADERS`).
    pub otlp_headers: std::collections::BTreeMap<String, String>,
    pub service_name: String,
    /// Share of traces exported, 0 to 1.
    pub sample_ratio: f64,
    /// Days a recall explanation is kept (GOV-04); 0 keeps them until their subject is erased.
    pub explanation_retention_days: u32,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        TelemetryConfig { otlp_endpoint: String::new(), otlp_headers: Default::default(), service_name: "memhouse".into(), sample_ratio: 1.0, explanation_retention_days: 30 }
    }
}

/// How proposals from agents without a commit grant are admitted (GOV-08).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
    /// The engine commits a proposal as soon as it passes the write gate.
    #[default]
    Auto,
    /// Proposals stay `candidate` until a principal with `memory:review` commits or rejects them.
    /// Conversation rounds (`ingest`) are always admitted by the engine.
    Review,
}

/// Labels denied to every principal of a kind, on top of `governance.denied_labels`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleLabels {
    pub agent: Vec<String>,
    pub user: Vec<String>,
    pub admin: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessConfig {
    pub admission: Admission,
    /// Lifetime of agent tokens issued by `POST /v1/tokens` (at most 3600).
    pub token_ttl_secs: u64,
    pub denied_labels: RoleLabels,
    /// What decides about a request: `scope`, the principal's role, permissions, subject patterns,
    /// kinds and labels, or `rebac`, those and a relationship to the subject (ACC-01).
    pub authorizer: AuthorizerKind,
    /// How relationships decide, under `authorizer = "rebac"`.
    pub relationships: RelationshipAccess,
}

/// See [`AccessConfig::authorizer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizerKind {
    #[default]
    Scope,
    Rebac,
}

/// How relationships decide about access (ACC-01).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RelationshipAccess {
    /// What each relation gives: `read`, or `write`, which includes it. A relation that is not
    /// named gives nothing.
    pub relations: crate::relations::Relations,
    /// The subjects that need a relationship: exact names, or prefixes ending in `*`. About the
    /// others the principal's own subject patterns decide alone.
    pub subjects: Vec<String>,
    /// Principals that need no relationship while they act for no other user, such as a context
    /// provider's: their subject patterns decide alone.
    pub exempt: Vec<String>,
}

impl Default for RelationshipAccess {
    fn default() -> Self {
        RelationshipAccess { relations: Default::default(), subjects: vec!["*".into()], exempt: vec![] }
    }
}

impl RelationshipAccess {
    /// Whether this subject needs a relationship.
    pub fn decides(&self, subject: &str) -> bool {
        self.subjects.iter().any(|p| p.strip_suffix('*').map_or(p == subject, |pre| subject.starts_with(pre)))
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.relations.0.is_empty(),
            "access.authorizer = \"rebac\" needs at least one relation in [access.relationships.relations], such as treats = \"write\": without one, only administrators have access"
        );
        for name in self.relations.0.keys() {
            crate::relations::relation_name(name)?;
            anyhow::ensure!(name != crate::relations::MEMBER, "access.relationships.relations can't name \"member\": it only puts a principal into a group");
        }
        let pattern = |p: &String| !p.is_empty() && !p.strip_suffix('*').unwrap_or(p).contains('*');
        anyhow::ensure!(
            !self.subjects.is_empty() && self.subjects.iter().all(pattern),
            "access.relationships.subjects is a list of exact subjects, prefixes ending in '*', or \"*\" for all"
        );
        Ok(())
    }
}

impl Default for AccessConfig {
    fn default() -> Self {
        AccessConfig { admission: Admission::Auto, token_ttl_secs: 900, denied_labels: RoleLabels::default(), authorizer: AuthorizerKind::Scope, relationships: Default::default() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseConfig {
    pub url: String,
    pub max_connections: u32,
    /// Name of the Docker container managed by `memhouse up` (if any).
    pub container: Option<String>,
    /// Postgres: row-level security on every memory table as a second line behind the
    /// service's own tenant and subject filters (TR-DB-03). The service sets the session
    /// settings the policies read; a direct connection without them reads nothing. Off by
    /// default: turning it on changes what a direct `psql` session of the service's role sees
    /// (`docs/operations.md`, "Row-level security").
    pub row_level_security: bool,
    /// Postgres: keep episodic memory in monthly partitions, so retention drops a partition
    /// instead of deleting its rows (TR-DB-04). Turning it on converts the memory table at the
    /// next start, in place and without moving a row; it is not converted back. Off by default.
    pub episodic_partitions: bool,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        DatabaseConfig {
            url: "postgres://memhouse:memhouse@127.0.0.1:54329/memhouse".into(),
            max_connections: 16,
            container: None,
            row_level_security: false,
            episodic_partitions: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddingConfig {
    /// `local` (bundled ONNX model, offline) or `openai` (any OpenAI-compatible endpoint:
    /// OpenAI, Ollama, vLLM, LM Studio, Azure-compatible gateways).
    pub provider: String,
    pub model: String,
    /// Vector dimension. Fixed per database at `init` time (TR-MS-04).
    pub dim: usize,
    pub base_url: Option<String>,
    /// Name of the environment variable that holds the API key (never the key itself).
    pub api_key_env: Option<String>,
    /// API providers: send `dimensions = dim` with each request, for models that can shorten
    /// their vectors (OpenAI `text-embedding-3-*`). Changes the embedder identity.
    pub request_dimensions: bool,
    /// API providers: seconds before one request is abandoned.
    pub timeout_secs: u64,
    /// API providers: retries after a 429, a 5xx or a connection error, with backoff.
    pub max_retries: u32,
    /// Max tokens the local model reads per text.
    pub max_length: usize,
    pub batch_size: usize,
    /// Parallel local model sessions (0 = auto: half the cores, at most 4).
    pub sessions: usize,
    /// CPU threads per local model session (0 = auto: cores / sessions).
    pub threads: usize,
    pub cache_dir: Option<PathBuf>,
    /// Local models: the commit of the model's repository on the hub its files are fetched at.
    /// The models MemHouse names are pinned in the binary (threat T19); set this for another
    /// model, or with `sha256` to move a pinned one to another revision.
    pub revision: Option<String>,
    /// Local models: the expected sha256 of the model's files at that revision, by file name
    /// (`"onnx/model.onnx" = "..."`). A file is checked when it is downloaded and when a process
    /// first loads it; a file without an entry is used unchecked, with a warning.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub sha256: std::collections::BTreeMap<String, String>,
    /// Prefix added to queries (some models need one, e.g. "search_query: ").
    pub query_prefix: Option<String>,
    pub passage_prefix: Option<String>,
    /// The model to change to (`[embedding.next]`, INT-08): `memhouse reembed` embeds every memory
    /// with it, and a server that has both answers with this one until the database is moved to
    /// the next and with the next from then on, without a restart. Takes the same keys. None:
    /// the model does not change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<Box<EmbeddingConfig>>,
}

impl EmbeddingConfig {
    /// Where the text to embed is sent, as scheme, host and port: the provider's own address
    /// unless `base_url` says another. None for a local model, which sends nothing.
    pub fn sends_text_to(&self) -> Option<String> {
        if self.provider == "local" {
            return None;
        }
        let url = self.base_url.as_deref().unwrap_or(OPENAI_BASE_URL);
        // Without the rest of the URL, which may hold a credential.
        Some(url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_else(|_| "the configured base_url".into()))
    }
}

/// Where an API embedder without a `base_url` sends its requests.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

impl Default for EmbeddingConfig {
    fn default() -> Self {
        EmbeddingConfig {
            provider: "local".into(),
            model: "bge-small-en-v1.5".into(),
            dim: 384,
            base_url: None,
            api_key_env: None,
            request_dimensions: false,
            timeout_secs: 60,
            max_retries: 3,
            max_length: 512,
            batch_size: 1,
            sessions: 0,
            threads: 0,
            cache_dir: None,
            revision: None,
            sha256: Default::default(),
            query_prefix: Some("Represent this sentence for searching relevant passages: ".into()),
            passage_prefix: None,
            next: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RerankConfig {
    pub enabled: bool,
    /// `local` cross-encoder model name.
    pub model: String,
    /// How many fused candidates are re-scored.
    pub candidates: usize,
    pub max_length: usize,
    /// Weight of the fused (keyword + vector) rank blended with the cross-encoder score.
    pub fused_weight: f32,
    /// Milliseconds the reranking step of a recall may take, on top of
    /// `[memory] recall_timeout_ms` (which covers retrieval, not this step). When they run out,
    /// or the reranker fails, the recall returns the fused results as they were ranked before
    /// reranking, with `rerank_skipped` set; never an empty result. 0 waits as long as it takes.
    pub timeout_ms: u64,
    /// The commit of the reranker's repository on the hub (see `[embedding] revision`).
    pub revision: Option<String>,
    /// The expected sha256 of the reranker's files, by file name (see `[embedding] sha256`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub sha256: std::collections::BTreeMap<String, String>,
}

impl Default for RerankConfig {
    fn default() -> Self {
        RerankConfig {
            enabled: false,
            model: "jina-reranker-v1-turbo-en".into(),
            candidates: 20,
            max_length: 256,
            fused_weight: 0.15,
            // The default cross-encoder on a laptop CPU, four recalls at once: p50 2.6 s,
            // p95 4.5 s (docs/benchmarks.md).
            timeout_ms: 5000,
            revision: None,
            sha256: Default::default(),
        }
    }
}

/// Optional chat model, used by the benchmark (answer + judge) and by optional fact extraction.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "LlmTable")]
pub struct LlmConfig {
    /// `openai` (OpenAI-compatible chat completions) or `anthropic`. For `[enrich.llm]` and
    /// `[enrich.large_llm]` also the user's own subscription ([`crate::harness`]): `chatgpt`
    /// (Sign in with ChatGPT), or an agent command line, whose terms are a grey area:
    /// `claude-code`, `codex`, `gemini-cli`, `copilot`, or `command` for any other.
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub max_tokens: u32,
    pub temperature: f32,
    /// Extra JSON merged into every request body (e.g. `{"reasoning": {"enabled": false}}`).
    pub extra: Option<serde_json::Value>,
    /// USD per million prompt tokens: the operator's own price for this model. With both
    /// prices set, a call's cost is known when the provider reports none, and a tenant's
    /// budget reserves the call's largest cost before it is made (ECON-06).
    pub input_usd_per_mtok: Option<f64>,
    /// USD per million completion tokens.
    pub output_usd_per_mtok: Option<f64>,
    /// How a subscription provider is used; the API providers ignore it.
    #[serde(skip_serializing_if = "SubscriptionConfig::is_default")]
    pub subscription: SubscriptionConfig,
}

/// How a subscription provider (`[enrich.llm] provider = "chatgpt"`, `"claude-code"`, ...) is used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionConfig {
    /// The program and any leading arguments of a command line. Empty: the provider's own
    /// program, from `PATH`. `chatgpt` starts no program and ignores it.
    /// Required for `provider = "command"`, which gets the prompt on stdin and answers on
    /// stdout; `{model}` in an argument is replaced by `model`.
    pub command: Vec<String>,
    /// A call that takes longer is stopped and retried. At most 280: a job's lease is 300 s.
    pub timeout_secs: u64,
    /// The most calls in any hour, so a large import can't use up the limits the user works
    /// under. The rest of the queue waits. 0 = no cap.
    pub max_calls_per_hour: usize,
}

impl Default for SubscriptionConfig {
    fn default() -> Self {
        SubscriptionConfig { command: vec![], timeout_secs: 120, max_calls_per_hour: 60 }
    }
}

impl SubscriptionConfig {
    fn is_default(&self) -> bool {
        *self == SubscriptionConfig::default()
    }
}

/// A model table as it is written: with a subscription provider, a `model` that is left out is
/// that provider's cheap default, not the API default, which the plan would not know.
#[derive(Deserialize)]
#[serde(default)]
struct LlmTable {
    provider: String,
    base_url: String,
    model: Option<String>,
    api_key_env: Option<String>,
    max_tokens: u32,
    temperature: f32,
    extra: Option<serde_json::Value>,
    input_usd_per_mtok: Option<f64>,
    output_usd_per_mtok: Option<f64>,
    subscription: SubscriptionConfig,
}

impl Default for LlmTable {
    fn default() -> Self {
        let d = LlmConfig::default();
        LlmTable {
            provider: d.provider,
            base_url: d.base_url,
            model: None,
            api_key_env: d.api_key_env,
            max_tokens: d.max_tokens,
            temperature: d.temperature,
            extra: d.extra,
            input_usd_per_mtok: d.input_usd_per_mtok,
            output_usd_per_mtok: d.output_usd_per_mtok,
            subscription: d.subscription,
        }
    }
}

impl From<LlmTable> for LlmConfig {
    fn from(t: LlmTable) -> Self {
        let model = t.model.unwrap_or_else(|| match crate::harness::find(&t.provider) {
            Some(h) => h.model.into(),
            None if t.provider == crate::harness::COMMAND => String::new(),
            None => LlmConfig::default().model,
        });
        LlmConfig {
            provider: t.provider,
            base_url: t.base_url,
            model,
            api_key_env: t.api_key_env,
            max_tokens: t.max_tokens,
            temperature: t.temperature,
            extra: t.extra,
            input_usd_per_mtok: t.input_usd_per_mtok,
            output_usd_per_mtok: t.output_usd_per_mtok,
            subscription: t.subscription,
        }
    }
}

impl LlmConfig {
    /// Whether this model runs on the user's own subscription rather than an API key.
    pub fn is_subscription(&self) -> bool {
        crate::harness::is_subscription(&self.provider)
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        LlmConfig {
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
            max_tokens: 512,
            temperature: 0.0,
            extra: None,
            input_usd_per_mtok: None,
            output_usd_per_mtok: None,
            subscription: SubscriptionConfig::default(),
        }
    }
}

/// Fields of a request whose cost the reservation cannot know: they name another model than the
/// one the prices are for, replace the prompt, or make the provider add input of its own to it
/// (tool definitions with their instructions, search results).
const UNBOUNDED_FIELDS: [&str; 10] = ["model", "models", "messages", "system", "tools", "functions", "plugins", "web_search_options", "mcp_servers", "container"];

impl LlmConfig {
    /// ECON-06: with prices, spend never passes a tenant's cap. That needs a largest cost for
    /// each call, so `extra` may neither take the limit off the answer, nor bring input that is
    /// not known before the call, nor name a model the prices are not for.
    pub fn check_priced(&self) -> anyhow::Result<()> {
        if self.input_usd_per_mtok.is_none() || self.output_usd_per_mtok.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            self.answer_limit().is_some(),
            "extra takes the token limit out of the request of a model with prices, so the largest cost of a call is unknown: set max_completion_tokens (or max_tokens) in extra to a number, or remove the prices"
        );
        if let Err(field) = self.added_input_bytes() {
            anyhow::bail!("extra sets {field:?} for a model with prices, so the largest cost of a call is unknown: remove it, or remove the prices");
        }
        Ok(())
    }

    /// Bytes `extra` adds to a request: more than the tokens it can add, since a token is at
    /// least a byte. An error names a field whose input cannot be bounded that way.
    pub fn added_input_bytes(&self) -> Result<u32, &'static str> {
        let Some(extra) = self.extra.as_ref() else { return Ok(0) };
        match UNBOUNDED_FIELDS.iter().find(|f| extra.get(**f).is_some_and(|v| !v.is_null())) {
            Some(field) => Err(field),
            None => Ok(u32::try_from(extra.to_string().len()).unwrap_or(u32::MAX)),
        }
    }

    /// The most completion tokens one request may bring back, after `extra` is merged into its
    /// body: `extra` can replace `max_tokens`, set the newer `max_completion_tokens`, and ask for
    /// several answers (`n`). None when the request carries no limit.
    pub fn answer_limit(&self) -> Option<u32> {
        let extra = |k: &str| self.extra.as_ref().and_then(|e| e.get(k));
        let first = match extra("max_tokens") {
            Some(v) => v.as_u64(),
            None => Some(self.max_tokens as u64),
        };
        // With both, which one the provider obeys is its own affair: the larger is the bound.
        let limit = first.max(extra("max_completion_tokens").and_then(|v| v.as_u64()))?;
        let answers = extra("n").and_then(|v| v.as_u64()).unwrap_or(1).max(1);
        Some(u32::try_from(limit.saturating_mul(answers)).unwrap_or(u32::MAX))
    }
}

/// Background fact extraction. Ingest stores rounds at once and queues a job per session;
/// workers call a small LLM, and the facts it returns go through the write gate like any
/// other memory. Recall never waits for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichConfig {
    /// Queue a job for every ingested session.
    pub enabled: bool,
    /// Run workers in this process (`memhouse serve`, `memhouse bench`).
    pub workers: usize,
    pub llm: LlmConfig,
    /// Characters of each assistant reply shown to the extractor (user text is sent in full).
    pub assistant_chars: usize,
    /// A chunk (the rounds read in one call) with less user text than this is skipped without an LLM call.
    pub min_user_chars: usize,
    pub max_attempts: i32,
    /// Rounds of one conversation that arrive in several ingests (an agent's hook sends every
    /// turn) wait for each other and are read in one call, up to about this many tokens;
    /// 0 = every ingest is a call of its own. An ingest that is larger is read at once, whole.
    pub gather_tokens: usize,
    /// Rounds that wait are read once their conversation has been quiet for this long.
    pub gather_quiet_secs: u64,
    /// No round waits longer than this for others, however busy its conversation is.
    pub gather_max_wait_secs: u64,
    /// Stop calling the LLM once this process has spent this much (USD); 0 = no limit.
    pub max_cost_usd: f64,
    /// Extract again with `large_llm` when a session's extraction confidence is below
    /// `escalate_below` (ECON-04, TR-MS-05). Off by default: one model reads every session.
    pub escalate: bool,
    /// The larger model of the last extraction tier. Keys left out of the table keep this
    /// tier's defaults (the endpoint, the model, the token limit).
    #[serde(deserialize_with = "enrich_large_llm")]
    pub large_llm: LlmConfig,
    /// Extraction confidence (0 to 1: how much of the extracted facts is found in the rounds
    /// they cite) below which a session goes to the large model.
    pub escalate_below: f32,
    /// The largest share of a tenant's extracted sessions that may go to the large model
    /// (ECON-04: 0.3). Past it the small model's facts stand.
    pub large_max_share: f32,
    /// Ask the extractor what each fact is about, from a closed list, and keep it as tags such as
    /// `about:place`, which `[memory] category_weight` reads. It changes the prompt: sessions
    /// extracted before are not answered from the cache.
    pub categories: bool,
}

impl Default for EnrichConfig {
    fn default() -> Self {
        EnrichConfig {
            enabled: false,
            workers: 8,
            llm: LlmConfig {
                base_url: "https://openrouter.ai/api/v1".into(),
                model: "qwen/qwen3.7-flash".into(),
                max_tokens: 3000,
                extra: Some(serde_json::json!({ "reasoning": { "enabled": false } })),
                ..LlmConfig::default()
            },
            assistant_chars: 300,
            min_user_chars: 40,
            max_attempts: 4,
            gather_tokens: 2000,
            gather_quiet_secs: 300,
            gather_max_wait_secs: 1800,
            max_cost_usd: 0.0,
            escalate: false,
            large_llm: LlmConfig { base_url: "https://openrouter.ai/api/v1".into(), model: "openai/gpt-4o-mini".into(), max_tokens: 3000, ..LlmConfig::default() },
            escalate_below: 0.6,
            large_max_share: 0.3,
            categories: false,
        }
    }
}

/// A model table laid over its tier's defaults: a table that sets only `api_key_env` keeps the
/// tier's endpoint, model and token limit, like a table that is left out.
fn overlay<'de, D: serde::Deserializer<'de>>(d: D, base: LlmConfig) -> Result<LlmConfig, D::Error> {
    use serde::de::Error;
    let given = serde_json::Value::deserialize(d)?;
    let mut merged = serde_json::to_value(&base).map_err(D::Error::custom)?;
    match (merged.as_object_mut(), given.as_object()) {
        (Some(m), Some(g)) => {
            m.extend(g.iter().map(|(k, v)| (k.clone(), v.clone())));
            // The tier's default model belongs to its HTTP endpoint. A subscription has no
            // default for a large tier: empty, which the start refuses with what to set.
            if g.get("provider").and_then(|p| p.as_str()).is_some_and(crate::harness::is_subscription) && !g.contains_key("model") {
                m.insert("model".into(), "".into());
            }
        }
        _ => return Err(D::Error::custom("a model table must be a table of keys")),
    }
    serde_json::from_value(merged).map_err(D::Error::custom)
}

fn intake_large_llm<'de, D: serde::Deserializer<'de>>(d: D) -> Result<LlmConfig, D::Error> {
    overlay(d, IntakeConfig::default().large_llm)
}

fn consolidation_llm<'de, D: serde::Deserializer<'de>>(d: D) -> Result<LlmConfig, D::Error> {
    overlay(d, ConsolidationConfig::default().llm)
}

fn enrich_large_llm<'de, D: serde::Deserializer<'de>>(d: D) -> Result<LlmConfig, D::Error> {
    overlay(d, EnrichConfig::default().large_llm)
}

impl EnrichConfig {
    /// Whether a model that can be called, the large one included, runs on a subscription.
    pub fn uses_subscription(&self) -> bool {
        self.llm.is_subscription() || (self.escalate && self.large_llm.is_subscription())
    }

    /// The workers this process starts. One for a subscription: `workers` is meant
    /// for an API endpoint, and a personal plan is not one to send parallel jobs to.
    pub fn effective_workers(&self) -> usize {
        if self.uses_subscription() {
            self.workers.min(1)
        } else {
            self.workers
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    /// API keys accepted by the REST and HTTP MCP endpoints. Generated by `memhouse init`.
    pub api_keys: Vec<String>,
    /// Also list the pre-v1 MCP tool names (`memory_recall`, ...) in `tools/list`. They are always
    /// callable until the sunset date; listing them helps agents configured with the old names.
    pub mcp_legacy_tools: bool,
    /// Serve the admin console at `/` (PROF-09). Off: the API and MCP only.
    pub console: bool,
    /// Origins, besides the server's own, whose pages may call the API from a browser
    /// (threat model T3): exact values such as `https://admin.example.com`. Empty (the
    /// default): same origin only. Such a page sends a key or token itself; the console's
    /// session cookie is never accepted from another origin. `*` is refused.
    pub cors_origins: Vec<String>,
    /// The origin browsers reach this server at when it is behind a reverse proxy, such as
    /// `https://memhouse.example.com` (scheme, host and port; no path). The console's own
    /// requests are recognized by it, and with an `https` value the session cookie is always
    /// the `Secure` one. Unset: the origin is taken from the request's `Host`, which a proxy
    /// must then pass on. Forwarding headers (`X-Forwarded-Host`) are never trusted.
    pub public_url: Option<String>,
    /// How long a console session lasts from login, whatever its use.
    pub session_ttl_secs: u64,
    /// A console session ends when it was not used for this long (to within a minute after);
    /// 0 turns the idle limit off, and a limit is at least 60.
    pub session_idle_secs: u64,
    /// Whether the session cookie is marked `Secure` (and named with the `__Host-` prefix):
    /// `auto` does so unless the request came for a loopback host (`localhost`, `127.0.0.1`,
    /// `[::1]`) and no `https` `public_url` is set: there browsers have no TLS to send it
    /// over; `always`; `never` (plain HTTP on a network you trust: the cookie can then be
    /// read on the wire).
    pub session_cookie_secure: CookieSecure,
}

/// See [`ServerConfig::session_cookie_secure`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CookieSecure {
    #[default]
    Auto,
    Always,
    Never,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            bind: "127.0.0.1:7077".into(),
            api_keys: vec![],
            mcp_legacy_tools: false,
            console: true,
            cors_origins: vec![],
            public_url: None,
            session_ttl_secs: 8 * 3600,
            session_idle_secs: 30 * 60,
            session_cookie_secure: CookieSecure::Auto,
        }
    }
}

/// The profile advisor (PROF-11): the sizes the Lite profile is measured at
/// (`docs/lite.md`), and how near to them a deployment may come before the advisor recommends
/// the next profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvisorConfig {
    /// The share of a limit from which the advisor warns.
    pub warn_at: f64,
    /// Records in the store, in every state: the size Lite is measured at.
    pub lite_max_records: u64,
    /// Records of one subject: every vector of a subject is scored on each recall.
    pub lite_max_subject_records: u64,
    /// Size of the database file in megabytes; 0: reported, not judged (no size is stated
    /// for the profile).
    pub lite_max_file_mb: u64,
    /// Records written in an hour; 0: reported, not judged. Lite has one writer.
    pub lite_max_writes_per_hour: u64,
}

impl Default for AdvisorConfig {
    fn default() -> Self {
        AdvisorConfig { warn_at: 0.8, lite_max_records: 100_000, lite_max_subject_records: 10_000, lite_max_file_mb: 0, lite_max_writes_per_hour: 0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub tenant: String,
    /// Subject used when a call does not name one (e.g. `user:me`, `repo:myproject`).
    pub default_subject: String,
    pub default_k: usize,
    /// Candidates fetched per retriever before fusion.
    pub candidates: usize,
    pub rrf_k: f32,
    pub keyword_weight: f32,
    pub vector_weight: f32,
    /// Cosine similarity above which a new explicit memory counts as a duplicate.
    pub dedup_threshold: f32,
    /// Recency bonus weight (0 disables). Applied as w / (1 + age_days / half_life_days).
    pub recency_weight: f32,
    pub recency_half_life_days: f32,
    /// Weight of the relevance score (keyword and vector ranks fused, or the reranker's score)
    /// in the final ranking score (HYB-05). 0 ranks by the other features alone.
    pub relevance_weight: f32,
    /// Weight of a record's confidence (0 to 1) in the final ranking score (0 disables).
    pub confidence_weight: f32,
    /// Weight of a record's validity in the final ranking score (0 disables): 1 for a confirmed
    /// record that is valid now, 0.5 for a candidate, 0 for one superseded or expired since the
    /// recall's `as_of` time.
    pub validity_weight: f32,
    /// Leave near-duplicates out of a recall, keeping the best-ranked of each group (ECON-03).
    pub recall_dedup: bool,
    /// Two returned memories whose vectors are at least this similar (cosine) are near-duplicates.
    pub recall_dedup_cosine: f32,
    /// Two returned memories whose texts share at least this part of their three-word shingles
    /// (Jaccard overlap) are near-duplicates.
    pub recall_dedup_overlap: f32,
    /// Characters of assistant text kept when indexing an episodic round.
    pub assistant_chars: usize,
    /// Read time expressions ("two weeks ago", "in March") and comparisons ("A or B") from the
    /// query and run extra retrieval probes for them.
    pub query_analysis: bool,
    /// RRF weight of the probe restricted to the query's time windows.
    pub window_weight: f32,
    /// The top N hits of the time-window probe get an extra RRF weight of `window_top_weight`
    /// (0 = off). A few strongly promoted in-window hits find the dated memory without
    /// demoting everything outside the window.
    pub window_top: usize,
    pub window_top_weight: f32,
    /// Memories returned beyond `default_k` when the question asks for a count or a list ("how
    /// many weddings did I attend"): its answer needs every instance, not the best match. Applies
    /// only when the caller names no `k`, needs `query_analysis`, and never passes 200 in all.
    /// 0 = off.
    pub list_extra: usize,
    /// RRF weight of the probe over the extracted facts about a category the question names
    /// ("which cities has she visited"). Needs facts with categories (`[enrich] categories`) and
    /// `query_analysis`. 0 = off.
    pub category_weight: f32,
    /// Lifetime of working memory when the write gives no `expires_at` (MEM-01).
    pub working_ttl_secs: u64,
    /// RRF weight of each sub-query probe (0 = off: on LongMemEval they added noise).
    pub subquery_weight: f32,
    /// Active template (support, sales, success, coding, personal).
    pub template: Option<String>,
    /// In the `context` block of a recall (`render_format = "context"`), this many of the
    /// best-ranked conversation excerpts are given whole; a long reply in an excerpt ranked
    /// below them is cut where its round's vector ends (`assistant_chars`) and marked, so the
    /// block holds more, shorter evidence. 0 gives every excerpt whole. The hits themselves
    /// always carry the whole text.
    pub context_whole_rounds: usize,
    /// Retrieval that fails or takes longer than this (milliseconds) answers with an empty
    /// result flagged `degraded` instead of an error (PERF-07). 0 waits as long as it takes.
    pub recall_timeout_ms: u64,
    /// Seconds a session's working memory is served from the in-process cache before it is read
    /// from the store again (PERF-05). Writes and deletions made through this process show at
    /// once; those made through another process show within this time. 0 turns the cache off.
    pub working_cache_secs: u64,
    /// Sessions kept in the working-memory cache; the least recently used is evicted.
    pub working_cache_sessions: usize,
    /// Working-memory records kept per session, newest first; older ones are found by search.
    pub working_cache_items: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        MemoryConfig {
            tenant: "default".into(),
            default_subject: "user:default".into(),
            default_k: 10,
            candidates: 100,
            rrf_k: 60.0,
            keyword_weight: 1.0,
            vector_weight: 1.0,
            dedup_threshold: 0.97,
            recency_weight: 0.0,
            recency_half_life_days: 90.0,
            relevance_weight: 1.0,
            confidence_weight: 0.0,
            validity_weight: 0.0,
            recall_dedup: true,
            recall_dedup_cosine: 0.97,
            recall_dedup_overlap: 0.9,
            assistant_chars: 1200,
            query_analysis: true,
            window_weight: 0.15,
            window_top: 3,
            window_top_weight: 1.0,
            list_extra: 0,
            category_weight: 0.0,
            working_ttl_secs: 86_400,
            subquery_weight: 0.0,
            template: None,
            context_whole_rounds: 3,
            recall_timeout_ms: 450,
            working_cache_secs: 5,
            working_cache_sessions: 1000,
            working_cache_items: 50,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GovernanceConfig {
    /// PII and secret categories redacted before anything is stored (GOV-05).
    /// Available: secret, card, ssn, iban, email, phone, ip.
    pub redact: Vec<String>,
    /// Quarantine content that looks like prompt injection instead of committing it (QUAL-02).
    pub quarantine_injection: bool,
    /// Sensitivity labels never returned by recall unless explicitly allowed.
    pub denied_labels: Vec<String>,
    /// Write an audit event for every recall, not only for writes and deletions.
    pub audit_reads: bool,
    /// Days after which episodic memory is purged (0 = keep). The built-in default is to keep
    /// (decided in G22): an upgrade never starts deleting stored conversations by itself.
    pub episodic_retention_days: u32,
    pub max_content_chars: usize,
    /// What happens to a match of a category in `redact` (GOV-05): `redact` (the default:
    /// replaced by `[REDACTED:<category>]`), `mask` (replaced by `[MASKED:<category>:<last 4>]`;
    /// for `card`, `ssn`, `iban` and `phone`) or `reject` (the write is refused). By category:
    /// `actions = { card = "mask", ssn = "reject" }`. `secret` is never masked.
    pub actions: std::collections::BTreeMap<String, RedactAction>,
    /// Source labels that are not trusted (GOV-10): a write whose `source` matches one of these
    /// patterns (`*` matches any run of characters) is held as a candidate until a reviewer
    /// decides, whatever its type's gate would do. Empty: every source is treated alike.
    pub untrusted_sources: Vec<String>,
    /// A file `memhouse serve` appends an anchor of the audit head to (GOV-12), every
    /// `audit_anchor_secs`: one JSON line per anchor. Put it on storage the database's
    /// administrators cannot rewrite. Empty: anchors are taken by `memhouse audit anchor` only.
    pub audit_anchor_path: String,
    /// Seconds between two anchors written to `audit_anchor_path` (at least 60).
    pub audit_anchor_secs: u64,
    /// Refuse to serve a database that is older than the one this installation last served
    /// (it was restored from a backup) until `memhouse restore` has re-applied the deletion
    /// ledger (TR-WF-03). The last state seen is kept under `MEMHOUSE_HOME/state/`.
    pub restore_guard: bool,
}

/// What the write gate does with a match of a redaction category (GOV-05). In order of
/// strictness: a policy may raise a category's action, never lower it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedactAction {
    Mask,
    Redact,
    Reject,
}

impl RedactAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            RedactAction::Mask => "mask",
            RedactAction::Redact => "redact",
            RedactAction::Reject => "reject",
        }
    }
}

/// The categories whose matches can be masked: those that end in digits a person recognises
/// their own value by.
pub const MASKABLE: [&str; 4] = ["card", "ssn", "iban", "phone"];

/// Whether `source` matches an untrusted-source pattern (`*` matches any run of characters).
pub fn source_matches(pattern: &str, source: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == source;
    }
    let mut rest = source;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

impl Default for GovernanceConfig {
    fn default() -> Self {
        GovernanceConfig {
            redact: vec!["secret".into(), "card".into(), "ssn".into(), "iban".into()],
            quarantine_injection: true,
            denied_labels: vec![],
            audit_reads: false,
            episodic_retention_days: 0,
            max_content_chars: 20_000,
            actions: Default::default(),
            untrusted_sources: vec![],
            audit_anchor_path: String::new(),
            audit_anchor_secs: 3600,
            restore_guard: true,
        }
    }
}

pub fn home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("MEMHOUSE_HOME") {
        return PathBuf::from(h);
    }
    user_home().unwrap_or_else(|| PathBuf::from(".")).join(".memhouse")
}

/// The user's home directory: `HOME`, or `USERPROFILE` on Windows.
pub fn user_home() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The per-user configuration directory: `%APPDATA%` on Windows, `~/Library/Application Support`
/// on macOS, `$XDG_CONFIG_HOME` or `~/.config` elsewhere.
pub fn user_config_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(target_os = "macos") {
        user_home().map(|h| h.join("Library/Application Support"))
    } else {
        env("XDG_CONFIG_HOME").filter(|p| p.is_absolute()).or_else(|| user_home().map(|h| h.join(".config")))
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("MEMHOUSE_CONFIG") {
        return PathBuf::from(p);
    }
    home_dir().join("config.toml")
}

impl Config {
    /// The environment variables this configuration reads credentials from, whatever their
    /// names: a program started for a subscription must not inherit them.
    pub fn credential_env(&self) -> Vec<String> {
        let llms = [self.llm.as_ref(), Some(&self.enrich.llm), Some(&self.enrich.large_llm), Some(&self.intake.llm), Some(&self.intake.large_llm), Some(&self.consolidation.llm)];
        let keys = llms.into_iter().flatten().filter_map(|l| l.api_key_env.clone());
        let embedding = [Some(&self.embedding), self.embedding.next.as_deref()].into_iter().flatten().filter_map(|e| e.api_key_env.clone());
        keys.chain(embedding).chain(self.siem.otlp_headers_env.values().cloned()).chain(self.other_credential_env.iter().cloned()).collect()
    }

    /// Load from `path` (or the default location). A missing file yields defaults.
    /// Environment variables override file values.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Config> {
        Self::read(path, true)
    }

    /// What the file at `path` (or the default location) says, without the environment's
    /// overrides: for a command that saves the configuration again. A value that came from the
    /// environment (a key, a database URL with its password) must not be written into the file,
    /// where it would outlive the variable.
    pub fn load_file(path: Option<&Path>) -> anyhow::Result<Config> {
        Self::read(path, false)
    }

    /// The database URL the environment sets over the file's, if it sets one.
    pub fn env_database_url() -> Option<String> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        var("MEMHOUSE_DATABASE_URL").or_else(|| var("DATABASE_URL"))
    }

    fn read(path: Option<&Path>, env: bool) -> anyhow::Result<Config> {
        let path = path.map(PathBuf::from).unwrap_or_else(default_config_path);
        let mut cfg = if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            toml::from_str(&text).map_err(|e| anyhow::anyhow!("invalid config {}: {e}", path.display()))?
        } else {
            Config::default()
        };
        if env {
            cfg.apply_env();
        }
        cfg.check_floor().map_err(|e| anyhow::anyhow!("{e} (config {})", path.display()))?;
        cfg.check_ranges().map_err(|e| anyhow::anyhow!("{e} (config {})", path.display()))?;
        Ok(cfg)
    }

    /// Shares and thresholds are fractions: `30` for 30% is an error, not a cap of 100%.
    pub fn check_ranges(&self) -> anyhow::Result<()> {
        for (name, v) in [
            ("intake.large_max_share", self.intake.large_max_share),
            ("intake.small_below", self.intake.small_below),
            ("intake.large_below", self.intake.large_below),
            ("enrich.large_max_share", self.enrich.large_max_share),
            ("enrich.escalate_below", self.enrich.escalate_below),
            ("advisor.warn_at", self.advisor.warn_at as f32),
            ("providers.max_delete_fraction", self.providers.max_delete_fraction),
        ] {
            anyhow::ensure!(v.is_finite() && (0.0..=1.0).contains(&v), "{name} must be a fraction from 0 to 1, not {v}");
        }
        // A year: far beyond any use, and safe to add to a time in both stores.
        let year = 366 * 86_400;
        anyhow::ensure!(
            self.enrich.gather_quiet_secs <= year && self.enrich.gather_max_wait_secs <= year,
            "enrich.gather_quiet_secs and enrich.gather_max_wait_secs are at most a year ({year} seconds)"
        );
        let b = &self.budgets;
        anyhow::ensure!(b.spend_usd.is_finite() && b.spend_usd >= 0.0, "budgets.spend_usd is 0 (no limit) or an amount in USD, not {}", b.spend_usd);
        anyhow::ensure!(b.unpriced_call_usd.is_finite() && b.unpriced_call_usd > 0.0, "budgets.unpriced_call_usd is more than 0: a call without a price is never free");
        anyhow::ensure!(b.soft_pct <= 100 && b.lower_tier_pct <= 100, "budgets.soft_pct and budgets.lower_tier_pct are percentages from 0 to 100");
        anyhow::ensure!(b.reservation_timeout_secs >= 60, "budgets.reservation_timeout_secs is at least 60: a model call may take that long");
        anyhow::ensure!(self.usage.flush_secs >= 1 && self.usage.max_pending >= 100, "usage.flush_secs is at least 1 and usage.max_pending at least 100");
        let k = &self.consolidation;
        crate::consolidation::Window::parse(&k.window)?;
        anyhow::ensure!(k.interval_secs >= 1, "consolidation.interval_secs is at least 1");
        anyhow::ensure!(
            (2..=k.batch_records).contains(&k.min_records) && k.batch_records <= 200,
            "consolidation.min_records is at least 2 and at most consolidation.batch_records, which is at most 200"
        );
        anyhow::ensure!(
            k.max_input_chars >= 1000 && (100..=20_000).contains(&k.max_summary_chars),
            "consolidation.max_input_chars is at least 1000 and consolidation.max_summary_chars between 100 and 20000"
        );
        for (table, m) in [
            ("llm", self.llm.as_ref()),
            ("intake.llm", Some(&self.intake.llm)),
            ("intake.large_llm", Some(&self.intake.large_llm)),
            ("enrich.llm", Some(&self.enrich.llm)),
            ("enrich.large_llm", Some(&self.enrich.large_llm)),
            ("consolidation.llm", Some(&self.consolidation.llm)),
        ] {
            let Some(m) = m else { continue };
            for (key, v) in [("input_usd_per_mtok", m.input_usd_per_mtok), ("output_usd_per_mtok", m.output_usd_per_mtok)] {
                anyhow::ensure!(v.is_none_or(|v| v.is_finite() && v >= 0.0), "{table}.{key} is a price in USD, 0 or more, not {}", v.unwrap_or_default());
            }
            m.check_priced().map_err(|e| anyhow::anyhow!("{table}: {e}"))?;
        }
        for (name, llm) in [("intake.llm", &self.intake.llm), ("intake.large_llm", &self.intake.large_llm)] {
            anyhow::ensure!(
                self.intake.classifier == ClassifierKind::Rules || !llm.is_subscription(),
                "{name}: provider {:?} is a personal subscription, which only [enrich] can use: the write gate reads every write, and a plan's limits would stop it. Keep intake.classifier = \"rules\" (free) or give an API endpoint",
                llm.provider
            );
        }
        for (name, llm) in [("enrich.llm", &self.enrich.llm), ("enrich.large_llm", &self.enrich.large_llm)] {
            anyhow::ensure!(
                !llm.is_subscription() || (1..=280).contains(&llm.subscription.timeout_secs),
                "{name}.subscription.timeout_secs is between 1 and 280 (a job is leased for 300 seconds)"
            );
        }
        let p = &self.providers;
        anyhow::ensure!(p.interval_secs >= 10, "providers.interval_secs is at least 10");
        anyhow::ensure!((1..=1000).contains(&p.page_size), "providers.page_size is between 1 and 1000");
        anyhow::ensure!(p.max_pages_per_run >= 1 && p.http_timeout_secs >= 1, "providers.max_pages_per_run and providers.http_timeout_secs are at least 1");
        self.templates.keys()?;
        // T3: a wildcard would let any page call the API from a visitor's browser.
        for o in &self.server.cors_origins {
            let rest = o.strip_prefix("https://").or_else(|| o.strip_prefix("http://"));
            anyhow::ensure!(
                rest.is_some_and(|r| !r.is_empty() && !r.contains(['/', '*', ' ', ','])),
                "server.cors_origins takes exact origins such as https://admin.example.com (scheme, host and port; no path, no wildcard), not {o:?}"
            );
        }
        anyhow::ensure!(
            self.server.session_idle_secs == 0 || self.server.session_idle_secs >= 60,
            "server.session_idle_secs must be 0 (no idle limit) or at least 60, not {}",
            self.server.session_idle_secs
        );
        if let Some(u) = &self.server.public_url {
            let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"));
            anyhow::ensure!(
                rest.is_some_and(|r| !r.is_empty() && !r.contains(['/', '*', ' ', ',', '?', '#', '@'])),
                "server.public_url is the origin the console is reached at, such as https://memhouse.example.com (scheme, host and port; no path), not {u:?}"
            );
        }
        anyhow::ensure!(self.server.session_ttl_secs >= 60 && self.server.session_ttl_secs <= 30 * 86_400, "server.session_ttl_secs must be between 60 and 2592000 (30 days)");
        Ok(())
    }

    /// This configuration after its change of embedding model: `[embedding.next]` as `[embedding]`.
    pub fn next_embedding(&self) -> Option<Config> {
        let next = self.embedding.next.as_deref()?;
        let mut c = self.clone();
        // The old model's key is still in the environment, and still a credential.
        c.other_credential_env = self.credential_env();
        c.embedding = EmbeddingConfig { next: None, ..next.clone() };
        Some(c)
    }

    /// The security baseline configuration can't lower (TR-CORE-05, AP-10): `secret` is always
    /// redacted, the injection screen is always on, tokens are short-lived.
    pub fn check_floor(&self) -> anyhow::Result<()> {
        if self.embedding.next.as_ref().is_some_and(|n| n.next.is_some()) {
            anyhow::bail!("embedding.next.next: a database changes to one model at a time");
        }
        if !self.governance.redact.iter().any(|r| r == "secret") {
            anyhow::bail!("governance.redact must include \"secret\": credentials are always redacted (security baseline)");
        }
        if !self.governance.quarantine_injection {
            anyhow::bail!("governance.quarantine_injection can't be turned off: the injection screen is part of the security baseline");
        }
        if self.access.authorizer == AuthorizerKind::Rebac {
            self.access.relationships.validate()?;
        }
        if self.access.token_ttl_secs == 0 || self.access.token_ttl_secs > 3600 {
            anyhow::bail!("access.token_ttl_secs must be between 1 and 3600 (agent tokens are short-lived)");
        }
        for (category, action) in &self.governance.actions {
            if !crate::gate::CATEGORIES.contains(&category.as_str()) {
                anyhow::bail!("governance.actions names {category:?}, which is not a redaction category (known: {})", crate::gate::CATEGORIES.join(", "));
            }
            if *action == RedactAction::Mask && !MASKABLE.contains(&category.as_str()) {
                anyhow::bail!(
                    "governance.actions: {category:?} can't be masked (only {}); a masked secret would still show part of the credential (security baseline)",
                    MASKABLE.join(", ")
                );
            }
        }
        if self.governance.untrusted_sources.iter().any(|p| p.trim().is_empty()) {
            anyhow::bail!("governance.untrusted_sources holds an empty pattern, which would match no source");
        }
        if !self.governance.audit_anchor_path.is_empty() && self.governance.audit_anchor_secs < 60 {
            anyhow::bail!("governance.audit_anchor_secs must be at least 60");
        }
        if self.siem.enabled() {
            if !(1..=30).contains(&self.siem.interval_secs) {
                anyhow::bail!("siem.interval_secs must be between 1 and 30 (audit events reach the SIEM within 60 seconds, GOV-15)");
            }
            if !(1..=5000).contains(&self.siem.batch) {
                anyhow::bail!("siem.batch must be between 1 and 5000");
            }
            let s = self.siem.syslog.trim();
            if !s.is_empty() && !(s.starts_with("tcp://") || s.starts_with("udp://")) {
                anyhow::bail!("siem.syslog must be tcp://host:port or udp://host:port");
            }
            let o = self.siem.otlp_endpoint.trim();
            if !o.is_empty() && !(o.starts_with("http://") || o.starts_with("https://")) {
                anyhow::bail!("siem.otlp_endpoint must be an http:// or https:// URL");
            }
            // The targets are named in logs, in the export's status and in the evidence
            // bundle: a credential has no place in them (headers come from the environment).
            if o.contains('@') || o.contains('?') || o.contains('#') || s.contains('@') {
                anyhow::bail!("siem.otlp_endpoint and siem.syslog take a scheme, a host, a port and (for OTLP) a path: no user, password, query or fragment. Give credentials as headers in siem.otlp_headers_env");
            }
        }
        Ok(())
    }

    pub fn save(&self, path: Option<&Path>) -> anyhow::Result<PathBuf> {
        let path = path.map(PathBuf::from).unwrap_or_else(default_config_path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, toml::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(path)
    }

    fn apply_env(&mut self) {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(v) = Self::env_database_url() {
            self.database.url = v;
        }
        if let Some(v) = var("MEMHOUSE_SUBJECT") {
            self.memory.default_subject = v;
        }
        if let Some(v) = var("MEMHOUSE_TENANT") {
            self.memory.tenant = v;
        }
        if let Some(v) = var("MEMHOUSE_LANGUAGES") {
            self.language.enabled = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }
        if let Some(v) = var("MEMHOUSE_TEMPLATES_DIR") {
            self.templates.registry_dir = v;
        }
        if let Some(v) = var("MEMHOUSE_TEMPLATE_KEYS") {
            self.templates.trusted_keys = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }
        if let Some(v) = var("MEMHOUSE_LANGUAGE_PACKS_DIR") {
            self.language.packs_dir = v;
        }
        if let Some(v) = var("MEMHOUSE_BIND") {
            self.server.bind = v;
        }
        if let Some(v) = var("MEMHOUSE_API_KEY") {
            if !self.server.api_keys.contains(&v) {
                self.server.api_keys.push(v);
            }
        }
        if let Some(v) = var("MEMHOUSE_EMBEDDING_PROVIDER") {
            self.embedding.provider = v;
        }
        if let Some(v) = var("MEMHOUSE_EMBEDDING_MODEL") {
            self.embedding.model = v;
        }
        if let Some(v) = var("MEMHOUSE_EMBEDDING_DIM").and_then(|v| v.parse().ok()) {
            self.embedding.dim = v;
        }
        if let Some(v) = var("MEMHOUSE_EMBEDDING_BASE_URL") {
            self.embedding.base_url = Some(v);
        }
        if let Some(v) = var("MEMHOUSE_EMBEDDING_API_KEY_ENV") {
            self.embedding.api_key_env = Some(v);
        }
        if let Some(v) = var("MEMHOUSE_RERANK").map(|v| v == "1" || v == "true") {
            self.rerank.enabled = v;
        }
        if let Some(v) = var("MEMHOUSE_ENRICH").map(|v| v == "1" || v == "true") {
            self.enrich.enabled = v;
        }
        if let Some(v) = var("MEMHOUSE_OTLP_ENDPOINT").or_else(|| var("OTEL_EXPORTER_OTLP_ENDPOINT")) {
            self.telemetry.otlp_endpoint = v;
        }
        if let Some(v) = var("OTEL_SERVICE_NAME") {
            self.telemetry.service_name = v;
        }
        if let Some(v) = var("MEMHOUSE_ENRICH_MODEL") {
            self.enrich.llm.model = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key of the configuration is hidden from a program started for a subscription, the
    /// next embedding model's too.
    #[test]
    fn credentials_are_named_wherever_they_are_configured() {
        let cfg: Config = toml::from_str("[embedding]\napi_key_env = \"NOW_KEY\"\n\n[embedding.next]\napi_key_env = \"NEXT_KEY\"\n").unwrap();
        let hidden = cfg.credential_env();
        assert!(["NOW_KEY", "NEXT_KEY"].iter().all(|k| hidden.iter().any(|h| h == k)), "{hidden:?}");
        // Also once the next model is the only one: the old one's key is still in the environment.
        let hidden = cfg.next_embedding().unwrap().credential_env();
        assert!(["NOW_KEY", "NEXT_KEY"].iter().all(|k| hidden.iter().any(|h| h == k)), "{hidden:?}");
    }

    #[test]
    fn an_embedding_model_says_where_text_goes() {
        let to = |t: &str| toml::from_str::<EmbeddingConfig>(t).unwrap().sends_text_to();
        assert_eq!(to("model = \"bge-small-en-v1.5\""), None);
        assert_eq!(to("provider = \"openai\"").as_deref(), Some("https://api.openai.com"));
        assert_eq!(to("provider = \"ollama\"\nbase_url = \"http://me:secret@gpu.internal:11434/v1?key=x\"").as_deref(), Some("http://gpu.internal:11434"));
    }

    /// A subscription gets its own cheap model, never the API default's name.
    #[test]
    fn a_subscription_defaults_to_its_own_cheap_model() {
        let cfg = |t: &str| toml::from_str::<Config>(t).unwrap();
        for h in crate::harness::HARNESSES {
            let c = cfg(&format!("[enrich.llm]\nprovider = \"{}\"", h.provider));
            assert_eq!(c.enrich.llm.model, h.model);
            assert_eq!((c.enrich.workers, c.enrich.effective_workers()), (8, 1));
            c.check_ranges().unwrap();
        }
        let c = cfg("[enrich.llm]\nprovider = \"claude-code\"\nmodel = \"sonnet\"\n[enrich.llm.subscription]\nmax_calls_per_hour = 5");
        assert_eq!((c.enrich.llm.model.as_str(), c.enrich.llm.subscription.max_calls_per_hour, c.enrich.llm.subscription.timeout_secs), ("sonnet", 5, 120));
        // The HTTP defaults are what they were, and a written configuration reads back the same.
        assert_eq!(cfg("[enrich.llm]\nmax_tokens = 9").enrich.llm.model, "gpt-4o-mini");
        assert_eq!((cfg("").enrich.llm.model, cfg("").enrich.effective_workers()), ("qwen/qwen3.7-flash".into(), 8));
        let back = cfg(&toml::to_string_pretty(&c).unwrap());
        assert_eq!((back.enrich.llm.model, back.enrich.llm.subscription), (c.enrich.llm.model, c.enrich.llm.subscription));
        // The large tier has no cheap default to fall back on.
        assert_eq!(cfg("[enrich.large_llm]\nprovider = \"codex\"").enrich.large_llm.model, "");
        assert_eq!(cfg("[enrich.large_llm]\napi_key_env = \"K\"").enrich.large_llm.model, "openai/gpt-4o-mini");
        // The write gate can't use one, and a call must end within its job's lease.
        assert!(cfg("[intake]\nclassifier = \"llm\"\n[intake.llm]\nprovider = \"codex\"").check_ranges().unwrap_err().to_string().contains("only [enrich]"));
        assert!(cfg("[enrich.llm]\nprovider = \"codex\"\nsubscription = { timeout_secs = 600 }").check_ranges().is_err());
    }

    /// GOV-10: untrusted-source patterns match whole labels, with `*` for any run of characters.
    /// The model to change to takes the keys of `[embedding]` with their own defaults, and is
    /// not written where there is none.
    #[test]
    fn the_next_embedding_model_is_a_configuration_of_its_own() {
        let cfg: Config = toml::from_str("[embedding]\nmodel = \"a\"\nquery_prefix = \"q: \"\n[embedding.next]\nmodel = \"b\"\ndim = 768\n").unwrap();
        let next = cfg.next_embedding().unwrap();
        assert_eq!((next.embedding.model.as_str(), next.embedding.dim), ("b", 768));
        assert_eq!(next.embedding.query_prefix, EmbeddingConfig::default().query_prefix);
        assert!(next.embedding.next.is_none() && next.check_floor().is_ok());
        assert!(Config::default().next_embedding().is_none());
        assert!(!toml::to_string(&Config::default()).unwrap().contains("next"));
        let twice: Config = toml::from_str("[embedding.next.next]\nmodel = \"c\"\n").unwrap();
        assert!(twice.check_floor().unwrap_err().to_string().contains("one model at a time"));
    }

    #[test]
    fn source_patterns_match_whole_labels() {
        for (pattern, source, matches) in [
            ("web:*", "web:forum", true),
            ("web:*", "web:", true),
            ("web:*", "intranet-web:forum", false),
            ("*-import", "crm-import", true),
            ("*-import", "crm-import-7", false),
            ("import:*:raw", "import:crm:raw", true),
            ("import:*:raw", "import:raw", false),
            ("forum", "forum", true),
            ("forum", "forum2", false),
            ("*", "anything", true),
        ] {
            assert_eq!(source_matches(pattern, source), matches, "{pattern:?} against {source:?}");
        }
    }

    /// GOV-05 and GOV-15: actions and the SIEM settings are checked at start.
    #[test]
    fn governance_two_settings_are_checked() {
        let mut cfg = Config::default();
        cfg.governance.actions.insert("card".into(), RedactAction::Mask);
        cfg.governance.actions.insert("ssn".into(), RedactAction::Reject);
        cfg.check_floor().unwrap();
        for bad in [("secret", RedactAction::Mask), ("email", RedactAction::Mask), ("passport", RedactAction::Redact)] {
            let mut c = cfg.clone();
            c.governance.actions.insert(bad.0.into(), bad.1);
            assert!(c.check_floor().is_err(), "{bad:?}");
        }
        let mut siem = cfg.clone();
        siem.siem.syslog = "siem.internal:514".into();
        assert!(siem.check_floor().is_err(), "a syslog target names its transport");
        siem.siem.syslog = "tcp://siem.internal:514".into();
        siem.check_floor().unwrap();
        for bad in ["https://user:pw@collector:4318", "https://collector:4318/?token=x"] {
            let mut c = siem.clone();
            c.siem.otlp_endpoint = bad.into(); // secret-scan: allow (fake fixture)
            assert!(c.check_floor().is_err(), "{bad}");
        }
        siem.siem.interval_secs = 120;
        assert!(siem.check_floor().is_err(), "an interval past the 60-second target");
        // The defaults: nothing purged, nothing exported, nothing untrusted.
        let d = Config::default();
        assert_eq!(d.governance.episodic_retention_days, 0);
        assert!(!d.siem.enabled() && d.governance.untrusted_sources.is_empty() && !d.database.row_level_security && !d.database.episodic_partitions);
    }

    /// A model table that sets one key keeps its tier's other defaults.
    /// Stored events and a key go only where the operator said both go.
    #[test]
    fn consolidation_has_no_default_endpoint_or_key() {
        let c: Config = toml::from_str("[consolidation]\nenabled = true\n[consolidation.llm]\nmodel = \"m\"\n").unwrap();
        assert_eq!((c.consolidation.llm.base_url.as_str(), c.consolidation.llm.api_key_env), ("", None));
        let c: Config = toml::from_str("[consolidation.llm]\nbase_url = \"http://127.0.0.1:8080/v1\"\n").unwrap();
        assert_eq!((c.consolidation.llm.api_key_env, c.consolidation.llm.max_tokens), (None, 1000));
    }

    #[test]
    fn a_partial_large_model_table_keeps_the_tiers_defaults() {
        let cfg: Config = toml::from_str("[enrich.large_llm]\napi_key_env = \"MY_KEY\"\n\n[intake.large_llm]\nmodel = \"my-large\"\n").unwrap();
        let (d, i) = (EnrichConfig::default().large_llm, IntakeConfig::default().large_llm);
        assert_eq!(cfg.enrich.large_llm.api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!((&cfg.enrich.large_llm.base_url, &cfg.enrich.large_llm.model, cfg.enrich.large_llm.max_tokens), (&d.base_url, &d.model, d.max_tokens));
        assert_eq!((cfg.intake.large_llm.model.as_str(), cfg.intake.large_llm.max_tokens, &cfg.intake.large_llm.base_url), ("my-large", i.max_tokens, &i.base_url));
        // A share is a fraction: 30 for 30% is refused, with the key's name.
        let mut wrong = Config::default();
        wrong.intake.large_max_share = 30.0;
        assert!(wrong.check_ranges().unwrap_err().to_string().contains("intake.large_max_share must be a fraction"));
        Config::default().check_ranges().unwrap();
        // Left out altogether: the same defaults.
        let none: Config = toml::from_str("").unwrap();
        assert_eq!(none.enrich.large_llm.base_url, d.base_url);
        let mut wrong = Config::default();
        wrong.enrich.llm.output_usd_per_mtok = Some(-1.0);
        assert!(wrong.check_ranges().unwrap_err().to_string().contains("enrich.llm.output_usd_per_mtok is a price in USD"));
    }

    #[test]
    fn a_model_with_prices_has_a_limit_on_its_answers() {
        let mut cfg = Config::default();
        cfg.enrich.llm.extra = Some(serde_json::json!({ "max_tokens": null }));
        cfg.check_ranges().unwrap();
        cfg.enrich.llm.input_usd_per_mtok = Some(1.0);
        cfg.enrich.llm.output_usd_per_mtok = Some(2.0);
        let err = cfg.check_ranges().unwrap_err().to_string();
        assert!(err.contains("enrich.llm: extra takes the token limit out of the request"), "{err}");
        cfg.enrich.llm.extra = Some(serde_json::json!({ "max_tokens": null, "max_completion_tokens": 500 }));
        cfg.check_ranges().unwrap();
        // Nor may the request bring input the reservation does not know.
        cfg.enrich.llm.extra = Some(serde_json::json!({ "tools": [{ "type": "web_search" }] }));
        let err = cfg.check_ranges().unwrap_err().to_string();
        assert!(err.contains("enrich.llm: extra sets \"tools\""), "{err}");
        // Nor may it go to another model than the one the prices are for.
        cfg.enrich.llm.extra = Some(serde_json::json!({ "model": "dearer" }));
        let err = cfg.check_ranges().unwrap_err().to_string();
        assert!(err.contains("enrich.llm: extra sets \"model\""), "{err}");
        cfg.enrich.llm.input_usd_per_mtok = None;
        cfg.check_ranges().unwrap();
    }

    /// PROF-12: an empty file starts with authentication, redaction and the injection screen on.
    #[test]
    fn empty_file_is_secure() {
        let cfg: Config = toml::from_str("").unwrap();
        cfg.check_floor().unwrap();
        assert!(cfg.governance.redact.iter().any(|r| r == "secret") && cfg.governance.quarantine_injection);
        // No bootstrap key: nothing authenticates until a key exists (there is no open mode).
        assert!(cfg.server.api_keys.is_empty());
        assert_eq!(cfg.access.admission, Admission::Auto);
        assert!(cfg.access.token_ttl_secs <= 3600);
    }

    /// A configuration read to be saved again holds what the file says, not the environment's
    /// overrides: a key or a database URL given for one run is not written into the file.
    #[test]
    fn a_file_read_for_saving_has_no_environment_overrides() {
        // Names no other test of this crate reads, set for this test alone.
        let dir = std::env::temp_dir().join(format!("memhouse-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[database]\nurl = \"sqlite:/tmp/x/memhouse.db\"\n\n[server]\napi_keys = [\"mh_file\"]\n").unwrap();
        std::env::set_var("MEMHOUSE_API_KEY", "mh_from_env");
        std::env::set_var("MEMHOUSE_DATABASE_URL", "postgres://u:pw@elsewhere/db");
        let (file, effective) = (Config::load_file(Some(&path)).unwrap(), Config::load(Some(&path)).unwrap());
        let overridden = Config::env_database_url();
        std::env::remove_var("MEMHOUSE_API_KEY");
        std::env::remove_var("MEMHOUSE_DATABASE_URL");
        assert_eq!((file.database.url.as_str(), file.server.api_keys.as_slice()), ("sqlite:/tmp/x/memhouse.db", ["mh_file".to_string()].as_slice()));
        assert_eq!(effective.database.url, "postgres://u:pw@elsewhere/db");
        assert!(effective.server.api_keys.contains(&"mh_from_env".to_string()));
        assert_eq!(overridden.as_deref(), Some("postgres://u:pw@elsewhere/db"));
        // Saved and read back, the file still holds nothing of the environment.
        file.save(Some(&path)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("mh_from_env") && !text.contains("elsewhere"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// TR-CORE-05: the baseline can't be configured off.
    #[test]
    fn floor_rejects_weaker_settings() {
        for bad in ["[governance]\nredact = [\"card\"]", "[governance]\nquarantine_injection = false", "[access]\ntoken_ttl_secs = 86400"] {
            let cfg: Config = toml::from_str(bad).unwrap();
            assert!(cfg.check_floor().is_err(), "{bad}");
        }
        let stricter: Config = toml::from_str("[governance]\nredact = [\"secret\", \"email\"]\n[access]\nadmission = \"review\"").unwrap();
        stricter.check_floor().unwrap();
    }

    /// What another build adds is kept as it is written, and is not in a file that has none.
    #[test]
    fn extensions_are_kept_and_not_read() {
        let cfg: Config = toml::from_str("[memory]\ntenant = \"acme\"\n[extensions.other]\non = true").unwrap();
        assert_eq!(cfg.extensions["other"]["on"], true);
        let back: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!((back.extensions, back.memory.tenant.as_str()), (cfg.extensions, "acme"));
        assert!(!toml::to_string(&Config::default()).unwrap().contains("extensions"));
    }
}
