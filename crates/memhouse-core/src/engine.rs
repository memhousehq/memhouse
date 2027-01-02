// SPDX-License-Identifier: Apache-2.0
//! The memory engine: one implementation of write gate, routing, ranking, redaction and audit,
//! shared by every transport (REST, MCP, CLI, benchmark).

use crate::config::Config;
use crate::error;
use crate::gate;
use crate::governance::{DeletionStep, Erase};
use crate::metrics;
use crate::policy::CompiledPolicy;
use crate::query;
use crate::traits::{ChatModel, EmbedKind, Embedder, Reranker, Store};
use crate::types::*;
use chrono::Utc;
use once_cell::sync::Lazy;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tracing::Instrument;
use uuid::Uuid;

#[derive(Clone)]
pub struct Engine {
    pub store: Arc<dyn Store>,
    /// Verifies credentials (keys, tokens) and issues tokens.
    pub auth: Arc<crate::identity::Authenticator>,
    /// Decides every operation a `Caller` makes.
    pub authorizer: Arc<dyn crate::access::Authorizer>,
    pub embedder: Arc<dyn Embedder>,
    pub reranker: Option<Arc<dyn Reranker>>,
    /// LLM for background enrichment (only workers use it; ingest just queues jobs).
    pub chat: Option<Arc<dyn ChatModel>>,
    /// The larger model of the last extraction tier (`enrich.escalate`, ECON-04).
    pub chat_large: Option<Arc<dyn ChatModel>>,
    /// The model that writes summaries of old episodic memory (`[consolidation]`, MEM-06).
    pub chat_consolidation: Option<Arc<dyn ChatModel>>,
    pub cfg: Arc<Config>,
    /// The compiled policy of each tenant (G08): read through `policy_for`.
    pub policies: Arc<crate::policy::PolicyCache>,
    /// Where policy specs and their activations live (the `PolicySource` seam).
    pub policy_source: Arc<dyn crate::policy::PolicySource>,
    /// One tenant run under a fixed policy whatever is active: the scratch tenant of an
    /// evaluation replay (QUAL-05).
    pub(crate) policy_pin: Option<Arc<(String, Arc<CompiledPolicy>)>>,
    /// An engine that shows what another policy would do ([`crate::preview`]): what it is asked
    /// is not traffic, so it is neither audited, explained, metered nor counted.
    pub(crate) preview: bool,
    /// What merges policy layers for a caller (the `PolicyLayers` seam, POL-06). Without one, a
    /// tenant that has an active layer is refused.
    pub(crate) policy_layers: Option<Arc<dyn crate::policy::PolicyLayers>>,
    /// Record an explanation for every recall (GOV-04). Off only to measure what it costs.
    pub explain_recalls: bool,
    /// The latest recall records, so an explanation can be read before its row is written.
    recent: Arc<std::sync::Mutex<Recent>>,
    /// Where writes wait between intake and the gate (the `IntakeQueue` seam, G10).
    pub intake: Arc<dyn crate::traits::IntakeQueue>,
    /// The write gate's statement classifier (QUAL-02).
    pub classifier: Arc<dyn crate::traits::Classifier>,
    /// Redacts personal data and secrets (stage 2 of the pipeline).
    pub pii: Arc<dyn crate::traits::PiiDetector>,
    /// Finish each write's pipeline in the request's own task right after answering (on by
    /// default; tests turn it off to leave proposals to workers).
    pub inline_intake: bool,
    /// The working memory of active sessions (PERF-05); see [`crate::working`].
    pub working: Arc<crate::working::WorkingCache>,
    /// Grants between agents, as last read from the store (INT-06); see [`crate::sharing`].
    pub(crate) grants: Arc<crate::sharing::GrantCache>,
    /// The enabled language packs (G36): statement markers, time phrases, injection phrases.
    pub languages: Arc<crate::lang::Languages>,
    /// Signalled whenever a deletion was carried out: `memhouse serve` then records the
    /// database's state for the restore guard at once, not at its next interval (TR-WF-03).
    pub deleted: Arc<tokio::sync::Notify>,
    /// The usage meter of this process (ECON-01): counts between two flushes. Shared by the
    /// engines made from this one, so a reconfigured engine loses no count.
    pub meter: Arc<crate::economics::Meter>,
    /// The engine that takes over when the database moves to `[embedding.next]` (INT-08).
    pub(crate) handover: Option<Arc<crate::handover::Handover>>,
}

/// Who recalls, and the read constraints of their authorization decision.
#[derive(Clone)]
pub(crate) struct RecallContext {
    pub principal: String,
    pub user: Option<String>,
    pub denied_labels: Vec<String>,
    pub authorizer: String,
    /// The purpose the caller stated, and the chain of relationships that allowed the recall.
    pub purpose: Option<String>,
    pub relationships: Vec<Uuid>,
    /// Agents whose agent-scoped memory the caller was granted (`shared_key` values).
    pub shared_agents: Vec<String>,
    /// The subjects of the org partition this reader may recall (TPL-02), as the authorizer
    /// decided for each. `None` where no authorizer stands between the reader and the store
    /// (the operator, the embedded engine): then every subject the policy names.
    pub org: Option<Vec<OrgRead>>,
}

/// One subject of the org partition a recall also searches, and what its reader may read
/// there: the constraints of the decision about that subject, not of the recall's own.
#[derive(Debug, Clone)]
pub(crate) struct OrgRead {
    pub subject: String,
    pub denied_labels: Vec<String>,
    /// Kinds to read there: those asked for that its decision allows. `None` is all.
    pub kinds: Option<Vec<MemoryKind>>,
    pub scope: Scope,
    /// Agents whose memory was granted to the reader there.
    pub shared_agents: Vec<String>,
}

/// Places of a recall the org partition's best hits take, after the subject's own: a quarter,
/// and at least one. The subject's memory is what the recall asked for; the organisation's
/// knowledge is added to it, not ranked against it.
fn org_places(k: usize) -> usize {
    (k / 4).max(1)
}

/// The places left for the org partition's best hits, of `all`: its terms among the hits
/// (`term`, in their order) have some already, those that stay among the `k` returned.
fn org_places_left(all: usize, k: usize, term: &[bool]) -> usize {
    (0..=all).rev().find(|p| term.iter().take(k - p).filter(|t| **t).count() + p <= all).unwrap_or(0)
}

/// The organisation's terms that notes and promises ahead of them push out of the first `stay`
/// hits, at most `places`: taken out of `hits`, to have the org partition's places before its
/// other hits do. The question named them.
fn terms_pushed_out(hits: &mut Vec<Hit>, stay: usize, places: usize) -> Vec<Hit> {
    let mut out = vec![];
    for h in hits.split_off(stay.min(hits.len())) {
        if h.exact && h.org && out.len() < places {
            out.push(h);
        } else {
            hits.push(h);
        }
    }
    out
}

fn off_task_record(id: Uuid) -> ExcludedRecord {
    ExcludedRecord {
        id,
        reason: ExclusionReason::Task,
        detail: "a procedure is returned for a task it matches: a file of the task, a requested tag, or two words in common with the query".into(),
    }
}

/// The deduplication key of a single write: its kind and text, and its scope when it has one, so
/// the same words noted in two scopes are two records (MEM-04).
fn write_hash(base: String, scope: &Scope) -> String {
    if scope.is_empty() {
        content_hash(&base)
    } else {
        content_hash(&format!("{base}\u{1f}scope\u{1f}{}", serde_json::to_string(scope).unwrap_or_default()))
    }
}

pub fn content_hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The state key under which a store marks when it last removed the explanations of a user's
/// recalls (`Store::recalls_delete`), in microseconds since 1970. The user is not readable in it:
/// the mark outlives the user's data.
pub fn recalls_erased_key(tenant: &str, user: &str) -> String {
    format!("recalls.erased.{tenant}.{}", content_hash(user))
}

/// Hash of a request without its key and caller, for idempotency checks.
fn request_hash(request: &impl serde::Serialize) -> String {
    let mut v = serde_json::to_value(request).unwrap_or_default();
    if let Some(o) = v.as_object_mut() {
        o.remove("request_key");
        o.remove("actor");
        // Waiting changes when the answer comes, not what is written.
        o.remove("wait");
    }
    content_hash(&v.to_string())
}

pub(crate) use crate::intake::Entry;
use crate::intake::{Op, PendingRecord, Proposal};

/// Where a write's code references come from (TPL-04).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Refs {
    /// The ones the write names.
    Own,
    /// A revision that names none: those of the version it replaces, judged by the store when
    /// it inserts the revision ([`NewMemory::refs_inherited`]).
    Inherited,
    /// Those of this record, exactly as the store holds them when it inserts the write
    /// ([`NewMemory::refs_from`]).
    Of(Uuid),
}

/// What a list may return.
pub(crate) struct Page {
    pub kinds: Option<Vec<MemoryKind>>,
    pub include_inactive: bool,
    pub limit: usize,
    pub denied_labels: Vec<String>,
    pub scope: Scope,
    pub shared_agents: Vec<String>,
}

fn encode_cursor(at: chrono::DateTime<Utc>, id: Uuid) -> String {
    hex::encode(format!("{}.{id}", at.timestamp_micros()))
}

fn decode_cursor(c: &str) -> anyhow::Result<(chrono::DateTime<Utc>, Uuid)> {
    let bad = || error::invalid("cursor is not one this API returned");
    let text = String::from_utf8(hex::decode(c).map_err(|_| bad())?).map_err(|_| bad())?;
    let (micros, id) = text.split_once('.').ok_or_else(bad)?;
    let at = chrono::DateTime::from_timestamp_micros(micros.parse().map_err(|_| bad())?).ok_or_else(bad)?;
    Ok((at, Uuid::parse_str(id).map_err(|_| bad())?))
}

/// Recall hits as the plain model-neutral text block (INT-04); [`crate::pack::render`] has the
/// other forms. MCP returns it as the tool's text content.
pub fn render(subject: &str, hits: &[Hit]) -> String {
    crate::pack::render(subject, hits, RenderFormat::Plain, &crate::pack::Rendering::plain())
}

pub use crate::pack::approx_tokens;

pub(crate) fn truncate_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// How much further than the first search the refill of a task-matched recall looks, when
/// procedures that do not match the task were dropped: this many times its limit, and this
/// many more. A bound, so that a recall is at most one search longer.
const TASK_REFILL_FACTOR: usize = 4;
const TASK_REFILL_MORE: usize = 16;

impl Engine {
    pub fn new(store: Arc<dyn Store>, embedder: Arc<dyn Embedder>, reranker: Option<Arc<dyn Reranker>>, cfg: Config) -> Engine {
        let authorizer: Arc<dyn crate::access::Authorizer> = match cfg.access.authorizer {
            crate::config::AuthorizerKind::Scope => Arc::new(crate::access::ScopeAuthorizer::new(&cfg)),
            crate::config::AuthorizerKind::Rebac => Arc::new(crate::rebac::RebacAuthorizer::new(&cfg, store.clone())),
        };
        let cfg = Arc::new(cfg);
        let auth = Arc::new(crate::identity::Authenticator::new(store.clone(), cfg.clone()));
        let policy_source = Arc::new(crate::policy::StorePolicies(store.clone()));
        let intake = store.intake_queue().unwrap_or_else(|| Arc::new(crate::intake::NoQueue));
        let working = Arc::new(crate::working::WorkingCache::new(cfg.memory.working_cache_secs, cfg.memory.working_cache_sessions, cfg.memory.working_cache_items));
        // A server validates its packs before it builds an engine (`Languages::load`, which names
        // the file and line of a problem); a configuration that reaches here unchecked and is
        // wrong must not run with other packs than the ones it names.
        let languages = Arc::new(crate::lang::Languages::load(&cfg.language).unwrap_or_else(|e| panic!("language packs: {e:#}")));
        store.set_languages(&languages.packs().iter().map(|p| (p.code().to_string(), p.file.text_search.clone())).collect::<Vec<_>>());
        Engine {
            store,
            auth,
            authorizer,
            embedder,
            reranker,
            chat: None,
            chat_large: None,
            chat_consolidation: None,
            cfg,
            policies: Default::default(),
            policy_source,
            policy_pin: None,
            preview: false,
            policy_layers: None,
            explain_recalls: true,
            recent: Default::default(),
            intake,
            classifier: Arc::new(crate::classify::RuleClassifier),
            pii: Arc::new(gate::RulePii),
            inline_intake: true,
            working,
            grants: Default::default(),
            languages,
            deleted: Default::default(),
            meter: Default::default(),
            handover: None,
        }
    }

    /// Fails when the database lacks a text-search configuration an enabled language pack
    /// names. Run once at start, and by `memhouse doctor`.
    pub async fn check_languages(&self) -> anyhow::Result<()> {
        self.store.check_text_search(&self.languages.text_search()).await
    }

    /// Replace the statement classifier (a small model, `intake.classifier = "llm"`).
    pub fn with_classifier(mut self, c: Arc<dyn crate::traits::Classifier>) -> Engine {
        self.classifier = c;
        self
    }

    /// Replace the intake queue (tests; the durable log in G31).
    pub fn with_intake(mut self, q: Arc<dyn crate::traits::IntakeQueue>) -> Engine {
        self.intake = q;
        self
    }

    /// Run `tenant` under `policy` whatever policy is active for it (an evaluation's scratch tenant).
    pub fn with_policy_pin(mut self, tenant: &str, policy: Arc<CompiledPolicy>) -> Engine {
        self.policy_pin = Some(Arc::new((tenant.to_string(), policy)));
        self
    }

    /// Leave every proposal to the workers instead of finishing it in the request's task.
    pub fn with_inline_intake(mut self, on: bool) -> Engine {
        self.inline_intake = on;
        self
    }

    fn provenance(policy: &CompiledPolicy, actor: &str, user: &Option<String>, request_key: &Option<String>) -> Provenance {
        Provenance {
            agent: Some(actor.to_string()),
            user: user.clone(),
            policy_version: Some(policy.version.clone()),
            request_key: request_key.clone(),
            extractor: None,
            extractor_config: None,
        }
    }

    /// Idempotency (CORE-06): the stored response for a repeated key, or an error when the key
    /// was used for a different request. `None` means go ahead.
    pub(crate) async fn replay<T: serde::de::DeserializeOwned>(&self, tenant: &str, key: &Option<String>, request: &impl serde::Serialize) -> anyhow::Result<Option<T>> {
        let Some(key) = key else { return Ok(None) };
        if key.is_empty() || key.len() > 255 || key.chars().any(char::is_control) {
            return Err(error::invalid("request_key must be 1 to 255 characters without control characters"));
        }
        let Some((hash, response)) = self.store.request_get(tenant, key).await? else { return Ok(None) };
        if hash != request_hash(request) {
            return Err(error::conflict(format!("request key '{key}' was already used for a different request")));
        }
        Ok(Some(serde_json::from_value(response)?))
    }

    async fn remember_key(
        &self,
        tenant: &str,
        subject: &str,
        op: &str,
        key: &Option<String>,
        request: &impl serde::Serialize,
        response: &impl serde::Serialize,
    ) -> anyhow::Result<()> {
        if let Some(key) = key {
            self.store.request_put(tenant, key, subject, op, &request_hash(request), &serde_json::to_value(response)?).await?;
        }
        Ok(())
    }

    /// The key of a write that is already queued. Failing to record it does not undo the write,
    /// so it is not an error (which would read as "not accepted"): a retry may then queue the
    /// same content again, and the gate rejects that copy as a near-duplicate of the first.
    pub(crate) async fn accepted_key(&self, tenant: &str, subject: &str, op: &str, key: &Option<String>, request: &impl serde::Serialize, response: &impl serde::Serialize) {
        if let Err(e) = self.remember_key(tenant, subject, op, key, request, response).await {
            metrics::inc("memhouse_request_key_failures_total", &[("op", op)], 1.0);
            tracing::warn!("the {op} was queued but its request key could not be recorded: {e:#}");
        }
    }

    /// Link `subject` to another subject (ACC-06), held in `subject`'s own partition.
    pub async fn link(&self, tenant: Option<String>, subject: &str, linked_subject: &str, link_type: &str, memory_id: Option<Uuid>, actor: &str) -> anyhow::Result<Link> {
        let tenant = self.tenant(&tenant);
        anyhow::ensure!(subject != linked_subject, "a link joins two different subjects");
        let link = Link {
            tenant: tenant.clone(),
            subject: subject.into(),
            linked_subject: linked_subject.into(),
            link_type: link_type.into(),
            memory_id,
            created_by: actor.into(),
            created_at: Utc::now(),
        };
        self.store.link_put(&link).await?;
        self.store.audit(actor, "subject.link", &tenant, Some(subject), memory_id, serde_json::json!({ "linked_subject": linked_subject, "link_type": link_type })).await?;
        Ok(link)
    }

    /// The same engine under another configuration (policy, authenticator and authorizer rebuilt).
    pub fn reconfigure(self, cfg: Config) -> Engine {
        let (chat, intake, pii, inline) = (self.chat.clone(), self.intake.clone(), self.pii.clone(), self.inline_intake);
        let chat_large = self.chat_large.clone();
        let chat_consolidation = self.chat_consolidation.clone();
        let meter = self.meter.clone();
        let policy_layers = self.policy_layers.as_ref().map(|l| l.reconfigured());
        // A classifier built for another `intake.classifier` setting is not kept: the rules
        // stand in until the caller sets the new one with `with_classifier`.
        let classifier: Arc<dyn crate::traits::Classifier> = if cfg.intake.classifier == self.cfg.intake.classifier {
            self.classifier.clone()
        } else {
            // The model classifier is built from the configuration by the server
            // (`memhouse_models::classifier_chat`); core can't build it, so say so.
            if cfg.intake.classifier != crate::config::ClassifierKind::default() {
                tracing::warn!("intake.classifier changed in reconfigure: the rules classify until with_classifier sets the model classifier");
            }
            Arc::new(crate::classify::RuleClassifier)
        };
        let mut e = Engine::new(self.store, self.embedder, self.reranker, cfg).with_chat(chat).with_classifier(classifier).with_intake(intake).with_inline_intake(inline);
        e.pii = pii;
        e.chat_large = chat_large;
        e.chat_consolidation = chat_consolidation;
        e.meter = meter;
        e.policy_layers = policy_layers;
        e
    }

