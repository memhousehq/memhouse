// SPDX-License-Identifier: Apache-2.0
//! Adapter interfaces (TR-CORE-02). The engine only talks to these.

use crate::types::*;
use async_trait::async_trait;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    Query,
    Passage,
}

#[async_trait]
pub trait Embedder: Send + Sync {
    /// Stable identifier (provider + model), stored with every record.
    fn id(&self) -> &str;
    fn dim(&self) -> usize;
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>>;
    /// The same for texts an erasure may remove meanwhile. An embedder that sends them away in
    /// several requests, or sends one again after a failure, overrides it and asks `may` before
    /// each: the default asks once.
    async fn embed_while(&self, texts: &[String], kind: EmbedKind, may: &dyn MaySend) -> anyhow::Result<Vec<Vec<f32>>> {
        may.check().await?;
        self.embed(texts, kind).await
    }
}

/// Whether texts may still be given to a model ([`Embedder::embed_while`],
/// [`ChatModel::chat_while`]).
#[async_trait]
pub trait MaySend: Send + Sync {
    /// An error when they may not, for instance because what they were taken from is erased.
    async fn check(&self) -> anyhow::Result<()>;
}

/// The refusal of a [`MaySend`]: what a text was taken from was erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("what the text was taken from was deleted meanwhile: it is not sent to a model")]
pub struct Withdrawn;

/// Texts that nothing takes back.
pub struct Always;