    /// The span of a write: who, which subject, under which policy; the record ids and outcome
    /// are recorded on it as they become known (QUAL-07).
    pub(crate) fn write_span(name: &'static str, policy: &CompiledPolicy, actor: &Option<String>, subject: &Option<String>) -> tracing::Span {
        let principal = actor.clone().unwrap_or_else(|| "api".into());
        let subject = subject.clone().unwrap_or_default();
        let version = &policy.version;
        match name {
            "memhouse.remember" => {
                tracing::info_span!("memhouse.remember", memhouse.principal = %principal, memhouse.subject = %subject, memhouse.policy_version = %version, memhouse.record_ids = tracing::field::Empty, memhouse.status = tracing::field::Empty, otel.status_code = tracing::field::Empty)
            }
            "memhouse.revise" => {
                tracing::info_span!("memhouse.revise", memhouse.principal = %principal, memhouse.policy_version = %version, memhouse.record_ids = tracing::field::Empty, memhouse.status = tracing::field::Empty, otel.status_code = tracing::field::Empty)
            }
            "memhouse.promote" => {
                tracing::info_span!("memhouse.promote", memhouse.principal = %principal, memhouse.policy_version = %version, memhouse.record_ids = tracing::field::Empty, memhouse.status = tracing::field::Empty, otel.status_code = tracing::field::Empty)
            }
            "memhouse.ingest" => {
                tracing::info_span!("memhouse.ingest", memhouse.principal = %principal, memhouse.subject = %subject, memhouse.policy_version = %version, memhouse.record_ids = tracing::field::Empty, memhouse.status = tracing::field::Empty, otel.status_code = tracing::field::Empty)
            }
            _ => {
                tracing::info_span!("memhouse.forget", memhouse.principal = %principal, memhouse.subject = %subject, memhouse.policy_version = %version, memhouse.record_ids = tracing::field::Empty, memhouse.status = tracing::field::Empty, otel.status_code = tracing::field::Empty)
            }
        }
    }

    /// Run an operation in its span and count it, with its outcome, in the metrics and in the
    /// usage meter of its tenant and principal (ECON-01).
    pub(crate) async fn traced<T>(
        &self,
        op: &'static str,
        who: (&str, &Option<String>),
        span: tracing::Span,
        fut: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let start = Instant::now();
        let r = fut.instrument(span.clone()).await;
        let outcome = Self::observed(op, &span, start, &r);
        self.meter_op(start, who.0, who.1.as_deref().unwrap_or("api"), op, outcome);
        r
    }

    /// Record how an operation ended on its span and in the metrics (not in the usage meter).
    /// Returns the outcome's name.
    fn observed<T>(op: &'static str, span: &tracing::Span, start: Instant, r: &anyhow::Result<T>) -> &'static str {
        let outcome = match r {
            Ok(_) => "ok",
            Err(e) => {
                span.record("otel.status_code", "ERROR");
                error::code_of(e).as_str()
            }
        };
        metrics::inc("memhouse_operations_total", &[("op", op), ("outcome", outcome)], 1.0);
        metrics::observe("memhouse_operation_duration_seconds", &[("op", op)], start.elapsed().as_secs_f64());
        outcome
    }

    /// Drop recent recall records that an erasure covers: an explanation holds the query text,
    /// and must not be served from memory after its stored copy is erased. That holds for a
    /// recall still running too: its record is not kept when it ends ([`Recent::keep`]).
    fn forget_recent(&self, tenant: &str, what: Erased) {
        if let Ok(mut q) = self.recent.lock() {
            q.forget(tenant, what);
        }
    }

    /// A recall's record: from memory if it was recent, else from the store. The one in memory
    /// is given only if the store holds no erasure of it: this process sees its own at once
    /// ([`Recent`]), not another one's (GOV-07).
    pub async fn recall_record(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<RecallRecord>> {
        let recent = self.recent.lock().ok().and_then(|q| q.records.iter().find(|r| r.recall_id == id && r.tenant == tenant).cloned());
        match recent {
            Some(r) if self.store.recall_erased(&r).await? => {
                if let Ok(mut q) = self.recent.lock() {
                    q.records.retain(|k| k.recall_id != id);
                }
                Ok(None)
            }
            Some(r) => Ok(Some(r)),
            None => self.store.recall_get(tenant, id).await,
        }
    }

    /// Replace the authorizer the configuration names (tests).
    pub fn with_authorizer(mut self, a: Arc<dyn crate::access::Authorizer>) -> Engine {
        self.authorizer = a;
        self
    }

    /// Replace the authenticator (tests shorten its cache).
    pub fn with_authenticator(mut self, a: crate::identity::Authenticator) -> Engine {
        self.auth = Arc::new(a);
        self
    }

    /// Act as a verified caller: every operation is authorized first.
    pub fn caller(&self, who: crate::identity::Identity) -> crate::caller::Caller {
        crate::caller::Caller { engine: self.now().clone(), who, purpose: None, relationships_at: 0 }
    }

    pub fn with_chat(mut self, chat: Option<Arc<dyn ChatModel>>) -> Engine {
        self.chat = chat;
        self
    }

    /// The large model enrichment escalates to (`enrich.escalate`).
    pub fn with_large_chat(mut self, chat: Option<Arc<dyn ChatModel>>) -> Engine {
        self.chat_large = chat;
        self
    }

    pub(crate) fn tenant(&self, t: &Option<String>) -> String {
        t.clone().unwrap_or_else(|| self.cfg.memory.tenant.clone())
    }

    pub(crate) fn subject(&self, s: &Option<String>) -> String {
        s.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| self.cfg.memory.default_subject.clone())
    }

    /// Embed passages through the content-addressed cache, so re-ingesting the same text is free.
    pub async fn embed_passages(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        self.embed_passages_of(texts, &Origin::Given).await
    }

    /// The same for texts taken from what an erasure may remove meanwhile: asked right before
    /// each request to the model, which may be a remote one. No request begins once it is gone.
    /// (An erasure that ends while one is under way is met by the insert, which checks again.
    /// It is not made to wait: a slow provider must not hold back an erasure.)
    pub(crate) async fn embed_passages_of(&self, texts: &[String], origin: &Origin<'_>) -> anyhow::Result<Vec<Vec<f32>>> {
        let model = self.embedder.id().to_string();
        let prefix = self.cfg.embedding.passage_prefix.clone().unwrap_or_default();
        let inputs: Vec<String> = texts.iter().map(|t| format!("{prefix}{t}")).collect();
        let hashes: Vec<String> = inputs.iter().map(|t| content_hash(t)).collect();
        let mut unique: Vec<String> = hashes.clone();
        unique.sort();
        unique.dedup();
        let cached: HashMap<String, Vec<f32>> = self.store.embed_cache_get(&model, &unique).await?.into_iter().collect();
        let mut missing_idx = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (i, h) in hashes.iter().enumerate() {
            if !cached.contains_key(h) && seen.insert(h.clone()) {
                missing_idx.push(i);
            }
        }
        let mut fresh: HashMap<String, Vec<f32>> = HashMap::new();
        if !missing_idx.is_empty() {
            let batch = self.cfg.embedding.batch_size.max(1) * 4;
            for chunk in missing_idx.chunks(batch) {
                let to_embed: Vec<String> = chunk.iter().map(|&i| inputs[i].clone()).collect();
                let vecs = self.embedder.embed_while(&to_embed, EmbedKind::Passage, &StillThere { engine: self, origin }).await?;
                let items: Vec<(String, Vec<f32>)> = chunk.iter().zip(vecs).map(|(&i, v)| (hashes[i].clone(), v)).collect();
                self.store.embed_cache_put(&model, &items).await?;
                fresh.extend(items);
            }
        }
        Ok(hashes.iter().map(|h| cached.get(h).or_else(|| fresh.get(h)).cloned().unwrap_or_default()).collect())
    }

    /// Whether all of it is still stored (or still queued).
    async fn still_there(&self, origin: &Origin<'_>) -> anyhow::Result<bool> {
        match origin {
            Origin::Given => Ok(true),
            Origin::Rounds(tenant, rounds) => {
                let ids: Vec<Uuid> = rounds.iter().map(|r| r.id).collect();
                let there = self.store.get_many(tenant, &ids).await?;
                Ok(ids.iter().all(|id| there.iter().any(|m| m.id == *id && m.status == MemoryStatus::Committed)))
            }
            Origin::Queued(p) => self.intake.holds(p).await,
        }
    }

    async fn embed_queries(&self, qs: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        let prefix = self.cfg.embedding.query_prefix.clone().unwrap_or_default();
        let texts: Vec<String> = qs.iter().map(|q| format!("{prefix}{q}")).collect();
        let v = self.embedder.embed(&texts, EmbedKind::Query).await?;
        anyhow::ensure!(v.len() == qs.len(), "embedder returned {} vectors for {} queries", v.len(), qs.len());
        Ok(v)
    }

    /// The records of a subject that name a file of the task (`paths`), for [`Self::on_task`].
    async fn task_links(&self, tenant: &str, subject: &str, paths: &[String], statements: &mut usize) -> anyhow::Result<std::collections::HashSet<Uuid>> {
        // In the form references are stored in (`./src//a.rs` is `src/a.rs`).
        let paths: Vec<String> = paths.iter().filter_map(|p| crate::staleness::normalize_path(p)).collect();
        if paths.is_empty() {
            return Ok(Default::default());
        }
        *statements += 1;
        Ok(self.store.code_refs_at(tenant, subject, &paths).await?.into_iter().map(|(id, _)| id).collect())
    }

    /// Whether a procedure matches the task a recall is for (MEM-02).
    fn on_task(&self, req: &RecallRequest, linked: &std::collections::HashSet<Uuid>, m: &Memory) -> bool {
        linked.contains(&m.id) || req.tags.is_some() || self.languages.values().matches_task(&req.query, &format!("{} {}", m.content, m.tags.join(" ")))
    }

    /// The hits of one org subject (TPL-02) by the rules a recall of that subject itself would
    /// apply: a procedure only for a task it matches (MEM-02), and a keyed preference as it
    /// applies to this reader's scope (MEM-04). `oq` is the search that found them: its subject,
    /// and what that subject's decision lets this reader see there.
    async fn org_rules(
        &self,
        policy: &CompiledPolicy,
        req: &RecallRequest,
        oq: &SearchQuery,
        mut hits: Vec<Hit>,
        statements: &mut usize,
        (off_task, overridden): (&mut Vec<ExcludedRecord>, &mut Vec<ExcludedRecord>),
    ) -> anyhow::Result<Vec<Hit>> {
        if req.as_of.is_some() {
            return Ok(hits);
        }
        let procedure = |h: &Hit| h.memory.kind == MemoryKind::Procedural;
        if policy.of(MemoryKind::Procedural).retrieval == crate::policy::Retrieval::TaskMatched && hits.iter().any(procedure) {
            let linked = self.task_links(&oq.tenant, &oq.subject, &req.paths, statements).await?;
            let fetched = hits.len();
            let (keep, dropped): (Vec<Hit>, Vec<Hit>) = hits.into_iter().partition(|h| !procedure(h) || self.on_task(req, &linked, &h.memory));
            hits = keep;
            off_task.extend(dropped.iter().map(|h| off_task_record(h.memory.id)));
            // Their places go to what is ranked below them, as in the subject's own recall.
            if hits.len() < fetched {
                let mut refill = oq.clone();
                refill.limit = oq.limit * TASK_REFILL_FACTOR + TASK_REFILL_MORE;
                refill.per_retriever = refill.per_retriever.max(refill.limit);
                *statements += 1;
                let mut more = self.store.search(&refill).await?;
                let have: std::collections::HashSet<Uuid> = hits.iter().chain(&dropped).map(|h| h.memory.id).collect();
                more.retain(|h| !have.contains(&h.memory.id) && (!procedure(h) || self.on_task(req, &linked, &h.memory)));
                more.truncate(fetched - hits.len());
                hits.extend(more);
            }
        }
        let keyed = |h: &Hit| h.memory.kind == MemoryKind::Preference && h.memory.metadata.get("pref_key").is_some();
        if policy.of(MemoryKind::Preference).retrieval == crate::policy::Retrieval::ScopeOrdered && hits.iter().any(keyed) {
            let reader = crate::preference::Reader { scope: &oq.scope, denied_labels: &oq.denied_labels, shared_agents: &oq.shared_agents, include_stale: oq.include_stale };
            let effective = self.effective_preferences(&oq.tenant, &oq.subject, None, &reader).await?;
            *statements += 1;
            let asked_for = |m: &Memory| {
                req.tags.as_ref().is_none_or(|t| t.iter().any(|x| m.tags.contains(x))) && req.occurred_range().is_none_or(|(a, b)| m.occurred_at.is_some_and(|t| a <= t && t < b))
            };
            crate::preference::apply_overrides(&mut hits, &effective, asked_for, false, overridden);
        }
        Ok(hits)
    }

    /// Store one explicit memory (a fact, preference, procedure, commitment...).
    pub async fn remember(&self, req: RememberRequest) -> anyhow::Result<RememberResult> {
        self.remember_with(req, Entry::Commit).await
    }

    pub(crate) async fn remember_with(&self, mut req: RememberRequest, entry: Entry) -> anyhow::Result<RememberResult> {
        if req.kind == Some(MemoryKind::Commitment) {
            // Which commitment another one replaces, and so when it was promised, is a
            // review's to say (`rephrase`), not a writer's.
            if let Some(o) = req.metadata.as_mut().and_then(|m| m.as_object_mut()) {
                o.remove("rephrased_from");
            }
        }
        self.remember_taking(req, entry, Refs::Own).await
    }

    /// A write that says where its code references come from ([`Refs`]).
    pub(crate) async fn remember_taking(&self, req: RememberRequest, entry: Entry, refs: Refs) -> anyhow::Result<RememberResult> {
        let tenant = self.tenant(&req.tenant);
        let policy = retryable(self.policy_for_actor(&tenant, req.actor.as_deref()).await)?;
        let span = Self::write_span("memhouse.remember", &policy, &req.actor, &req.subject);
        let actor = req.actor.clone();
        retryable(self.traced("remember", (&tenant, &actor), span, self.remember_untraced(req, entry, refs, &policy)).await)
    }

    async fn remember_untraced(&self, req: RememberRequest, entry: Entry, refs: Refs, policy: &CompiledPolicy) -> anyhow::Result<RememberResult> {
        let tenant = self.tenant(&req.tenant);
        let subject = self.subject(&req.subject);
        let actor = req.actor.clone().unwrap_or_else(|| "api".into());
        if let Some(done) = self.replay::<RememberResult>(&tenant, &req.request_key, &req).await? {
            return Ok(done);
        }
        // The storage quota is asked before the gate (ECON-06): a write it refuses stores
        // nothing, so there is nothing to judge. A repeated request has its answer by now.
        self.quota_check(&tenant, &actor, 1, req.content.len() as u64).await?;
        let result = self.remember_once(&req, &tenant, &subject, &actor, (entry, Op::Remember, refs), policy).await?;
        self.accepted_key(&tenant, &subject, "remember", &req.request_key, &req, &result).await;
        Ok(result)
    }

    /// Stages 2 and 3 of a single write (stage 1, authorization, is the caller's): validate,
    /// redact, deduplicate exactly, queue durably, answer `candidate`. With `wait`, also run the
    /// rest of the pipeline and answer with the gate's decision.
    pub(crate) async fn remember_once(
        &self,
        req: &RememberRequest,
        tenant: &str,
        subject: &str,
        actor: &str,
        how: (Entry, Op, Refs),
        policy: &CompiledPolicy,
    ) -> anyhow::Result<RememberResult> {
        let (entry, op, refs) = how;
        let (refs_inherited, refs_from) = match refs {
            Refs::Own => (false, None),
            Refs::Inherited => (true, None),
            Refs::Of(id) => (false, Some(id)),
        };
        let (tenant, subject, actor) = (tenant.to_string(), subject.to_string(), actor.to_string());
        let kind = req.kind.unwrap_or(MemoryKind::Semantic);
        if !policy.allows(kind) {
            return Err(policy.kind_refused(kind));
        }
        let type_policy = policy.of(kind);
        let scope = req.scope.clone().unwrap_or_default();
        if ScopeLevel::NARROWEST_FIRST.iter().any(|l| scope.get(*l).is_some_and(|v| v.trim().is_empty() || v.len() > 200 || v.chars().any(char::is_control))) {
            return Err(error::invalid("a scope value is 1 to 200 characters without control characters"));
        }
        if let Some(st) = &req.structured {
            if st.record_type.trim().is_empty() || !st.attrs.is_object() {
                return Err(error::invalid("structured needs a record_type and an attrs object"));
            }
        }
        // The pipeline adds its own keys to the metadata, so it must be an object.
        if req.metadata.as_ref().is_some_and(|m| !m.is_object()) {
            return Err(error::invalid("metadata must be a JSON object"));
        }
        // Routing input (HYB-01): a JSON record written as content is a structured record.
        let (content, structured) = match (&req.structured, crate::classify::structured_from_content(&req.content)) {
            (None, Some((st, text))) => (text, Some(st)),
            _ => (req.content.clone(), req.structured.clone()),
        };
        // What the limit was checked against: kept with the queued record, as a number.
        let chars = content.chars().count();
        let (content, mut redactions) = self.redact(policy, &content).await?;
        let structured = match structured {
            Some(st) => Some(Structured { attrs: self.redact_attrs(policy, &st.attrs, &mut redactions).await?, record_type: st.record_type }),
            None => None,
        };
        // Metadata is stored with the record, so it is redacted like the content: nothing a
        // detector finds reaches the queue (TR-IN-02).
        let mut metadata = match &req.metadata {
            Some(m) => self.redact_metadata(policy, kind, m, &mut redactions, false).await?,
            None => serde_json::json!({}),
        };
        if kind == MemoryKind::Commitment {
            // A due date or a reference that cannot be read is the writer's to correct; what
            // is the server's in `metadata.commitment` is dropped (TR-TPL-05).
            crate::commitment::check(&metadata)?;
            crate::commitment::clean(&mut metadata);
            if type_policy.commitments.is_some() {
                // A revision would commit by superseding: under the hold a commitment is
                // written anew, and the one before it stays what it was.
                if req.supersedes.is_some() {
                    return Err(error::invalid(
                        "a commitment held until it is fulfilled (types.commitment.hold_until_fulfilled) is not written as a revision: write it anew; an open one that was a mistake is rejected by a reviewer",
                    ));
                }
                // A due date given with the record's structured form counts like one in the metadata.
                let stated = structured.as_ref().and_then(|s| s.attrs.get("due_at")).and_then(|d| d.as_str()).and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok());
                if let Some(due) = stated.filter(|_| metadata.get("commitment").and_then(|c| c.get("due_at")).is_none()) {
                    metadata["commitment"]["due_at"] = serde_json::json!(crate::commitment::stamp(due.with_timezone(&Utc)));
                }
            }
        }
        // Code references as a writer may state them (TPL-04): repository paths in one form,
        // each once; the staleness marks are the server's.
        let code_refs = crate::staleness::written_refs(&req.code_refs)?;
        // The engine's own keys are never taken from a caller: the provenance of a promotion
        // is written by `promote` only, the worker's marks by the worker.
        crate::intake::drop_engine_metadata(&mut metadata, op);
        // The size of the material a fact stands for is counted by enrichment, which does not
        // write through here: the usage report's estimate reads it (ECON-01), so a caller's is
        // not kept. Nor is one a revision inherits: its text is the writer's, not the rounds'.
        if let Some(o) = metadata.as_object_mut() {
            o.remove("source_tokens");
            // The mark of a summary is the consolidation job's to set (MEM-06). Dropped here and
            // not only at the gate: a proposal that is still queued is read with its metadata,
            // and one that is set aside never reaches the gate.
            crate::consolidation::drop_mark(o);
        }
        // Structured records with the same text but other attributes are different records, and
        // so are commitments in the same words about another object or due at another time.
        let mut keyed = match &structured {
            None => format!("{}\u{1f}{}", kind.as_str(), content),
            Some(st) => format!("{}\u{1f}{}\u{1f}{}\u{1f}{}", kind.as_str(), content, st.record_type, st.attrs),
        };
        if kind == MemoryKind::Commitment {
            let due = req.valid_to.filter(|_| type_policy.commitments.is_some());
            if let Some(terms) = crate::commitment::terms(&metadata, due) {
                keyed = format!("{keyed}\u{1f}{terms}");
            }
        }
        let hash = write_hash(keyed, &scope);
        // A signal must reach the gate every time it is seen: the repeat is what commits it.
        // So must a correction (MEM-02), which is promoted by being given again.
        let flag = |k: &str| metadata.get(k).and_then(|v| v.as_bool()) == Some(true);
        let signal = type_policy.gate.holds_signals() && (flag("signal") || flag("correction"));

        if req.supersedes.is_none() && !signal {
            // (A record the worker rejected only because the policy had changed while it was queued
            // is not found: this request passed the policy in force now, so it is written.)
            let existing = self.store.find_by_hash(&tenant, &subject, &hash).await?;
            let stored = match existing {
                Some(id) => self.store.get(&tenant, id).await?,
                None => None,
            };
            // A held correction the gate recognised by its wording counts its repeats too.
            let counted = stored.as_ref().is_some_and(|m| m.status == MemoryStatus::Candidate && m.metadata.get("counted").is_some());
            if let Some(existing) = existing.filter(|_| !counted) {
                let status = stored.as_ref().map(|m| m.status).unwrap_or(MemoryStatus::Committed);
                metrics::inc("memhouse_writes_total", &[("status", "deduplicated")], 1.0);
                // A promotion that lands on an identical record still happened (MEM-05): its
                // sources, kinds and labels join a record that is itself a promotion, and it is
                // audited either way. A record someone wrote independently is left as it is.
                let mut note = "identical memory already stored".to_string();
                if op == Op::Promote {
                    let sources = crate::intake::promoted_from_in(&metadata);
                    let kinds: Vec<String> = metadata["promoted_from_kinds"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(String::from)).collect();
                    let audit = crate::intake::AuditEntry {
                        actor: actor.clone(),
                        action: "memory.promote".into(),
                        subject: Some(subject.clone()),
                        memory_id: Some(existing),
                        detail: serde_json::json!({ "from": metadata["promoted_from"], "from_kinds": metadata["promoted_from_kinds"], "to": kind.as_str(), "status": status.as_str(), "deduplicated": true, "reason": metadata.get("promotion_reason") }),
                    };
                    if self.store.promotion_merge(&tenant, existing, &sources, &kinds, &req.labels, &audit).await? {
                        note = "identical promoted memory already stored; these sources were added to it".into();
                    } else {
                        self.store.audit(&audit.actor, &audit.action, &tenant, audit.subject.as_deref(), audit.memory_id, audit.detail.clone()).await?;
                        note = "identical memory already stored independently of these sources; it was left as it is".into();
                    }
                }
                return Ok(RememberResult { id: existing, status, deduplicated: true, redactions, superseded: None, note: Some(note), statement: None, route: None });
            }
        }

        let now = Utc::now();
        let id = Uuid::now_v7();
        let expires_at = req.expires_at.or_else(|| type_policy.ttl_secs.map(|t| now + chrono::Duration::seconds(t as i64)));
        // Working memory written in a session lives until the session's last write plus the TTL
        // (MEM-01), unless the write set its own expiry.
        let session = scope.session.clone().filter(|_| type_policy.ttl_secs.is_some());
        let follows_session = session.is_some() && req.expires_at.is_none();
        if follows_session {
            metadata["ttl"] = serde_json::json!("session");
        } else if let Some(o) = metadata.as_object_mut() {
            o.remove("ttl");
        }
        let source = req.source.clone().unwrap_or_else(|| actor.clone());
        let mem = Memory {
            id,
            tenant: tenant.clone(),
            subject: subject.clone(),
            kind,
            status: MemoryStatus::Candidate,
            content,
            session_id: None,
            turn_ref: None,
            occurred_at: req.occurred_at.or(Some(now)),
            valid_from: now,
            valid_to: req.valid_to,
            supersedes: req.supersedes,
            labels: req.labels.clone(),
            tags: req.tags.clone(),
            source: source.clone(),
            confidence: 1.0,
            metadata,
            created_at: now,
            expires_at,
            scope,
            provenance: Self::provenance(policy, &actor, &req.user, &req.request_key),
            language: None,
            stale_since: None,
        };
        let proposal = Proposal {
            id,
            tenant: tenant.clone(),
            subject: subject.clone(),
            actor: actor.clone(),
            user: req.user.clone(),
            source,
            op,
            entry,
            records: vec![PendingRecord {
                memory: mem,
                content_hash: hash,
                redactions: redactions.clone(),
                focus: None,
                structured,
                code_refs,
                refs_inherited,
                refs_from,
                chars: Some(chars),
            }],
            session_id: None,
            enqueued_at: now,
        };
        self.enqueue(&proposal).await?;
        let span = tracing::Span::current();
        span.record("memhouse.record_ids", id.to_string().as_str());
        // From here the write is accepted: a failure while waiting answers the candidate (the
        // workers finish it), never an error that would invite a duplicate retry.
        // A session reads its own scratchpad back at once, so its working memory always waits.
        if req.wait || session.is_some() {
            let waited = match self.settle(&tenant, &subject, id, std::time::Duration::from_millis(self.cfg.intake.wait_timeout_ms)).await {
                Ok(_) => self.result_of(&tenant, id, redactions.clone()).await,
                Err(e) => Err(e),
            };
            match waited {
                Ok(r) => {
                    if let Some(s) = &session {
                        self.session_wrote(&tenant, &subject, s, &r, follows_session.then_some(expires_at).flatten(), req.supersedes.is_some()).await;
                    }
                    span.record("memhouse.status", r.status.as_str());
                    return Ok(r);
                }
                Err(e) => tracing::warn!("write {id} is queued; waiting for its gate decision failed: {e:#}"),
            }
        } else {
            self.nudge(&tenant, &subject, id);
        }
        span.record("memhouse.status", "candidate");
        Ok(RememberResult { id, status: MemoryStatus::Candidate, deduplicated: false, redactions, superseded: None, note: None, statement: None, route: None })
    }

    /// Store a conversation as episodic memory, one record per user/assistant round.
    pub async fn ingest(&self, req: IngestRequest) -> anyhow::Result<IngestResult> {
        self.ingest_with(req, Entry::Commit).await
    }

    pub(crate) async fn ingest_with(&self, req: IngestRequest, entry: Entry) -> anyhow::Result<IngestResult> {
        let tenant = self.tenant(&req.tenant);
        let policy = retryable(self.policy_for_actor(&tenant, req.actor.as_deref()).await)?;
        let span = Self::write_span("memhouse.ingest", &policy, &req.actor, &req.subject);
        let actor = req.actor.clone();
        retryable(self.traced("ingest", (&tenant, &actor), span, self.ingest_untraced(req, entry, &policy)).await)
    }

    async fn ingest_untraced(&self, req: IngestRequest, entry: Entry, policy: &CompiledPolicy) -> anyhow::Result<IngestResult> {
        let tenant = self.tenant(&req.tenant);
        let subject = self.subject(&req.subject);
        let actor = req.actor.clone().unwrap_or_else(|| "api".into());
        if let Some(done) = self.replay::<IngestResult>(&tenant, &req.request_key, &req).await? {
            return Ok(done);
        }
        let bytes: usize = req.messages.iter().map(|m| m.content.len()).sum();
        self.quota_check(&tenant, &actor, req.messages.len() as u64, bytes as u64).await?;
        let result = self.ingest_once(&req, &tenant, &subject, &actor, entry, policy).await?;
        self.accepted_key(&tenant, &subject, "ingest", &req.request_key, &req, &result).await;
        Ok(result)
    }