#[async_trait]
impl MaySend for Always {
    async fn check(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
pub trait Reranker: Send + Sync {
    fn id(&self) -> &str;
    /// One relevance score per document, same order as `docs`.
    async fn rerank(&self, query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>>;
}

/// A chat model used by background enrichment.
#[async_trait]
pub trait ChatModel: Send + Sync {
    fn id(&self) -> String;
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)>;
    /// The same for a text an erasure may remove meanwhile. The caller has asked `may` before the
    /// first request; a model that sends the text again after a failure overrides this and asks
    /// before each further one.
    async fn chat_while(&self, system: &str, user: &str, _may: &dyn MaySend) -> anyhow::Result<(String, LlmUsage)> {
        self.chat(system, user).await
    }
    /// What the model charges, when that is known before a call (a configured price): a
    /// tenant's budget then reserves the call's largest cost (ECON-06). `None`: the cost is
    /// known only from what the provider reports afterwards, if it reports one.
    fn pricing(&self) -> Option<crate::economics::Pricing> {
        None
    }
    /// How long the model can't be called for (a subscription's usage limit, a command line
    /// that is not signed in). Workers claim no job meanwhile. `None`: it can be called.
    fn paused(&self) -> Option<std::time::Duration> {
        None
    }
}

/// A [`ChatModel`]'s error when the call failed for a reason that has nothing to do with the
/// job: the job is put back as it was, without using up one of its attempts.
#[derive(Debug)]
pub struct ModelUnavailable {
    pub reason: String,
    pub retry_after: std::time::Duration,
}

impl std::fmt::Display for ModelUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for ModelUnavailable {}

/// Finds and redacts personal data and secrets before anything is stored (TR-MS-01, GOV-05).
/// The deterministic rules of [`crate::gate`] are the implementation today; a model-based
/// detector plugs in here.
#[async_trait]
pub trait PiiDetector: Send + Sync {
    fn id(&self) -> &str;
    /// The text with every match of `categories` replaced, and the categories found (each once).
    async fn redact(&self, text: &str, categories: &[String]) -> anyhow::Result<(String, Vec<String>)>;
}

/// Reads what a statement asserts for the write gate (QUAL-02, TR-MS-01): rules first
/// ([`crate::classify::RuleClassifier`]), a small model behind the same interface.
#[async_trait]
pub trait Classifier: Send + Sync {
    fn id(&self) -> String;
    async fn classify(&self, text: &str, kind: MemoryKind, lang: &crate::lang::Detected) -> anyhow::Result<crate::classify::Classification>;
    /// The same for a write of `tenant`: a classifier with per-tenant limits (the tiered one's
    /// cap on large-model calls) counts against it. The write gate calls this one.
    async fn classify_for(&self, _tenant: &str, text: &str, kind: MemoryKind, lang: &crate::lang::Detected) -> anyhow::Result<crate::classify::Classification> {
        self.classify(text, kind, lang).await
    }
    /// The same, with every model call made through the tenant's budget (ECON-06): the write
    /// gate calls this one. A classifier that asks a model overrides it, and reads the
    /// statement with its rules when the budget refuses the call: the gate is never skipped.
    /// One without a model needs nothing more than `classify_for`.
    async fn classify_within(
        &self,
        _gate: &crate::economics::ModelGate,
        who: &crate::economics::Spender<'_>,
        text: &str,
        kind: MemoryKind,
        lang: &crate::lang::Detected,
    ) -> anyhow::Result<crate::classify::Classification> {
        self.classify_for(who.tenant, text, kind, lang).await
    }
}

/// The intake queue (ADR 0004, TR-LT-05): a write is acknowledged once its redacted proposal is
/// here, durably. Postgres implements it as a table claimed with `SKIP LOCKED`; Scale swaps in a
/// log (G31) without touching the pipeline stages.
#[async_trait]
pub trait IntakeQueue: Send + Sync {
    fn name(&self) -> &'static str;
    /// Durable on return.
    async fn enqueue(&self, p: &crate::intake::Proposal) -> anyhow::Result<()>;
    /// Claim up to `limit` proposals: pending ones whose retry time has come, or running ones
    /// whose lease expired. Proposals of one subject are handed out one at a time, in the order
    /// they were queued (so a correction lands after what it corrects). `subject` (tenant,
    /// subject) limits the claim to one subject.
    async fn claim(&self, limit: usize, lease_secs: u64, subject: Option<(&str, &str)>) -> anyhow::Result<Vec<crate::intake::IntakeJob>>;
    /// Mark a proposal finished (a no-op when the store did it in the insert's transaction).
    async fn finish(&self, id: Uuid, outcome: &serde_json::Value) -> anyhow::Result<()>;
    /// A failed attempt: retry after a backoff, or, with `dead`, set the proposal aside (TR-IN-07).
    /// `keep_payload` keeps a dead proposal's content for the operator when its records could
    /// not be stored; a proposal that will be retried always keeps its content.
    /// `attempt` is the claim's attempt number: a worker whose lease expired and was claimed
    /// again changes nothing.
    async fn fail(&self, id: Uuid, attempt: i32, error: &str, dead: bool, keep_payload: bool) -> anyhow::Result<()>;
    /// The record with this id while its proposal is unfinished (as a `candidate`) or dead and
    /// not stored (as `quarantined`).
    async fn pending(&self, tenant: &str, record_id: Uuid) -> anyhow::Result<Option<Memory>>;
    /// Whether a proposal is unfinished and still has every record it was claimed with: an
    /// erasure takes the record out of it, or all of it.
    async fn holds(&self, p: &crate::intake::Proposal) -> anyhow::Result<bool>;
    /// The id of the unfinished proposal holding this record.
    async fn pending_proposal(&self, tenant: &str, record_id: Uuid) -> anyhow::Result<Option<Uuid>>;
    /// The commitments about an outside object that unfinished proposals of a tenant hold, in
    /// the order they were queued: those that name it (`metadata.commitment.ref`), and those
    /// that name none in `own_subject`, the object's own. Accepted, and not stored yet.
    async fn pending_commitments(&self, tenant: &str, object: &crate::commitment::CommitmentRef, own_subject: Option<&str>) -> anyhow::Result<Vec<Memory>>;
    /// Whether the proposal is still pending or running.
    async fn unfinished(&self, id: Uuid) -> anyhow::Result<bool>;
    /// Whether any proposal of this subject is still pending or running.
    async fn subject_unfinished(&self, tenant: &str, subject: &str) -> anyhow::Result<bool>;
    /// What the pipeline decided for a finished proposal, while it is kept.
    async fn outcome(&self, id: Uuid) -> anyhow::Result<Option<serde_json::Value>>;
    async fn status(&self, tenant: Option<&str>) -> anyhow::Result<IntakeStatus>;
    /// Delete finished proposals older than this (the pending index stays small).
    async fn prune(&self, done_older_than_secs: u64) -> anyhow::Result<u64>;
    /// Drop unfinished proposals of a subject, a tenant, or by a user, agent or source (erasure,
    /// TR-WF-01). With `ForgetScope::Record` only that record leaves its proposal (the proposal
    /// goes when it was the last). A record that was only queued leaves a `memory` row in the
    /// deletion ledger, in every scope but subject and tenant, whose erasure has a row of its own:
    /// a restore must not bring the queued copy back (TR-WF-03). Returns how many proposals changed.
    async fn discard(&self, tenant: &str, scope: ForgetScope, value: &str) -> anyhow::Result<u64>;
    /// `discard` for a deletion request: an error, having dropped nothing, once the request is
    /// completed (as `Store::erase_for`), decided in the transaction that drops them.
    async fn discard_for(&self, tenant: &str, scope: ForgetScope, value: &str, _request: Uuid) -> anyhow::Result<u64> {
        self.discard(tenant, scope, value).await
    }
}

/// Builds the audit events of an observation from the changes it made.
pub type ObservationAudit<'a> = dyn for<'r> Fn(&'r [RefChange]) -> Vec<crate::intake::AuditEntry> + Send + Sync + 'a;
/// Builds the audit events of a revalidation from (before, written, after).
pub type RevalidationAudit<'a> = dyn for<'r> Fn(&'r [CodeRef], &'r [CodeRef], &'r [CodeRef]) -> Vec<crate::intake::AuditEntry> + Send + Sync + 'a;
/// No audit event (the conformance kit, tests).
pub fn no_audit(_: &[RefChange]) -> Vec<crate::intake::AuditEntry> {
    vec![]
}
/// No audit event of a revalidation.
pub fn no_revalidation_audit(_: &[CodeRef], _: &[CodeRef], _: &[CodeRef]) -> Vec<crate::intake::AuditEntry> {
    vec![]
}

/// Which held candidates a write is compared with (see [`Store::nearest_held`]).
#[derive(Debug, Clone, Copy)]
pub struct Held<'a> {
    /// `metadata.held`: `plan` or `signal`.
    pub reason: &'a str,
    /// Only this kind, if given.
    pub kind: Option<MemoryKind>,
    /// Only records of exactly this scope.
    pub scope: &'a Scope,
    /// Only records whose `metadata.counted` is this (`Some(None)`: those without one). Part
    /// of the lookup, not a filter on its result: nearer records of the other sort must not
    /// use up the limit.
    pub counted: Option<Option<&'a str>>,
    /// Only records with exactly these labels. A held record is counted, confirmed or
    /// committed by a write with its own labels and no other: a caller writes no label it is
    /// denied, so it can neither change nor learn of a held record that carries one.
    pub labels: &'a [String],
}

#[async_trait]
pub trait Store: Send + Sync {
    async fn migrate(&self, dim: usize, embedder_id: &str) -> anyhow::Result<()>;
    async fn insert(&self, records: &[NewMemory]) -> anyhow::Result<()>;
    /// The intake queue kept in this store, if it has one (Postgres: a table in the same
    /// database, so a proposal's insert and its completion commit together).
    /// The enabled languages and the text-search configuration of each (G36): the store indexes
    /// a record's text with the configuration of its language, and a recall's keyword search
    /// probes every configuration.
    fn set_languages(&self, _text_search: &[(String, String)]) {}

    /// Fails, naming the configuration, when the database lacks one a language pack names.
    async fn check_text_search(&self, _configs: &[String]) -> anyhow::Result<()> {
        Ok(())
    }

    fn intake_queue(&self) -> Option<std::sync::Arc<dyn IntakeQueue>> {
        None
    }
    /// The insert stage (TR-IN-03, TR-IN-04): write what the pipeline decided for one proposal in
    /// one transaction: records with their structured rows, supersessions, confirmations, the
    /// enrichment job, the proposal's completion and the audit events. Returns false, writing
    /// nothing, when the proposal was already applied or has been discarded (erased meanwhile).
    async fn apply_intake(&self, _w: &crate::intake::IntakeWrite) -> anyhow::Result<bool> {
        anyhow::bail!("this store has no write pipeline")
    }
    /// Structured records of a subject matched exactly (HYB-02): of `record_type` if given,
    /// whose attributes contain `attrs` if given, and, if `values` is not empty, with a top-level
    /// attribute equal to one of them (case-insensitive). Filtered like recall (`q`'s status,
    /// labels, validity and scope rules); at most `q.limit`, newest first.
    async fn structured_lookup(&self, _q: &SearchQuery, _record_type: Option<&str>, _attrs: Option<&serde_json::Value>, _values: &[String]) -> anyhow::Result<Vec<Hit>> {
        Ok(vec![])
    }
    /// Unexpired records of a subject the gate holds as candidates for the reason `held`
    /// (`metadata.held`: `plan` for plans awaiting their event, `signal` for inferred preferences
    /// awaiting a repeat), most similar first. Candidates waiting for a reviewer are not among them.
    /// Only records of exactly `scope`, and of `kind` if given: filtered before the limit, so
    /// closer candidates of other scopes never hide one of the write's own.
    async fn nearest_held(&self, _tenant: &str, _subject: &str, _embedding: &[f32], _limit: usize, _which: &Held<'_>) -> anyhow::Result<Vec<(Uuid, f32)>> {
        Ok(vec![])
    }
    /// One hybrid statement per subject: keyword + vector candidates fused by RRF.
    async fn search(&self, q: &SearchQuery) -> anyhow::Result<Vec<Hit>>;
    /// Several probes of one recall. Stores that can run them as one statement do (PERF-02).
    async fn search_many(&self, qs: &[SearchQuery]) -> anyhow::Result<Vec<Vec<Hit>>> {
        futures::future::try_join_all(qs.iter().map(|q| self.search(q))).await
    }
    /// Database round trips a recall with this many probes makes.
    fn statements_per_recall(&self, probes: usize) -> usize {
        probes
    }
    /// `search` without any filter but tenant and subject: the candidates a recall explanation
    /// classifies (GOV-04).
    async fn search_unfiltered(&self, _q: &SearchQuery) -> anyhow::Result<Vec<Hit>> {
        anyhow::bail!("this store can't explain recalls")
    }
    /// The query plan of `search` for these parameters (stores with a planner), so tests can check
    /// that recall never scans outside the subject (TR-RQ-01).
    async fn search_plan(&self, _q: &SearchQuery) -> anyhow::Result<Option<serde_json::Value>> {
        Ok(None)
    }
    async fn get(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<Memory>>;
    async fn list(&self, q: &ListQuery) -> anyhow::Result<Vec<Memory>>;
    /// The record of the subject whose content hash matches (exact dedup), superseded ones
    /// aside. Several records can share a hash: a held candidate and the rejected repeats that
    /// were counted on it. The answer must not depend on how the store happens to lay rows
    /// out: a committed record first, then a candidate, then any other; the oldest of those
    /// (`created_at`, then id). A record the worker rejected for a policy that changed while it was
    /// queued is no answer: rejected, with [`crate::intake::REJECTED_FOR`] in its metadata and in
    /// its own `memory.reject` audit event. A record with the mark and no such event is.
    async fn find_by_hash(&self, tenant: &str, subject: &str, hash: &str) -> anyhow::Result<Option<Uuid>>;
    /// Which of these content hashes the subject already has (batch dedup for ingest), without the
    /// records [`Store::find_by_hash`] does not answer with.
    async fn existing_hashes(&self, tenant: &str, subject: &str, hashes: &[String]) -> anyhow::Result<std::collections::HashSet<String>>;
    /// Most similar committed record of the same kind (near-dup check).
    async fn nearest(&self, tenant: &str, subject: &str, kind: MemoryKind, embedding: &[f32]) -> anyhow::Result<Option<(Uuid, f32)>>;
    /// The `n` most similar committed records of the same kind and exactly the same scope, most
    /// similar first (the gate's duplicate, correction and update candidates). A write never
    /// deduplicates against or supersedes a record of another scope (MEM-04).
    async fn nearest_many(&self, tenant: &str, subject: &str, kind: MemoryKind, embedding: &[f32], n: usize, scope: &Scope) -> anyhow::Result<Vec<(Uuid, f32)>>;
    async fn set_superseded(&self, tenant: &str, id: Uuid, by: Uuid) -> anyhow::Result<bool>;
    async fn set_status(&self, tenant: &str, id: Uuid, status: MemoryStatus) -> anyhow::Result<bool>;
    /// Hard delete of one record and every derived representation; records the deletion in the ledger.
    async fn delete(&self, tenant: &str, id: Uuid, actor: &str) -> anyhow::Result<bool>;
    /// Erase everything held about a subject. Returns the number of records removed.
    /// `purge_cache` also removes the subject's cached vectors (always true for erasure requests).
    async fn delete_subject(&self, tenant: &str, subject: &str, actor: &str, purge_cache: bool) -> anyhow::Result<u64>;
    /// Retention (MEM-01): delete records of a kind written more than `days` ago, with the same
    /// cascade as `delete` (cached vectors, derived facts, enrichment jobs, cached extractions,
    /// ledger rows). Records promoted from them stay. Returns records plus derived facts removed.
    async fn purge_older_than(&self, tenant: &str, kind: MemoryKind, days: u32) -> anyhow::Result<u64>;
    /// A session wrote working memory: its committed working records that follow the session
    /// (`metadata.ttl = "session"`) now expire at `until`, if that is later (MEM-01: end of
    /// session plus the TTL). Returns how many moved.
    async fn session_extend(&self, _tenant: &str, _subject: &str, _session: &str, _until: chrono::DateTime<chrono::Utc>) -> anyhow::Result<u64> {
        Ok(0)
    }

    // Evaluation suites and runs (QUAL-04).
    /// Store a tenant's suite, replacing one of the same name.
    async fn eval_suite_put(&self, _s: &crate::eval::StoredSuite) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no evaluation suites")
    }
    /// A tenant's suites, by name.
    async fn eval_suites(&self, _tenant: &str) -> anyhow::Result<Vec<crate::eval::StoredSuite>> {
        Ok(vec![])
    }
    /// The tenants that have suites.
    async fn eval_tenants(&self) -> anyhow::Result<Vec<String>> {
        Ok(vec![])
    }
    async fn eval_suite_delete(&self, _tenant: &str, _name: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Keep the result of a replay, with the policy version it ran under.
    async fn eval_run_put(&self, _r: &crate::eval::EvalRun) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no evaluation runs")
    }
    /// The newest replay of a suite's items (by hash) that did not belong to a failed gate: the
    /// reference a gate compares with. Only a replay scored under `scoring` (its fingerprint's;
    /// a stored replay without one has 0) is one: a newer replay of a build that scores
    /// another way does not hide it. Nor is one under a policy merged from several layers
    /// (`policy::LAYERED_PREFIX`), which is not what the tenant runs. Looked up as such, not within a page of recent runs.
    async fn eval_reference(&self, tenant: &str, suite: &str, suite_hash: &str, scoring: u32) -> anyhow::Result<Option<crate::eval::EvalRun>> {
        Ok(self.eval_runs(tenant, Some(suite), usize::MAX >> 1).await?.into_iter().find(|r| {
            r.suite_hash == suite_hash && r.fingerprint.scoring == scoring && r.gate_passed != Some(false) && !r.policy_version.starts_with(crate::policy::LAYERED_PREFIX)
        }))
    }
    /// A tenant's replays, newest first, of one suite or of all.
    async fn eval_runs(&self, _tenant: &str, _suite: Option<&str>, _limit: usize) -> anyhow::Result<Vec<crate::eval::EvalRun>> {
        Ok(vec![])
    }

    // Grants between agents (INT-06).
    /// Store a grant and its audit event in one transaction: no grant is ever active unaudited.
    async fn grant_put(&self, _g: &Grant, _audit: &crate::intake::AuditEntry) -> anyhow::Result<()> {
        anyhow::bail!("this store has no grants")
    }
    /// Grants of a tenant, newest first. For one agent (`grantee`): every grant given to it that
    /// is active now, however many (what authorization reads). Without: the newest 1,000 in any
    /// state (a listing).
    async fn grants(&self, _tenant: &str, _grantee: Option<&str>) -> anyhow::Result<Vec<Grant>> {
        Ok(vec![])
    }
    /// Revoke a grant now, with its audit event in the same transaction. False, writing
    /// nothing, if it doesn't exist or was revoked already.
    async fn grant_revoke(&self, _tenant: &str, _id: Uuid, _audit: &crate::intake::AuditEntry) -> anyhow::Result<bool> {
        anyhow::bail!("this store has no grants")
    }
    // Relationships between principals and subjects (ACC-01).
    /// Store a relationship and its audit event in one transaction, as the tenant's next change,
    /// whose number is returned and added to the event's detail as `changed`. Changes of one
    /// tenant are numbered in the order they are committed.
    async fn relationship_put(&self, _r: &crate::relations::Relationship, _audit: &crate::intake::AuditEntry) -> anyhow::Result<u64> {
        anyhow::bail!("this store has no relationships")
    }
    /// A tenant's relationships that match the filter, newest first by id, after `cursor`.
    /// Without `ended`, only those that were not ended (their validity may be over all the same).
    async fn relationships(
        &self,
        _tenant: &str,
        _filter: &crate::relations::RelationshipFilter,
        _ended: bool,
        _cursor: Option<Uuid>,
        _limit: usize,
    ) -> anyhow::Result<Vec<crate::relations::Relationship>> {
        Ok(vec![])
    }
    /// End every relationship that matches and was not ended, now, as one change, with one audit
    /// event (its detail gets `ended`, their number, and `changed`). Nothing is written if none
    /// matches.
    async fn relationships_end(
        &self,
        _tenant: &str,
        _filter: &crate::relations::RelationshipFilter,
        _audit: &crate::intake::AuditEntry,
    ) -> anyhow::Result<crate::relations::RelationshipsEnded> {
        anyhow::bail!("this store has no relationships")
    }
    /// What `relations::evaluate` needs to decide about one principal and one subject at a moment:
    /// every relationship that holds then, apart from its purpose, and is a membership the
    /// principal's groups are found by, or leads from the principal or one of those groups to the
    /// subject. It may return others too. Groups are followed for `relations::MAX_MEMBERSHIPS`.
    async fn relationships_reaching(
        &self,
        _tenant: &str,
        _principal: &str,
        _subject: &str,
        _at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Vec<crate::relations::Relationship>> {
        anyhow::bail!("this store has no relationships")
    }
    /// The number of the tenant's newest change of relationships; 0 before the first (TR-AZ-03).
    async fn relationships_changed(&self, _tenant: &str) -> anyhow::Result<u64> {
        anyhow::bail!("this store has no relationships")
    }
    /// A promotion whose text and scope equal an existing promoted record's: add its sources,
    /// their kinds and labels to that record, with the `memory.promote` event, in one
    /// transaction that also checks the sources are still stored. False if `id` is not a
    /// promoted record (nothing is changed).
    async fn promotion_merge(
        &self,
        _tenant: &str,
        _id: Uuid,
        _sources: &[Uuid],
        _kinds: &[String],
        _labels: &[String],
        _audit: &crate::intake::AuditEntry,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("this store can't merge promotions")
    }
    async fn embed_cache_get(&self, model: &str, hashes: &[String]) -> anyhow::Result<Vec<(String, Vec<f32>)>>;
    async fn embed_cache_put(&self, model: &str, items: &[(String, Vec<f32>)]) -> anyhow::Result<()>;
    async fn audit(&self, actor: &str, action: &str, tenant: &str, subject: Option<&str>, memory_id: Option<Uuid>, detail: serde_json::Value) -> anyhow::Result<()>;
    async fn audit_log(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<AuditEvent>>;
    /// Recompute the hash chain. Returns (events checked, first broken event id).
    async fn audit_verify(&self) -> anyhow::Result<(u64, Option<i64>)>;
    async fn stats(&self, tenant: &str) -> anyhow::Result<Stats>;
    async fn subjects(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<(String, i64)>>;
    /// The subjects a suite can be sampled from (TPL-08), those written to last first: with a
    /// record in any state but quarantine, and of any type but working memory. A subject that
    /// has only a held plan or an open commitment is one of them, unlike in `subjects`.
    async fn subjects_sampled(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<String>>;
    /// Records by id, in any order (missing ids are skipped).
    async fn get_many(&self, tenant: &str, ids: &[Uuid]) -> anyhow::Result<Vec<Memory>>;

    // Enrichment queue (one row per ingested session), claimed with SKIP LOCKED.
    async fn enrich_enqueue(&self, tenant: &str, subject: &str, session_id: &str, round_ids: &[Uuid]) -> anyhow::Result<i64>;
    /// Claim up to `limit` pending jobs (or running ones whose lease expired).
    async fn enrich_claim(&self, limit: usize, lease_secs: i64) -> anyhow::Result<Vec<EnrichJob>>;
    /// The same for one subject only: what a replay or a test uses, so it never takes a job of
    /// another subject or tenant.
    async fn enrich_claim_for(&self, _tenant: &str, _subject: &str, _limit: usize, _lease_secs: i64) -> anyhow::Result<Vec<EnrichJob>> {
        anyhow::bail!("this store cannot claim enrichment jobs of one subject")
    }
    /// Mark a claimed job done. `attempt` is as in `enrich_fail`: a worker that lost its claim
    /// must not end the wait another has put the job in.
    async fn enrich_finish(&self, id: i64, attempt: i32, cache_key: Option<&str>, outcome: &EnrichOutcome) -> anyhow::Result<()>;
    /// Retry later, or mark failed after `max_attempts`. `attempt` is the claim that failed
    /// ([`EnrichJob::attempts`]). When the job is no longer running under it (the lease ran out
    /// and another worker claimed, finished or deferred the job), nothing changes.
    async fn enrich_fail(&self, id: i64, attempt: i32, error: &str, max_attempts: i32) -> anyhow::Result<()>;
    /// Put a claimed job back for `delay_secs` without counting the attempt: the model could
    /// not be called, which says nothing about the job. `attempt` is as in `enrich_fail`. The
    /// default counts the attempt and never gives up.
    async fn enrich_release(&self, id: i64, attempt: i32, reason: &str, _delay_secs: i64) -> anyhow::Result<()> {
        self.enrich_fail(id, attempt, reason, i32::MAX).await
    }
    async fn enrich_status(&self, tenant: &str, subject: Option<&str>) -> anyhow::Result<EnrichStatus>;
    /// Outcomes of finished jobs (for cost and lag reports).
    async fn enrich_outcomes(&self, tenant: &str, subject: &str) -> anyhow::Result<Vec<EnrichOutcome>>;
    /// Content-addressed cache of extraction answers (purged with the subject on erasure).
    async fn llm_cache_get(&self, key: &str) -> anyhow::Result<Option<String>>;
    async fn llm_cache_put(&self, key: &str, model: &str, text: &str) -> anyhow::Result<()>;
    /// Cache the answer to an extraction of job `job` and record its key on the job (which may
    /// hold several, comma-separated: one per model that read the session), in one transaction:
    /// the erasure that removes the job with any of its rounds then finds the entry whenever
    /// it runs, also between the model call and the end of the job. Returns false, storing
    /// nothing, when the job is gone: its rounds were deleted during the call, and nothing
    /// derived from them is kept (TR-WF-01). The default caches without that guarantee.
    async fn llm_cache_put_for(&self, _job: i64, key: &str, model: &str, text: &str) -> anyhow::Result<bool> {
        self.llm_cache_put(key, model, text).await.map(|_| true)
    }

    // Schema v2: the rest of a logical record, links, policies and request keys.
    /// Full records for an export, in id order after `after` (TR-CORE-03).
    async fn export_records(&self, tenant: &str, subject: Option<&str>, after: Option<Uuid>, limit: usize) -> anyhow::Result<Vec<crate::format::RecordLine>>;
    async fn export_links(&self, tenant: &str, subject: Option<&str>) -> anyhow::Result<Vec<Link>>;
    async fn export_policies(&self) -> anyhow::Result<Vec<crate::format::PolicyLine>>;
    /// Insert records exactly as given (ids, states, timestamps, provenance); ids already present
    /// are skipped. Returns how many were inserted.
    async fn import_records(&self, rows: &[ImportRow]) -> anyhow::Result<u64>;
    /// Record a compiled policy version (first write wins).
    async fn policy_put(&self, policy: &crate::format::PolicyLine) -> anyhow::Result<()>;
    /// A compiled policy body by version (`None` if never recorded).
    async fn policy_body(&self, version: &str) -> anyhow::Result<Option<serde_json::Value>>;
    // Policy specs (G08): numbered versions per tenant, approval and activations. From G24 a
    // spec is for one layer of its tenant (POL-06) and an activation says which: the empty key
    // is the tenant-wide policy, `team:<id>` and `agent:<id>` the layers under it
    // (`policy::layer_key_of`). The methods without a layer are the tenant-wide policy's.
    /// Store a spec as the tenant's next version, `proposed`.
    async fn policy_propose(
        &self,
        tenant: &str,
        name: &str,
        spec: &serde_json::Value,
        spec_hash: &str,
        by: &str,
        note: Option<&str>,
    ) -> anyhow::Result<crate::policy::PolicySpecRecord> {
        self.policy_propose_commit(&crate::policy::PolicyProposal {
            tenant: tenant.to_string(),
            name: name.to_string(),
            spec: spec.clone(),
            spec_hash: spec_hash.to_string(),
            by: by.to_string(),
            note: note.map(str::to_string),
            if_active: None,
            audit: vec![],
        })
        .await
    }
    /// Store a spec as the tenant's next version, `proposed`, and write the proposal's audit
    /// events, each with the version's number as `version` in its detail
    /// ([`crate::policy::PolicyProposal::audit_for`]), in one transaction: both or neither. Neither,
    /// and a conflict, where `if_active` does not hold.
    async fn policy_propose_commit(&self, proposal: &crate::policy::PolicyProposal) -> anyhow::Result<crate::policy::PolicySpecRecord>;
    async fn policy_spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<crate::policy::PolicySpecRecord>>;
    /// Every spec version of a tenant, of every layer, oldest first.
    async fn policy_specs(&self, tenant: &str) -> anyhow::Result<Vec<crate::policy::PolicySpecRecord>>;
    /// Mark a `proposed` version approved and activate it, in one transaction. False if it
    /// was not `proposed`. With `gate`, the same transaction first compares the tenant's
    /// suites and, if named, its last activation with what the regression gate read, and
    /// answers a conflict (`policy::gate_inputs_changed`), writing nothing, if they differ.
    /// [`Store::policy_commit`] of the tenant-wide policy without an audit event.
    async fn policy_approve(&self, tenant: &str, version: u32, approver: &str, compiled: &str, gate: Option<&crate::policy::GateInputs>) -> anyhow::Result<bool> {
        use crate::policy::{LayerChange, PolicyCommit};
        let commit = PolicyCommit::new(tenant, "", LayerChange::Approve { version }, approver, compiled);
        self.policy_commit(&PolicyCommit { gate: gate.cloned(), ..commit }).await
    }
    /// Activate an approved version, or the default policy (`None`). The store refuses a
    /// version that is not approved. [`Store::policy_commit`] of the tenant-wide policy without
    /// a condition or an audit event.
    async fn policy_activate(&self, tenant: &str, version: Option<u32>, compiled: &str, action: &str, by: &str) -> anyhow::Result<()> {
        use crate::policy::{LayerChange, PolicyCommit};
        self.policy_commit(&PolicyCommit::new(tenant, "", LayerChange::Activate { version, action: action.into() }, by, compiled)).await?;
        Ok(())
    }
    /// An approval or a rollback as one transaction ([`crate::policy::PolicyCommit`]). Under
    /// the tenant's lock (the one [`Store::template_commit`] takes): check `gate`, `if_last` (the
    /// layer's last activation, id and version), `if_layers` (the last activation, id and
    /// version, of every layer that has a version active, the tenant-wide one included) and
    /// `if_teams` (the team of each named principal of the tenant, read again inside the
    /// transaction and compared with `policy::team_is`); check that the version's spec is
    /// for the layer (`policy::layer_key_of` of its stored spec); then write the approval and
    /// activation, or the activation, and every audit event. A condition that does not hold
    /// is a conflict (`policy::activation_changed`, `policy::layers_changed`,
    /// `policy::team_changed`). A store whose principal updates can run beside this
    /// transaction makes them wait for it (Postgres: `principal_put` takes the tenant's
    /// lock); a version of
    /// another layer is `policy::wrong_layer`; a version that is not approved is not
    /// activated. `Ok(false)` only for an approval of a version that is not `proposed`.
    /// Whenever the result is not `Ok(true)`, nothing was written, the audit events included.
    async fn policy_commit(&self, commit: &crate::policy::PolicyCommit) -> anyhow::Result<bool>;
    /// The tenant-wide spec activated last, if a spec (not the default policy) is active.
    async fn policy_active(&self, tenant: &str) -> anyhow::Result<Option<crate::policy::PolicySpecRecord>>;
    /// The spec active in each layer of the tenant that has one, the tenant-wide one included,
    /// in version order, with the id of the activation it is active by. One read: a policy
    /// command holds its commit to it (`PolicyCommit::if_layers`).
    async fn policy_active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, crate::policy::PolicySpecRecord)>>;
    /// Activations of the tenant-wide policy, newest first.
    async fn policy_history(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<crate::policy::PolicyActivation>> {
        self.policy_history_in(tenant, "", limit).await
    }
    /// Activations of one layer, newest first.
    async fn policy_history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<crate::policy::PolicyActivation>>;
    /// Add a link between two subjects (an existing one is left as it is).
    async fn link_put(&self, link: &Link) -> anyhow::Result<()>;
    async fn links(&self, tenant: &str, subject: &str) -> anyhow::Result<Vec<Link>>;
    /// Add a link and its audit event, in one transaction, and return it. One that exists (the
    /// same subjects and type) is returned as stored, and nothing is written. It waits for an
    /// erasure of either subject that is under way.
    async fn link_create(&self, _link: &Link, _audit: &crate::intake::AuditEntry) -> anyhow::Result<Link> {
        anyhow::bail!("this store can't add links through the API")
    }
    /// Remove a link and add the audit event, in one transaction; `false`, and nothing written, if
    /// there is none.
    async fn link_delete(&self, _tenant: &str, _subject: &str, _linked_subject: &str, _link_type: &str, _audit: &crate::intake::AuditEntry) -> anyhow::Result<bool> {
        anyhow::bail!("this store can't remove links")
    }
    /// The stored (request hash, response) for an idempotency key (CORE-06).
    async fn request_get(&self, tenant: &str, key: &str) -> anyhow::Result<Option<(String, serde_json::Value)>>;
    async fn request_put(&self, tenant: &str, key: &str, subject: &str, operation: &str, request_hash: &str, response: &serde_json::Value) -> anyhow::Result<()>;
    /// Move records past `expires_at` to `expired` (working memory). Returns how many.
    async fn expire_due(&self, tenant: &str) -> anyhow::Result<u64>;
    /// Structured records of a subject by type, matched exactly on attributes (HYB-02).
    async fn structured_query(&self, tenant: &str, subject: &str, record_type: &str, attrs: &serde_json::Value) -> anyhow::Result<Vec<(Uuid, serde_json::Value)>>;
    /// The structured form and code references stored under a record's id.
    async fn representations(&self, _tenant: &str, _id: Uuid) -> anyhow::Result<(Option<Structured>, Vec<CodeRef>)> {
        Ok((None, vec![]))
    }
    /// Ids of records matched by a `forget` by user, agent or source (CORE-05), in any state and
    /// any subject: `user` matches the acting user or the user scope, `agent` the writing agent
    /// or the agent scope, `source` the source label.
    async fn forget_matches(&self, _tenant: &str, _scope: ForgetScope, _value: &str, _limit: usize) -> anyhow::Result<Vec<Uuid>> {
        anyhow::bail!("this store can't forget by user, agent or source")
    }
    /// How many records a `forget` would delete, for every scope but `record`.
    async fn forget_count(&self, _tenant: &str, _scope: ForgetScope, _value: &str) -> anyhow::Result<u64> {
        anyhow::bail!("this store can't count records to forget")
    }
    /// Erase a whole tenant: every subject with the cascade of `delete_subject`. Returns records removed.
    async fn delete_tenant(&self, _tenant: &str, _actor: &str) -> anyhow::Result<u64> {
        anyhow::bail!("this store can't erase a tenant")
    }
    /// The same erasure as [`Self::delete_tenant`], with whether it is complete. Under a legal
    /// hold records stay, and with them the tenant's usage and budget: `complete` is false, and
    /// the counts a process has not written yet are kept. A store that has holds or a usage
    /// meter says it from the erasure itself. This default looks afterwards, and what it can't
    /// read counts as erased, so that no erased usage is written again.
    async fn erase_tenant(&self, tenant: &str, actor: &str) -> anyhow::Result<TenantErasure> {
        let deleted = self.delete_tenant(tenant, actor).await?;
        let left = self.forget_count(tenant, ForgetScope::Tenant, tenant).await.unwrap_or(0);
        Ok(TenantErasure { deleted, complete: left == 0 })
    }
    /// Keep a recall's record for its explanation (GOV-04).
    async fn recall_put(&self, _r: &RecallRecord) -> anyhow::Result<()> {
        Ok(())
    }
    async fn recall_get(&self, _tenant: &str, _id: Uuid) -> anyhow::Result<Option<RecallRecord>> {
        Ok(None)
    }
    /// Whether an erasure covers this record, so that `recall_put` would not store it: asked
    /// before a copy in memory is given out, since the erasure may be another process's.
    async fn recall_erased(&self, _r: &RecallRecord) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// The tenant's recall explanations written at or after `since`, newest first: the recorded
    /// questions a suite sampled from the tenant's own data asks (TPL-08). They hold the query
    /// as it was asked, which is why retention purges them after
    /// `telemetry.explanation_retention_days`.
    async fn recalls_recent(&self, _tenant: &str, _since: chrono::DateTime<chrono::Utc>, _limit: usize) -> anyhow::Result<Vec<RecallRecord>> {
        Ok(vec![])
    }
    /// Delete recall records of a tenant: all, or one acting user's, or those older than `days`.
    /// From when it removed all of a user's, `recall_put` stores none of a recall made before.
    async fn recalls_delete(&self, _tenant: &str, _user: Option<&str>, _older_than_days: Option<u32>) -> anyhow::Result<u64> {
        Ok(0)
    }
    /// Replace a record's sensitivity labels (no re-embedding, ACC-04). False if it doesn't exist.
    async fn set_labels(&self, _tenant: &str, _id: Uuid, _labels: &[String]) -> anyhow::Result<bool> {
        anyhow::bail!("this store can't relabel")
    }
    /// Move records in a state that may become `status` to it; returns how many moved.
    async fn set_status_many(&self, tenant: &str, ids: &[Uuid], status: MemoryStatus) -> anyhow::Result<u64> {
        let mut n = 0;
        for id in ids {
            n += self.set_status(tenant, *id, status).await? as u64;
        }
        Ok(n)
    }

    // Principals and credentials (G06).
    async fn principal_get(&self, _id: &str) -> anyhow::Result<Option<crate::identity::Principal>> {
        anyhow::bail!("this store has no principals")
    }
    /// Create or replace a principal.
    async fn principal_put(&self, _p: &crate::identity::Principal) -> anyhow::Result<()> {
        anyhow::bail!("this store has no principals")
    }
    /// [`Store::principal_put`] on condition that the teams are still as the caller read them, read
    /// again inside the write's transaction; otherwise nothing is written and the answer is
    /// [`crate::policy::team_changed`] (POL-06).
    async fn principal_put_if(&self, p: &crate::identity::Principal, if_teams: &[crate::policy::HeldTeam]) -> anyhow::Result<()> {
        anyhow::ensure!(if_teams.is_empty(), "this store can't hold a principal's update to the teams it was checked against");
        self.principal_put(p).await
    }
    /// Set or clear when a principal of the tenant was disabled, and nothing else of it, under the
    /// conditions of [`Store::principal_put_if`]. False when the tenant has no such principal.
    async fn principal_disable_if(
        &self,
        _tenant: &str,
        _id: &str,
        _disabled_at: Option<chrono::DateTime<chrono::Utc>>,
        _if_teams: &[crate::policy::HeldTeam],
    ) -> anyhow::Result<bool> {
        anyhow::bail!("this store has no principals")
    }
    async fn principals(&self, _tenant: Option<&str>) -> anyhow::Result<Vec<crate::identity::Principal>> {
        anyhow::bail!("this store has no principals")
    }
    async fn api_key_get(&self, _id: &str) -> anyhow::Result<Option<crate::identity::ApiKey>> {
        anyhow::bail!("this store has no API keys")
    }
    async fn api_key_put(&self, _k: &crate::identity::ApiKey) -> anyhow::Result<()> {
        anyhow::bail!("this store has no API keys")
    }
    /// Revoke now (`expire_at` = None) or let the key expire at a time (rotation grace).
    async fn api_key_end(&self, _id: &str, _expire_at: Option<chrono::DateTime<chrono::Utc>>) -> anyhow::Result<bool> {
        anyhow::bail!("this store has no API keys")
    }
    /// Write a change of credentials whole, under the conditions of [`Store::principal_put_if`].
    /// False, with nothing written, when the key to end is revoked already or is none.
    async fn credential_commit(&self, _c: &crate::identity::CredentialCommit<'_>) -> anyhow::Result<bool> {
        anyhow::bail!("this store has no API keys")
    }
    async fn api_keys(&self, _principal: Option<&str>) -> anyhow::Result<Vec<crate::identity::ApiKey>> {
        anyhow::bail!("this store has no API keys")
    }
    /// A token signing secret by id, and the current one (created on first use).
    /// Store a console session (threat model T3). The row holds the hash of the session
    /// secret, never the secret.
    async fn session_put(&self, _s: &crate::identity::Session) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no sessions")
    }
    /// A session by the hash of its secret.
    async fn session_get(&self, _id: &str) -> anyhow::Result<Option<crate::identity::Session>> {
        Ok(None)
    }
    /// Record that a session was used at `at`.
    async fn session_touch(&self, _id: &str, _at: chrono::DateTime<chrono::Utc>) -> anyhow::Result<()> {
        Ok(())
    }
    /// End a session: its row is deleted. False when there was none.
    async fn session_delete(&self, _id: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Delete every session past its end at `now`, or last used before `idle_before`.
    async fn sessions_purge(&self, _now: chrono::DateTime<chrono::Utc>, _idle_before: Option<chrono::DateTime<chrono::Utc>>) -> anyhow::Result<u64> {
        Ok(0)
    }
    /// Records waiting for a reviewer (GOV-11): those of `statuses`, newest first, of one
    /// subject or of every subject, after the keyset position `before`.
    async fn review_queue(
        &self,
        _tenant: &str,
        _statuses: &[MemoryStatus],
        _subject: Option<&str>,
        _before: Option<(chrono::DateTime<chrono::Utc>, Uuid)>,
        _limit: usize,
    ) -> anyhow::Result<Vec<Memory>> {
        anyhow::bail!("this store has no review queue")
    }
    /// What the profile advisor measures (PROF-11): how much the deployment holds.
    async fn usage(&self, _tenant: &str) -> anyhow::Result<StoreUsage> {
        anyhow::bail!("this store does not report its usage")
    }
    /// Add to the meter's counters and replace the storage samples of their hours, in one
    /// transaction (ECON-01). A counter is added to (`value = value + delta`), so the flushes
    /// of several processes add up.
    async fn usage_add(&self, _rows: &[crate::economics::UsageDelta], _storage: &[crate::economics::StorageSample]) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no usage meter")
    }
    /// The meter's rows of a tenant whose hour starts in `[from, to)`.
    async fn usage_rows(&self, _tenant: &str, _from: chrono::DateTime<chrono::Utc>, _to: chrono::DateTime<chrono::Utc>) -> anyhow::Result<Vec<crate::economics::UsageDelta>> {
        anyhow::bail!("this store keeps no usage meter")
    }
    /// The same, summed over the hours: one row per principal and counter, with `from` as its
    /// `bucket`. What a report reads, so that a long window does not load every hour of it.
    async fn usage_sums(&self, tenant: &str, from: chrono::DateTime<chrono::Utc>, to: chrono::DateTime<chrono::Utc>) -> anyhow::Result<Vec<crate::economics::UsageDelta>> {
        Ok(crate::economics::summed(self.usage_rows(tenant, from, to).await?, from))
    }
    async fn usage_storage(&self, _tenant: &str, _from: chrono::DateTime<chrono::Utc>, _to: chrono::DateTime<chrono::Utc>) -> anyhow::Result<Vec<crate::economics::StorageSample>> {
        anyhow::bail!("this store keeps no usage meter")
    }
    /// The first hour the meter has a row for the tenant.
    async fn usage_since(&self, _tenant: &str) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
        anyhow::bail!("this store keeps no usage meter")
    }
    /// What one tenant stores: its records of every state, and the bytes of their content.
    async fn tenant_storage(&self, _tenant: &str) -> anyhow::Result<(i64, i64)> {
        anyhow::bail!("this store does not report a tenant's storage")
    }
    /// The tenant's own budget, when it has one. An error is an error: the caller must not
    /// read it as "no budget".
    async fn budget_get(&self, _tenant: &str) -> anyhow::Result<Option<crate::economics::TenantBudget>> {
        anyhow::bail!("this store keeps no budgets")
    }
    async fn budgets(&self) -> anyhow::Result<Vec<crate::economics::TenantBudget>> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// Change a tenant's budget. In one transaction: the budget as it is now is read, the
    /// change applied ([`crate::economics::BudgetChange::apply`]), its audit event written,
    /// the marks of the period the change is made in cleared, and the tenant's deferred
    /// enrichment jobs made due (each keeps its reason until it is claimed).
    async fn budget_set(&self, _change: &crate::economics::BudgetChange) -> anyhow::Result<crate::economics::TenantBudget> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// The tenant's period row with its open reservations, read together. None when the tenant
    /// has made no call in it.
    async fn budget_period(&self, _tenant: &str, _period_start: chrono::DateTime<chrono::Utc>) -> anyhow::Result<Option<crate::economics::BudgetPeriod>> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// The period rows of every tenant for the period that starts at `period_start`.
    async fn budget_periods(&self, _period_start: chrono::DateTime<chrono::Utc>) -> anyhow::Result<Vec<crate::economics::BudgetPeriod>> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// The sum of the tenant's open reservations of a period, micro-USD.
    async fn budget_reserved(&self, _tenant: &str, _period_start: chrono::DateTime<chrono::Utc>) -> anyhow::Result<i64> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// Reserve the cost of a model call against the tenant's period (ECON-06). An error, and
    /// nothing written, when the tenant was erased after the work began (`began`). In one
    /// transaction, under a lock on the tenant's period row: the tenant's budget, the period's
    /// spend and its open reservations are read, [`crate::economics::decide`] decides, the
    /// reservation is written when granted (and `hold` is set), a refusal is counted, and each
    /// new mark is set with its audit event. Two callers cannot both take the last room.
    async fn budget_reserve(&self, _req: &crate::economics::ReserveRequest) -> anyhow::Result<crate::economics::ReserveOutcome> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// End a reservation: remove it and add what the call cost to the spend of the period it
    /// was reserved in (also when that period has ended meanwhile), in one transaction.
    /// A reservation that had lapsed is settled too: the charge in full is replaced by what the
    /// call cost, with an audit event ([`crate::economics::late_audit`]). False when the
    /// reservation is gone: it was settled already, or lapsed longer ago than
    /// [`crate::economics::LAPSED_KEPT`].
    async fn budget_settle(&self, _id: Uuid, _how: crate::economics::Settlement) -> anyhow::Result<bool> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// Charge in full the reservations that lapsed before `now`, once each: they are no longer
    /// open, and are removed after [`crate::economics::LAPSED_KEPT`]. Each tenant's with one audit event ([`crate::economics::expired_audit`]) in the same transaction.
    /// Returns how many.
    async fn budget_expire(&self, _now: chrono::DateTime<chrono::Utc>) -> anyhow::Result<u64> {
        anyhow::bail!("this store keeps no budgets")
    }

    // Consolidation (MEM-06, `crate::consolidation`). A store that has it also withdraws a
    // summary (committed to expired, quarantined to rejected) in the transaction that changes
    // the status, labels, expiry, validity or staleness of one of its sources.

    /// Events that are due for a summary: episodic, committed, stored before `before`, with no
    /// end and no staleness, not themselves derived, without a summary and not kept out; in
    /// groups of at least `min`, the oldest group first.
    async fn consolidation_groups(&self, _tenant: &str, _before: chrono::DateTime<chrono::Utc>, _min: usize, _limit: usize) -> anyhow::Result<Vec<crate::consolidation::DueGroup>> {
        anyhow::bail!("this store has no consolidation")
    }
    /// The oldest due events of one group.
    async fn consolidation_sources(
        &self,
        _tenant: &str,
        _key: &crate::consolidation::GroupKey,
        _before: chrono::DateTime<chrono::Utc>,
        _limit: usize,
    ) -> anyhow::Result<Vec<Memory>> {
        anyhow::bail!("this store has no consolidation")
    }
    /// All due events in groups of at least `min`.
    async fn consolidation_backlog(&self, _tenant: &str, _before: chrono::DateTime<chrono::Utc>, _min: usize) -> anyhow::Result<crate::consolidation::Backlog> {
        anyhow::bail!("this store has no consolidation")
    }
    async fn consolidation_counts(&self, _tenant: &str) -> anyhow::Result<crate::consolidation::Counts> {
        anyhow::bail!("this store has no consolidation")
    }
    /// Leave these events of a group out of later runs, all or none: false, writing nothing (no
    /// audit event either), when one of them is no longer due, no longer has the group's labels,
    /// or is not the version that was read.
    async fn consolidation_keep_out(
        &self,
        _tenant: &str,
        _key: &crate::consolidation::GroupKey,
        _events: &[crate::consolidation::ReadEvent],
        _why: crate::consolidation::KeepOut,
        _audit: &crate::intake::AuditEntry,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("this store has no consolidation")
    }
    /// Remove up to `limit` withdrawn summaries that no legal hold matches, each with its
    /// ledger rows and audit event. The events of an expired one are due again; those of a
    /// rejected one are kept out. Returns how many went.
    async fn consolidation_drop_withdrawn(&self, _tenant: &str, _limit: usize) -> anyhow::Result<u64> {
        Ok(0)
    }
    /// Remove a summary and keep its events out, with the ledger row and `audit` (completed
    /// with the subject and the source ids), in one transaction.
    async fn consolidation_rollback(&self, _tenant: &str, _id: Uuid, _by: &str, _audit: &crate::intake::AuditEntry) -> anyhow::Result<crate::consolidation::Rollback> {
        anyhow::bail!("this store has no consolidation")
    }
    /// Forget which events were kept out (of a subject, or all), with an audit event.
    async fn consolidation_allow(&self, _tenant: &str, _subject: Option<&str>, _by: &str) -> anyhow::Result<u64> {
        anyhow::bail!("this store has no consolidation")
    }
    /// Set a mark of the tenant's period if it is not set, with its audit event in the same
    /// transaction. True when this call set it.
    async fn budget_mark(
        &self,
        _tenant: &str,
        _period_start: chrono::DateTime<chrono::Utc>,
        _period_end: chrono::DateTime<chrono::Utc>,
        _mark: crate::economics::Mark,
        _audit: &crate::intake::AuditEntry,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("this store keeps no budgets")
    }
    /// Put a claimed enrichment job back to wait until `until`, with the reason on its row
    /// (ECON-06). It is not a failed attempt: the attempt the claim counted is taken back.
    /// `budget_at` is the `updated_at` of the tenant's budget the refusal was decided on (none:
    /// it had none of its own). When the budget has changed since, the job is due at once: a
    /// change does not see a job that is still running. In one order with [`Store::budget_set`].
    /// `attempt` is the claim's own count ([`EnrichJob::attempts`]): a worker that outlived its
    /// lease changes nothing once another has claimed the job.
    async fn enrich_defer(
        &self,
        _id: i64,
        _attempt: i32,
        _until: chrono::DateTime<chrono::Utc>,
        _reason: &str,
        _budget_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("this store cannot defer an enrichment job")
    }
    async fn signing_key(&self, _kid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        anyhow::bail!("this store can't sign tokens")
    }
    async fn signing_key_current(&self) -> anyhow::Result<(String, Vec<u8>)> {
        anyhow::bail!("this store can't sign tokens")
    }
    /// Code references of a subject (a repository) whose stored hash differs from the given one.
    async fn stale_code_refs(&self, tenant: &str, subject: &str, path: &str, blob_hash: &str) -> anyhow::Result<Vec<Uuid>>;
    /// Record what files of a subject (a repository) were seen as (TPL-04, TR-TPL-02): in one
    /// transaction, load the references at the paths of `staleness::paths_of(files)` that
    /// belong to committed or candidate records, write what `staleness::plan` gives, and set
    /// each touched record's `stale_since` to the earliest of its stale references (none when
    /// no reference is stale). Returns the references that were flagged, cleared or moved,
    /// each with its record's state before (`was_stale`) and afterwards (`stale`). A record
    /// that is stale is left out by `search`, `search_many` and `structured_lookup` unless the
    /// query has `include_stale`.
    ///
    /// What the contract needs of an implementation:
    /// - two observations of one record never leave its `stale_since` out of step with its
    ///   references: the records are locked (in id order) before their references are read;
    /// - a batch of renames is written whatever order the rows come in (`b` to `c`, then `a`
    ///   to `b`, on a record that references both);
    /// - the audit events `audit` gives for the changes are written in the same transaction,
    ///   so no change is left without its event.
    async fn code_refs_observe(
        &self,
        tenant: &str,
        subject: &str,
        files: &[FileState],
        at: chrono::DateTime<chrono::Utc>,
        audit: &ObservationAudit<'_>,
    ) -> anyhow::Result<Vec<RefChange>>;
    /// The code references of a subject at these paths, with the id of the record each belongs
    /// to, whatever the record's state; ordered by record id, then path.
    async fn code_refs_at(&self, tenant: &str, subject: &str, paths: &[String]) -> anyhow::Result<Vec<(Uuid, CodeRef)>>;
    /// Revalidate references of one record (`staleness::revalidated`): each takes its new hash
    /// and is no longer stale, and the record's `stale_since` follows. Returns the record's
    /// references afterwards, or `None` when the tenant has no such record. `audit` is given
    /// the references as they were, those written (with the hash each took) and the
    /// references afterwards, all read inside the transaction; the events it gives are
    /// written in that transaction.
    async fn code_refs_revalidate(&self, tenant: &str, id: Uuid, refs: Option<&[CodeRef]>, audit: &RevalidationAudit<'_>) -> anyhow::Result<Option<Vec<CodeRef>>>;

    // Re-embedding to another model in place (see `reembed`). Stores that can't do it say so.
    /// The identity the stored vectors were made with, and the target of an unfinished re-embedding.
    async fn embedding_identity(&self) -> anyhow::Result<(Option<EmbeddingIdentity>, Option<EmbeddingIdentity>)> {
        anyhow::bail!("this store can't re-embed in place; export, then import into a new database")
    }
    /// The model whose vectors the database holds now, read each time: a process that is to take
    /// over with another model asks after every recall (`handover`), so it is one small read.
    async fn current_embedder(&self) -> anyhow::Result<Option<String>> {
        Ok(self.embedding_identity().await?.0.map(|i| i.embedder))
    }
    /// Write with this model from now on, which must be the one the database holds. Unlike
    /// `migrate` it changes no schema, so it can be called under load.
    async fn adopt(&self, to: &EmbeddingIdentity) -> anyhow::Result<()> {
        self.migrate(to.dim, &to.embedder).await
    }
    /// How much there is to re-embed (no changes made).
    async fn reembed_estimate(&self) -> anyhow::Result<ReembedEstimate> {
        anyhow::bail!("this store can't re-embed in place")
    }
    /// Prepare space for vectors of `target` next to the current ones, and record the target.
    async fn reembed_begin(&self, _target: &EmbeddingIdentity) -> anyhow::Result<()> {
        anyhow::bail!("this store can't re-embed in place")
    }
    /// Records with a vector but none yet for the target, in id order after `after`.
    async fn reembed_pending(&self, _after: Option<Uuid>, _limit: usize) -> anyhow::Result<Vec<ReembedRow>> {
        anyhow::bail!("this store can't re-embed in place")
    }
    async fn reembed_write(&self, _target: &EmbeddingIdentity, _rows: &[ReembedVectors]) -> anyhow::Result<()> {
        anyhow::bail!("this store can't re-embed in place")
    }
    /// Switch to the target atomically if nothing is pending (writers are blocked meanwhile, readers
    /// are not). Returns the number still pending when it couldn't switch. The conditions of
    /// `terms` are checked and its audit event is written in the switch's own transaction.
    async fn reembed_cutover(&self, _target: &EmbeddingIdentity, _terms: &crate::reembed::SwitchTerms) -> anyhow::Result<Option<u64>> {
        anyhow::bail!("this store can't re-embed in place")
    }
    /// Drop the target's vectors and forget the target; the current vectors are untouched.
    async fn reembed_abort(&self) -> anyhow::Result<bool> {
        anyhow::bail!("this store can't re-embed in place")
    }

    // Moving an installation to another store (`migrate`, TR-MIG-01). Stores that can't say so.
    /// The stored vectors of these records, exactly as they are held: a migration copies them,
    /// it does not embed again. Records without a vector are returned with none.
    async fn export_vectors(&self, _tenant: &str, _ids: &[Uuid]) -> anyhow::Result<Vec<crate::migrate::RecordVectors>> {
        anyhow::bail!("this store cannot export vectors")
    }
    /// What the store holds, for a migration's plan and its checks. Reads only, and answers with
    /// an empty summary on a database that has no schema yet.
    async fn migration_summary(&self) -> anyhow::Result<crate::migrate::Summary> {
        anyhow::bail!("this store cannot be migrated from or to")
    }
    /// Up to `limit` rows of one table of [`crate::migrate::TABLES`], in key order after the row
    /// `after` (a row of an earlier page). Each row is an object of the table's columns.
    async fn migration_dump(&self, _table: &str, _after: Option<&serde_json::Value>, _limit: usize) -> anyhow::Result<Vec<serde_json::Value>> {
        anyhow::bail!("this store cannot be migrated from")
    }
    /// Insert rows of one table exactly as given, with their keys (an audit event keeps its id
    /// and its hashes, so the chain verifies here as it did there). Rows already present are
    /// left as they are. Returns how many were inserted.
    async fn migration_load(&self, _table: &str, _rows: &[serde_json::Value]) -> anyhow::Result<u64> {
        anyhow::bail!("this store cannot be migrated to")
    }
    /// Told once everything has been loaded: the store gets itself ready to be read at its new
    /// size (Postgres refreshes the planner's statistics, without which the first statements
    /// over a freshly filled table scan it whole).
    async fn migration_loaded(&self) -> anyhow::Result<()> {
        Ok(())
    }
    // Governance II (G22): retention rules, legal hold, the deletion workflow, durable job
    // runs, the audit head, small durable state and the deletion ledger.
    /// Carry out one retention rule (GOV-06) with the cascade of `purge_older_than`, skipping
    /// what a legal hold keeps (GOV-09). Each batch is one transaction that also adds its count
    /// to `spec.run`, so a purge that is killed and run again removes and counts every record
    /// once (TR-WF-02). A store with monthly partitions drops a partition whole when every row
    /// in it is due (TR-DB-04).
    async fn purge(&self, tenant: &str, spec: &crate::governance::PurgeSpec) -> anyhow::Result<crate::governance::PurgeOutcome> {
        // A store written before G22 keeps working: a type's own rule goes through
        // `purge_older_than`, and expired working memory stays as `expire_due` left it
        // (`expired`, never recalled). Only a rule within a scope needs a store that knows scopes.
        match (spec.is_plain(), spec.age) {
            // `purge_older_than` takes everything that is due: a bound it cannot keep is
            // refused, not ignored.
            (Some(_), _) if spec.max_batches.is_some() => anyhow::bail!("this store purges a type in one go: it cannot stop a purge after a number of batches"),
            (Some(days), _) => Ok(crate::governance::PurgeOutcome { records: self.purge_older_than(tenant, spec.kind, days).await?, complete: true, ..Default::default() }),
            // Only the type's own rule: one for a scope is refused below, like an age rule.
            (None, crate::governance::PurgeAge::Expired) if spec.scope.is_none() && spec.except.is_empty() => {
                Ok(crate::governance::PurgeOutcome { complete: true, ..Default::default() })
            }
            (None, _) => anyhow::bail!("this store purges by type and age only: it cannot carry out a retention rule for one scope"),
        }
    }
    /// Store a legal hold with its audit event, in one transaction.
    async fn legal_hold_put(&self, _h: &crate::governance::LegalHold, _audit: &crate::intake::AuditEntry) -> anyhow::Result<()> {
        anyhow::bail!("this store has no legal holds")
    }
    /// Release an active hold now, with its audit event. False, writing nothing, if it does
    /// not exist or was released already.
    async fn legal_hold_release(&self, _tenant: &str, _id: Uuid, _by: &str, _audit: &crate::intake::AuditEntry) -> anyhow::Result<bool> {
        anyhow::bail!("this store has no legal holds")
    }
    /// A tenant's holds, newest first; only those not released with `active_only`.
    async fn legal_holds(&self, _tenant: &str, _active_only: bool) -> anyhow::Result<Vec<crate::governance::LegalHold>> {
        Ok(vec![])
    }
    /// One hold of the tenant by its id, in any state.
    async fn legal_hold_get(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<crate::governance::LegalHold>> {
        Ok(self.legal_holds(tenant, false).await?.into_iter().find(|h| h.id == id))
    }
    /// Whether an active legal hold keeps this record itself (not what was derived from it).
    /// The default reads the hold list, which is capped; a store asks its own predicate.
    async fn record_held(&self, tenant: &str, id: Uuid) -> anyhow::Result<bool> {
        let Some(m) = self.get(tenant, id).await? else { return Ok(false) };
        Ok(self.legal_holds(tenant, true).await?.iter().any(|h| h.holds(&m)))
    }
    /// Records a `forget` of this scope matches that an active legal hold keeps. For a record:
    /// the record itself and what was derived or promoted from it.
    async fn held_count(&self, _tenant: &str, _scope: ForgetScope, _value: &str) -> anyhow::Result<u64> {
        Ok(0)
    }
    /// Store a deletion request, replacing the row of the same id (never a completed one).
    /// A completion is not written while a record noted under the request (`deletion_pending`)
    /// is still there, held or not: the request stays as it is.
    /// A new request is ordered with the erasures under way: each has ended before it is stored, or
    /// notes under it what it leaves. So is a completion. A new one keeps only those canaries whose record is still there.
    async fn deletion_put(&self, _d: &crate::governance::DeletionRequest) -> anyhow::Result<()> {
        Ok(())
    }
    /// Store a request in the state it has reached together with the audit event of that state
    /// (`deletion.held`, `deletion.unverified`, or `deletion.certificate` with the completion),
    /// in one transaction; nothing is written if it was completed already, or if the completion
    /// is not (see `deletion_put`).
    async fn deletion_record(&self, _d: &crate::governance::DeletionRequest, audit: &crate::intake::AuditEntry) -> anyhow::Result<()> {
        self.audit(&audit.actor, &audit.action, &_d.tenant, audit.subject.as_deref(), audit.memory_id, audit.detail.clone()).await
    }
    async fn deletion_get(&self, _tenant: &str, _id: Uuid) -> anyhow::Result<Option<crate::governance::DeletionRequest>> {
        Ok(None)
    }
    /// Erase for a deletion request (G39): the erasure of `delete`, `delete_subject` or
    /// `erase_tenant`, which in the same transaction adds what it removed to the request's
    /// count and notes under the request what a legal hold kept below it. A forget by id takes the
    /// record out of the store's own intake queue in that transaction too. Decided there as well:
    /// `Erase::Pending` erases nothing once the note is gone, and `Erase::Record` nothing if no
    /// record with the id matches the request (it may be another one with the id the caller
    /// found, or gone: who took it noted what was left below it). An error, having erased
    /// nothing, once the request is completed: what matches it now was written since, and an
    /// execution that comes late must not take it. None, having done nothing, from a store that has
    /// no such erasure: the caller then uses the plain one.
    async fn erase_for(
        &self,
        _tenant: &str,
        _what: crate::governance::Erase<'_>,
        _actor: &str,
        _step: &crate::governance::DeletionStep<'_>,
    ) -> anyhow::Result<Option<crate::governance::Erasure>> {
        Ok(None)
    }
    /// Records an active legal hold keeps from this request: those its scope matches and those
    /// noted under it (`erase_for`), each counted once.
    async fn deletion_held(&self, tenant: &str, step: &crate::governance::DeletionStep<'_>) -> anyhow::Result<u64> {
        self.held_count(tenant, step.scope, step.value).await
    }
    /// The records noted under a request that are still there, those no hold keeps any more first.
    async fn deletion_pending(&self, _tenant: &str, _request: Uuid, _limit: usize) -> anyhow::Result<Vec<crate::governance::PendingErasure>> {
        Ok(vec![])
    }
    /// Add what one execution deleted to a request that is not completed, atomically (a sum in
    /// the store, not a value written back), and count the execution. What `erase_for` counted
    /// itself is not in `_deleted`. Returns the request as
    /// it is afterwards; none from a store that keeps no requests.
    async fn deletion_progress(&self, _tenant: &str, _id: Uuid, _deleted: u64) -> anyhow::Result<Option<crate::governance::DeletionRequest>> {
        Ok(None)
    }
    /// A tenant's requests that are not completed, oldest first, after the keyset position
    /// `after` (the time and id of the last one of the page before).
    async fn deletions_open(&self, _tenant: &str, _after: Option<(chrono::DateTime<chrono::Utc>, Uuid)>, _limit: usize) -> anyhow::Result<Vec<crate::governance::DeletionRequest>> {
        Ok(vec![])
    }
    /// A tenant's deletion requests, newest first, in one state or in any.
    async fn deletions(&self, _tenant: &str, _status: Option<crate::governance::DeletionStatus>, _limit: usize) -> anyhow::Result<Vec<crate::governance::DeletionRequest>> {
        Ok(vec![])
    }
    /// Up to `limit` records a `forget` of this scope matches, as canaries: their ids and the
    /// keys of their cached vectors, read before the deletion (TR-WF-01).
    async fn canaries(&self, _tenant: &str, _scope: ForgetScope, _value: &str, _limit: usize) -> anyhow::Result<Vec<crate::governance::Canary>> {
        Ok(vec![])
    }
    /// Where these canaries are still found, in every representation the store keeps.
    async fn canary_probe(&self, _tenant: &str, _canaries: &[crate::governance::Canary]) -> anyhow::Result<crate::governance::CanaryReport> {
        Ok(Default::default())
    }
    /// The unfinished run of a tenant's job, or a new one.
    async fn job_begin(&self, tenant: &str, job: &str) -> anyhow::Result<crate::governance::JobRun> {
        Ok(crate::governance::JobRun { id: Uuid::new_v4(), tenant: tenant.into(), job: job.into(), state: serde_json::json!({}), started_at: chrono::Utc::now(), resumed: false })
    }
    /// Records a run has counted in a step, over every attempt.
    async fn job_count(&self, _run: Uuid, _step: &str) -> anyhow::Result<u64> {
        Ok(0)
    }
    /// Mark a step of a run done and write its audit event (if any), in one transaction; a
    /// step already done writes nothing. Returns whether this call marked it.
    async fn job_step_done(&self, _run: Uuid, _step: &str, _audit: Option<&crate::intake::AuditEntry>) -> anyhow::Result<bool> {
        Ok(true)
    }
    async fn job_finish(&self, _run: Uuid) -> anyhow::Result<()> {
        Ok(())
    }
    /// The newest audit event (GOV-12), if there is one.
    async fn audit_head(&self) -> anyhow::Result<Option<crate::governance::AuditHead>> {
        Ok(None)
    }
    /// The hash of the audit event with this id.
    async fn audit_hash_at(&self, _id: i64) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    /// Audit events of every tenant after the event `after`, oldest first: what the SIEM
    /// export reads (GOV-15). Events are committed in id order, so none appears behind `after`.
    async fn audit_after(&self, _after: i64, _limit: usize) -> anyhow::Result<Vec<AuditEvent>> {
        Ok(vec![])
    }
    /// Whether the tenant has an event of `action` whose detail holds `value` under `key`.
    async fn audit_find(&self, _tenant: &str, _action: &str, _key: &str, _value: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// The tenant's newest events of one action, newest first; with `before`, those older than
    /// that event, so a caller can read on page by page.
    async fn audit_of_action(&self, _tenant: &str, _action: &str, _before: Option<i64>, _limit: usize) -> anyhow::Result<Vec<AuditEvent>> {
        Ok(vec![])
    }
    /// Whether the store keeps the small durable state below, and with it the leases that keep
    /// two processes from doing one job at once. A store that does not has one process.
    fn keeps_state(&self) -> bool {
        false
    }
    /// A value of the store's own small durable state (cursors, leases, the instance id).
    async fn state_get(&self, _key: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    async fn state_put(&self, _key: &str, _value: &str) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no state")
    }
    /// Set a value only if it is still `expect` (`None`: not set). False if it was not.
    async fn state_cas(&self, _key: &str, _expect: Option<&str>, _value: &str) -> anyhow::Result<bool> {
        anyhow::bail!("this store keeps no state")
    }
    /// Every row of the deletion ledger, oldest first (TR-WF-03).
    async fn ledger_export(&self) -> anyhow::Result<Vec<crate::governance::LedgerEntry>> {
        anyhow::bail!("this store cannot export its deletion ledger")
    }
    /// Apply the deletions of `entries` the store's ledger does not have yet, each with the
    /// cascade of the deletion it records, add them to the ledger as they were made, and close
    /// with a `backup.restore` event of `tenant` carrying `detail` (a JSON object, or null: anything
    /// else is refused before any work). One transaction: a restored
    /// database is never seen with half its deletions.
    async fn ledger_apply(
        &self,
        _entries: &[crate::governance::LedgerEntry],
        _actor: &str,
        _tenant: &str,
        _detail: serde_json::Value,
    ) -> anyhow::Result<crate::governance::Reapplied> {
        anyhow::bail!("this store cannot re-apply a deletion ledger")
    }
    /// Row-level security as the store has it (TR-DB-03); none for a store without it.
    async fn rls_status(&self) -> anyhow::Result<Option<serde_json::Value>> {
        Ok(None)
    }
    /// The monthly partitions of episodic memory (TR-DB-04), oldest first; none for a store
    /// or a database without them.
    async fn episodic_partitions(&self) -> anyhow::Result<Option<Vec<String>>> {
        Ok(None)
    }

    /// The marker a migration left in this store ([`crate::migrate::Marker`]), if one did.
    async fn migration_marker(&self) -> anyhow::Result<Option<serde_json::Value>> {
        Ok(None)
    }
    async fn set_migration_marker(&self, _marker: &serde_json::Value) -> anyhow::Result<()> {
        anyhow::bail!("this store cannot be migrated to")
    }

    // ---- template installs (G24, schema v14) ----

    /// The one transaction of a template command (TPL-01): under the tenant's lock, the
    /// conditions of [`crate::template_install::TemplateCommit`] are checked against what is
    /// stored now, and then its policy version (stored, approved and activated, or an earlier
    /// one activated again), its suites, its install rows and its audit events are written,
    /// in the order the type documents. Either all of it is written or none: a condition that
    /// does not hold, a row in another state than the change names, a policy version number
    /// that is taken and a second active install for the tenant are each a conflict that
    /// leaves every table as it was. The statements are the ones the policy and suite
    /// methods of this trait run, in this transaction; those methods wait for the same lock.
    /// A store that erases a tenant in more than one statement outside one such lock makes
    /// the erasure and this transaction exclude each other, so that none of what a command
    /// wrote is left behind for an erased tenant.
    async fn template_commit(&self, _commit: &crate::template_install::TemplateCommit) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no template installs")
    }
    /// The install that is active for a tenant, if one is.
    async fn template_install_active(&self, _tenant: &str) -> anyhow::Result<Option<crate::template_install::TemplateInstall>> {
        Ok(None)
    }
    async fn template_install_get(&self, _tenant: &str, _id: Uuid) -> anyhow::Result<Option<crate::template_install::TemplateInstall>> {
        Ok(None)
    }
    /// A tenant's installs in any state, newest first: the newest `limit`, and the active
    /// one when it is older than those. Read by one statement, so that the active install
    /// and the history are of one moment.
    async fn template_installs(&self, _tenant: &str, _limit: usize) -> anyhow::Result<Vec<crate::template_install::TemplateInstall>> {
        Ok(vec![])
    }

    // ---- context providers (G23, schema v13) ----

    /// Store a provider's whole row, new or replaced (its configuration, principal, state,
    /// schedule and lease), with the audit event in the same transaction. For copying a row as
    /// it is (a migration, a test); a change to a provider that may be syncing goes through
    /// [`Store::provider_configure`] or [`Store::provider_set_enabled`].
    async fn provider_put(&self, _p: &crate::provider::ProviderRecord, _audit: &crate::intake::AuditEntry) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no context providers")
    }
    /// Add a provider, or change what an administrator sets on one that exists, with the
    /// audit event in the same transaction; the row as it is stored afterwards.
    ///
    /// Of a provider that exists only `config`, `principal_id` and `updated_at` are written,
    /// in one statement. Its state (the cursor), its schedule, its lease and `enabled` are a
    /// sync's or another call's to write: they are not read from `_p`, so a change made
    /// while a sync is under way cannot put back an older cursor or lease.
    ///
    /// A provider's kind and its subject prefix cannot change while it exists (its id map and
    /// its principal's subjects are built on them): a row that has another of either is
    /// refused with a conflict and nothing is written. The store decides this in the
    /// statement that writes, so of two calls at once for a new provider the second is held
    /// to what the first stored. With `_same_account` the same holds for its `base_url`: a
    /// provider whose objects settle commitments (TR-TPL-05) stays with its account.
    async fn provider_configure(
        &self,
        _p: &crate::provider::ProviderRecord,
        _same_account: bool,
        _audit: &crate::intake::AuditEntry,
    ) -> anyhow::Result<crate::provider::ProviderRecord> {
        anyhow::bail!("this store keeps no context providers")
    }
    /// Turn a provider's scheduled syncs on or off, with the audit event in the same
    /// transaction; the row as stored afterwards, `None` when there is no such provider.
    /// Only `enabled` and `updated_at` are written, and `next_due_at` (to `_now`) when a
    /// provider that has none is turned on: never its state or its lease.
    async fn provider_set_enabled(
        &self,
        _tenant: &str,
        _name: &str,
        _enabled: bool,
        _now: chrono::DateTime<chrono::Utc>,
        _audit: &crate::intake::AuditEntry,
    ) -> anyhow::Result<Option<crate::provider::ProviderRecord>> {
        anyhow::bail!("this store keeps no context providers")
    }
    async fn provider_get(&self, _tenant: &str, _name: &str) -> anyhow::Result<Option<crate::provider::ProviderRecord>> {
        Ok(None)
    }
    /// A tenant's providers by name, or every tenant's.
    async fn providers(&self, _tenant: Option<&str>) -> anyhow::Result<Vec<crate::provider::ProviderRecord>> {
        Ok(vec![])
    }
    /// Remove a provider's row and its id map (not the records it wrote), with the audit event.
    /// False when there was none.
    async fn provider_delete(&self, _tenant: &str, _name: &str, _audit: &crate::intake::AuditEntry) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Take the enabled provider that is due first and that nobody is syncing, and lease it
    /// for `lease_secs`: two schedulers never run one provider at once.
    async fn provider_claim_due(&self, _now: chrono::DateTime<chrono::Utc>, _lease_secs: u64) -> anyhow::Result<Option<crate::provider::ProviderRecord>> {
        Ok(None)
    }
    /// Lease one provider by name for a sync started by hand: the lease taken (its
    /// `lease_until`), or `None` while another sync of it holds one.
    async fn provider_lease(&self, _tenant: &str, _name: &str, _now: chrono::DateTime<chrono::Utc>, _lease_secs: u64) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
        Ok(None)
    }
    /// Write a provider's state (cursor, status, counters) and when it is due next, as the
    /// holder of the lease `held` (the `lease_until` that the claim, the lease or the last
    /// call of this returned). With `release` the lease ends and `None` is returned; without,
    /// it is extended by `lease_secs` from now and the new `lease_until` is returned.
    ///
    /// A lease is its `lease_until`, and a store never gives the same value twice for one
    /// provider, also after a release: each is later than every one before it.
    ///
    /// A caller whose lease ran out and was taken by another sync is refused with a conflict
    /// and writes nothing: a late worker must not move the new holder's cursor or end its lease.
    #[allow(clippy::too_many_arguments)]
    async fn provider_progress(
        &self,
        _tenant: &str,
        _name: &str,
        _state: &crate::provider::SyncState,
        _next_due_at: Option<chrono::DateTime<chrono::Utc>>,
        _held: chrono::DateTime<chrono::Utc>,
        _release: bool,
        _lease_secs: u64,
    ) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
        anyhow::bail!("this store keeps no context providers")
    }
    /// Insert or replace rows of the external-id map, by (tenant, provider, object,
    /// external id, facet).
    async fn external_ids_put(&self, _rows: &[crate::provider::ExternalId]) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no external-id map")
    }
    /// The same for a sync: the rows (all of one provider) are written only while that
    /// provider's row still carries the lease `_held`, checked in the transaction that writes
    /// them. A sync whose lease was taken by another, or whose provider was removed, is
    /// refused with a conflict and writes nothing: it must not replace what the new holder
    /// wrote, nor leave rows of a provider that is gone.
    async fn external_ids_put_leased(&self, _rows: &[crate::provider::ExternalId], _held: chrono::DateTime<chrono::Utc>) -> anyhow::Result<()> {
        anyhow::bail!("this store keeps no external-id map")
    }
    /// Every row of one outside object, by facet.
    async fn external_ids_of(&self, _tenant: &str, _provider: &str, _object: &str, _external_id: &str) -> anyhow::Result<Vec<crate::provider::ExternalId>> {
        Ok(vec![])
    }
    /// A page of a provider's map in key order, after the key `after` (object, external id, facet).
    async fn external_ids_page(&self, _tenant: &str, _provider: &str, _after: Option<(&str, &str, &str)>, _limit: usize) -> anyhow::Result<Vec<crate::provider::ExternalId>> {
        Ok(vec![])
    }
    /// How many rows a provider's map has in each status.
    async fn external_id_counts(&self, _tenant: &str, _provider: &str) -> anyhow::Result<Vec<(crate::provider::ExternalStatus, u64)>> {
        Ok(vec![])
    }
    /// Commitments held until fulfilled (TPL-02, TR-TPL-05): records of kind `commitment`
    /// that carry the server's mark (`metadata.commitment.held`), in the statuses and under
    /// the conditions the query gives, soonest due first.
    async fn commitments(&self, _q: &crate::commitment::CommitmentQuery) -> anyhow::Result<Vec<Memory>> {
        Ok(vec![])
    }

    /// Change held commitments, each with its audit event, in one transaction: a change is
    /// made only if the record is still what the change was planned on (its status and its
    /// `metadata.commitment`, its review mark and its labels, read again under the
    /// transaction's lock: [`crate::commitment::CommitmentChange::applies`]), and its event is
    /// written with it or not at all. Of the changes marked `together` all are made or none. With `fence`, nothing is written unless the provider's
    /// row still carries that lease (a conflict). The ids of the records that were changed.
    async fn commitments_apply(
        &self,
        _tenant: &str,
        _changes: &[crate::commitment::CommitmentChange],
        _fence: Option<&crate::commitment::ProviderFence>,
    ) -> anyhow::Result<Vec<Uuid>> {
        anyhow::bail!("this store does not hold commitments until they are fulfilled")
    }

    /// The distinct external ids of one object type that have a row that is not a tombstone,
    /// in order, after `after`: what a snapshot of the outside system is compared with.
    async fn external_objects(&self, _tenant: &str, _provider: &str, _object: &str, _after: Option<&str>, _limit: usize) -> anyhow::Result<Vec<String>> {
        Ok(vec![])
    }
}