    /// Stages 2 and 3 of a conversation: rounds built, redacted, deduplicated against the
    /// subject's stored rounds, queued as one proposal.
    async fn ingest_once(&self, req: &IngestRequest, tenant: &str, subject: &str, actor: &str, entry: Entry, policy: &CompiledPolicy) -> anyhow::Result<IngestResult> {
        let (tenant, subject, actor) = (tenant.to_string(), subject.to_string(), actor.to_string());
        if !policy.allows(MemoryKind::Episodic) {
            return Err(policy.kind_refused(MemoryKind::Episodic));
        }
        let session = req.session_id.clone().unwrap_or_else(|| Uuid::now_v7().to_string());
        let rounds = if req.per_message {
            req.messages
                .iter()
                .enumerate()
                .map(|(i, m)| Round {
                    text: format!("{}: {}", m.role, own_lines(m)),
                    focus: None,
                    timestamp: m.timestamp,
                    refs: vec![m.id.clone().unwrap_or_else(|| i.to_string())],
                    vector_chars: None,
                    cut_text: (own_lines(m) != m.content.trim()).then(|| format!("{}: {}", m.role, m.content.trim())),
                })
                .collect()
        } else {
            build_rounds(&req.messages, self.cfg.memory.assistant_chars)
        };
        let now = Utc::now();
        let mut out = IngestResult::default();
        /// A round past redaction: its index, stored text, redactions and hash, and how many
        /// characters of the text its vector is made from (when not all).
        struct Gated(usize, String, Vec<String>, String, Option<usize>);
        let mut gated_rounds: Vec<Gated> = vec![];
        for (i, r) in rounds.iter().enumerate() {
            // An empty round is skipped; a detector that fails refuses the whole call, before
            // anything is queued, rather than dropping the round unredacted or unseen.
            let (text, redactions) = match self.redact(policy, truncate_chars(&r.text, policy.policy.write_gate.max_content_chars)).await {
                Ok(v) => v,
                // A round without text is passed over. One the policy refuses (a category set
                // to `reject`) is left out too, and counted: the answer says how many rounds
                // of the conversation were not stored.
                Err(e) if error::code_of(&e) == error::ErrorCode::InvalidRequest => {
                    if !r.text.trim().is_empty() {
                        out.refused += 1;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            // Scoped rounds (an agent-private conversation) are their scope's own records: two
            // agents that ingest the same round each keep theirs.
            // The vector's part of a round with a long reply, redacted as text of its own. If
            // redaction made it differ from the start of the stored text (a match across the
            // cut), the vector is made from the whole text.
            let head_text = r.vector_chars.map(|n| truncate_chars(&r.text, n).trim_end());
            let head = match head_text.filter(|h| h.chars().count() < text.chars().count()) {
                Some(h) => self.redact(policy, h).await.ok().map(|(h, _)| h).filter(|h| text.starts_with(h.as_str())),
                None => None,
            };
            // The deduplication key is made from the round as it was stored before replies
            // were kept whole (G38): every reply cut, redacted as that text was. A round
            // ingested then has this hash, so the same conversation sent again is not stored
            // twice. For a round that ends with its long reply that text is the vector's part.
            let before = match r.cut_text.as_deref() {
                Some(c) if Some(c) == head_text && head.is_some() => head.clone(),
                Some(c) => self.redact(policy, truncate_chars(c, policy.policy.write_gate.max_content_chars)).await.ok().map(|(c, _)| c),
                None => None,
            };
            let hashed = before.as_deref().unwrap_or(text.as_str());
            let h = write_hash(format!("episodic\u{1f}{session}\u{1f}{i}\u{1f}{hashed}"), req.scope.as_ref().unwrap_or(&Scope::default()));
            let vector_chars = head.map(|h| h.chars().count());
            gated_rounds.push(Gated(i, text, redactions, h, vector_chars));
        }
        let existing = self.store.existing_hashes(&tenant, &subject, &gated_rounds.iter().map(|g| g.3.clone()).collect::<Vec<_>>()).await?;
        let source = req.source.clone().unwrap_or_else(|| actor.clone());
        let mut records: Vec<PendingRecord> = Vec::with_capacity(gated_rounds.len());
        for Gated(i, text, redactions, hash, vector_chars) in gated_rounds {
            let r = &rounds[i];
            if existing.contains(&hash) {
                out.deduplicated += 1;
                continue;
            }
            let ts = r.timestamp.or(req.session_time);
            let mut metadata = serde_json::json!({ "round": i, "message_refs": r.refs });
            if let Some(n) = vector_chars {
                metadata["vector_chars"] = serde_json::json!(n);
            }
            if !redactions.is_empty() {
                metadata["redactions"] = serde_json::json!(redactions);
            }
            let focus = match r.focus.as_deref() {
                Some(f) => match self.redact(policy, f).await {
                    Ok((t, _)) => Some(t),
                    Err(e) if error::code_of(&e) == error::ErrorCode::InvalidRequest => None,
                    Err(e) => return Err(e),
                },
                None => None,
            };
            records.push(PendingRecord {
                chars: None,
                memory: Memory {
                    id: Uuid::now_v7(),
                    tenant: tenant.clone(),
                    subject: subject.clone(),
                    kind: MemoryKind::Episodic,
                    status: MemoryStatus::Candidate,
                    content: text,
                    session_id: Some(session.clone()),
                    turn_ref: Some(r.refs.join(",")),
                    occurred_at: ts,
                    valid_from: ts.unwrap_or(now),
                    valid_to: None,
                    supersedes: None,
                    labels: req.labels.clone(),
                    tags: vec![],
                    source: source.clone(),
                    confidence: 1.0,
                    metadata,
                    created_at: now,
                    expires_at: None,
                    scope: req.scope.clone().unwrap_or_default(),
                    provenance: Self::provenance(policy, &actor, &req.user, &req.request_key),
                    language: None,
                    stale_since: None,
                },
                content_hash: hash,
                redactions,
                focus,
                structured: None,
                code_refs: vec![],
                refs_inherited: false,
                refs_from: None,
            });
        }
        if records.is_empty() {
            return Ok(out);
        }
        out.ids = records.iter().map(|r| r.memory.id).collect();
        let proposal = Proposal {
            id: out.ids[0],
            tenant: tenant.clone(),
            subject: subject.clone(),
            actor: actor.clone(),
            user: req.user.clone(),
            source,
            op: Op::Ingest,
            entry,
            records,
            session_id: Some(session.clone()),
            enqueued_at: now,
        };
        self.enqueue(&proposal).await?;
        let span = tracing::Span::current();
        span.record("memhouse.record_ids", out.ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",").as_str());
        // Accepted from here: a failure while waiting answers `queued`, not an error.
        let waited = if req.wait {
            match self.settle(&tenant, &subject, proposal.id, std::time::Duration::from_millis(self.cfg.intake.wait_timeout_ms)).await {
                Ok(_) => self.store.get_many(&tenant, &out.ids).await.map(Some),
                Err(e) => Err(e),
            }
        } else {
            self.nudge(&tenant, &subject, proposal.id);
            Ok(None)
        };
        match waited {
            Ok(Some(stored)) => {
                out.queued = stored.len() < out.ids.len();
                out.quarantined = stored.iter().filter(|m| m.status == MemoryStatus::Quarantined).count();
                out.stored = stored.len() - out.quarantined;
            }
            other => {
                if let Err(e) = other {
                    tracing::warn!("ingest {} is queued; waiting for the pipeline failed: {e:#}", proposal.id);
                }
                // While queued, `stored` counts the rounds accepted (the 1.x meaning of the field).
                out.queued = true;
                out.stored = out.ids.len();
            }
        }
        span.record("memhouse.status", format!("{} stored, {} quarantined{}", out.stored, out.quarantined, if out.queued { ", queued" } else { "" }).as_str());
        Ok(out)
    }

    /// Hybrid recall: keyword (BM25) + exact per-subject vector search fused by RRF in one SQL
    /// statement for all probes (PERF-02). Query analysis adds a time-window probe for dated questions; probes
    /// are fused by weighted RRF, then optional cross-encoder reranking, recency weighting and
    /// token-budget packing.
    pub async fn recall(&self, req: RecallRequest) -> anyhow::Result<RecallResult> {
        let ctx = RecallContext {
            principal: req.actor.clone().unwrap_or_else(|| "api".into()),
            user: None,
            denied_labels: self.cfg.governance.denied_labels.clone(),
            authorizer: "operator".into(),
            purpose: None,
            relationships: vec![],
            shared_agents: vec![],
            org: None,
        };
        self.recall_with(req, ctx).await
    }

    /// Recall with the labels a caller may not read filtered inside the statement (TR-RQ-03),
    /// traced (QUAL-07), measured, and recorded for its explanation (GOV-04).
    pub(crate) async fn recall_with(&self, req: RecallRequest, ctx: RecallContext) -> anyhow::Result<RecallResult> {
        let e = self.now();
        let asked = Asked { t0: Instant::now(), at: Utc::now() };
        // PERF-07: retrieval that fails or overruns its budget answers empty and flagged. There
        // is one budget, however many times the recall is done.
        let budget = self.cfg.memory.recall_timeout_ms;
        let mut deadline = (budget > 0).then(|| tokio::time::Instant::now() + std::time::Duration::from_millis(budget));
        // Boxed: a recall is a large future, and this one would hold three of them.
        if e.handover.is_none() {
            let done = Box::pin(e.recall_here(req, ctx, &mut deadline)).await;
            return e.recall_given(done, asked, deadline).await;
        }
        // A model is waiting to take over: if the database moved to it while this recall ran,
        // or just before, what was compared may be vectors of two models (see `handover`). That
        // answer is not given, so nothing is counted or recorded of it.
        let done = Box::pin(e.recall_here(req.clone(), ctx.clone(), &mut deadline)).await;
        // Not known is a failure inside, whatever the database says of it: the recall degrades.
        let next = async { e.handed_over().await.map_err(|err| error::unavailable(format!("which embedding model the database holds could not be read: {err:#}"))) };
        match within(deadline, next).await {
            Ok(None) => e.recall_given(done, asked, deadline).await,
            Ok(Some(next)) => {
                let done = Box::pin(next.recall_here(req, ctx, &mut deadline)).await;
                next.recall_given(done, asked, deadline).await
            }
            Err(err) => e.recall_given(RecallDone { result: Err(err), record: None, numbers: None, audit: None, ..done }, asked, deadline).await,
        }
    }

    /// The end of a recall whose answer is the one given: its audit event where the policy asks
    /// for one, then its counts and its explanation. These are dated by when the recall was
    /// asked, not by its last attempt: an erasure since then covers them.
    async fn recall_given(&self, done: RecallDone, asked: Asked, deadline: Option<tokio::time::Instant>) -> anyhow::Result<RecallResult> {
        let RecallDone { mut result, span, tenant, principal, record, numbers, audit } = done;
        if self.preview {
            // The failure itself, not an empty answer: the two policies are compared.
            return result;
        }
        let Asked { t0, at } = asked;
        if let Some((actor, subject, detail)) = audit {
            // Inside the recall's deadline too: an audit that can't be written in time degrades
            // the answer to empty rather than returning unaudited reads late.
            let written = within(deadline, self.store.audit(&actor, "memory.recall", &tenant, Some(&subject), None, detail)).instrument(span.clone()).await;
            if let Err(e) = written {
                result = Err(e);
            }
        }
        let answered = result.is_ok();
        let result = match result {
            Err(e) if degradable(&e) => {
                span.record("otel.status_code", "ERROR");
                degraded(e, t0, "recall")
            }
            r => r,
        };
        let outcome = match &result {
            Ok(_) => "ok",
            Err(e) => {
                span.record("otel.status_code", "ERROR");
                error::code_of(e).as_str()
            }
        };
        metrics::inc("memhouse_operations_total", &[("op", "recall"), ("outcome", outcome)], 1.0);
        metrics::observe("memhouse_operation_duration_seconds", &[("op", "recall")], t0.elapsed().as_secs_f64());
        self.meter_op(t0, &tenant, &principal, "recall", outcome);
        if answered {
            if let Some(n) = numbers {
                self.meter_recall(t0, &tenant, &principal, n);
            }
            if let Some(record) = record {
                self.keep_explanation(RecallRecord { at, ..record }, t0);
            }
        }
        result.map(|r| RecallResult { took_ms: t0.elapsed().as_secs_f64() * 1000.0, ..r })
    }

    /// Keep a recall's record for its explanation (GOV-04): in memory now, and in the store off
    /// the request path. `began` is when the recall was asked: one that an erasure has overtaken
    /// since leaves no explanation.
    fn keep_explanation(&self, record: RecallRecord, began: Instant) {
        let s = &record.stages;
        for (stage, ms) in [("embed", s.embed_ms), ("search", s.search_ms), ("rerank", s.rerank_ms), ("total", s.total_ms)] {
            metrics::observe("memhouse_recall_stage_duration_seconds", &[("stage", stage)], ms / 1000.0);
        }
        metrics::observe("memhouse_recall_statements", &[], s.statements as f64);
        if !self.recent.lock().is_ok_and(|mut q| q.keep(record.clone(), began)) {
            return;
        }
        let store = self.store.clone();
        tokio::spawn(async move {
            if let Err(e) = store.recall_put(&record).await {
                tracing::warn!("recall explanation {} not stored: {e:#}", record.recall_id);
            }
        });
    }

    /// One attempt at a recall, with nothing counted, audited or recorded yet: that is done of
    /// the attempt whose answer is given ([`Engine::recall_given`]).
    async fn recall_here(&self, req: RecallRequest, mut ctx: RecallContext, deadline: &mut Option<tokio::time::Instant>) -> RecallDone {
        let recall_id = Uuid::now_v7();
        let (tenant, principal) = (self.tenant(&req.tenant), ctx.principal.clone());
        let done = |result, span| RecallDone { result, span, tenant: tenant.clone(), principal: principal.clone(), record: None, numbers: None, audit: None };
        // Resolved before the span opens: a refresh read is not part of the recall's statement.
        let policy = match within(*deadline, self.policy_for_actor(&tenant, req.actor.as_deref())).await {
            Ok(p) => p,
            Err(e) => return done(Err(e), tracing::Span::none()),
        };
        ctx.denied_labels = with_policy_labels(&ctx.denied_labels, &policy);
        let span = tracing::info_span!(
            "memhouse.recall",
            memhouse.recall_id = %recall_id,
            memhouse.principal = %ctx.principal,
            memhouse.policy_version = %policy.version,
            memhouse.subject = tracing::field::Empty,
            memhouse.returned = tracing::field::Empty,
            memhouse.record_ids = tracing::field::Empty,
            memhouse.rerank_skipped = tracing::field::Empty,
            db.statements = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        match self.recall_inner(req, ctx, recall_id, &policy, deadline).instrument(span.clone()).await {
            Ok((r, numbers, record, audit)) => RecallDone { record, numbers, audit, ..done(Ok(r), span) },
            Err(e) => done(Err(e), span),
        }
    }

    async fn recall_inner(
        &self,
        req: RecallRequest,
        ctx: RecallContext,
        recall_id: Uuid,
        policy: &CompiledPolicy,
        deadline: &mut Option<tokio::time::Instant>,
    ) -> anyhow::Result<(RecallResult, Option<crate::economics::RecallNumbers>, Option<RecallRecord>, Option<ReadAudit>)> {
        let rank = &policy.policy.ranking;
        let denied_labels = ctx.denied_labels.clone();
        let start = Instant::now();
        // The time the recall is dated by: taken before anything of the subject is read.
        let started_at = Utc::now();
        let tenant = self.tenant(&req.tenant);
        let subject = self.subject(&req.subject);
        let mode = req.mode.unwrap_or_default();
        let use_rerank = req.rerank.unwrap_or(self.cfg.rerank.enabled) && self.reranker.is_some();
        let now = req.reference_time.or(req.as_of).unwrap_or_else(Utc::now);
        let scope = req.scope.clone().unwrap_or_default();
        // A range the caller gives is a filter on every probe, inside the statement; the windows
        // read from the question are only a boost, and add nothing once the range is known.
        let range = req.occurred_range();
        anyhow::ensure!(req.occurred_from.zip(req.occurred_to).is_none_or(|(a, b)| a < b), error::invalid("occurred_from must be before occurred_to"));
        // For what a recall adds beside its search: working notes, preferences, commitments.
        let in_range = |m: &Memory| range.is_none_or(|(a, b)| m.occurred_at.is_some_and(|t| a <= t && t < b));
        // MEM-01: inside a session, the session's working memory comes first, from the session
        // cache. A recall of working memory alone is answered from it entirely (PERF-05).
        let session_first = scope.session.clone().filter(|s| {
            s != crate::access::NOBODY
                && policy.of(MemoryKind::Working).retrieval == crate::policy::Retrieval::SessionCache
                && req.as_of.is_none()
                && req.kinds.as_ref().is_none_or(|k| k.contains(&MemoryKind::Working))
        });
        let working_only = session_first.is_some() && req.kinds.as_deref() == Some(&[MemoryKind::Working]) && req.exact.is_none();
        let analyzed = req.analyze.unwrap_or(rank.query_analysis);
        // The question's language, among those the tenant reads (G36).
        let lang = (!working_only && analyzed).then(|| self.languages.detect(&req.query, policy.policy.languages.as_deref()));
        // A count or a list needs every instance, so it gets more of the best-ranked memories
        // than another question (`ranking.list_extra`). A caller that names `k` gets that many.
        let list_extra = lang.as_ref().filter(|l| rank.list_extra > 0 && query::asks_for_list(&l.pack, &req.query)).map_or(0, |_| rank.list_extra);
        let k = req.k.unwrap_or(rank.default_k.saturating_add(list_extra)).clamp(1, 200);
        // One more probe over the facts about what the question asks for (G26). A caller that filters
        // by tags has said which: the probe would widen that.
        let about: Vec<String> = match &lang {
            Some(l) if self.cfg.memory.category_weight > 0.0 && req.tags.is_none() => query::categories(&l.pack, &req.query).iter().map(|c| crate::category::tag(c)).collect(),
            _ => vec![],
        };
        let plan = if let Some(lang) = lang {
            let mut p = query::analyze_detected(&lang, &req.query, now);
            // A probe with no weight is not run at all.
            if rank.window_weight <= 0.0 || range.is_some() {
                p.windows.clear();
            }
            if rank.subquery_weight <= 0.0 {
                p.subqueries.clear();
            }
            // Identifiers in the question ("order A-1001") get an exact structured probe (HYB-03).
            p.exact = query::identifiers(&lang.pack, &req.query);
            Some(p).filter(|p| !p.windows.is_empty() || !p.subqueries.is_empty() || !p.exact.is_empty())
        } else {
            None
        };
        let subqueries: &[String] = plan.as_ref().map(|p| p.subqueries.as_slice()).unwrap_or(&[]);
        // The session's working memory is read while the query is embedded, so a cache miss adds
        // no latency either.
        let embed = async {
            if mode == RetrievalMode::Keyword || working_only {
                Ok(vec![None; 1 + subqueries.len()])
            } else {
                let texts: Vec<String> = std::iter::once(&req.query).chain(subqueries).cloned().collect();
                let v = within(*deadline, self.embed_queries(&texts).instrument(tracing::info_span!("recall.embed", texts = texts.len()))).await?;
                Ok::<_, anyhow::Error>(v.into_iter().map(Some).collect::<Vec<_>>())
            }
        };
        let load = async {
            match &session_first {
                Some(s) => {
                    // A recall of working memory alone that asks for more than the cache keeps
                    // per session reads the store, so no note is out of its reach.
                    let more = (working_only && k > self.working.max_items()).then_some(k);
                    within(*deadline, self.session_working(&tenant, &subject, s, more).instrument(tracing::info_span!("recall.working"))).await.map(Some)
                }
                None => Ok(None),
            }
        };
        let (embeddings, working) = tokio::join!(embed, load);
        let (mut embeddings, working) = (embeddings?, working?);
        let embed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let now_valid = req.as_of.unwrap_or_else(Utc::now);
        // TPL-04: a memory about a file that changed since is left out until it is revalidated.
        // A recall of the past (`as_of`) asks what was known then, so it is not filtered.
        let include_stale = req.include_stale || req.as_of.is_some();
        // The cache is per session, not per reader: every access rule is applied here.
        let (mut session_hits, session_statements) = match working {
            Some((items, loaded, full)) => {
                let visible = |m: &Memory| {
                    m.status == MemoryStatus::Committed
                        && !m.labels.iter().any(|l| denied_labels.contains(l))
                        && scope.sees(&m.scope, m.kind, &ctx.shared_agents)
                        && m.valid_from <= now_valid
                        && m.valid_to.is_none_or(|t| t > now_valid)
                        && req.tags.as_ref().is_none_or(|t| t.iter().any(|x| m.tags.contains(x)))
                        && (include_stale || m.stale_since.is_none())
                        && in_range(m)
                };
                let mut mine: Vec<Memory> = items.into_iter().filter(visible).collect();
                let mut statements = usize::from(loaded);
                // What was read holds the session's newest notes, whoever wrote them and whether
                // or not they are still live. If it was cut at its limit and too few of them are
                // this reader's to give, older ones may lie beyond it: read the session with the
                // reader's scope, grants, labels, tags, validity and expiry in the statement.
                let want = if working_only { k } else { (k / 2).max(1) };
                if full && mine.len() < want {
                    if let Some(s) = &session_first {
                        let q = ListQuery {
                            tenant: tenant.clone(),
                            subject: Some(subject.clone()),
                            kinds: Some(vec![MemoryKind::Working]),
                            limit: want,
                            denied_labels: denied_labels.clone(),
                            scope: scope.clone(),
                            shared_agents: ctx.shared_agents.clone(),
                            session: Some(s.clone()),
                            tags: req.tags.clone(),
                            live_at: Some(now_valid),
                            // Stale notes are left out by the statement too, or the newest
                            // of them would use up its limit (TPL-04).
                            fresh_only: !include_stale,
                            occurred: range,
                            ..Default::default()
                        };
                        // Every filter is in the statement, before its limit: however many
                        // newer notes don't count, the newest that do are the ones returned.
                        mine = within(*deadline, self.store.list(&q)).await?.into_iter().filter(visible).collect();
                        statements += 1;
                    }
                }
                (mine, statements)
            }
            None => (vec![], 0),
        };
        let fused_limit = if use_rerank { self.cfg.rerank.candidates.max(k) } else { k };
        let rerank_n = self.cfg.rerank.candidates.max(1);
        // Near-duplicate removal (ECON-03) frees places; the candidates ranked just below the
        // ones a recall without it would consider are fetched in the same statement to fill them.
        let fetch_limit = if rank.dedup { fused_limit + k.clamp(5, 20) } else { fused_limit };
        let q = SearchQuery {
            tenant: tenant.clone(),
            subject: subject.clone(),
            text: req.query.clone(),
            embedding: embeddings[0].take(),
            kinds: req.kinds.clone(),
            tags: req.tags.clone(),
            denied_labels,
            as_of: req.as_of,
            valid_at: now_valid,
            mode,
            // Each retriever returns at least what is fetched, or the reserve would be empty
            // whenever `candidates` is no larger than k.
            per_retriever: rank.candidates.max(fetch_limit),
            limit: fetch_limit,
            rrf_k: rank.rrf_k,
            keyword_weight: rank.keyword_weight,
            vector_weight: rank.vector_weight,
            windows: range.into_iter().collect(),
            scope: scope.clone(),
            include_candidates: req.include_candidates,
            shared_agents: ctx.shared_agents.clone(),
            // The vectors are read for near-duplicate removal, and for the answer context,
            // which marks the earlier of two statements by them (`pack::earlier_statements`)
            // whether duplicates are removed or not.
            with_vectors: rank.dedup || req.render_format == Some(RenderFormat::Context),
            include_stale,
            terms: false,
            current_only: false,
        };
        // Extra probes: the same query inside the time windows it mentions, and one per sub-query.
        let mut probes: Vec<(SearchQuery, f32)> = vec![];
        if let Some(p) = &plan {
            if !p.windows.is_empty() {
                let mut w = q.clone();
                w.windows = p.windows.iter().map(|w| (w.start, w.end)).collect();
                // The reserve comes from the main probe alone.
                w.limit = fused_limit;
                probes.push((w, rank.window_weight));
            }
            for (sq, emb) in p.subqueries.iter().zip(embeddings.into_iter().skip(1)) {
                let mut s = q.clone();
                s.text = sq.clone();
                s.embedding = emb;
                s.limit = fused_limit;
                probes.push((s, rank.subquery_weight));
            }
        }
        // After the windows, whose probe is the first one where there is any (the fusion below).
        if !about.is_empty() {
            let mut a = q.clone();
            a.tags = Some(about);
            a.limit = fused_limit;
            probes.push((a, self.cfg.memory.category_weight));
        }
        // TPL-02, the org partition: the same query in each subject of the organisation's
        // knowledge this reader may recall, in the same statement as the other probes. The
        // labels, the kinds, the scope and the grants are that subject's decision on what was
        // asked for; the recall's tags and validity narrow it further.
        let org_reads: Vec<OrgRead> = if working_only {
            vec![]
        } else {
            let named = &policy.policy.recall.org_subjects;
            let readable: Vec<OrgRead> = match &ctx.org {
                None => named
                    .iter()
                    .map(|o| OrgRead {
                        subject: o.clone(),
                        denied_labels: ctx.denied_labels.clone(),
                        kinds: q.kinds.clone(),
                        scope: scope.clone(),
                        shared_agents: ctx.shared_agents.clone(),
                    })
                    .collect(),
                Some(allowed) => allowed.iter().filter(|o| named.contains(&o.subject)).cloned().collect(),
            };
            readable.into_iter().filter(|o| o.subject != subject).collect()
        };
        // MEM-03: the terms the question names, of the subject and of the organisation's
        // knowledge, by exact match of their names: one more probe each in the same statement.
        // Part of question analysis; attributes asked for explicitly decide alone.
        let term_places = crate::terms::places(k);
        let named_terms = if term_places == 0 || working_only || !analyzed || req.exact.is_some() || policy.of(MemoryKind::Taxonomic).retrieval != crate::policy::Retrieval::Exact {
            String::new()
        } else {
            crate::terms::haystack(&req.query)
        };
        let org_queries: Vec<SearchQuery> = org_reads
            .iter()
            .filter_map(|o| {
                let mut oq = q.clone();
                oq.subject = o.subject.clone();
                oq.denied_labels = o.denied_labels.clone();
                oq.scope = o.scope.clone();
                oq.shared_agents = o.shared_agents.clone();
                oq.kinds = o.kinds.clone();
                if oq.kinds.as_ref().is_some_and(|k| k.is_empty()) {
                    // No kind both asked for and allowed is nothing to read, not every kind.
                    return None;
                }
                // A term the question names may be among them, and has or loses its place elsewhere.
                oq.limit = org_places(k) + if named_terms.is_empty() { 0 } else { term_places };
                oq.per_retriever = oq.per_retriever.max(oq.limit);
                // Held plans and proposals of the org subject are not the customer's to see.
                oq.include_candidates = false;
                // Nor are its replaced versions, which must not take the place of one in use.
                oq.current_only = true;
                oq.with_vectors = false;
                Some(oq)
            })
            .collect();
        let term_queries: Vec<(bool, SearchQuery)> = std::iter::once((false, &q))
            .chain(org_queries.iter().map(|o| (true, o)))
            .filter(|(_, o)| !named_terms.is_empty() && o.kinds.as_ref().is_none_or(|k| k.contains(&MemoryKind::Taxonomic)))
            .map(|(org, o)| (org, crate::terms::probe(o, &named_terms)))
            .collect();
        let t_search = Instant::now();
        let n_probes = 1 + probes.len() + org_queries.len() + term_queries.len();
        let statements = if working_only { 0 } else { self.store.statements_per_recall(n_probes) };
        let all: Vec<SearchQuery> =
            std::iter::once(q.clone()).chain(probes.iter().map(|(p, _)| p.clone())).chain(org_queries.iter().cloned()).chain(term_queries.iter().map(|(_, t)| t.clone())).collect();
        let mut lists = if working_only {
            vec![vec![]]
        } else {
            within(*deadline, self.store.search_many(&all).instrument(tracing::info_span!("recall.search", probes = n_probes, db.statements = statements))).await?
        };
        let term_lists = if term_queries.is_empty() { vec![] } else { lists.split_off(lists.len().saturating_sub(term_queries.len())) };
        let term_hits = crate::terms::best(term_queries.iter().map(|(org, _)| *org).zip(term_lists).collect(), &named_terms, term_places);
        // The org subjects' lists are kept apart: they are added after the subject's own
        // hits are ranked, and never fused with them.
        let org_lists: Vec<Vec<Hit>> = if org_queries.is_empty() { vec![] } else { lists.split_off(lists.len().saturating_sub(org_queries.len())) };
        // The exact probe (HYB-02/03): structured records matched on the request's attributes or
        // on identifiers in the question, never by similarity.
        let exact_values: Vec<String> = plan.as_ref().map(|p| p.exact.clone()).unwrap_or_default();
        let mut exact_statements = 0;
        let mut exact_hits = if req.exact.is_some() || !exact_values.is_empty() {
            let (rt, attrs) = match &req.exact {
                Some(x) => (x.record_type.as_deref(), Some(&x.attrs).filter(|a| a.as_object().is_some_and(|o| !o.is_empty()))),
                None => (None, None),
            };
            let mut xq = q.clone();
            xq.limit = k;
            // Attributes asked for explicitly decide alone. A type alone narrows the identifiers
            // in the question: those matches first, then the type's other records.
            let (values, fallback) = match &req.exact {
                Some(_) if attrs.is_some() => (vec![], false),
                Some(_) => (exact_values, true),
                None => (exact_values, false),
            };
            let mut found = within(*deadline, self.store.structured_lookup(&xq, rt, attrs, &values).instrument(tracing::info_span!("recall.exact"))).await?;
            if fallback && !values.is_empty() && found.len() < k {
                let more = within(*deadline, self.store.structured_lookup(&xq, rt, None, &[]).instrument(tracing::info_span!("recall.exact"))).await?;
                let seen: std::collections::HashSet<Uuid> = found.iter().map(|h| h.memory.id).collect();
                found.extend(more.into_iter().filter(|h| !seen.contains(&h.memory.id)));
                found.truncate(k);
            }
            exact_statements += 1 + usize::from(fallback && !values.is_empty());
            found
        } else {
            vec![]
        };
        // Records asked for by their identifier come before the terms.
        let have: std::collections::HashSet<Uuid> = exact_hits.iter().map(|h| h.memory.id).collect();
        exact_hits.extend(term_hits.into_iter().filter(|h| !have.contains(&h.memory.id)));
        let mut statements = statements + exact_statements + session_statements;
        // Each probe's list as a recall without the reserve would see it; what lies below is
        // the main list's reserve, which only fills places freed by duplicates.
        let mut reserve: Vec<Hit> = vec![];
        for (i, l) in lists.iter_mut().enumerate() {
            if l.len() > fused_limit {
                let tail = l.split_off(fused_limit);
                if i == 0 {
                    reserve = tail;
                }
            }
        }
        let mut hits = if probes.is_empty() {
            lists.pop().unwrap_or_default()
        } else {
            let rest = lists.split_off(1);
            let main = lists.pop().unwrap_or_default();
            let (top, top_w) = (rank.window_top, rank.window_top_weight);
            let bonus = (top > 0 && top_w > 0.0 && plan.as_ref().is_some_and(|p| !p.windows.is_empty())).then(|| (rest[0].iter().take(top).cloned().collect::<Vec<Hit>>(), top_w));
            let lists: Vec<(Vec<Hit>, f32)> = std::iter::once((main, 1.0)).chain(rest.into_iter().zip(probes.iter().map(|(_, w)| *w))).chain(bonus).collect();
            fuse(lists, rank.rrf_k, fused_limit)
        };
        let search_ms = t_search.elapsed().as_secs_f64() * 1000.0;
        let t_rerank = Instant::now();
        let candidates = hits.len();

        // Set when reranking was asked for and left out: the fused order is the answer then.
        let mut rerank_skipped: Option<&'static str> = None;
        // Set when the reranker scored the hits: with none or one there is nothing to order,
        // and it is not called.
        let mut reranked = false;
        if use_rerank && hits.len() > 1 {
            // Re-score only the head of the fused list; the tail keeps its fused order below it.
            let rr = self.reranker.as_ref().unwrap();
            let n = hits.len().min(rerank_n);
            let docs: Vec<String> = hits[..n].iter().map(|h| h.memory.content.clone()).collect();
            // Reranking has a budget of its own (`[rerank] timeout_ms`), not what retrieval
            // left of its deadline: a cross-encoder on a CPU takes seconds, retrieval
            // milliseconds, and under one deadline every reranked recall came back empty (G38).
            // Out of time or failed, the recall keeps what retrieval found (PERF-07).
            let budget = self.cfg.rerank.timeout_ms;
            let run = rr.rerank(&req.query, &docs).instrument(tracing::info_span!("recall.rerank", docs = n));
            let scores = if budget == 0 {
                run.await.map_err(|e| (e, "failed"))
            } else {
                match tokio::time::timeout(std::time::Duration::from_millis(budget), run).await {
                    Ok(r) => r.map_err(|e| (e, "failed")),
                    Err(_) => Err((anyhow::anyhow!("reranking took longer than rerank.timeout_ms"), "deadline")),
                }
            };
            match scores {
                Ok(scores) if scores.len() == n => {
                    // Blend the cross-encoder with the fused rank so a good keyword/vector agreement still counts.
                    for (i, (h, s)) in hits[..n].iter_mut().zip(scores).enumerate() {
                        let fused_prior = 1.0 - i as f32 / n as f32;
                        h.rerank_score = Some(s);
                        h.score = 2.0 + sigmoid(s) + self.cfg.rerank.fused_weight * fused_prior;
                    }
                    hits[..n].sort_by(|a, b| b.score.total_cmp(&a.score));
                    reranked = true;
                }
                other => {
                    let (e, why) = other.map(|s| (anyhow::anyhow!("the reranker scored {} of {n} documents", s.len()), "failed")).unwrap_or_else(|e| e);
                    tracing::warn!("rerank skipped ({why}), fused results returned: {e:#}");
                    if !self.preview {
                        metrics::inc("memhouse_rerank_skipped_total", &[("reason", why)], 1.0);
                    }
                    tracing::Span::current().record("memhouse.rerank_skipped", why);
                    rerank_skipped = Some(why);
                }
            }
            // The steps below are retrieval again: they get what retrieval had left.
            *deadline = deadline.map(|d| d + t_rerank.elapsed());
        }

        // HYB-05: the final score combines relevance, recency, confidence and validity with
        // the compiled policy's weights. Recency is measured from the recall's own time.
        let present = Utc::now();
        crate::pack::score(&mut hits, rank, req.as_of.unwrap_or(present), present);

        // MEM-02, task-matched retrieval: a procedure is returned only for a task it matches
        // (`task_matches`). Similarity alone never brings one in: the vector retriever always
        // has a nearest record, however unrelated.
        let mut off_task: Vec<ExcludedRecord> = vec![];
        let procedure = |h: &Hit| h.memory.kind == MemoryKind::Procedural && h.memory.status == MemoryStatus::Committed;
        if policy.of(MemoryKind::Procedural).retrieval == crate::policy::Retrieval::TaskMatched && req.as_of.is_none() && hits.iter().chain(&reserve).any(procedure) {
            let linked = within(*deadline, self.task_links(&tenant, &subject, &req.paths, &mut statements).instrument(tracing::info_span!("recall.task"))).await?;
            let on_task = |m: &Memory| self.on_task(&req, &linked, m);
            let fetched = hits.len();
            hits.retain(|h| {
                let keep = !procedure(h) || on_task(&h.memory);
                if !keep {
                    off_task.push(off_task_record(h.memory.id));
                }
                keep
            });
            reserve.retain(|h| !procedure(h) || on_task(&h.memory));
            // The places the procedures took are filled from what is ranked below them: the
            // same search, further down, with the procedures in it held to the same test. So
            // a procedure that does not match never costs the caller a memory that does, or
            // a procedure that does (k = 1 would otherwise return nothing).
            if hits.len() < fetched && !working_only {
                let mut refill = q.clone();
                refill.limit = fused_limit * TASK_REFILL_FACTOR + TASK_REFILL_MORE;
                // Each retriever as far as the refill looks: with `ranking.candidates = 1` it
                // would otherwise return the one record that was just dropped.
                refill.per_retriever = refill.per_retriever.max(refill.limit);
                let mut more = within(*deadline, self.store.search(&refill).instrument(tracing::info_span!("recall.task_refill"))).await?;
                statements += 1;
                let have: std::collections::HashSet<Uuid> = hits.iter().chain(&reserve).map(|h| h.memory.id).chain(off_task.iter().map(|x| x.id)).collect();
                more.retain(|h| !have.contains(&h.memory.id) && (!procedure(h) || on_task(&h.memory)));
                more.truncate(fetched - hits.len());
                crate::pack::score(&mut more, rank, req.as_of.unwrap_or(present), present);
                hits.extend(more);
                // Among themselves in rank order, as every list is; a reranked head keeps its
                // place, since its scores are on a higher scale.
                hits.sort_by(|a, b| b.score.total_cmp(&a.score));
            }
        }

        if !exact_hits.is_empty() {
            let top = hits.first().map(|h| h.score).unwrap_or(0.0);
            let ids: std::collections::HashSet<Uuid> = exact_hits.iter().map(|h| h.memory.id).collect();
            // The exact lookup reads no vectors. A hit it replaces keeps the vector the search
            // read (in the list or in its reserve, which is dropped for these ids below):
            // near-duplicate removal and the answer context's marks compare by it.
            let mut vectors: HashMap<Uuid, Vec<f32>> =
                hits.iter().chain(&reserve).filter(|h| ids.contains(&h.memory.id)).filter_map(|h| Some((h.memory.id, h.embedding.clone()?))).collect();
            hits.retain(|h| !ids.contains(&h.memory.id));
            let n = exact_hits.len();
            let exact: Vec<Hit> = exact_hits
                .into_iter()
                .enumerate()
                .map(|(i, mut h)| {
                    h.exact = true;
                    h.embedding = h.embedding.take().or_else(|| vectors.remove(&h.memory.id));
                    h.score = top + 1.0 + (n - i) as f32;
                    h
                })
                .collect();
            hits.splice(0..0, exact);
        }
        // Scope-ordered lookup (MEM-04): a preference that is also set at a narrower scope the
        // reader is in gives way to that one. Only recalls that hit a keyed preference pay for it.
        let mut overridden: Vec<ExcludedRecord> = vec![];
        let keyed = |h: &Hit| h.memory.kind == MemoryKind::Preference && h.memory.status == MemoryStatus::Committed && h.memory.metadata.get("pref_key").is_some();
        if req.as_of.is_none() && policy.of(MemoryKind::Preference).retrieval == crate::policy::Retrieval::ScopeOrdered && hits.iter().any(keyed) {
            let reader = crate::preference::Reader { scope: &scope, denied_labels: &ctx.denied_labels, shared_agents: &ctx.shared_agents, include_stale };
            let effective = within(*deadline, self.effective_preferences(&tenant, &subject, None, &reader).instrument(tracing::info_span!("recall.preferences"))).await?;
            statements += 1;
            let tagged = |m: &Memory| req.tags.as_ref().is_none_or(|t| t.iter().any(|x| m.tags.contains(x)));
            crate::preference::apply_overrides(&mut hits, &effective, |m| tagged(m) && in_range(m), req.exact.is_some(), &mut overridden);
        }
        if !session_hits.is_empty() {
            // A mixed recall keeps at least half its places for ranked memories.
            session_hits.truncate(if working_only { k } else { (k / 2).max(1) });
            let ids: std::collections::HashSet<Uuid> = session_hits.iter().map(|m| m.id).collect();
            hits.retain(|h| !ids.contains(&h.memory.id));
            let top = hits.first().map(|h| h.score).unwrap_or(0.0);
            let n = session_hits.len();
            let first: Vec<Hit> = session_hits
                .drain(..)
                .enumerate()
                .map(|(i, memory)| Hit {
                    memory,
                    score: top + 1.0 + (n - i) as f32,
                    keyword_rank: None,
                    vector_rank: None,
                    similarity: None,
                    rerank_score: None,
                    exact: false,
                    working: true,
                    commitment: None,
                    org: false,
                    embedding: None,
                    features: None,
                })
                .collect();
            hits.splice(0..0, first);
        }
        // TPL-02, TR-TPL-05: the subject's open commitments, and those that ran past their
        // due date not long ago, are part of every recall of the subject: what was promised
        // and is not done is what whoever talks to the subject next has to know. They are
        // listed first, soonest due first, each marked for what it is (`commitment` on the
        // hit), never as a fact; one that still waits for a reviewer is left out like any
        // proposal. Read in a statement of its own, by the server's mark and the status, with
        // what may not be listed left out by the store; a further page is read only when a
        // full one did not hold enough open ones this reader may see.
        let wants_commitments = policy.of(MemoryKind::Commitment).commitments.is_some()
            && !working_only
            && req.as_of.is_none()
            && req.kinds.as_ref().is_none_or(|k| k.contains(&MemoryKind::Commitment));
        if wants_commitments {
            let mut cq = crate::commitment::CommitmentQuery {
                tenant: tenant.clone(),
                subject: Some(subject.clone()),
                statuses: vec![MemoryStatus::Candidate, MemoryStatus::Expired],
                overdue_since: Some(present - chrono::Duration::days(crate::commitment::OVERDUE_RECALL_DAYS)),
                occurred: range,
                limit: 100,
                ..Default::default()
            };
            let places = crate::commitment::RECALL_MAX.min((k / 2).max(1));
            let mut standing: Vec<Memory> = vec![];
            loop {
                let page = within(*deadline, self.store.commitments(&cq).instrument(tracing::info_span!("recall.commitments"))).await?;
                statements += 1;
                cq.after = page.last().map(crate::commitment::position);
                let last = page.len() < cq.limit;
                standing.extend(page.into_iter().filter(|m| {
                    !m.labels.iter().any(|l| ctx.denied_labels.contains(l))
                        && scope.sees(&m.scope, m.kind, &ctx.shared_agents)
                        && (include_stale || m.stale_since.is_none())
                        && req.tags.as_ref().is_none_or(|t| t.iter().any(|x| m.tags.contains(x)))
                        && in_range(m)
                        && match crate::commitment::state(m) {
                            // Neither is a wording that no review put in use.
                            Some(crate::commitment::CommitmentState::Open) => {
                                !(crate::commitment::waits_for_review(m) || crate::commitment::is_unadopted(m)) || req.include_candidates
                            }
                            Some(crate::commitment::CommitmentState::Expired) => crate::commitment::overdue_in_recall(m, present),
                            _ => false,
                        }
                }));
                // Soonest due first: later pages hold no open one due before these.
                if last || standing.iter().filter(|m| m.status == MemoryStatus::Candidate).count() >= places {
                    break;
                }
            }
            // Open before overdue; within each, soonest due first.
            standing.sort_by_key(|m| (m.status != MemoryStatus::Candidate, crate::commitment::due_at(m), m.id));
            standing.truncate(places);
            if !standing.is_empty() {
                let ids: std::collections::HashSet<Uuid> = standing.iter().map(|m| m.id).collect();
                hits.retain(|h| !ids.contains(&h.memory.id));
                let top = hits.first().map(|h| h.score).unwrap_or(0.0);
                let n = standing.len();
                let first: Vec<Hit> = standing
                    .into_iter()
                    .enumerate()
                    .map(|(i, memory)| Hit {
                        memory,
                        score: top + 1.0 + (n - i) as f32,
                        keyword_rank: None,
                        vector_rank: None,
                        similarity: None,
                        rerank_score: None,
                        exact: false,
                        working: false,
                        commitment: None,
                        org: false,
                        embedding: None,
                        features: None,
                    })
                    .collect();
                hits.splice(0..0, first);
            }
        }
        // What the recall itself leaves out, for the explanation: near-duplicates, then below
        // k, then over the budget.
        let mut cut: Vec<ExcludedRecord> = vec![];
        if rank.dedup {
            let ids: std::collections::HashSet<Uuid> = hits.iter().map(|h| h.memory.id).collect();
            // A keyed preference is resolved by scope before it is returned (MEM-04); the
            // reserve was not, so it never fills a place with one.
            reserve.retain(|h| !ids.contains(&h.memory.id) && !keyed(h));
            crate::pack::score(&mut reserve, rank, req.as_of.unwrap_or(present), present);
            hits = crate::pack::dedup(hits, reserve, k, rank, &mut cut);
        }
        // The org partition's best hits take the last places (`org_places`), after the
        // subject's own memories and never instead of all of them.
        if org_lists.iter().any(|l| !l.is_empty()) || hits.iter().any(|h| h.exact && h.org) {
            // A term of the organisation that the question names has taken one already.
            let terms: Vec<bool> = hits.iter().map(|h| h.exact && h.org).collect();
            let places = org_places_left(org_places(k).min(k.saturating_sub(1)), k, &terms);
            let pushed = terms_pushed_out(&mut hits, k - places, places);
            let have: std::collections::HashSet<Uuid> = hits.iter().chain(&pushed).map(|h| h.memory.id).collect();
            // Each subject's list by the rules of its own recall, before the places are given.
            let mut lists = Vec::with_capacity(org_lists.len());
            for (list, oq) in org_lists.into_iter().zip(&org_queries) {
                let mut list = within(*deadline, self.org_rules(policy, &req, oq, list, &mut statements, (&mut off_task, &mut overridden))).await?;
                // Before the places are filled, or one that is there already would take a place.
                list.retain(|h| !have.contains(&h.memory.id) && h.memory.status == MemoryStatus::Committed);
                lists.push((list, 1.0));
            }
            let mut ranked = fuse(lists, rank.rrf_k, places - pushed.len());
            crate::pack::score(&mut ranked, rank, req.as_of.unwrap_or(present), present);
            let mut org = pushed;
            org.extend(ranked);
            let at = hits.len().min(k - org.len().min(k));
            let floor = hits[..at].last().map(|h| h.score).unwrap_or(1.0);
            for (i, h) in org.iter_mut().enumerate() {
                h.org = true;
                // Below the subject's own hits that stay, in the org list's order.
                h.score = floor - (i + 1) as f32 * 1e-4;
            }
            hits.splice(at..at, org);
        }
        // Every hit that is a commitment held until fulfilled says what it is.
        for h in hits.iter_mut() {
            h.commitment = crate::commitment::state(&h.memory);
        }
        if hits.len() > k {
            cut.extend(hits.split_off(k).iter().enumerate().map(|(i, h)| ExcludedRecord {
                id: h.memory.id,
                reason: ExclusionReason::Rank,
                detail: format!("rank {} of {} candidates; k = {k}", k + i + 1, candidates),
            }));
        }
        // MEM-06: a summary recalled together with its sources stands just ahead of them. Only
        // now, among the hits that are returned: one below k never takes an event's place.
        crate::pack::summaries_first(&mut hits);
        cut.extend(overridden);
        // A procedure the exact probe returned after all is not also listed as left out.
        off_task.retain(|x| !hits.iter().any(|h| h.memory.id == x.id));
        cut.extend(off_task);
        // PERF-06: the token budget is a hard cap on the returned memories and on the block.
        let format = req.render_format.or(req.render.then_some(RenderFormat::Plain));
        let rendered = crate::pack::pack(
            &mut hits,
            req.token_budget,
            format,
            &subject,
            &mut cut,
            &crate::pack::Rendering { langs: &self.languages, whole_rounds: self.cfg.memory.context_whole_rounds },
        );
        let audit = policy.policy.recall.audit_reads.then(|| {
            let returned = serde_json::json!({ "returned": hits.iter().map(|h| h.memory.id).collect::<Vec<_>>() });
            (req.actor.clone().unwrap_or_else(|| "api".into()), subject.clone(), returned)
        });
        let rerank_ms = if use_rerank { t_rerank.elapsed().as_secs_f64() * 1000.0 } else { 0.0 };
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        let span = tracing::Span::current();
        span.record("memhouse.subject", subject.as_str());
        span.record("memhouse.returned", hits.len());
        span.record("memhouse.record_ids", hits.iter().map(|h| h.memory.id.to_string()).collect::<Vec<_>>().join(",").as_str());
        span.record("db.statements", statements);
        // The meter's numbers of this recall (ECON-01): counted for every recall, from what
        // is in hand. No query and no content is kept, and no statement is added.
        let numbers = self.metered(&tenant).then(|| {
            let returned: Vec<crate::economics::Returned<'_>> = hits
                .iter()
                .map(|h| crate::economics::Returned {
                    tokens: approx_tokens(&h.memory.content) as u64,
                    source_tokens: h.memory.metadata["source_tokens"].as_u64().filter(|_| h.memory.metadata["derived"].as_bool() == Some(true)),
                    session: h.memory.session_id.as_deref(),
                    committed: h.memory.status == MemoryStatus::Committed,
                    created_at: h.memory.created_at,
                })
                .collect();
            let u = &self.cfg.usage;
            crate::economics::recall_numbers(&returned, scope.session.as_deref().filter(|s| *s != crate::access::NOBODY), started_at, u.avoided_tokens_cap, u.turn_min_age_secs)
        });
        let record = self.explain_recalls.then(|| {
            let t_instrument = Instant::now();
            let mut record = RecallRecord {
                recall_id,
                // Replaced by when the recall was asked, which is what the store compares with
                // an erasure (`recall_given`, `recall_put`).
                at: started_at,
                tenant: tenant.clone(),
                subject: subject.clone(),
                principal: ctx.principal,
                user: ctx.user,
                policy_version: policy.version.clone(),
                authorizer: ctx.authorizer,
                purpose: ctx.purpose,
                relationships: ctx.relationships,
                query: req.query.clone(),
                k,
                kinds: req.kinds.clone(),
                tags: req.tags.clone(),
                scope: scope.clone(),
                shared_agents: ctx.shared_agents,
                denied_labels: ctx.denied_labels,
                as_of: req.as_of,
                valid_at: req.as_of.unwrap_or(now_valid),
                include_stale,
                mode,
                token_budget: req.token_budget,
                reranked,
                rerank_skipped: rerank_skipped.map(String::from),
                windows: plan.as_ref().map(|p| p.windows.clone()).unwrap_or_default(),
                occurred_from: req.occurred_from,
                occurred_to: req.occurred_to,
                returned: hits
                    .iter()
                    .enumerate()
                    .map(|(i, h)| ReturnedRecord {
                        id: h.memory.id,
                        rank: i + 1,
                        score: h.score,
                        keyword_rank: h.keyword_rank,
                        vector_rank: h.vector_rank,
                        similarity: h.similarity,
                        rerank_score: h.rerank_score,
                        tokens: approx_tokens(&h.memory.content),
                        features: h.features,
                    })
                    .collect(),
                cut,
                stages: RecallStages { embed_ms, search_ms, rerank_ms, total_ms, statements, probes: n_probes, instrument_ms: 0.0 },
            };
            record.stages.instrument_ms = t_instrument.elapsed().as_secs_f64() * 1000.0;
            record
        });
        let result = RecallResult {
            instructions: (format == Some(RenderFormat::Context)).then(|| crate::pack::ANSWER_INSTRUCTIONS.to_string()),
            rendered,
            hits,
            took_ms: start.elapsed().as_secs_f64() * 1000.0,
            embed_ms,
            search_ms,
            rerank_ms,
            candidates,
            reranked,
            rerank_skipped: rerank_skipped.map(String::from),
            recall_id: self.explain_recalls.then_some(recall_id),
            plan,
            degraded: None,
        };
        Ok((result, numbers, record, audit))
    }

    /// Replace a memory with new content; the old version stays for audit but is no longer recalled.
    pub async fn update(&self, tenant: Option<String>, id: Uuid, content: String, actor: Option<String>) -> anyhow::Result<RememberResult> {
        // The pre-v1 call answered with the stored revision: it waits for the gate.
        self.revise(ReviseRequest { tenant, id, content, actor, wait: true, ..Default::default() }).await
    }

    /// A new version of a memory that supersedes the current one (CORE-04). Fields the request
    /// leaves out are taken from the current version.
    pub async fn revise(&self, req: ReviseRequest) -> anyhow::Result<RememberResult> {
        self.revise_with(req, Entry::Commit).await
    }

    pub(crate) async fn revise_with(&self, req: ReviseRequest, entry: Entry) -> anyhow::Result<RememberResult> {
        let tenant = self.tenant(&req.tenant);
        let policy = retryable(self.policy_for_actor(&tenant, req.actor.as_deref()).await)?;
        let span = Self::write_span("memhouse.revise", &policy, &req.actor, &None);
        let actor = req.actor.clone();
        retryable(self.traced("revise", (&tenant, &actor), span, self.revise_untraced(req, entry, &policy)).await)
    }

    async fn revise_untraced(&self, req: ReviseRequest, entry: Entry, policy: &CompiledPolicy) -> anyhow::Result<RememberResult> {
        let tenant = self.tenant(&req.tenant);
        let actor = req.actor.clone().unwrap_or_else(|| "api".into());
        if let Some(done) = self.replay::<RememberResult>(&tenant, &req.request_key, &req).await? {
            return Ok(done);
        }
        // A revision is a new version beside the old one: it takes room like any write.
        self.quota_check(&tenant, &actor, 1, req.content.len() as u64).await?;
        // A version still in the intake queue is settled first, so it is revised as stored.
        self.settle_record(&tenant, req.id).await?;
        let old = self.store.get(&tenant, req.id).await?.ok_or_else(|| error::not_found(format!("memory {} not found", req.id)))?;
        if old.status != MemoryStatus::Committed {
            return Err(error::conflict(format!("memory {} is {}; only the current, committed version can be revised", req.id, old.status.as_str())));
        }
        // MEM-06: a summary says what its sources say. A corrected one would be neither: the
        // correction belongs on the source, which withdraws the summary by itself.
        if crate::consolidation::is_summary(&old) {
            return Err(error::conflict(format!("memory {} is a summary of older memories: revise the one of its sources that is wrong, or roll the summary back", req.id)));
        }
        // References it does not name are the predecessor's, taken again by the store when it
        // inserts the revision (TPL-04).
        let mut refs_inherited = false;
        let (structured, code_refs) = if req.structured.is_some() && req.code_refs.is_some() {
            (req.structured.clone(), req.code_refs.clone().unwrap_or_default())
        } else {
            let (s, c) = self.store.representations(&tenant, req.id).await?;
            // A revision ends the staleness of the version it replaces (TPL-04). References it
            // inherits take the content their file was last seen with, which is what the
            // reviser had before them; one to a file that was deleted is not carried over.
            // What the reviser had before them. The store compares it with the predecessor's
            // references as they are when it inserts the revision: a file seen with other
            // content in between leaves the revision stale.
            let inherited = || crate::staleness::inherited_refs(&c);
            refs_inherited = req.code_refs.is_none() && !c.is_empty();
            (req.structured.clone().or(s), req.code_refs.clone().unwrap_or_else(inherited))
        };
        // New content that is itself a structured record replaces the old structured form.
        let structured = if req.structured.is_none() && crate::classify::structured_from_content(&req.content).is_some() { None } else { structured };
        let inherited_metadata = Some(inherited_metadata(&old.metadata)).filter(|m| m.as_object().is_some_and(|o| !o.is_empty()));
        let mut metadata = req.metadata.clone().or(inherited_metadata);
        if let Some(o) = metadata.as_mut().and_then(|m| m.as_object_mut()).filter(|_| req.kind.unwrap_or(old.kind) == MemoryKind::Commitment) {
            // As for any write (`remember_with`): a revision is no reviewer's rewording, of
            // the record it revises or of what that one had replaced.
            o.remove("rephrased_from");
        }
        let write = RememberRequest {
            tenant: Some(tenant.clone()),
            subject: Some(old.subject.clone()),
            content: req.content.clone(),
            kind: Some(req.kind.unwrap_or(old.kind)),
            tags: req.tags.clone().unwrap_or(old.tags),
            occurred_at: req.occurred_at,
            valid_to: req.valid_to.or(old.valid_to),
            supersedes: Some(req.id),
            source: req.source.clone(),
            metadata,
            actor: Some(actor.clone()),
            labels: req.labels.clone().unwrap_or(old.labels),
            scope: Some(req.scope.clone().unwrap_or(old.scope)),
            user: req.user.clone(),
            request_key: req.request_key.clone(),
            // A note that follows its session keeps doing so: its expiry is the session's, set
            // again by the write, not an expiry the revision asked for.
            expires_at: req.expires_at.or(old.expires_at.filter(|_| old.metadata.get("ttl").and_then(|t| t.as_str()) != Some("session"))),
            structured,
            code_refs,
            wait: req.wait,
        };
        let result = self.remember_once(&write, &tenant, &old.subject, &actor, (entry, Op::Revise, if refs_inherited { Refs::Inherited } else { Refs::Own }), policy).await?;
        self.accepted_key(&tenant, &old.subject, "revise", &req.request_key, &req, &result).await;
        Ok(result)
    }

    /// Commit a candidate (GOV-08): by the engine at once, or by a reviewer. A revision whose
    /// predecessor is no longer current is rejected instead, so history never forks.
    pub(crate) async fn admit(&self, tenant: &str, id: Uuid, by: &str) -> anyhow::Result<(MemoryStatus, Option<Uuid>)> {
        self.settle_record(tenant, id).await?;
        let m = self.store.get(tenant, id).await?.ok_or_else(|| error::not_found(format!("memory {id} not found")))?;
        if m.status == MemoryStatus::Quarantined {
            // GOV-11: what the injection screen held is never committed as it stands.
            return Err(error::conflict(format!("memory {id} is quarantined; only candidates are admitted: reject it, or approve another wording of it (review with `content`)")));
        }
        if m.status != MemoryStatus::Candidate {
            return Err(error::conflict(format!("memory {id} is {}; only candidates are admitted", m.status.as_str())));
        }
        if crate::commitment::is_held(&m) {
            // TR-TPL-05: no approval commits a commitment that is held until its connector
            // confirms it. Here and not only in the review call: every way to admit a
            // candidate ends in this function.
            return self.commitment_approve(tenant, &m, by).await.map(|status| (status, None));
        }
        if let Some(old) = m.supersedes {
            if !self.store.set_superseded(tenant, old, id).await? {
                self.store.set_status(tenant, id, MemoryStatus::Rejected).await?;
                self.store.audit(by, "memory.reject", tenant, Some(&m.subject), Some(id), serde_json::json!({ "reason": "the version it revises is no longer current" })).await?;
                return Ok((MemoryStatus::Rejected, None));
            }
        }
        self.store.set_status(tenant, id, MemoryStatus::Committed).await?;
        if let Some(s) = &m.scope.session {
            self.working.drop_session(tenant, &m.subject, s);
        }
        self.store.audit(by, "memory.admit", tenant, Some(&m.subject), Some(id), serde_json::json!({ "supersedes": m.supersedes })).await?;
        Ok((MemoryStatus::Committed, m.supersedes))
    }

    /// Refuse a candidate.
    pub(crate) async fn reject(&self, tenant: &str, id: Uuid, by: &str, reason: &str) -> anyhow::Result<MemoryStatus> {
        self.settle_record(tenant, id).await?;
        let m = self.store.get(tenant, id).await?.ok_or_else(|| error::not_found(format!("memory {id} not found")))?;
        if !self.store.set_status(tenant, id, MemoryStatus::Rejected).await? {
            return Err(error::conflict(format!("memory {id} is {}; it can't be rejected", m.status.as_str())));
        }
        self.store.audit(by, "memory.reject", tenant, Some(&m.subject), Some(id), serde_json::json!({ "reason": reason })).await?;
        Ok(MemoryStatus::Rejected)
    }

    /// A record still in the intake queue: run its proposal through the pipeline first, so what
    /// follows (a review, a forget) acts on the stored record.
    pub(crate) async fn settle_record(&self, tenant: &str, id: Uuid) -> anyhow::Result<()> {
        if let Some(m) = self.intake.pending(tenant, id).await? {
            if m.status == MemoryStatus::Candidate {
                let proposal = self.intake.pending_proposal(tenant, id).await?.unwrap_or(id);
                self.settle(tenant, &m.subject, proposal, std::time::Duration::from_millis(self.cfg.intake.wait_timeout_ms)).await?;
            }
        }
        Ok(())
    }

    /// A record by id: stored, or still in the intake queue (then `candidate`, CORE-02).
    pub async fn get_record(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<Memory>> {
        if let Some(m) = self.store.get(tenant, id).await? {
            return Ok(Some(m));
        }
        match self.intake.pending(tenant, id).await? {
            Some(m) => Ok(Some(m)),
            // Its insert may have committed between the two reads.
            None => self.store.get(tenant, id).await,
        }
    }

    pub async fn forget(&self, tenant: Option<String>, id: Uuid, actor: Option<String>) -> anyhow::Result<bool> {
        let (t, start) = (self.tenant(&tenant), Instant::now());
        let r = self.forget_record(&t, id, actor.clone(), None).await.map(|(ok, _)| ok);
        // Counted for its principal like a `forget` by any other scope (ECON-01).
        self.meter_op(start, &t, actor.as_deref().unwrap_or("api"), "forget", r.as_ref().map(|_| "ok").unwrap_or_else(|e| error::code_of(e).as_str()));
        r
    }

    /// Whether there was anything to forget, and how much of it the store has counted already.
    async fn forget_record(&self, t: &str, id: Uuid, actor: Option<String>, step: Option<&DeletionStep<'_>>) -> anyhow::Result<(bool, u64)> {
        let t = t.to_string();
        let actor = actor.unwrap_or_else(|| "api".into());
        self.settle_record(&t, id).await?;
        let mem = self.get_record(&t, id).await?;
        // Whatever of it is still queued goes first (a proposal that could not be settled, or a
        // poison one whose records could not be stored): only this record leaves the proposal,
        // and it waits for an insert in progress, so the delete below sees what that wrote.
        // For a deletion request the store does both in one transaction, with the count.
        let (queued, erased) = match step {
            Some(step) => {
                let erased = self.erase_step(&t, Erase::Record(id), &actor, Some(step)).await?;
                // (Finds nothing where the queue is the store's own, and it did so.)
                (self.discard_step(&t, ForgetScope::Record, &id.to_string(), Some(step)).await? > 0 || erased.queued, erased)
            }
            None => {
                let queued = self.intake.discard(&t, ForgetScope::Record, &id.to_string()).await? > 0;
                (queued, self.erase_step(&t, Erase::Record(id), &actor, None).await?)
            }
        };
        let ok = erased.deleted > 0 || queued;
        self.working.drop_record(id);
        if ok {
            self.store.audit(&actor, "memory.delete", &t, mem.as_ref().map(|m| m.subject.as_str()), Some(id), serde_json::json!({ "queued": queued })).await?;
        }
        Ok((ok, erased.counted))
    }

    /// Drop what is still queued of a forget, for its deletion request if it has one.
    async fn discard_step(&self, tenant: &str, scope: ForgetScope, value: &str, step: Option<&DeletionStep<'_>>) -> anyhow::Result<u64> {
        match step {
            Some(step) => self.intake.discard_for(tenant, scope, value, step.request).await,
            None => self.intake.discard(tenant, scope, value).await,
        }
    }

    /// One erasure in the store: for a deletion request where the store does that, so that its
    /// count and what a hold keeps are committed with it, else the plain one.
    pub(crate) async fn erase_step(&self, tenant: &str, what: Erase<'_>, actor: &str, step: Option<&DeletionStep<'_>>) -> anyhow::Result<StepDone> {
        if let Some(step) = step {
            if let Some(e) = self.store.erase_for(tenant, what, actor, step).await? {
                return Ok(StepDone { deleted: e.deleted, counted: e.deleted, complete: e.complete, queued: e.queued, by_store: true });
            }
        }
        let (deleted, complete) = match what {
            // (A store that notes nothing has nothing pending.)
            Erase::Pending(_) => (0, true),
            Erase::Record(id) => (self.store.delete(tenant, id, actor).await? as u64, true),
            Erase::Subject(s) => (self.store.delete_subject(tenant, s, actor, true).await?, true),
            Erase::Tenant => {
                let t = self.store.erase_tenant(tenant, actor).await?;
                (t.deleted, t.complete)
            }
        };
        Ok(StepDone { deleted, counted: 0, complete, queued: false, by_store: false })
    }

    /// `forget` by record, subject, user, agent, source or the whole tenant (CORE-05), with one
    /// audit event for the call.
    pub async fn forget_by(&self, req: ForgetRequest) -> anyhow::Result<ForgetResult> {
        let tenant = self.tenant(&req.tenant);
        let policy = self.policy_for(&tenant).await?;
        let span = Self::write_span("memhouse.forget", &policy, &req.actor, &req.subject);
        // Deletion never asks the budget or the quota (ECON-06).
        let actor = req.actor.clone();
        let start = Instant::now();
        let r = self.forget_untraced(req).instrument(span.clone()).await;
        let outcome = Self::observed("forget", &span, start, &r);
        // The erasure of a whole tenant counts nothing: it began before the tenant was erased.
        self.meter_op(start, &tenant, actor.as_deref().unwrap_or("api"), "forget", outcome);
        r
    }

    async fn forget_untraced(&self, req: ForgetRequest) -> anyhow::Result<ForgetResult> {
        let tenant = self.tenant(&req.tenant);
        let actor = req.actor.clone().unwrap_or_else(|| "api".into());
        let mut named: Vec<(ForgetScope, String)> = vec![];
        if let Some(id) = req.id {
            named.push((ForgetScope::Record, id.to_string()));
        }
        for (scope, v) in [
            (ForgetScope::Subject, &req.subject),
            (ForgetScope::User, &req.user),
            (ForgetScope::Agent, &req.agent),
            (ForgetScope::Source, &req.source),
            (ForgetScope::Untrusted, &req.untrusted),
        ] {
            if let Some(v) = v {
                if v.trim().is_empty() {
                    return Err(error::invalid(format!("{} is empty", scope.as_str())));
                }
                named.push((scope, v.clone()));
            }
        }
        if req.all {
            named.push((ForgetScope::Tenant, tenant.clone()));
        }
        let [(scope, value)] = named.as_slice() else {
            return Err(error::invalid("forget needs exactly one of id, subject, user, agent, source, untrusted or all"));
        };
        let (scope, value) = (*scope, value.clone());
        if scope == ForgetScope::Tenant && req.confirm.as_deref() != Some(tenant.as_str()) {
            return Err(error::invalid(format!("forgetting the whole tenant needs confirm set to the tenant's name ('{tenant}')")));
        }
        if let Some(done) = self.replay::<ForgetResult>(&tenant, &req.request_key, &req).await? {
            return Ok(done);
        }
        // The idempotency key is kept with the subject it is about, so erasing it removes the key.
        let mut key_subject = match scope {
            ForgetScope::Subject => value.clone(),
            _ => String::new(),
        };
        let mut held_target = false;
        if scope == ForgetScope::Record {
            let id = req.id.expect("named");
            // A preview changes nothing: a record still queued is not claimed, embedded and
            // committed for it. Only an execution settles the record first.
            if !req.dry_run {
                self.settle_record(&tenant, id).await?;
            }
            let mem = self.get_record(&tenant, id).await?.ok_or_else(|| error::not_found(format!("memory {id} not found")))?;
            if req.dry_run {
                // Asked of the store for this record, not looked up in a list of holds (which
                // is capped): the record is held when the count of held matches of a forget
                // by its id is larger than the count of its held dependents.
                held_target = self.store.record_held(&tenant, id).await?;
            }
            key_subject = mem.subject;
        }
        let result = if req.dry_run {
            // `deleted` is what would go, `held` what a legal hold would keep: a held match is
            // counted once, under `held`.
            let held = self.store.held_count(&tenant, scope, &value).await?;
            let deleted = match (scope, held_target) {
                (ForgetScope::Record, true) => 0,
                (ForgetScope::Record, false) => 1,
                _ => self.store.forget_count(&tenant, scope, &value).await?.saturating_sub(held),
            };
            ForgetResult { scope, value, deleted, dry_run: true, held, deletion_id: None }
        } else {
            // The deletion workflow (TR-WF-01): the request is recorded with a sample of what it
            // matches before anything is deleted, carried out, and closed with a certificate
            // once nothing is left; what a legal hold keeps is deleted when the hold is released.
            let mut d = crate::governance::DeletionRequest {
                id: Uuid::new_v4(),
                tenant: tenant.clone(),
                scope,
                value: value.clone(),
                actor: actor.clone(),
                requested_at: Utc::now(),
                status: crate::governance::DeletionStatus::Running,
                completed_at: None,
                deleted: 0,
                held: 0,
                executions: 0,
                canaries: self.store.canaries(&tenant, scope, &value, crate::governance::CANARIES).await?,
                certificate: None,
            };
            self.store.deletion_put(&d).await?;
            // An id is only given out for a request the store keeps: on a store without the
            // deletion workflow the erasure is carried out as before, without a certificate.
            // As the store has it: an erasure that was under way may have taken some of the sample.
            let stored = self.store.deletion_get(&tenant, d.id).await?;
            let durable = stored.is_some();
            if let Some(stored) = stored {
                d = stored;
                self.run_deletion(&mut d, None).await?;
            } else {
                // No workflow, no certificate and no `deletion.certificate` event: such a
                // store cannot sample or probe, so nothing would stand behind "verified".
                d.deleted = self.execute_forget(&tenant, scope, &value, &actor, None).await?.0;
                self.deleted.notify_waiters();
                d.held = self.store.held_count(&tenant, scope, &value).await?;
            }
            if scope == ForgetScope::Record && d.deleted == 0 && d.held == 0 {
                // Gone between the lookup and the deletion: nothing was asked of the workflow.
                return Err(error::not_found(format!("memory {value} not found")));
            }
            ForgetResult { scope, value, deleted: d.deleted, dry_run: false, held: d.held, deletion_id: durable.then_some(d.id) }
        };
        let span = tracing::Span::current();
        if scope == ForgetScope::Record {
            span.record("memhouse.record_ids", result.value.as_str());
        }
        span.record(
            "memhouse.status",
            format!(
                "{} {}: {} deleted{}",
                scope.as_str(),
                if req.dry_run { "dry run" } else { "forgotten" },
                result.deleted,
                if result.held > 0 { format!(", {} held", result.held) } else { String::new() }
            )
            .as_str(),
        );
        if !req.dry_run {
            self.remember_key(&tenant, &key_subject, "forget", &req.request_key, &req, &result).await?;
        }
        Ok(result)
    }

    /// Carry out a `forget` once: delete everything the scope matches that no legal hold keeps
    /// (GOV-09), with one audit event for the call. Idempotent: a second execution deletes what
    /// the first could not. Returns the records deleted, and how many of them the store added
    /// to the count of the request (`step`) as it erased them.
    pub(crate) async fn execute_forget(&self, tenant: &str, scope: ForgetScope, value: &str, actor: &str, step: Option<&DeletionStep<'_>>) -> anyhow::Result<(u64, u64)> {
        Ok(match scope {
            ForgetScope::Record => {
                let id: Uuid = value.parse().map_err(|_| error::invalid(format!("{value:?} is not a record id")))?;
                // Counted by whoever asked for it, not here a second time.
                let (ok, counted) = self.forget_record(tenant, id, Some(actor.to_string()), step).await?;
                (ok as u64, counted)
            }
            ForgetScope::Subject => {
                let n = self.forget_subject_for(tenant, value, actor, step).await?;
                self.forget_recent(tenant, Erased::Subject(value.to_string()));
                (n.deleted, n.counted)
            }
            ForgetScope::Tenant => {
                // No flush of this process is under way from here until its counts are
                // forgotten: one would write back what the deletion removes.
                let quiet = self.meter.quiet().await;
                let StepDone { deleted: n, counted, complete, .. } = self.erase_step(tenant, Erase::Tenant, actor, step).await?;
                // With records left (a legal hold keeps them) the tenant is still there, and so
                // is its stored usage: what is not written yet belongs with it. The store says
                // which it was, so a hold placed meanwhile is not missed.
                if complete {
                    self.meter.forget_tenant(tenant);
                }
                drop(quiet);
                self.forget_recent(tenant, Erased::Tenant);
                self.working.clear();
                self.grants.clear();
                self.store.audit(actor, "tenant.erase", tenant, None, None, serde_json::json!({ "records": n })).await?;
                (n, counted)
            }
            ForgetScope::User | ForgetScope::Agent | ForgetScope::Source | ForgetScope::Untrusted => {
                // Queued writes that match go first, so none lands after the erasure. A queued
                // write has not met the gate yet, so none is "held as untrusted": what is
                // discarded for that scope is what is queued from the named source, when the
                // policy does not trust it. (`*` names no source: writes of untrusted sources
                // still queued are held when the gate reaches them, and go with the next purge.)
                let queued = match scope {
                    ForgetScope::Untrusted => {
                        let untrusted = self.policy_for(tenant).await?.policy.write_gate.untrusted_sources.iter().any(|p| crate::config::source_matches(p, value));
                        if untrusted && value != "*" {
                            self.discard_step(tenant, ForgetScope::Source, value, step).await?
                        } else {
                            0
                        }
                    }
                    _ => self.discard_step(tenant, scope, value, step).await?,
                };
                if queued > 0 {
                    self.store.audit(actor, "intake.discard", tenant, None, None, serde_json::json!({ "by": scope.as_str(), "value": value, "proposals": queued })).await?;
                }
                let before = self.store.forget_count(tenant, scope, value).await?;
                // Each record goes with its full cascade (derived facts, cached vectors, jobs,
                // ledger row). Facts derived from a match may match too and are then gone already.
                let (mut by_store, mut counted) = (step.is_some(), 0);
                for _ in 0..=before / 500 + 10 {
                    let ids = self.store.forget_matches(tenant, scope, value, 500).await?;
                    if ids.is_empty() {
                        break;
                    }
                    for id in ids {
                        let done = self.erase_step(tenant, Erase::Record(id), actor, step).await?;
                        by_store &= done.by_store;
                        counted += done.counted;
                    }
                }
                self.working.clear();
                if scope == ForgetScope::User {
                    // Explanations hold the user's queries: the stored ones, and those still
                    // held in memory for a recall that was just made. These before, so that a
                    // recall under way keeps none, and after, for those made meanwhile.
                    self.forget_recent(tenant, Erased::User(value.to_string()));
                    self.store.recalls_delete(tenant, Some(value), None).await?;
                    self.forget_recent(tenant, Erased::User(value.to_string()));
                }
                // What still matches is what a legal hold keeps (GOV-09); anything else is a failure.
                let left = self.store.forget_count(tenant, scope, value).await?;
                let held = self.store.held_count(tenant, scope, value).await?;
                anyhow::ensure!(left <= held, "forget by {}: {left} records still match ({held} of them under a legal hold)", scope.as_str());
                // What the store counted with each erasure, where it did: a write or another
                // pass between the two counts changes the difference, not what this one erased.
                let deleted = if by_store { counted } else { before.saturating_sub(left) };
                self.store.audit(actor, "memory.forget", tenant, None, None, serde_json::json!({ "by": scope.as_str(), "value": value, "records": deleted })).await?;
                (deleted, counted)
            }
        })
    }

    pub async fn forget_subject(&self, tenant: Option<String>, subject: &str, actor: Option<String>) -> anyhow::Result<u64> {
        let t = self.tenant(&tenant);
        let actor = actor.unwrap_or_else(|| "api".into());
        Ok(self.forget_subject_for(&t, subject, &actor, None).await?.deleted)
    }

    async fn forget_subject_for(&self, tenant: &str, subject: &str, actor: &str, step: Option<&DeletionStep<'_>>) -> anyhow::Result<StepDone> {
        let done = self.erase_step(tenant, Erase::Subject(subject), actor, step).await?;
        self.working.drop_subject(tenant, subject);
        self.store.audit(actor, "subject.erase", tenant, Some(subject), None, serde_json::json!({ "records": done.deleted })).await?;
        Ok(done)
    }

    /// Drop a subject's records but keep the content-addressed embedding cache. For benchmarks and
    /// tests over public data that re-ingest the same text; not an erasure (use `forget_subject`).
    pub async fn reset_subject(&self, tenant: Option<String>, subject: &str, actor: Option<String>) -> anyhow::Result<u64> {
        let t = self.tenant(&tenant);
        let actor = actor.unwrap_or_else(|| "api".into());
        let n = self.store.delete_subject(&t, subject, &actor, false).await?;
        self.working.drop_subject(&t, subject);
        self.store.audit(&actor, "subject.reset", &t, Some(subject), None, serde_json::json!({ "records": n })).await?;
        Ok(n)
    }

    pub async fn list(
        &self,
        tenant: Option<String>,
        subject: Option<String>,
        kinds: Option<Vec<MemoryKind>>,
        limit: usize,
        offset: usize,
        include_inactive: bool,
    ) -> anyhow::Result<Vec<Memory>> {
        let tenant = self.tenant(&tenant);
        let policy = self.policy_for(&tenant).await?;
        self.store
            .list(&ListQuery {
                tenant,
                subject,
                kinds,
                include_inactive,
                limit: limit.clamp(1, 1000),
                offset,
                before: None,
                denied_labels: with_policy_labels(&self.cfg.governance.denied_labels, &policy),
                scope: Scope::default(),
                shared_agents: vec![],
                session: None,
                tags: None,
                live_at: None,
                fresh_only: false,
                occurred: None,
            })
            .await
    }

    /// One page of a subject's memories, newest first, with keyset paging.
    pub async fn list_page(
        &self,
        tenant: Option<String>,
        subject: String,
        kinds: Option<Vec<MemoryKind>>,
        include_inactive: bool,
        limit: usize,
        cursor: Option<&str>,
    ) -> anyhow::Result<MemoryPage> {
        let page = Page { kinds, include_inactive, limit, denied_labels: self.cfg.governance.denied_labels.clone(), scope: Scope::default(), shared_agents: vec![] };
        self.list_page_with(tenant, subject, page, cursor).await
    }

    pub(crate) async fn list_page_with(&self, tenant: Option<String>, subject: String, page: Page, cursor: Option<&str>) -> anyhow::Result<MemoryPage> {
        let limit = page.limit.clamp(1, 1000);
        let before = cursor.map(decode_cursor).transpose()?;
        let tenant = self.tenant(&tenant);
        let policy = self.policy_for(&tenant).await?;
        let q = ListQuery {
            tenant,
            subject: Some(subject),
            kinds: page.kinds,
            include_inactive: page.include_inactive,
            limit: limit + 1,
            offset: 0,
            before,
            denied_labels: with_policy_labels(&page.denied_labels, &policy),
            scope: page.scope,
            shared_agents: page.shared_agents,
            session: None,
            tags: None,
            live_at: None,
            fresh_only: false,
            occurred: None,
        };
        let mut items = self.store.list(&q).await?;
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|m| encode_cursor(m.created_at, m.id))
        } else {
            None
        };
        Ok(MemoryPage { items, next_cursor })
    }

    /// One page of the review queue (GOV-11): records in `statuses` that `visible` lets the
    /// reviewer see, newest first. Records the reviewer may not see are passed over, so a
    /// page is filled from further down the queue.
    pub(crate) async fn review_queue_page(
        &self,
        tenant: &str,
        statuses: &[MemoryStatus],
        subject: Option<&str>,
        limit: usize,
        cursor: Option<&str>,
        visible: &(dyn Fn(&Memory) -> bool + Sync),
    ) -> anyhow::Result<MemoryPage> {
        let limit = limit.clamp(1, 200);
        let mut before = cursor.map(decode_cursor).transpose()?;
        let mut items = Vec::with_capacity(limit);
        // Bounded: a reviewer who may see almost nothing gets a cursor to go on with.
        for _ in 0..20 {
            let batch = self.store.review_queue(tenant, statuses, subject, before, limit + 1).await?;
            let full = batch.len() > limit;
            for m in batch {
                if items.len() == limit {
                    return Ok(MemoryPage { items, next_cursor: before.map(|(at, id)| encode_cursor(at, id)) });
                }
                before = Some((m.created_at, m.id));
                if visible(&m) {
                    items.push(m);
                }
            }
            if !full {
                return Ok(MemoryPage { items, next_cursor: None });
            }
        }
        Ok(MemoryPage { items, next_cursor: before.map(|(at, id)| encode_cursor(at, id)) })
    }

    /// The committed working memory of a session, newest first, and whether it was read from the
    /// store (a cache miss: one statement) rather than the session cache.
    /// `more`: the caller wants up to this many, more than the cache keeps per session; they are
    /// read from the store and not cached.
    /// The third value says whether the read was cut at its limit, counted before expired notes
    /// are left out: the session may then have older notes that were not read.
    pub(crate) async fn session_working(&self, tenant: &str, subject: &str, session: &str, more: Option<usize>) -> anyhow::Result<(Vec<Memory>, bool, bool)> {
        let now = Utc::now();
        let generation = self.working.generation();
        if more.is_none() {
            let cached = self.working.get(tenant, subject, session, now);
            if !self.preview {
                metrics::inc("memhouse_working_cache_total", &[("outcome", if cached.is_some() { "hit" } else { "miss" })], 1.0);
            }
            if let Some((items, full)) = cached {
                return Ok((items, false, full));
            }
        }
        let q = ListQuery {
            tenant: tenant.to_string(),
            subject: Some(subject.to_string()),
            kinds: Some(vec![MemoryKind::Working]),
            limit: more.unwrap_or(self.working.max_items()),
            session: Some(session.to_string()),
            ..Default::default()
        };
        let mut items = self.store.list(&q).await?;
        let full = items.len() >= q.limit;
        if more.is_none() {
            self.working.put(generation, tenant, subject, session, items.clone());
        }
        items.retain(|m| m.expires_at.is_none_or(|t| t > now));
        Ok((items, true, full))
    }

    /// After a session's working-memory write committed: the session's other working records
    /// take the new expiry (MEM-01: end of session plus the TTL), and the session cache shows the
    /// write at once. Failures here leave the write as it is and the cache to its next refresh.
    async fn session_wrote(&self, tenant: &str, subject: &str, session: &str, result: &RememberResult, extend_to: Option<chrono::DateTime<Utc>>, revision: bool) {
        if result.status != MemoryStatus::Committed || result.deduplicated {
            self.working.drop_session(tenant, subject, session);
            return;
        }
        if let Some(until) = extend_to {
            if let Err(e) = self.store.session_extend(tenant, subject, session, until).await {
                // The cache must not show an expiry the store doesn't have: read it again.
                tracing::warn!("working memory of session {session} was not extended: {e:#}");
                self.working.drop_session(tenant, subject, session);
                return;
            }
        }
        // A revision replaced a note the cache may hold: the session reads the store again.
        if revision {
            self.working.drop_session(tenant, subject, session);
            return;
        }
        let generation = self.working.generation();
        match self.store.get(tenant, result.id).await {
            Ok(Some(m)) => self.working.wrote(generation, &m, session, extend_to),
            _ => self.working.drop_session(tenant, subject, session),
        }
    }

    /// Apply each type's retention (MEM-01, GOV-06): see [`Engine::retention_run`]. Returns
    /// records purged, or expired when nothing was purged.
    pub async fn apply_retention(&self) -> anyhow::Result<u64> {
        let r = self.retention_run(Default::default()).await?;
        Ok(if r.purged > 0 { r.purged } else { r.expired })
    }
}

/// A write that failed inside MemHouse or the database before it was queued stored nothing:
/// the caller may retry it (PERF-07).
pub(crate) fn retryable<T>(r: anyhow::Result<T>) -> anyhow::Result<T> {
    r.map_err(|e| if error::code_of(&e) == error::ErrorCode::Internal { error::unavailable(format!("the write was not accepted, so nothing was stored; retry: {e:#}")) } else { e })
}

/// What a recall that is audited (`recall.audit_reads`) leaves in the log: the actor, the
/// subject, and the event's detail.
type ReadAudit = (String, String, serde_json::Value);

/// When a recall was asked, before anything was read, however many attempts it takes.
struct Asked {
    t0: Instant,
    at: chrono::DateTime<Utc>,
}

pub(crate) struct StillThere<'a> {
    pub engine: &'a Engine,
    pub origin: &'a Origin<'a>,
}

#[async_trait::async_trait]
impl crate::traits::MaySend for StillThere<'_> {
    async fn check(&self) -> anyhow::Result<()> {
        if self.engine.still_there(self.origin).await? {
            Ok(())
        } else {
            Err(crate::traits::Withdrawn.into())
        }
    }
}

/// What a text for a model was taken from.
pub(crate) enum Origin<'a> {
    /// The caller has it: no erasure removes it.
    Given,
    /// Committed rounds of a tenant.
    Rounds(&'a str, &'a [Memory]),
    /// A write in the queue.
    Queued(&'a crate::intake::Proposal),
}

/// One attempt at a recall, and what it leaves behind if its answer is the one given.
struct RecallDone {
    result: anyhow::Result<RecallResult>,
    span: tracing::Span,
    tenant: String,
    principal: String,
    record: Option<RecallRecord>,
    numbers: Option<crate::economics::RecallNumbers>,
    audit: Option<ReadAudit>,
}

/// The latest recall records of this process, and its latest erasures of what they hold.
#[derive(Default)]
struct Recent {
    records: std::collections::VecDeque<RecallRecord>,
    erased: std::collections::VecDeque<(Instant, String, Erased)>,
    /// The latest erasure no longer on the list: whether it covers a recall from before it is
    /// not known any more.
    unlisted: Option<Instant>,
}

/// What [`Engine::erase_step`] did: `counted` of the records are in the request's count already.
pub(crate) struct StepDone {
    pub deleted: u64,
    pub counted: u64,
    /// Whether nothing of the tenant is left; true for a record or a subject.
    pub complete: bool,
    /// Whether the store took a queued copy of the record too.
    pub queued: bool,
    /// Whether the store did it for the request, and so counted it.
    pub by_store: bool,
}

/// Which of a tenant's recall records an erasure covers.
enum Erased {
    Subject(String),
    User(String),
    Tenant,
}

impl Erased {
    fn covers(&self, r: &RecallRecord) -> bool {
        match self {
            Erased::Subject(s) => r.subject == *s,
            Erased::User(u) => r.user.as_ref() == Some(u),
            Erased::Tenant => true,
        }
    }
}

impl Recent {
    /// Keep the record of a recall that was asked at `began`, unless an erasure since then covers
    /// it: the answer was still under way when the erasure looked for what to remove. Returns
    /// whether it is kept. The caller holds the lock an erasure takes, so none falls in between.
    fn keep(&mut self, r: RecallRecord, began: Instant) -> bool {
        if self.unlisted.is_some_and(|at| at >= began) || self.erased.iter().any(|(at, tenant, what)| *at >= began && *tenant == r.tenant && what.covers(&r)) {
            return false;
        }
        if self.records.len() >= 256 {
            self.records.pop_front();
        }
        self.records.push_back(r);
        true
    }

    fn forget(&mut self, tenant: &str, what: Erased) {
        self.records.retain(|r| r.tenant != tenant || !what.covers(r));
        if self.erased.len() >= 256 {
            self.unlisted = self.erased.pop_front().map(|(at, ..)| at);
        }
        self.erased.push_back((Instant::now(), tenant.to_string(), what));
    }
}

/// Await `fut` until `deadline` (if any); running out of time is a retryable failure.
async fn within<T>(deadline: Option<tokio::time::Instant>, fut: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    match deadline {
        None => fut.await,
        Some(d) => match tokio::time::timeout_at(d, fut).await {
            Ok(r) => r,
            Err(_) => Err(error::unavailable("retrieval took longer than memory.recall_timeout_ms")),
        },
    }
}

/// A failure recall answers with an empty, flagged result (PERF-07): one inside MemHouse or a
/// dependency. A refused or invalid request stays an error, so no data leaks either way.
fn degradable(e: &anyhow::Error) -> bool {
    matches!(error::code_of(e), error::ErrorCode::Internal | error::ErrorCode::Unavailable)
}

fn degraded(e: anyhow::Error, start: Instant, op: &str) -> anyhow::Result<RecallResult> {
    if !degradable(&e) {
        return Err(e);
    }
    let reason = format!("{e:#}");
    tracing::warn!("{op} degraded to an empty result: {reason}");
    metrics::inc("memhouse_recall_degraded_total", &[], 1.0);
    Ok(RecallResult {
        hits: vec![],
        took_ms: start.elapsed().as_secs_f64() * 1000.0,
        embed_ms: 0.0,
        search_ms: 0.0,
        rerank_ms: 0.0,
        candidates: 0,
        reranked: false,
        rerank_skipped: None,
        plan: None,
        rendered: None,
        instructions: None,
        recall_id: None,
        degraded: Some(reason),
    })
}

/// Labels a read may not return: the caller's, and those the tenant's policy denies.
pub(crate) fn with_policy_labels(denied: &[String], policy: &CompiledPolicy) -> Vec<String> {
    let mut all: Vec<String> = denied.iter().chain(&policy.policy.recall.denied_labels).cloned().collect();
    all.sort();
    all.dedup();
    all
}

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// A user/assistant exchange indexed as one episodic record.
#[derive(Debug, Clone)]
pub struct Round {
    /// The whole exchange, every reply in full (G38).
    pub text: String,
    /// The user's own words, when the round also holds replies (embedded as a second vector).
    pub focus: Option<String>,
    pub timestamp: Option<chrono::DateTime<Utc>>,
    /// Caller references (or positions) of the messages it contains.
    pub refs: Vec<String>,
    /// How many characters of `text` the round's vector is made from, when that is not all of
    /// it: up to and including the first `assistant_chars` characters of the first long reply.
    pub vector_chars: Option<usize>,
    /// The round as it was stored before replies were kept whole, when that is not `text`:
    /// every reply cut to `assistant_chars`, and no line set in. The deduplication key is made from it, so a
    /// conversation stored then and sent again is found, not stored a second time.
    pub cut_text: Option<String>,
}

/// Where a line begins with the mark of a reply, however its role was written.
static REPLY_LINE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\n(assistant:)").expect("valid regex"));

/// `text` of a message with a line of the user's own that begins like a reply set in by a
/// space, so that the first line that does begin with "assistant:" is the reply
/// ([`user_words`]). A reply is left as it is.
fn set_in<'a>(role: &str, text: &'a str) -> Cow<'a, str> {
    if role.eq_ignore_ascii_case("assistant") {
        return Cow::Borrowed(text);
    }
    REPLY_LINE.replace_all(text, "\n $1")
}

fn own_lines(m: &Message) -> Cow<'_, str> {
    set_in(&m.role, m.content.trim())
}

/// Group messages into rounds: each user message plus the replies that follow it.
///
/// A reply is stored whole, so a detail far down a long answer is kept, found by the keyword
/// search and returned with its round (G38; before, the text past `assistant_chars` was stored
/// nowhere). The round's vector is made from the text up to `assistant_chars` characters into
/// the first long reply, so a long answer does not drown the user's own words in it.
pub fn build_rounds(messages: &[Message], assistant_chars: usize) -> Vec<Round> {
    let mut rounds: Vec<Round> = Vec::new();
    let mut cur: Option<Round> = None;
    // The current round with every reply cut, as it used to be stored (`Round::cut_text`).
    let mut cut = String::new();
    let close = |mut c: Round, cut: &mut String| {
        let cut = std::mem::take(cut);
        c.cut_text = (cut != c.text).then_some(cut);
        c
    };
    for (i, m) in messages.iter().enumerate() {
        let role = m.role.to_ascii_lowercase();
        let r = m.id.clone().unwrap_or_else(|| i.to_string());
        let is_user = role == "user" || role == "human" || role == "customer";
        if is_user || cur.is_none() {
            if let Some(c) = cur.take() {
                rounds.push(close(c, &mut cut));
            }
            cur = Some(Round { text: String::new(), focus: None, timestamp: m.timestamp, refs: vec![], vector_chars: None, cut_text: None });
        }
        let content = own_lines(m);
        let c = cur.as_mut().unwrap();
        if is_user && c.text.is_empty() && m.content.trim().chars().count() >= 20 {
            c.focus = Some(content.to_string());
        }
        if !c.text.is_empty() {
            c.text.push('\n');
            cut.push('\n');
        }
        c.text.push_str(&format!("{}: ", m.role));
        cut.push_str(&format!("{}: ", m.role));
        // The vector's part ends where the first long reply used to be cut: for a round that
        // ends with that reply, the same characters as were stored, and so the same vector
        // (and cache key). Replies after it are in the text, not in the vector.
        let head = if is_user { m.content.trim() } else { truncate_chars(&m.content, assistant_chars).trim() };
        if c.vector_chars.is_none() && head.chars().count() < m.content.trim().chars().count() {
            c.vector_chars = Some(c.text.chars().count() + set_in(&m.role, head).chars().count());
        }
        // As it used to be stored: with no line set in.
        cut.push_str(head);
        c.text.push_str(&content);
        c.refs.push(r);
        if c.timestamp.is_none() {
            c.timestamp = m.timestamp;
        }
    }
    if let Some(c) = cur {
        rounds.push(close(c, &mut cut));
    }
    // A round that is only the user's message needs no second vector.
    for r in rounds.iter_mut() {
        if r.refs.len() < 2 {
            r.focus = None;
        }
    }
    rounds
}

/// The metadata a revision takes from the version it replaces when it names none: all of it
/// but what was worked out from the old text. `vector_chars` is where the old text's vector
/// ends, and an `event_date` or a `planned_for` stored with the `observed_at` it was resolved
/// against is a date the rules or the extractor read in the old words: the revision's own
/// text is read again (the write gate dates a statement that has no `event_date`). A date the
/// caller gave, which has no `observed_at` beside it, is kept.
pub fn inherited_metadata(old: &serde_json::Value) -> serde_json::Value {
    let mut m = old.clone();
    if let Some(o) = m.as_object_mut() {
        o.remove("vector_chars");
        if o.contains_key("observed_at") && (o.contains_key("event_date") || o.contains_key("planned_for")) {
            o.remove("event_date");
            o.remove("planned_for");
            o.remove("observed_at");
        }
    }
    m
}

/// The text a record's vector is made from: all of its content, or, for a round with a long
/// reply, the first `metadata.vector_chars` characters of it ([`build_rounds`]). Every path
/// that embeds a stored record uses this (the write pipeline, an import, a re-embedding), so
/// a record's vector does not depend on how it came to be embedded.
pub fn vector_text(m: &Memory) -> &str {
    vector_part(&m.content, &m.metadata)
}

/// [`vector_text`] of a record given as its content and metadata.
pub fn vector_part<'a>(content: &'a str, metadata: &serde_json::Value) -> &'a str {
    match metadata.get("vector_chars").and_then(|n| n.as_u64()) {
        Some(n) => truncate_chars(content, n as usize).trim_end(),
        None => content,
    }
}

/// The vector's part of a record when it is not all of its content. Its vector is cached
/// under the key of this text, not of the content, so a store that erases a record removes
/// the cached vector of both (every representation goes, TR-WF-01).
pub fn cut_vector_part<'a>(content: &'a str, metadata: &serde_json::Value) -> Option<&'a str> {
    let part = vector_part(content, metadata);
    (part.len() != content.len()).then_some(part)
}

/// What a round's text says in the user's own words: the part before the assistant's reply,
/// nothing for a round that is only a reply, and all of a text with no reply marked
/// `assistant:` in it (a statement, a message between named people).
///
/// Relative time phrases are resolved from this part only. A reply that says "three weeks
/// ago" is a guess, an example or general knowledge, not when something happened to the user.
pub fn user_words(content: &str) -> &str {
    reply_at(content).map_or(content, |at| &content[..at.saturating_sub(1)])
}

/// Where the assistant's reply begins in a round's text: at its `assistant:`, whatever the
/// case the role was sent in.
pub(crate) fn reply_at(content: &str) -> Option<usize> {
    const MARK: &str = "assistant:";
    if content.get(..MARK.len()).is_some_and(|c| c.eq_ignore_ascii_case(MARK)) {
        return Some(0);
    }
    REPLY_LINE.find(content).map(|m| m.start() + 1)
}

/// Weighted reciprocal rank fusion of several probes' ranked lists. The first list's hit data
/// (keyword/vector ranks, similarity) is kept for a memory found by several probes.
fn fuse(lists: Vec<(Vec<Hit>, f32)>, rrf_k: f32, limit: usize) -> Vec<Hit> {
    let mut by_id: HashMap<Uuid, Hit> = HashMap::new();
    let mut score: HashMap<Uuid, f32> = HashMap::new();
    for (hits, w) in lists {
        for (rank, h) in hits.into_iter().enumerate() {
            *score.entry(h.memory.id).or_default() += w / (rrf_k + 1.0 + rank as f32);
            by_id.entry(h.memory.id).or_insert(h);
        }
    }
    let mut out: Vec<Hit> = by_id
        .into_values()
        .map(|mut h| {
            h.score = score[&h.memory.id];
            h
        })
        .collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.memory.id.cmp(&b.memory.id)));
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, c: &str) -> Message {
        Message { role: role.into(), content: c.into(), timestamp: None, id: None }
    }

    #[test]
    fn a_term_that_is_cut_off_takes_no_org_place() {
        // One place of two: the term has it, unless a promise and a working note come first.
        assert_eq!(org_places_left(1, 2, &[true, false, false]), 0);
        assert_eq!(org_places_left(1, 2, &[false, false, true]), 1);
        assert_eq!(org_places_left(1, 2, &[false, true]), 1);
        assert_eq!(org_places_left(2, 8, &[true, false]), 1);
        assert_eq!(org_places_left(2, 8, &[true, true, false]), 0);
        assert_eq!(org_places_left(2, 8, &[]), 2);
        assert_eq!(org_places_left(0, 1, &[false]), 0);
    }

    #[test]
    fn rounds_group_user_and_replies() {
        let r = build_rounds(&[msg("user", "hi"), msg("assistant", "hello"), msg("user", "I moved to Lisbon"), msg("assistant", "nice"), msg("assistant", "anything else?")], 100);
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].refs, vec!["2", "3", "4"]);
        assert!(r[1].text.starts_with("user: I moved to Lisbon"));
    }

    /// G38: a long reply is stored whole; the round's vector is made from the text up to the
    /// cut in its first long reply, and the round as it used to be stored (every reply cut)
    /// is kept for the deduplication key.
    #[test]
    fn a_long_reply_is_kept_whole_and_the_vector_keeps_its_part() {
        let long = format!("  Here are ten ideas. {} The tenth is the Sugar Factory.  ", "More. ".repeat(60));
        let r = build_rounds(&[msg("user", "Any dessert places in Orlando for me?"), msg("assistant", &long), msg("assistant", "Anything else?")], 100);
        assert_eq!(r.len(), 1);
        assert!(r[0].text.contains("The tenth is the Sugar Factory.") && r[0].text.ends_with("assistant: Anything else?"));
        let m = |text: &str, n: Option<usize>| {
            let mut metadata = serde_json::json!({});
            if let Some(n) = n {
                metadata["vector_chars"] = serde_json::json!(n);
            }
            vector_part(text, &metadata).to_string()
        };
        // The vector's part: up to the cut in the long reply, without the reply after it.
        let head = format!("user: Any dessert places in Orlando for me?\nassistant: {}", truncate_chars(&long, 100).trim());
        assert_eq!(m(&r[0].text, r[0].vector_chars), head);
        // What the round's text was before: each reply cut to `assistant_chars` and trimmed,
        // the later reply included. A second long reply was cut too.
        assert_eq!(r[0].cut_text.as_deref(), Some(format!("{head}\nassistant: Anything else?").as_str()));
        let two = build_rounds(&[msg("user", "Two lists, please."), msg("assistant", &long), msg("assistant", &long)], 100);
        let cut = truncate_chars(&long, 100).trim();
        assert_eq!(two[0].cut_text.as_deref(), Some(format!("user: Two lists, please.\nassistant: {cut}\nassistant: {cut}").as_str()));
        // A round that ends with its long reply was stored as the vector's part is now.
        let last = build_rounds(&[msg("user", "Any dessert places in Orlando for me?"), msg("assistant", &long)], 100);
        assert_eq!(last[0].cut_text.as_deref(), Some(head.as_str()));
        assert_eq!(m(&last[0].text, last[0].vector_chars), head);
        // A round whose replies are short is embedded whole, as before, and was stored as it is.
        let short = build_rounds(&[msg("user", "hi there"), msg("assistant", "hello")], 100);
        assert_eq!((short[0].vector_chars, m(&short[0].text, None)), (None, "user: hi there\nassistant: hello".to_string()));
        assert_eq!(short[0].cut_text, None);
        // A long message of the user was never cut, and does not end the vector's part.
        let wordy = build_rounds(&[msg("user", &"word ".repeat(80)), msg("assistant", "ok")], 100);
        assert_eq!((wordy[0].vector_chars, wordy[0].cut_text.as_deref()), (None, None));
        // Characters, not bytes: the cut never falls inside a letter.
        let accented = build_rounds(&[msg("user", "où?"), msg("assistant", &"é".repeat(300))], 100);
        assert_eq!(m(&accented[0].text, accented[0].vector_chars).chars().count(), "user: où?\nassistant: ".chars().count() + 100);
    }

    #[test]
    fn a_revision_does_not_inherit_what_was_read_in_the_old_text() {
        let old = serde_json::json!({ "round": 3, "vector_chars": 120, "event_date": "2023-07-14", "observed_at": "2023-07-15T10:00:00Z", "team": "blue" });
        assert_eq!(inherited_metadata(&old), serde_json::json!({ "round": 3, "team": "blue" }));
        // The day an extracted plan was planned for goes the same way.
        let plan = serde_json::json!({ "derived": true, "planned_for": "2023-08-02", "observed_at": "2023-07-15T10:00:00Z" });
        assert_eq!(inherited_metadata(&plan), serde_json::json!({ "derived": true }));
        // A date the caller gave has no `observed_at` beside it: it stays.
        for given in [serde_json::json!({ "event_date": "2023-07-14" }), serde_json::json!({ "planned_for": "2023-08-02" })] {
            assert_eq!(inherited_metadata(&given), given);
        }
    }

    /// A line of the user's own that begins like a reply is not where the reply begins.
    #[test]
    fn the_users_words_end_where_the_reply_begins() {
        let own = "My diary entry:\nassistant: I adopted a cat yesterday.";
        let r = build_rounds(&[msg("user", own), msg("assistant", "Lovely!\nassistant: indeed")], 100);
        assert_eq!(user_words(&r[0].text), "user: My diary entry:\n assistant: I adopted a cat yesterday.");
        assert_eq!(user_words(&build_rounds(&[msg("user", own)], 100)[0].text), "user: My diary entry:\n assistant: I adopted a cat yesterday.");
    }

    /// A reply is known by its role in any case; and a line set in leaves the key a round was
    /// stored under, and the text its second vector is made from, as they can be found again.
    #[test]
    fn a_line_that_is_set_in_changes_no_key() {
        assert_eq!(user_words("User: hi\nAssistant: Was that yesterday?"), "User: hi");
        assert_eq!((user_words("ASSISTANT: hello"), user_words("user: hi")), ("", "user: hi"));
        let own = "My diary entry:\nAssistant: I adopted a cat yesterday.";
        let alone = build_rounds(&[msg("user", own)], 100);
        assert_eq!(user_words(&alone[0].text), "user: My diary entry:\n Assistant: I adopted a cat yesterday.");
        assert_eq!(alone[0].cut_text.as_deref(), Some(format!("user: {own}").as_str()));
        let r = build_rounds(&[msg("user", own), msg("Assistant", "Lovely!")], 100);
        assert_eq!(r[0].cut_text.as_deref(), Some(format!("user: {own}\nAssistant: Lovely!").as_str()));
        let focus = r[0].focus.clone().unwrap();
        assert_eq!(crate::reembed::recover_focus(&r[0].text, &content_hash(&focus), &[""]), Some(focus));
    }

    #[test]
    fn leading_assistant_message_gets_own_round() {
        let r = build_rounds(&[msg("assistant", "Welcome!"), msg("user", "thanks")], 100);
        assert_eq!(r.len(), 2);
    }
}
