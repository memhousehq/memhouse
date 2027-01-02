// SPDX-License-Identifier: Apache-2.0
//! Postgres store adapter: pgvector for exact per-subject vector scoring, built-in full-text search
//! for keywords, hybrid fusion in a single SQL statement (TR-RQ), hash-chained audit, deletion ledger.

use async_trait::async_trait;
use chrono::{DateTime, SubsecRound, Utc};
use memhouse_core::engine::recalls_erased_key;
use memhouse_core::format::{PolicyLine, RecordLine};
use memhouse_core::relations::{Relationship, RelationshipFilter, RelationshipsEnded, MAX_MEMBERSHIPS, MEMBER};
use memhouse_core::types::*;
use memhouse_core::Store;
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::{Connection, Row};
use uuid::Uuid;

mod consolidation;
mod economics;
mod governance;
mod provider;
mod template;
mod transfer;

/// A statement `format!`ted from this file's constants, numbers and fixed column names only;
/// values from callers are always bound, never formatted in (what sqlx's `AssertSqlSafe` asserts).
macro_rules! trusted_sql {
    ($($t:tt)*) => {
        sqlx::AssertSqlSafe(format!($($t)*))
    };
}

/// The logical schema version this build migrates to (see `docs/schema.md`).
pub const SCHEMA_VERSION: u32 = memhouse_core::format::SCHEMA_VERSION;

#[derive(Clone)]
pub struct PgStore {
    pub pool: PgPool,
    /// Prefix the engine adds to passages before embedding; needed to purge cache entries on deletion.
    passage_prefix: String,
    /// The embedder this process writes with (set by `migrate`), stamped on every row so the
    /// database refuses vectors from a process left on the old model after a re-embedding.
    embedder: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Configuration hash of that embedder (model, dimension, prefix), stamped with every vector.
    embedder_config: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// When the database's embedder was last compared with ours (recall checks every 5 s).
    checked: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    recheck: std::time::Duration,
    /// The text-search configuration of each enabled language (G36), as the engine set it.
    text_search: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// Row-level security is on (TR-DB-03): the pool's connections carry the service scope,
    /// and the read and write paths narrow theirs to the request's tenant and subject.
    rls: bool,
    /// Convert the memory table to monthly episodic partitions at `migrate` (TR-DB-04).
    want_partitions: bool,
    /// The memory table is partitioned (read from the catalog by `migrate`).
    partitioned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Months whose partition this process has seen.
    known_partitions: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<chrono::NaiveDate>>>,
}

/// What a deployment turns on in its database (`[database]`): both are off by default, so an
/// upgrade changes neither the layout of the memory table nor what a direct session reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct PgOptions {
    /// Row-level security on every memory table (TR-DB-03).
    pub row_level_security: bool,
    /// Monthly partitions for episodic memory (TR-DB-04).
    pub episodic_partitions: bool,
}

impl PgStore {
    /// The text-search configurations of the enabled languages, without repeats.
    fn ts(&self) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for (_, cfg) in self.text_search.lock().unwrap().iter() {
            if !out.contains(cfg) {
                out.push(cfg.clone());
            }
        }
        out
    }
}

/// The items in order, each id once when `dedupe` (the first of an id stays).
fn first_of_each<T>(items: impl Iterator<Item = T>, id: impl Fn(&T) -> Uuid, dedupe: bool) -> Vec<T> {
    let mut seen = std::collections::HashSet::new();
    items.filter(|i| !dedupe || seen.insert(id(i))).collect()
}

fn drop_next_columns() -> String {
    let cols: Vec<String> = NEXT_COLS.iter().map(|(next, _)| format!("DROP COLUMN IF EXISTS {next}")).collect();
    format!("ALTER TABLE mh_memory {}", cols.join(", "))
}

/// Columns that hold vectors for the re-embedding target until the switch.
const NEXT_COLS: [(&str, &str); 5] = [
    ("embedding_next", "embedding"),
    ("embedding_alt_next", "embedding_alt"),
    ("alt_hash_next", "alt_hash"),
    ("embedder_next", "embedder"),
    ("embedder_config_next", "embedder_config"),
];

const COLS: &str = "m.id, m.tenant, m.subject, m.kind, m.status, m.content, m.session_id, m.turn_ref, \
    m.occurred_at, m.valid_from, m.valid_to, m.supersedes, m.labels, m.tags, m.source, m.confidence, \
    m.metadata, m.created_at, m.expires_at, m.scope_org, m.scope_team, m.scope_agent, m.scope_user, m.scope_session, \
    m.prov_agent, m.prov_user, m.policy_version, m.request_key, m.extractor, m.extractor_config, m.language, m.stale_since";

/// A bound of a range as Postgres can hold it: its first time is 4714-11-24 BC, and an open start,
/// or an end that nothing is before, lies before it.
fn bound(t: DateTime<Utc>) -> DateTime<Utc> {
    t.max(DateTime::from_timestamp(-210_866_803_200, 0).unwrap_or(t))
}

fn vec_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 10 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{x}"));
    }
    s.push(']');
    s
}

/// Turn free text into an OR-of-terms tsquery string that is always syntactically valid.
pub fn or_query(text: &str) -> String {
    let mut terms: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 2).map(|w| w.to_lowercase()).collect();
    terms.sort();
    terms.dedup();
    terms.truncate(64);
    terms.join(" | ")
}

fn row_to_memory(r: &PgRow) -> anyhow::Result<Memory> {
    let kind: String = r.try_get("kind")?;
    let status: String = r.try_get("status")?;
    Ok(Memory {
        id: r.try_get("id")?,
        tenant: r.try_get("tenant")?,
        subject: r.try_get("subject")?,
        kind: MemoryKind::parse(&kind).ok_or_else(|| anyhow::anyhow!("unknown kind '{kind}' in the database"))?,
        status: MemoryStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown status '{status}' in the database"))?,
        content: r.try_get("content")?,
        session_id: r.try_get("session_id")?,
        turn_ref: r.try_get("turn_ref")?,
        occurred_at: r.try_get("occurred_at")?,
        valid_from: r.try_get("valid_from")?,
        valid_to: r.try_get("valid_to")?,
        supersedes: r.try_get("supersedes")?,
        labels: r.try_get("labels")?,
        tags: r.try_get("tags")?,
        source: r.try_get("source")?,
        confidence: r.try_get("confidence")?,
        metadata: r.try_get("metadata")?,
        created_at: r.try_get("created_at")?,
        expires_at: r.try_get("expires_at")?,
        scope: Scope {
            org: r.try_get("scope_org")?,
            team: r.try_get("scope_team")?,
            agent: r.try_get("scope_agent")?,
            user: r.try_get("scope_user")?,
            session: r.try_get("scope_session")?,
        },
        provenance: Provenance {
            agent: r.try_get("prov_agent")?,
            user: r.try_get("prov_user")?,
            policy_version: r.try_get("policy_version")?,
            request_key: r.try_get("request_key")?,
            extractor: r.try_get("extractor")?,
            extractor_config: r.try_get("extractor_config")?,
        },
        language: r.try_get("language")?,
        stale_since: r.try_get("stale_since")?,
    })
}

fn row_to_audit(r: &PgRow) -> anyhow::Result<AuditEvent> {
    let detail: String = r.try_get("detail")?;
    Ok(AuditEvent {
        id: r.try_get("id")?,
        at: r.try_get("at")?,
        actor: r.try_get("actor")?,
        action: r.try_get("action")?,
        tenant: r.try_get("tenant")?,
        subject: r.try_get("subject")?,
        memory_id: r.try_get("memory_id")?,
        detail: serde_json::from_str(&detail).unwrap_or(serde_json::Value::String(detail)),
        prev_hash: r.try_get("prev_hash")?,
        hash: r.try_get("hash")?,
    })
}

fn row_to_code_ref(r: &PgRow) -> anyhow::Result<CodeRef> {
    Ok(CodeRef { path: r.try_get("path")?, blob_hash: r.try_get("blob_hash")?, stale_since: r.try_get("stale_since")?, seen_hash: r.try_get("seen_hash")? })
}

/// A record is stale from the earliest time one of its references became stale (TPL-04).
const RESTALE_SQL: &str = "UPDATE mh_memory m SET stale_since = (SELECT min(c.stale_since) FROM mh_code_ref c WHERE c.memory_id = m.id) \
     WHERE m.tenant = $1 AND m.id = ANY($2) RETURNING m.id, m.stale_since";

fn row_to_link(r: &PgRow) -> anyhow::Result<Link> {
    Ok(Link {
        tenant: r.try_get("tenant")?,
        subject: r.try_get("subject")?,
        linked_subject: r.try_get("linked_subject")?,
        link_type: r.try_get("link_type")?,
        memory_id: r.try_get("memory_id")?,
        created_by: r.try_get("created_by")?,
        created_at: r.try_get("created_at")?,
    })
}

/// A full export record: the memory plus what only the store holds.
fn row_to_record(r: &PgRow) -> anyhow::Result<RecordLine> {
    let m = row_to_memory(r)?;
    let record_type: Option<String> = r.try_get("record_type")?;
    let attrs: Option<serde_json::Value> = r.try_get("attrs")?;
    let code_refs: serde_json::Value = r.try_get("code_refs")?;
    Ok(RecordLine {
        id: m.id,
        tenant: m.tenant,
        subject: m.subject,
        kind: m.kind,
        status: m.status,
        content: m.content,
        content_hash: r.try_get("content_hash")?,
        session_id: m.session_id,
        turn_ref: m.turn_ref,
        occurred_at: m.occurred_at,
        valid_from: m.valid_from,
        valid_to: m.valid_to,
        expires_at: m.expires_at,
        supersedes: m.supersedes,
        superseded_by: r.try_get("superseded_by")?,
        labels: m.labels,
        tags: m.tags,
        scope: m.scope,
        source: m.source,
        confidence: m.confidence,
        provenance: m.provenance,
        language: m.language,
        alt_hash: r.try_get("alt_hash")?,
        structured: record_type.map(|t| Structured { record_type: t, attrs: attrs.unwrap_or_else(|| serde_json::json!({})) }),
        code_refs: serde_json::from_value(code_refs)?,
        metadata: m.metadata,
        created_at: m.created_at,
        updated_at: r.try_get("updated_at")?,
    })
}

/// The v2 additions (`docs/schema.md`). Expand-only: new columns are nullable and new tables
/// stand alone, so a v1 process keeps working against a v2 database.
const SCHEMA_V2_DDL: &str = r#"
ALTER TABLE mh_memory
  ADD COLUMN IF NOT EXISTS expires_at       timestamptz,
  ADD COLUMN IF NOT EXISTS scope_org        text,
  ADD COLUMN IF NOT EXISTS scope_team       text,
  ADD COLUMN IF NOT EXISTS scope_agent      text,
  ADD COLUMN IF NOT EXISTS scope_user       text,
  ADD COLUMN IF NOT EXISTS scope_session    text,
  ADD COLUMN IF NOT EXISTS prov_agent       text,
  ADD COLUMN IF NOT EXISTS prov_user        text,
  ADD COLUMN IF NOT EXISTS policy_version   text,
  ADD COLUMN IF NOT EXISTS request_key      text,
  ADD COLUMN IF NOT EXISTS extractor        text,
  ADD COLUMN IF NOT EXISTS extractor_config text,
  ADD COLUMN IF NOT EXISTS embedder_config  text;
CREATE INDEX IF NOT EXISTS mh_memory_expiry_idx ON mh_memory (tenant, expires_at) WHERE expires_at IS NOT NULL;

-- Structured records (HYB-02): the queryable form, under the text record's id (HYB-04).
CREATE TABLE IF NOT EXISTS mh_structured (
  memory_id   uuid PRIMARY KEY REFERENCES mh_memory (id) ON DELETE CASCADE,
  tenant      text NOT NULL,
  subject     text NOT NULL,
  record_type text NOT NULL,
  attrs       jsonb NOT NULL
);
CREATE INDEX IF NOT EXISTS mh_structured_type_idx ON mh_structured (tenant, subject, record_type);
CREATE INDEX IF NOT EXISTS mh_structured_attrs_idx ON mh_structured USING gin (attrs jsonb_path_ops);

-- Files a memory is about (TR-TPL-02); a changed blob hash marks the memory stale.
CREATE TABLE IF NOT EXISTS mh_code_ref (
  memory_id  uuid NOT NULL REFERENCES mh_memory (id) ON DELETE CASCADE,
  tenant     text NOT NULL,
  subject    text NOT NULL,
  path       text NOT NULL,
  blob_hash  text NOT NULL,
  PRIMARY KEY (memory_id, path)
);
CREATE INDEX IF NOT EXISTS mh_code_ref_path_idx ON mh_code_ref (tenant, subject, path);

-- Links between subjects (ACC-06), held by the subject that has them.
CREATE TABLE IF NOT EXISTS mh_link (
  tenant         text NOT NULL,
  subject        text NOT NULL,
  linked_subject text NOT NULL,
  link_type      text NOT NULL,
  memory_id      uuid REFERENCES mh_memory (id) ON DELETE CASCADE,
  created_by     text NOT NULL,
  created_at     timestamptz NOT NULL,
  PRIMARY KEY (tenant, subject, linked_subject, link_type)
);
CREATE INDEX IF NOT EXISTS mh_link_linked_idx ON mh_link (tenant, linked_subject);

-- Idempotency keys (CORE-06): the first response to a key is returned for its repeats.
CREATE TABLE IF NOT EXISTS mh_request_key (
  tenant       text NOT NULL,
  key          text NOT NULL,
  subject      text NOT NULL,
  operation    text NOT NULL,
  request_hash text NOT NULL,
  response     jsonb NOT NULL,
  created_at   timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (tenant, key)
);
CREATE INDEX IF NOT EXISTS mh_request_key_subject_idx ON mh_request_key (tenant, subject);

-- Compiled policies that admitted records (provenance.policy_version).
CREATE TABLE IF NOT EXISTS mh_policy (
  version    text PRIMARY KEY,
  body       jsonb NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
"#;

/// The v3 additions (G06): principals, their API keys and the token signing keys. Identity is not
/// memory: these tables are not exported in the Memory Format.
const SCHEMA_V3_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_principal (
  id            text PRIMARY KEY,
  tenant        text NOT NULL,
  kind          text NOT NULL CHECK (kind IN ('agent', 'user', 'admin')),
  name          text,
  subjects      text[] NOT NULL DEFAULT '{*}',
  kinds         text[] NOT NULL DEFAULT '{}',
  denied_labels text[] NOT NULL DEFAULT '{}',
  org           text,
  team          text,
  can_commit    boolean NOT NULL DEFAULT false,
  act_as        boolean NOT NULL DEFAULT false,
  disabled_at   timestamptz,
  created_at    timestamptz NOT NULL DEFAULT now(),
  created_by    text NOT NULL
);
CREATE INDEX IF NOT EXISTS mh_principal_tenant_idx ON mh_principal (tenant);

-- Only the sha256 of a key's secret is kept; the key id is public.
CREATE TABLE IF NOT EXISTS mh_api_key (
  id           text PRIMARY KEY,
  principal_id text NOT NULL REFERENCES mh_principal (id),
  hash         text NOT NULL,
  scopes       text[] NOT NULL,
  expires_at   timestamptz,
  revoked_at   timestamptz,
  created_at   timestamptz NOT NULL DEFAULT now(),
  created_by   text NOT NULL
);
CREATE INDEX IF NOT EXISTS mh_api_key_principal_idx ON mh_api_key (principal_id);

-- Secrets that sign agent tokens; the newest unretired one signs, any listed one verifies.
CREATE TABLE IF NOT EXISTS mh_signing_key (
  id         text PRIMARY KEY,
  secret     bytea NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  retired_at timestamptz
);
"#;

/// The v4 addition (G07): recall explanations (GOV-04). Kept with their subject: erasing the
/// subject, user or tenant erases them, and retention purges them.
const SCHEMA_V4_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_recall (
  id          uuid PRIMARY KEY,
  tenant      text NOT NULL,
  subject     text NOT NULL,
  principal   text NOT NULL,
  acting_user text,
  at          timestamptz NOT NULL,
  body        jsonb NOT NULL
);
CREATE INDEX IF NOT EXISTS mh_recall_subject_idx ON mh_recall (tenant, subject);
CREATE INDEX IF NOT EXISTS mh_recall_user_idx ON mh_recall (tenant, acting_user) WHERE acting_user IS NOT NULL;
CREATE INDEX IF NOT EXISTS mh_recall_at_idx ON mh_recall (at);
"#;

/// The v5 additions (G08): behaviour policy specs, their approval and activations. Specs are
/// numbered per tenant; an activation names an approved spec or, with no version, the default
/// policy. The trigger refuses to activate anything else (POL-03).
/// v6 (G10): the intake queue of the write pipeline (ADR 0004). Content is redacted before it
/// gets here; a finished proposal keeps only its ids and outcome until it is pruned.
const SCHEMA_V6_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_intake (
  id           uuid PRIMARY KEY,
  seq          bigserial,
  tenant       text NOT NULL,
  subject      text NOT NULL,
  record_ids   uuid[] NOT NULL,
  agent        text,
  acting_user  text,
  source       text,
  scope_agent  text,
  scope_user   text,
  status       text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'running', 'done', 'dead')),
  attempts     int NOT NULL DEFAULT 0,
  run_after    timestamptz NOT NULL DEFAULT now(),
  locked_until timestamptz,
  enqueued_at  timestamptz NOT NULL DEFAULT now(),
  finished_at  timestamptz,
  payload      jsonb,
  outcome      jsonb,
  error        text
);
-- Small by design: only unfinished proposals are indexed for claiming, and finished ones are pruned.
CREATE INDEX IF NOT EXISTS mh_intake_queue_idx ON mh_intake (seq) WHERE status IN ('pending', 'running');
CREATE INDEX IF NOT EXISTS mh_intake_order_idx ON mh_intake (tenant, subject, seq) WHERE status IN ('pending', 'running');
CREATE INDEX IF NOT EXISTS mh_intake_records_idx ON mh_intake USING gin (record_ids);
CREATE INDEX IF NOT EXISTS mh_intake_done_idx ON mh_intake (finished_at) WHERE status = 'done';
-- A process still on the old model after a re-embedding can't queue writes either.
ALTER TABLE mh_intake ADD COLUMN IF NOT EXISTS embedder text;
CREATE OR REPLACE TRIGGER mh_intake_embedder_guard BEFORE INSERT ON mh_intake FOR EACH ROW EXECUTE FUNCTION mh_memory_embedder_guard();
"#;

/// v8 (G13): a tenant's evaluation suites and the result of each replay, kept with the policy
/// version it ran under (QUAL-04). Neither is memory: they are not exported.
/// Schema v10 (G19, TPL-04): staleness of code references. A reference remembers since when its
/// file has other content than the stored hash, and the hash last seen; the record carries the
/// earliest of them, so the recall statement filters on its own row and reads no other table.
/// Expand-only: every column is nullable, and a version 9 process that writes a record leaves
/// them empty (not stale).
const SCHEMA_V10_DDL: &str = r#"
ALTER TABLE mh_code_ref ADD COLUMN IF NOT EXISTS stale_since timestamptz;
ALTER TABLE mh_code_ref ADD COLUMN IF NOT EXISTS seen_hash text;
ALTER TABLE mh_memory ADD COLUMN IF NOT EXISTS stale_since timestamptz;
-- A reference is matched by its path in one form (`staleness::normalize_path`: `/`
-- separators, no `.` or empty segment). This build writes it so; the trigger does the same
-- for a version 9 process that is still running after the upgrade and writes the path as its
-- caller spelled it. A path that leaves the repository (`..`) is left as it is.
CREATE OR REPLACE FUNCTION mh_code_ref_canonical_path() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE parts text[];
BEGIN
  parts := ARRAY(SELECT s FROM unnest(string_to_array(replace(NEW.path, chr(92), '/'), '/')) WITH ORDINALITY AS t(s, i) WHERE s <> '' AND s <> '.' ORDER BY i);
  IF cardinality(parts) > 0 AND NOT ('..' = ANY(parts)) THEN
    NEW.path := array_to_string(parts, '/');
  END IF;
  RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER mh_code_ref_canonical_path BEFORE INSERT OR UPDATE OF path ON mh_code_ref
  FOR EACH ROW EXECUTE FUNCTION mh_code_ref_canonical_path();
"#;

/// Schema v11 (G20): console sessions (threat model T3). Only the sha256 of a session's secret
/// is kept. A row exists while its session can be used: logout, expiry and the retention pass
/// delete it. Expand-only: a new table that a version 10 process never reads. No reference to
/// `mh_principal`: the bootstrap principal has no row there.
const SCHEMA_V11_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_session (
  id           text PRIMARY KEY,
  tenant       text NOT NULL,
  principal_id text NOT NULL,
  key_id       text NOT NULL,
  key_check    text,
  created_at   timestamptz NOT NULL DEFAULT now(),
  expires_at   timestamptz NOT NULL,
  last_seen_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS mh_session_expires_idx ON mh_session (expires_at);
"#;

/// Schema v9 (G36): the language of each record, and a keyword index in that language's
/// text-search configuration. Expand-only: `tsv` (the `english` index) stays on every row;
/// `tsv_lang` is filled, by the trigger, only for a record whose language has another
/// configuration, so a server with English alone stores and computes nothing more.
const SCHEMA_V9_DDL: &str = r#"
ALTER TABLE mh_memory ADD COLUMN IF NOT EXISTS language text;
ALTER TABLE mh_memory ADD COLUMN IF NOT EXISTS ts_config text;
ALTER TABLE mh_memory ADD COLUMN IF NOT EXISTS tsv_lang tsvector;
CREATE OR REPLACE FUNCTION mh_memory_tsv_lang() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  NEW.tsv_lang := to_tsvector(NEW.ts_config::regconfig, NEW.content);
  RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER mh_memory_tsv_lang BEFORE INSERT OR UPDATE OF content, ts_config ON mh_memory
  FOR EACH ROW WHEN (NEW.ts_config IS NOT NULL) EXECUTE FUNCTION mh_memory_tsv_lang();
CREATE INDEX IF NOT EXISTS mh_memory_tsv_lang_idx ON mh_memory USING gin (tsv_lang) WHERE tsv_lang IS NOT NULL;
"#;

const SCHEMA_V8_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_eval_suite (
  tenant     text NOT NULL,
  name       text NOT NULL,
  hash       text NOT NULL,
  suite      jsonb NOT NULL,
  created_by text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (tenant, name)
);
CREATE TABLE IF NOT EXISTS mh_eval_run (
  id             uuid PRIMARY KEY,
  tenant         text NOT NULL,
  suite          text NOT NULL,
  suite_hash     text NOT NULL,
  policy_version text NOT NULL,
  trigger        text NOT NULL,
  run            jsonb NOT NULL,
  created_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS mh_eval_run_suite_idx ON mh_eval_run (tenant, suite, created_at DESC);
"#;

/// v7 (G11): grants between agents (INT-06), and an index for the links a promoted record keeps
/// to its sources (MEM-05), so deleting a source finds what was promoted from it.
const SCHEMA_V7_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_grant (
  id         uuid PRIMARY KEY,
  tenant     text NOT NULL,
  grantor    text NOT NULL,
  grantee    text NOT NULL,
  subjects   text NOT NULL DEFAULT '*',
  kinds      text[] NOT NULL DEFAULT '{}',
  created_by text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz,
  revoked_at timestamptz,
  CHECK (grantor <> grantee)
);
CREATE INDEX IF NOT EXISTS mh_grant_grantee_idx ON mh_grant (tenant, grantee) WHERE revoked_at IS NULL;
CREATE INDEX IF NOT EXISTS mh_memory_promoted_idx ON mh_memory USING gin ((metadata -> 'promoted_from')) WHERE metadata ? 'promoted_from';
CREATE INDEX IF NOT EXISTS mh_memory_session_idx ON mh_memory (tenant, subject, scope_session) WHERE scope_session IS NOT NULL;
"#;

/// v20 (G27): relationships between principals, groups and subjects (ACC-01).
const SCHEMA_V20_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_relationship (
  id         uuid PRIMARY KEY,
  tenant     text NOT NULL,
  source     text NOT NULL,
  relation   text NOT NULL,
  object     text NOT NULL,
  valid_from timestamptz NOT NULL,
  valid_to   timestamptz,
  purpose    text,
  consent    text,
  created_by text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  ended_at   timestamptz,
  changed    bigint NOT NULL,
  CHECK (valid_to > valid_from)
);
CREATE INDEX IF NOT EXISTS mh_relationship_source_idx ON mh_relationship (tenant, source, relation) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS mh_relationship_object_idx ON mh_relationship (tenant, object) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS mh_relationship_pair_idx ON mh_relationship (tenant, source, object) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS mh_relationship_consent_idx ON mh_relationship (tenant, consent) WHERE ended_at IS NULL AND consent IS NOT NULL;
CREATE INDEX IF NOT EXISTS mh_relationship_changed_idx ON mh_relationship (tenant, changed);
CREATE INDEX IF NOT EXISTS mh_relationship_page_idx ON mh_relationship (tenant, id);
"#;

const SCHEMA_V5_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_policy_spec (
  tenant      text NOT NULL,
  version     int NOT NULL CHECK (version > 0),
  name        text NOT NULL,
  spec        jsonb NOT NULL,
  spec_hash   text NOT NULL,
  status      text NOT NULL CHECK (status IN ('proposed', 'approved')),
  note        text,
  proposed_by text NOT NULL,
  proposed_at timestamptz NOT NULL DEFAULT now(),
  approved_by text,
  approved_at timestamptz,
  PRIMARY KEY (tenant, version),
  CHECK ((status = 'approved') = (approved_by IS NOT NULL AND approved_at IS NOT NULL))
);

CREATE TABLE IF NOT EXISTS mh_policy_activation (
  id       bigserial PRIMARY KEY,
  tenant   text NOT NULL,
  version  int,
  compiled text NOT NULL,
  action   text NOT NULL,
  by_whom  text NOT NULL,
  at       timestamptz NOT NULL DEFAULT now(),
  FOREIGN KEY (tenant, version) REFERENCES mh_policy_spec (tenant, version)
);
CREATE INDEX IF NOT EXISTS mh_policy_activation_tenant_idx ON mh_policy_activation (tenant, id DESC);

CREATE OR REPLACE FUNCTION mh_policy_activation_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.version IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM mh_policy_spec WHERE tenant = NEW.tenant AND version = NEW.version AND status = 'approved'
  ) THEN
    RAISE EXCEPTION 'policy v% of tenant % is not approved; only approved policies execute', NEW.version, NEW.tenant;
  END IF;
  RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER mh_policy_activation_guard BEFORE INSERT ON mh_policy_activation FOR EACH ROW EXECUTE FUNCTION mh_policy_activation_guard();
"#;

/// Schema v17 (G24, POL-06). Expand-only: a column and three indexes. An activation says which layer
/// of the tenant it is of; rows from before are the tenant-wide policy's (the empty key), which
/// is what every earlier statement meant. The second index finds the rejection of one record, the
/// third the events of one action.
const SCHEMA_V17_DDL: &str = r#"
ALTER TABLE mh_policy_activation ADD COLUMN IF NOT EXISTS layer text NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS mh_policy_activation_layer_idx ON mh_policy_activation (tenant, layer, id DESC);
CREATE INDEX IF NOT EXISTS mh_audit_reject_idx ON mh_audit (tenant, memory_id) WHERE action = 'memory.reject';
CREATE INDEX IF NOT EXISTS mh_audit_action_idx ON mh_audit (tenant, action, id DESC);
"#;

impl PgStore {
    /// One probe's recall statement (the `db.search` span is the caller's).
    async fn search_one(&self, q: &SearchQuery) -> anyhow::Result<Vec<Hit>> {
        self.ensure_current().await?;
        let p = Probe::of(q);
        let sql = search_sql(Variant::of(q), &self.ts());
        // Under row-level security the statement runs narrowed to its tenant and subject (TR-DB-03).
        let mut conn = self.scoped(&q.tenant, Some(&q.subject)).await?;
        let rows = search_query(sql, q, &p.tsq, p.kinds.clone(), p.use_kw, p.use_vec).fetch_all(&mut *conn).await?;
        rows.iter().map(row_to_hit).collect()
    }
}

impl PgStore {
    /// `delete_subject`; with a deletion request, what went is added to its count in the same
    /// transaction (G39).
    pub(crate) async fn delete_subject_for(&self, tenant: &str, subject: &str, actor: &str, purge_cache: bool, request: Option<Uuid>) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        if let Some(request) = request {
            self.deletion_fence(&mut tx, tenant, request).await?;
        }
        let (n, complete, ids) = self.erase_subject_in(&mut tx, tenant, subject, purge_cache, true).await?;
        if complete {
            // Dated when it is written, not when the transaction began: it is the mark an
            // explanation written afterwards is compared with (`recall_put`).
            sqlx::query("INSERT INTO mh_deletion_ledger (at, tenant, subject, scope, actor) VALUES (clock_timestamp(), $1, $2, $4, $3)")
                .bind(tenant)
                .bind(subject)
                .bind(actor)
                .bind(if purge_cache { "subject" } else { "subject-reset" })
                .execute(&mut *tx)
                .await?;
        } else {
            // A legal hold keeps part of the subject (GOV-09): the ledger names what went, record
            // by record, so a restore re-applies exactly that; the subject's own row is written
            // when the erasure completes.
            // (`record` rows: each is re-applied exactly, without the cascade of a single forget,
            // and `record-reset` ones leave the caches, as the reset itself did.)
            sqlx::query("INSERT INTO mh_deletion_ledger (tenant, subject, memory_id, scope, actor) SELECT $1, $2, i, $5, $3 FROM unnest($4::uuid[]) AS t(i)")
                .bind(tenant)
                .bind(subject)
                .bind(actor)
                .bind(&ids)
                .bind(if purge_cache { "record" } else { "record-reset" })
                .execute(&mut *tx)
                .await?;
        }
        if let Some(request) = request {
            self.deletion_count(&mut tx, tenant, request, n).await?;
        }
        tx.commit().await?;
        Ok(n)
    }

    /// `erase_tenant`; with a deletion request, what goes with each subject is added to its
    /// count in the transaction that erases the subject (G39).
    pub(crate) async fn erase_tenant_for(&self, tenant: &str, actor: &str, request: Option<Uuid>) -> anyhow::Result<TenantErasure> {
        let mut total = 0;
        // Under a legal hold the tenant's held records stay, and with them its queue, links and
        // the rest: the erasure is finished when the hold is released (GOV-09).
        // Looked up and acted on under the hold guard, in one transaction: a hold cannot be
        // placed between the look and the removal of the queue it would have kept.
        let mut tx = self.pool.begin().await?;
        if let Some(request) = request {
            self.deletion_fence(&mut tx, tenant, request).await?;
        }
        sqlx::query(governance::HOLD_GUARD_SHARED).bind(tenant).execute(&mut *tx).await?;
        let held: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_legal_hold WHERE tenant = $1 AND released_at IS NULL").bind(tenant).fetch_one(&mut *tx).await?;
        if held == 0 {
            sqlx::query("DELETE FROM mh_intake WHERE tenant = $1").bind(tenant).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        let mut after = String::new();
        loop {
            // Every subject, in any state (`subjects` lists only those with committed records),
            // each visited once: a subject a hold keeps records of is not asked for again.
            let subjects: Vec<String> = sqlx::query_scalar("SELECT DISTINCT subject FROM mh_memory WHERE tenant = $1 AND subject > $2 ORDER BY subject LIMIT 500")
                .bind(tenant)
                .bind(&after)
                .fetch_all(&self.pool)
                .await?;
            let Some(last) = subjects.last() else { break };
            after = last.clone();
            for s in subjects {
                total += self.delete_subject_for(tenant, &s, actor, true, request).await?;
            }
        }
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory WHERE tenant = $1").bind(tenant).fetch_one(&self.pool).await?;
        // Whatever was read before the loop: a hold placed while it ran keeps its records, and
        // with them the tenant's queue, links and the rest.
        if left > 0 {
            return Ok(TenantErasure { deleted: total, complete: false });
        }
        // What is left without a record: links, remembered responses, queued jobs and writes.
        let mut tx = self.pool.begin().await?;
        if let Some(request) = request {
            self.deletion_fence(&mut tx, tenant, request).await?;
        }
        // No explanation of the tenant is being written while its explanations are removed.
        sqlx::query(governance::TENANT_ERASE_EXCLUSIVE).bind(tenant).execute(&mut *tx).await?;
        // Counted again under the lock, which a write of the tenant holds shared until it
        // commits: the erasure is not recorded as complete while a record of the tenant is
        // there (one written since the count above). The next pass finishes it.
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory WHERE tenant = $1").bind(tenant).fetch_one(&mut *tx).await?;
        if left > 0 {
            return Ok(TenantErasure { deleted: total, complete: false });
        }
        self.erase_tenant_rest(&mut tx, tenant).await?;
        sqlx::query("INSERT INTO mh_deletion_ledger (at, tenant, scope, actor) VALUES (clock_timestamp(), $1, 'tenant', $2)").bind(tenant).bind(actor).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(TenantErasure { deleted: total, complete: true })
    }
}

const SPEC_COLS: &str = "tenant, version, name, spec, spec_hash, status, note, proposed_by, proposed_at, approved_by, approved_at";

fn row_to_spec(r: &PgRow) -> anyhow::Result<memhouse_core::policy::PolicySpecRecord> {
    let status: String = r.try_get("status")?;
    let version: i32 = r.try_get("version")?;
    Ok(memhouse_core::policy::PolicySpecRecord {
        tenant: r.try_get("tenant")?,
        version: version as u32,
        name: r.try_get("name")?,
        spec: r.try_get("spec")?,
        spec_hash: r.try_get("spec_hash")?,
        status: memhouse_core::policy::SpecStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown policy status {status}"))?,
        note: r.try_get("note")?,
        proposed_by: r.try_get("proposed_by")?,
        proposed_at: r.try_get("proposed_at")?,
        approved_by: r.try_get("approved_by")?,
        approved_at: r.try_get("approved_at")?,
    })
}

fn row_to_principal(r: &PgRow) -> anyhow::Result<memhouse_core::identity::Principal> {
    use memhouse_core::identity::{Principal, PrincipalKind};
    let kind: String = r.try_get("kind")?;
    let kinds: Vec<String> = r.try_get("kinds")?;
    Ok(Principal {
        id: r.try_get("id")?,
        tenant: r.try_get("tenant")?,
        kind: PrincipalKind::parse(&kind).ok_or_else(|| anyhow::anyhow!("unknown principal kind {kind}"))?,
        name: r.try_get("name")?,
        subjects: r.try_get("subjects")?,
        kinds: kinds.iter().map(|k| MemoryKind::parse(k).ok_or_else(|| anyhow::anyhow!("unknown kind {k}"))).collect::<anyhow::Result<_>>()?,
        denied_labels: r.try_get("denied_labels")?,
        org: r.try_get("org")?,
        team: r.try_get("team")?,
        can_commit: r.try_get("can_commit")?,
        act_as: r.try_get("act_as")?,
        disabled_at: r.try_get("disabled_at")?,
        created_at: r.try_get("created_at")?,
        created_by: r.try_get("created_by")?,
    })
}

fn row_to_key(r: &PgRow) -> anyhow::Result<memhouse_core::identity::ApiKey> {
    Ok(memhouse_core::identity::ApiKey {
        id: r.try_get("id")?,
        principal_id: r.try_get("principal_id")?,
        hash: r.try_get("hash")?,
        scopes: r.try_get("scopes")?,
        expires_at: r.try_get("expires_at")?,
        revoked_at: r.try_get("revoked_at")?,
        created_at: r.try_get("created_at")?,
        created_by: r.try_get("created_by")?,
    })
}

fn row_to_session(r: &PgRow) -> anyhow::Result<memhouse_core::identity::Session> {
    Ok(memhouse_core::identity::Session {
        id: r.try_get("id")?,
        tenant: r.try_get("tenant")?,
        principal_id: r.try_get("principal_id")?,
        key_id: r.try_get("key_id")?,
        key_check: r.try_get("key_check")?,
        created_at: r.try_get("created_at")?,
        expires_at: r.try_get("expires_at")?,
        last_seen_at: r.try_get("last_seen_at")?,
    })
}

// One argument per hashed field, in hash order; a struct would hide that order.
#[allow(clippy::too_many_arguments)]
fn audit_hash(prev: &str, at: &DateTime<Utc>, actor: &str, action: &str, tenant: &str, subject: Option<&str>, memory_id: Option<Uuid>, detail: &str) -> String {
    let mut h = Sha256::new();
    for part in [
        prev,
        &at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        actor,
        action,
        tenant,
        subject.unwrap_or(""),
        &memory_id.map(|u| u.to_string()).unwrap_or_default(),
        detail,
    ] {
        h.update(part.as_bytes());
        h.update([0x1f]);
    }
    hex::encode(h.finalize())
}

impl PgStore {
    pub async fn connect(url: &str, max_connections: u32, passage_prefix: &str) -> anyhow::Result<PgStore> {
        Self::connect_with(url, max_connections, passage_prefix, PgOptions::default()).await
    }

    /// `connect`, with row-level security and episodic partitions as the configuration asks.
    pub async fn connect_with(url: &str, max_connections: u32, passage_prefix: &str, options: PgOptions) -> anyhow::Result<PgStore> {
        let mut pool = PgPoolOptions::new().max_connections(max_connections).acquire_timeout(std::time::Duration::from_secs(10));
        if options.row_level_security {
            // The session settings the policies read (TR-DB-03) are set by the service: every
            // connection starts in the service scope, and returns to it when it is released,
            // whatever tenant and subject its last user narrowed it to.
            pool = pool
                .after_connect(|conn, _| {
                    Box::pin(async move {
                        sqlx::query(governance::RLS_RESET_SQL).execute(conn).await?;
                        Ok(())
                    })
                })
                .after_release(|conn, _| {
                    Box::pin(async move {
                        sqlx::query(governance::RLS_RESET_SQL).execute(conn).await?;
                        Ok(true)
                    })
                });
        }
        let pool = pool.connect(url).await.map_err(|e| anyhow::anyhow!("cannot connect to Postgres at {}: {e}", redact_url(url)))?;
        Ok(PgStore {
            pool,
            passage_prefix: passage_prefix.to_string(),
            embedder: Default::default(),
            embedder_config: Default::default(),
            checked: Default::default(),
            recheck: std::time::Duration::from_secs(5),
            text_search: Default::default(),
            rls: options.row_level_security,
            want_partitions: options.episodic_partitions,
            partitioned: Default::default(),
            known_partitions: Default::default(),
        })
    }

    pub async fn meta(&self, key: &str) -> anyhow::Result<Option<String>> {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass('mh_meta') IS NOT NULL").fetch_one(&self.pool).await?;
        if !exists {
            return Ok(None);
        }
        Ok(sqlx::query_scalar("SELECT value FROM mh_meta WHERE key = $1").bind(key).fetch_optional(&self.pool).await?)
    }

    /// How often recall compares the database's embedder with this process's (default 5 s).
    pub fn with_identity_recheck(mut self, every: std::time::Duration) -> PgStore {
        self.recheck = every;
        self
    }

    /// A transaction that has the memory table for itself, to add or drop columns.
    async fn alone(&self) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
        for wait in lock_waits() {
            let mut tx = self.pool.begin().await?;
            if lock_readers_out(&mut tx).await? {
                return Ok(tx);
            }
            drop(tx);
            tokio::time::sleep(wait).await;
        }
        Err(kept_busy())
    }

    /// One attempt at the switch of a re-embedding.
    async fn try_cutover(&self, target: &EmbeddingIdentity, terms: &memhouse_core::reembed::SwitchTerms) -> anyhow::Result<Cutover> {
        let mut tx = self.pool.begin().await?;
        // Blocks writers (and other re-embedders) but not readers, until commit.
        sqlx::query("LOCK TABLE mh_memory IN SHARE ROW EXCLUSIVE MODE").execute(&mut *tx).await?;
        let recorded: Option<String> = sqlx::query_scalar("SELECT value FROM mh_meta WHERE key = 'reembed_target_embedder'").fetch_optional(&mut *tx).await?;
        anyhow::ensure!(recorded.as_deref() == Some(target.embedder.as_str()), "no re-embedding to {} is in progress", target.embedder);
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory WHERE embedding IS NOT NULL AND embedding_next IS NULL").fetch_one(&mut *tx).await?;
        if pending > 0 {
            tx.rollback().await?;
            return Ok(Cutover::Pending(pending as u64));
        }
        let old: Option<String> = sqlx::query_scalar("SELECT value FROM mh_meta WHERE key = 'embedder'").fetch_optional(&mut *tx).await?;
        // The old model's cached vectors are copies of content under a model no longer used; they
        // go, so deletions never have to chase them (TR-WF-01).
        if let Some(old) = old {
            sqlx::query("DELETE FROM mh_embed_cache WHERE model = $1").bind(old).execute(&mut *tx).await?;
        }
        // Whoever else switches the database needs the lock above, so this stands until the end.
        if let Some(from) = &terms.from {
            let held: std::collections::HashMap<String, String> =
                sqlx::query_as("SELECT key, value FROM mh_meta WHERE key IN ('embedder', 'embedding_dim', 'passage_prefix')").fetch_all(&mut *tx).await?.into_iter().collect();
            let value = |k: &str| held.get(k).cloned().unwrap_or_default();
            let held = EmbeddingIdentity { embedder: value("embedder"), dim: value("embedding_dim").parse()?, passage_prefix: value("passage_prefix") };
            if held != *from {
                return Err(memhouse_core::reembed::baseline_changed(from, Some(&held)));
            }
        }
        // What the switch waits for from here on it gives up after a moment, and starts over: the
        // others may wait for the memory table, which this transaction holds.
        sqlx::query(GIVE_UP_SOON).execute(&mut *tx).await?;
        if let Some(gate) = &terms.gate {
            // Nobody registers a suite or activates a policy between this look and the switch.
            if !got(sqlx::query("LOCK TABLE mh_eval_suite, mh_policy_activation IN SHARE MODE").execute(&mut *tx).await)? {
                return Ok(Cutover::Busy);
            }
            let suites: Vec<(String, String, String)> = sqlx::query_as("SELECT tenant, name, hash FROM mh_eval_suite").fetch_all(&mut *tx).await?;
            let mut base = vec![];
            for (tenant, _) in gate {
                base.push(policy_base_on(&mut tx, tenant).await?);
            }
            if let Some(tenant) = memhouse_core::reembed::gate_moved(gate, &suites, &base) {
                return Err(memhouse_core::reembed::gate_changed(&tenant));
            }
        }
        if let Some((tenant, event)) = &terms.audit {
            if !got(sqlx::query("SELECT pg_advisory_xact_lock(7270001)").execute(&mut *tx).await)? {
                return Ok(Cutover::Busy);
            }
            self.audit_in(&mut tx, tenant, event).await?;
        }
        // From here on readers wait too, for as long as changing the catalog takes; what can take
        // longer is done above.
        if !lock_readers_out(&mut tx).await? {
            return Ok(Cutover::Busy);
        }
        let drops: Vec<String> = NEXT_COLS.iter().map(|(_, cur)| format!("DROP COLUMN {cur}")).collect();
        sqlx::query(trusted_sql!("ALTER TABLE mh_memory {}", drops.join(", "))).execute(&mut *tx).await?;
        for (next, cur) in NEXT_COLS {
            sqlx::query(trusted_sql!("ALTER TABLE mh_memory RENAME COLUMN {next} TO {cur}")).execute(&mut *tx).await?;
        }
        for (k, v) in [("embedder", target.embedder.clone()), ("embedding_dim", target.dim.to_string()), ("passage_prefix", target.passage_prefix.clone())] {
            sqlx::query("INSERT INTO mh_meta(key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value").bind(k).bind(v).execute(&mut *tx).await?;
        }
        sqlx::query("DELETE FROM mh_meta WHERE key LIKE 'reembed_target_%'").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(Cutover::Done)
    }

    /// Fail recall in a process whose model is no longer the database's (after `memhouse reembed`).
    /// Writes are refused by the database itself; this covers reads, checked every `recheck`.
    async fn ensure_current(&self) -> anyhow::Result<()> {
        let Some(mine) = self.embedder.lock().unwrap().clone() else { return Ok(()) };
        {
            let mut at = self.checked.lock().unwrap();
            if at.is_some_and(|t| t.elapsed() < self.recheck) {
                return Ok(());
            }
            *at = Some(std::time::Instant::now());
        }
        match self.meta("embedder").await? {
            // A conflict, not a failure: recall refuses instead of degrading to an empty result.
            Some(db) if db != mine => {
                Err(memhouse_core::error::conflict(format!("this database is now embedded with {db}, not {mine}; restart with the new [embedding] configuration")))
            }
            _ => Ok(()),
        }
    }

    async fn has_next_columns(&self) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'mh_memory' AND column_name = 'embedding_next')",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    async fn identity_of(&self, prefix: &str) -> anyhow::Result<Option<EmbeddingIdentity>> {
        let (Some(embedder), Some(dim)) = (self.meta(&format!("{prefix}embedder")).await?, self.meta(&format!("{prefix}embedding_dim")).await?) else {
            return Ok(None);
        };
        let passage_prefix = self.meta(&format!("{prefix}passage_prefix")).await?.unwrap_or_default();
        Ok(Some(EmbeddingIdentity { embedder, dim: dim.parse()?, passage_prefix }))
    }
}

/// Lock everybody out of the memory table until the transaction ends, or say that somebody
/// is in it. The lock is not waited for in the queue, where a long reader (an export, a backup)
/// would hold back every recall behind this transaction: it is given up well within a recall's
/// time, and the caller rolls back and tries again.
async fn lock_readers_out(tx: &mut sqlx::Transaction<'static, sqlx::Postgres>) -> anyhow::Result<bool> {
    sqlx::query(GIVE_UP_SOON).execute(&mut **tx).await?;
    if !got(sqlx::query("LOCK TABLE mh_memory IN ACCESS EXCLUSIVE MODE").execute(&mut **tx).await)? {
        return Ok(false);
    }
    sqlx::query("SET LOCAL lock_timeout = 0").execute(&mut **tx).await?;
    Ok(true)
}

const GIVE_UP_SOON: &str = "SET LOCAL lock_timeout = '150ms'";

/// Whether a lock was got: not if it was given up, and the transaction is then over.
fn got<T>(lock: Result<T, sqlx::Error>) -> anyhow::Result<bool> {
    match lock {
        Ok(_) => Ok(true),
        // lock_not_available, deadlock_detected
        Err(e) if matches!(e.as_database_error().and_then(|d| d.code()).as_deref(), Some("55P03" | "40P01")) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// How long to wait between two attempts at that lock: a little over a minute in all. Shortly at
/// first: under steady writes it is mostly a writer that had read the table and now waits for
/// this very transaction, and each moment more brings records without a vector of the next model.
fn lock_waits() -> impl Iterator<Item = std::time::Duration> {
    std::iter::repeat_n(25, 8).chain(std::iter::repeat_n(200, 25)).chain(std::iter::repeat_n(1000, 60)).map(std::time::Duration::from_millis)
}

fn kept_busy() -> anyhow::Error {
    anyhow::anyhow!(
        "another session has been reading the memories for over a minute (an export or a backup, or an idle transaction): run the command again when it has ended (progress is kept)"
    )
}

/// What came of one attempt at the switch of a re-embedding.
enum Cutover {
    Done,
    /// This many records have no vector of the new model yet.
    Pending(u64),
    /// Another session holds the table; nothing was changed.
    Busy,
}

/// A database URL without its credentials: the user and password before the host, and the
/// value of any password parameter after it (`?password=…`, `sslpassword=…`).
pub fn redact_url(url: &str) -> String {
    // The user and password are in the authority, which ends at the first `/`, `?` or `#`: an
    // `@` after that (in a password parameter, say) is not their separator.
    let url = match url.find("://") {
        Some(s) => {
            let rest = &url[s + 3..];
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            match rest[..end].rfind('@') {
                Some(at) => format!("{}://***@{}", &url[..s], &rest[at + 1..]),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    };
    let Some((head, query)) = url.split_once('?') else { return url };
    let params: Vec<String> = query
        .split('&')
        .map(|p| match p.split_once('=') {
            // A percent-encoded name (`p%61ssword`) is decoded by the driver: what it spells is
            // not judged here, its value is hidden.
            Some((k, _)) if k.to_ascii_lowercase().contains("pass") || k.contains('%') => format!("{k}=***"),
            _ => p.to_string(),
        })
        .collect();
    format!("{head}?{}", params.join("&"))
}

/// The scope filter on the agent level. A reader with grants (INT-06) gets its own statement,
/// so the statement of every other recall stays exactly the one the guard's latency baselines
/// were measured with.
const AGENT_FILTER: &str = "    AND ($22::text IS NULL OR m.scope_agent IS NULL OR m.scope_agent = $22)\n";
/// Another agent's records only with a grant: for every kind (`*`), or for the record's kind.
const AGENT_FILTER_SHARED: &str = "    AND ($22::text IS NULL OR m.scope_agent IS NULL OR m.scope_agent = $22\n         \
     OR (m.scope_agent || chr(31) || '*') = ANY($26::text[]) OR (m.scope_agent || chr(31) || m.kind) = ANY($26::text[]))\n";

/// The scope filter on the session level: records of the session the reader names, and
/// unscoped ones.
const SESSION_FILTER: &str = "    AND ($24::text IS NULL OR m.scope_session IS NULL OR m.scope_session = $24)\n";
/// For a reader marked as naming no session (`$24` is `access::NOBODY`): every session's
/// records as in API 1.4, except working memory, which is session-local (MEM-01).
const SESSION_FILTER_NONE: &str = "    AND ($24::text IS NOT NULL AND (m.scope_session IS NULL OR m.kind <> 'working'))\n";

/// Which statement a recall runs: the common one, or one for a reader with grants (`shared`)
/// and one for a reader that names no session (`no_session`).
#[derive(Clone, Copy, Default)]
struct Variant {
    shared: bool,
    no_session: bool,
    /// The statement also returns each row's vector (near-duplicate removal, ECON-03).
    vectors: bool,
    /// Not a search: the terms a prepared text names (MEM-03).
    terms: bool,
    /// No superseded version, also with `as_of`.
    current: bool,
}

impl Variant {
    fn of(q: &SearchQuery) -> Variant {
        Variant {
            terms: q.terms,
            current: q.current_only,
            shared: !q.shared_agents.is_empty(),
            no_session: q.scope.session.as_deref() == Some(memhouse_core::access::NOBODY),
            vectors: q.with_vectors,
        }
    }
}

/// The filters of a recall. The default variant is the statement the guard's baselines were
/// measured with.
fn search_filters(v: Variant) -> String {
    let f = SEARCH_FILTERS
        .replace("{AGENT}\n", if v.shared { AGENT_FILTER_SHARED } else { AGENT_FILTER })
        .replace("{SESSION}\n", if v.no_session { SESSION_FILTER_NONE } else { SESSION_FILTER });
    if v.current {
        f + "    AND m.status <> 'superseded'\n"
    } else {
        f
    }
}

/// The single-statement hybrid recall (keyword + vector candidates fused by RRF, section 4.5).
const SEARCH_FILTERS: &str = r#"    -- As-of recall also sees versions superseded since; validity below keeps the one true then.
    AND (m.status = 'committed' OR ($7::timestamptz IS NOT NULL AND m.status = 'superseded') OR ($25::bool AND m.status = 'candidate'))
    AND ($4::text[] IS NULL OR m.kind = ANY($4))
    AND ($5::text[] IS NULL OR m.tags && $5)
    AND NOT (m.labels && $6::text[])
    AND m.valid_from <= $16 AND (m.valid_to IS NULL OR m.valid_to > $16)
    AND (m.expires_at IS NULL OR m.expires_at > $16)
    AND ($20::text IS NULL OR m.scope_org IS NULL OR m.scope_org = $20)
    AND ($21::text IS NULL OR m.scope_team IS NULL OR m.scope_team = $21)
{AGENT}
    AND ($23::text IS NULL OR m.scope_user IS NULL OR m.scope_user = $23)
{SESSION}
    AND ($7::timestamptz IS NULL OR m.occurred_at IS NULL OR m.occurred_at <= $7)
    AND (cardinality($18::timestamptz[]) = 0 OR EXISTS (
      SELECT 1 FROM unnest($18::timestamptz[], $19::timestamptz[]) w(s, e)
      WHERE m.occurred_at >= w.s AND m.occurred_at < w.e))
    -- A record about a file that changed since is left out until it is revalidated (TPL-04).
    AND ($27::bool OR m.stale_since IS NULL)
"#;

/// The recall statement. `filtered = false` drops every filter but tenant and subject: the
/// candidates a recall explanation classifies (why each was excluded).
fn search_sql_with(filtered: bool, v: Variant, ts: &[String]) -> String {
    let filters = if filtered { search_filters(v) } else { String::new() };
    // The vector in pgvector's wire form (`vector_send`: four bytes a dimension), not as
    // `real[]`: an array carries a length with every element, so twice the bytes, and both
    // sides handle it element by element. With the 120 vectors of a recall of 100 and its
    // reserve that was a fifth of the statement's time on the benchmark machine (G38).
    let emb = if v.vectors { "vector_send(m.embedding)" } else { "NULL::bytea" };
    if v.terms {
        return terms_sql(&filters, emb);
    }
    let sql = format!(
        r#"
WITH q AS (
  SELECT CASE WHEN $3 = '' THEN NULL ELSE to_tsquery('english', $3) END AS tsq
),
base AS (
  SELECT m.id, m.tsv, m.embedding, m.embedding_alt
  FROM mh_memory m
  WHERE m.tenant = $1 AND m.subject = $2
{filters}),
-- BM25 (k1 = 1.2, b = 0.75) over the subject's memories. Term frequencies come from the stored
-- tsvector positions, document frequencies from the matched rows (a row matches a term iff it
-- contains it), document length is the number of distinct lexemes.
matched AS (
  SELECT b.id, b.tsv FROM base b, q
  WHERE $10 AND q.tsq IS NOT NULL AND b.tsv @@ q.tsq
),
qterms AS (
  SELECT DISTINCT lex FROM unnest(tsvector_to_array(to_tsvector('english', $17))) AS lex
),
stats AS (
  SELECT count(*)::float8 AS n, greatest(avg(length(tsv)), 1)::float8 AS avgdl FROM base
),
tf AS (
  SELECT mt.id, u.lexeme, coalesce(array_length(u.positions, 1), 1)::float8 AS tf, length(mt.tsv)::float8 AS dl
  FROM matched mt, unnest(mt.tsv) u
  WHERE u.lexeme IN (SELECT lex FROM qterms)
),
df AS (SELECT lexeme, count(*)::float8 AS df FROM tf GROUP BY lexeme),
kw AS (
  SELECT id, row_number() OVER (ORDER BY bm25 DESC, id) AS rk FROM (
    SELECT tf.id, sum(ln(1 + (st.n - df.df + 0.5) / (df.df + 0.5))
                      * tf.tf * 2.2 / (tf.tf + 1.2 * (0.25 + 0.75 * tf.dl / st.avgdl))) AS bm25
    FROM tf JOIN df USING (lexeme), stats st
    GROUP BY tf.id
  ) s
  ORDER BY rk LIMIT $8
),
vec AS (
  SELECT id, row_number() OVER (ORDER BY dist, id) AS rk, 1 - dist AS sim FROM (
    SELECT b.id, least(b.embedding <=> $9::vector, coalesce(b.embedding_alt <=> $9::vector, 2)) AS dist
    FROM base b
    WHERE $11 AND b.embedding IS NOT NULL
  ) d
  ORDER BY rk LIMIT $8
),
fused AS (
  SELECT id, sum(s) AS score, max(krk) AS krk, max(vrk) AS vrk, max(sim) AS sim FROM (
    SELECT id, $13::float8 / ($12::float8 + rk) AS s, rk::int AS krk, NULL::int AS vrk, NULL::float8 AS sim FROM kw
    UNION ALL
    SELECT id, $14::float8 / ($12::float8 + rk), NULL, rk::int, sim FROM vec
  ) u GROUP BY id
),
-- Rank first, then fetch only the top rows, each by primary key. The tenant and subject filter
-- keeps this step inside the subject too (TR-RQ-01). It is applied outside the fetch by id
-- (`OFFSET 0` keeps the planner from moving it in): next to the id it offered the planner the
-- indexes on (tenant, subject) as well, and for a subject the statistics do not know yet (a
-- new one, until the next ANALYZE) both are estimated at one row. The planner then took such
-- an index and read the whole subject once for every returned row (G38).
top AS (
  SELECT * FROM fused ORDER BY score DESC, sim DESC NULLS LAST LIMIT $15
)
SELECT {COLS}, f.score, f.krk, f.vrk, f.sim, {emb} AS emb, 0 AS probe
FROM top f CROSS JOIN LATERAL (
  SELECT y.* FROM (SELECT * FROM mh_memory x WHERE x.id = f.id OFFSET 0) y WHERE y.tenant = $1 AND y.subject = $2
) m
ORDER BY f.score DESC, f.sim DESC NULLS LAST
"#
    );
    localize(sql, ts)
}

/// The terms of a subject that a prepared text names (MEM-03), with the parameters and the
/// columns of the recall statement: it is one more probe under the recall's `UNION ALL`, so a
/// recall stays one round trip. It reads the subject's taxonomic records alone, which
/// `mh_memory_subject_idx` finds by status and kind.
fn terms_sql(filters: &str, emb: &str) -> String {
    format!(
        r#"
SELECT {COLS}, 1.0::float8 AS score, NULL::int AS krk, NULL::int AS vrk, NULL::float8 AS sim, {emb} AS emb, 0 AS probe
FROM mh_memory m CROSS JOIN LATERAL (
  SELECT max(octet_length(n #>> '{{}}')) AS len
  FROM jsonb_array_elements(CASE WHEN jsonb_typeof(m.metadata -> '{key}') = 'array' THEN m.metadata -> '{key}' ELSE '[]' END) n
  WHERE jsonb_typeof(n) = 'string' AND strpos($17, ' ' || (n #>> '{{}}') || ' ') > 0
) name
WHERE m.tenant = $1 AND m.subject = $2 AND m.kind = 'taxonomic' AND m.status IN ('committed', 'superseded')
{filters}
    AND name.len IS NOT NULL
ORDER BY name.len DESC, m.created_at DESC, m.id LIMIT $15
"#,
        key = memhouse_core::terms::KEY
    )
}

/// The recall statement for the text-search configurations of the enabled languages. With
/// `english` alone it is unchanged: the statement the guard's baselines were measured with.
/// Otherwise the question is parsed with every configuration, and each row is matched in the
/// configuration of its own language (`tsv_lang`), or in `english` when it has none.
fn localize(sql: String, ts: &[String]) -> String {
    if ts.is_empty() || (ts.len() == 1 && ts[0] == "english") {
        return sql;
    }
    // Configuration names come from validated packs (lower-case letters, digits and `_`).
    let ts: Vec<&String> = ts.iter().filter(|c| c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')).collect();
    let tsq = ts.iter().map(|c| format!("to_tsquery('{c}', $3)")).collect::<Vec<_>>().join(" || ");
    let terms = ts.iter().map(|c| format!("tsvector_to_array(to_tsvector('{c}', $17))")).collect::<Vec<_>>().join(" || ");
    sql.replace("to_tsquery('english', $3)", &format!("({tsq})"))
        .replace("tsvector_to_array(to_tsvector('english', $17))", &format!("({terms})"))
        .replace("SELECT m.id, m.tsv, m.embedding, m.embedding_alt", "SELECT m.id, coalesce(m.tsv_lang, m.tsv) AS tsv, m.embedding, m.embedding_alt")
}

use governance::forget_condition;

fn search_sql(v: Variant, ts: &[String]) -> String {
    search_sql_with(true, v, ts)
}

/// Several probes of one recall as one statement (PERF-02: one round trip): each probe's search,
/// with its own parameters, under `UNION ALL`, rows tagged with the probe's position.
fn multi_search_sql(probes: &[Variant], ts: &[String]) -> String {
    probes
        .iter()
        .enumerate()
        .map(|(i, v)| format!("({})", renumber(&search_sql(*v, ts), i * SEARCH_PARAMS).replace("0 AS probe", &format!("{i} AS probe"))))
        .collect::<Vec<_>>()
        .join("\nUNION ALL\n")
}

/// Parameters of one recall statement (`$26`, the granting agents, is only read by the
/// statement of a reader that has grants).
const SEARCH_PARAMS: usize = 27;

/// Shift every `$N` in `sql` by `by`.
fn renumber(sql: &str, by: usize) -> String {
    if by == 0 {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len() + 64);
    let mut chars = sql.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        out.push(c);
        if c == '$' {
            let mut n = String::new();
            while let Some((_, d)) = chars.peek().filter(|(_, d)| d.is_ascii_digit()) {
                n.push(*d);
                chars.next();
            }
            if n.is_empty() {
                continue;
            }
            out.push_str(&(n.parse::<usize>().expect("digits") + by).to_string());
        }
    }
    out
}

/// Bind a `SearchQuery` to `sql` (the recall statement, or an EXPLAIN of it).
///
/// The statement is not kept as a prepared statement on the connection (`persistent(false)`),
/// so Postgres plans it for the values of each call. A kept statement is given a generic plan
/// after five executions whenever that plan's estimated cost is lower, and for this statement
/// the generic plan is the wrong one: it knows no subject, estimates one row, and joins by
/// nested loops (68 ms against 10 ms for a subject of 1,294 records, as a prepared statement
/// in psql on the benchmark database, 27 November 2026). On the benchmark's new subjects the
/// two estimates are nearly equal, so the choice flipped from run to run, and with it the
/// search time (G19).
fn search_query<'a>(
    sql: String,
    q: &'a SearchQuery,
    tsq: &'a str,
    kinds: Option<Vec<String>>,
    use_kw: bool,
    use_vec: bool,
) -> sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments> {
    bind_search(sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false), q, tsq, kinds, use_kw, use_vec)
}

/// The probe-dependent values of a `SearchQuery`.
struct Probe {
    tsq: String,
    kinds: Option<Vec<String>>,
    use_kw: bool,
    use_vec: bool,
}

impl Probe {
    fn of(q: &SearchQuery) -> Probe {
        let use_kw = q.mode != RetrievalMode::Dense && !q.terms;
        Probe {
            tsq: if use_kw { or_query(&q.text) } else { String::new() },
            kinds: q.kinds.as_ref().map(|ks| ks.iter().map(|k| k.as_str().to_string()).collect()),
            use_kw,
            use_vec: q.mode != RetrievalMode::Keyword && q.embedding.is_some(),
        }
    }
}

fn row_to_hit(r: &PgRow) -> anyhow::Result<Hit> {
    Ok(Hit {
        memory: row_to_memory(r)?,
        score: r.try_get::<f64, _>("score")? as f32,
        keyword_rank: r.try_get("krk")?,
        vector_rank: r.try_get("vrk")?,
        similarity: r.try_get::<Option<f64>, _>("sim")?.map(|s| s as f32),
        rerank_score: None,
        exact: false,
        working: false,
        commitment: None,
        org: false,
        // The exact lookup's rows have no vector column; a vector that is there must decode.
        embedding: match r.try_get::<Option<&[u8]>, _>("emb") {
            Ok(bytes) => bytes.map(vector_from_wire).transpose()?,
            Err(sqlx::Error::ColumnNotFound(_)) => None,
            Err(e) => return Err(e.into()),
        },
        features: None,
    })
}

/// A vector from pgvector's binary form (`vector_send`): the dimension and an unused field,
/// two bytes each, then one big-endian `float4` per dimension. The values are the stored ones,
/// bit for bit.
fn vector_from_wire(b: &[u8]) -> anyhow::Result<Vec<f32>> {
    match b {
        [hi, lo, _, _, rest @ ..] if rest.len() == usize::from(u16::from_be_bytes([*hi, *lo])) * 4 => {
            Ok(rest.chunks_exact(4).map(|c| f32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect())
        }
        _ => anyhow::bail!("a stored vector is not in pgvector's binary form ({} bytes)", b.len()),
    }
}

/// Bind one probe's parameters (`SEARCH_PARAMS` of them, in order).
fn bind_search<'a>(
    query: sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments>,
    q: &'a SearchQuery,
    tsq: &'a str,
    kinds: Option<Vec<String>>,
    use_kw: bool,
    use_vec: bool,
) -> sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments> {
    query
        .bind(&q.tenant)
        .bind(&q.subject)
        .bind(tsq)
        .bind(kinds)
        .bind(q.tags.clone())
        .bind(&q.denied_labels)
        .bind(q.as_of)
        .bind(q.per_retriever as i64)
        .bind(q.embedding.as_ref().map(|v| vec_literal(v)))
        .bind(use_kw)
        .bind(use_vec)
        .bind(q.rrf_k as f64)
        .bind(q.keyword_weight as f64)
        .bind(q.vector_weight as f64)
        .bind(q.limit as i64)
        .bind(q.valid_at)
        .bind(&q.text)
        .bind(q.windows.iter().map(|w| bound(w.0)).collect::<Vec<_>>())
        .bind(q.windows.iter().map(|w| bound(w.1)).collect::<Vec<_>>())
        .bind(&q.scope.org)
        .bind(&q.scope.team)
        .bind(&q.scope.agent)
        .bind(&q.scope.user)
        .bind(&q.scope.session)
        .bind(q.include_candidates)
        .bind(&q.shared_agents)
        .bind(q.include_stale)
}

/// The schema as it was at version 1, kept verbatim: `migrate` runs it, then the v2 additions,
/// and the upgrade test builds a v1 database from it.
pub fn schema_v1_ddl(dim: usize) -> String {
    format!(
        r#"
CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE IF NOT EXISTS mh_meta (key text PRIMARY KEY, value text NOT NULL);
CREATE TABLE IF NOT EXISTS mh_memory (
  id            uuid PRIMARY KEY,
  tenant        text NOT NULL,
  subject       text NOT NULL,
  kind          text NOT NULL,
  status        text NOT NULL,
  content       text NOT NULL,
  content_hash  text NOT NULL,
  tsv           tsvector GENERATED ALWAYS AS (to_tsvector('english', content)) STORED,
  embedding     vector({dim}),
  embedding_alt vector({dim}),
  alt_hash      text,
  embedder      text,
  session_id    text,
  turn_ref      text,
  occurred_at   timestamptz,
  valid_from    timestamptz NOT NULL,
  valid_to      timestamptz,
  supersedes    uuid,
  superseded_by uuid,
  labels        text[] NOT NULL DEFAULT '{{}}',
  tags          text[] NOT NULL DEFAULT '{{}}',
  source        text NOT NULL,
  confidence    real NOT NULL DEFAULT 1,
  metadata      jsonb NOT NULL DEFAULT '{{}}',
  created_at    timestamptz NOT NULL DEFAULT now(),
  updated_at    timestamptz NOT NULL DEFAULT now()
);
-- Second vector for episodic rounds: the user's own words, so a passing remark is not drowned
-- out by a long assistant reply. alt_hash is its embedding-cache key (purged on deletion).
ALTER TABLE mh_memory ADD COLUMN IF NOT EXISTS embedding_alt vector({dim});
ALTER TABLE mh_memory ADD COLUMN IF NOT EXISTS alt_hash text;
CREATE INDEX IF NOT EXISTS mh_memory_subject_idx ON mh_memory (tenant, subject, status, kind);
CREATE INDEX IF NOT EXISTS mh_memory_hash_idx ON mh_memory (tenant, subject, content_hash);
CREATE INDEX IF NOT EXISTS mh_memory_tsv_idx ON mh_memory USING gin (tsv);
CREATE INDEX IF NOT EXISTS mh_memory_tags_idx ON mh_memory USING gin (tags);
CREATE INDEX IF NOT EXISTS mh_memory_created_idx ON mh_memory (tenant, kind, created_at);
-- No approximate vector index on subject data: per-subject scoring is exact (SCALE-03).

CREATE TABLE IF NOT EXISTS mh_embed_cache (
  model     text NOT NULL,
  hash      text NOT NULL,
  embedding real[] NOT NULL,
  PRIMARY KEY (model, hash)
);

CREATE TABLE IF NOT EXISTS mh_audit (
  id        bigserial PRIMARY KEY,
  at        timestamptz NOT NULL,
  actor     text NOT NULL,
  action    text NOT NULL,
  tenant    text NOT NULL,
  subject   text,
  memory_id uuid,
  detail    text NOT NULL,
  prev_hash text NOT NULL,
  hash      text NOT NULL
);
CREATE INDEX IF NOT EXISTS mh_audit_subject_idx ON mh_audit (tenant, subject);

-- Every deletion is recorded so it can be re-applied after a restore from backup (TR-WF-03).
CREATE TABLE IF NOT EXISTS mh_deletion_ledger (
  id           bigserial PRIMARY KEY,
  at           timestamptz NOT NULL DEFAULT now(),
  tenant       text NOT NULL,
  subject      text,
  memory_id    uuid,
  scope        text NOT NULL,
  actor        text NOT NULL
);

-- Enrichment queue: one job per ingested session, claimed by workers with SKIP LOCKED.
CREATE TABLE IF NOT EXISTS mh_enrich_job (
  id           bigserial PRIMARY KEY,
  tenant       text NOT NULL,
  subject      text NOT NULL,
  session_id   text NOT NULL,
  round_ids    uuid[] NOT NULL,
  status       text NOT NULL DEFAULT 'pending',
  attempts     int NOT NULL DEFAULT 0,
  run_after    timestamptz NOT NULL DEFAULT now(),
  locked_until timestamptz,
  enqueued_at  timestamptz NOT NULL DEFAULT now(),
  finished_at  timestamptz,
  cache_key    text,
  outcome      jsonb,
  error        text
);
CREATE INDEX IF NOT EXISTS mh_enrich_job_queue_idx ON mh_enrich_job (status, run_after) WHERE status IN ('pending', 'running');
CREATE INDEX IF NOT EXISTS mh_enrich_job_subject_idx ON mh_enrich_job (tenant, subject);
CREATE INDEX IF NOT EXISTS mh_enrich_job_rounds_idx ON mh_enrich_job USING gin (round_ids);
CREATE INDEX IF NOT EXISTS mh_memory_sources_idx ON mh_memory USING gin ((metadata -> 'source_ids'));

-- Extraction answers keyed by model + prompt version + input, so a repeated session is free.
CREATE TABLE IF NOT EXISTS mh_llm_cache (
  key        text PRIMARY KEY,
  model      text NOT NULL,
  response   text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);

-- Every row carries the embedder that wrote it; after a re-embedding, a process still on the old
-- model can't add vectors that would be compared with the new ones.
CREATE OR REPLACE FUNCTION mh_memory_embedder_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE current text := (SELECT value FROM mh_meta WHERE key = 'embedder');
BEGIN
  IF NEW.embedder IS NOT NULL AND NEW.embedder IS DISTINCT FROM current THEN
    RAISE EXCEPTION 'this database is now embedded with %, not %; restart with the new [embedding] configuration', current, NEW.embedder;
  END IF;
  RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER mh_memory_embedder_guard BEFORE INSERT ON mh_memory FOR EACH ROW EXECUTE FUNCTION mh_memory_embedder_guard();
"#
    )
}

/// ADR 0007: refuse pgvector below 0.5, warn below 0.7.0 (half-precision and binary vectors).
async fn check_pgvector(pool: &PgPool) -> anyhow::Result<()> {
    let v: Option<String> = sqlx::query_scalar("SELECT extversion FROM pg_extension WHERE extname = 'vector'").fetch_optional(pool).await?;
    let v = v.ok_or_else(|| anyhow::anyhow!("the pgvector extension is not installed"))?;
    let parts: Vec<u32> = v.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    let (major, minor) = (parts.first().copied().unwrap_or(0), parts.get(1).copied().unwrap_or(0));
    if (major, minor) < (0, 5) {
        anyhow::bail!("pgvector {v} is too old; MemHouse needs 0.5 or later and recommends 0.8 (ALTER EXTENSION vector UPDATE)");
    }
    if (major, minor) < (0, 7) {
        tracing::warn!("pgvector {v} works, but half-precision and binary vectors need 0.7.0 or later; 0.8 is recommended");
    }
    Ok(())
}

/// A record and its vectors as columns: one path for `insert` and `import_records`.
struct WriteRow<'a> {
    r: &'a RecordLine,
    embedding: Option<String>,
    alt: Option<String>,
}

impl PgStore {
    /// Fill the v2 columns of records written under schema v1, in batches (the same rules as
    /// `format::legacy_provenance`), then record schema version 2.
    /// Code references written before paths were normalized on write, put in the form they
    /// are matched in (`staleness::canonical_paths`): `./src//a.rs` becomes `src/a.rs`. Where
    /// a memory then has two rows for one path, the one already in that form is kept.
    async fn canonical_code_paths(&self) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let rows: Vec<(Uuid, String)> = sqlx::query_as("SELECT memory_id, path FROM mh_code_ref ORDER BY memory_id, path FOR UPDATE").fetch_all(&mut *tx).await?;
        let moves = memhouse_core::staleness::canonical_paths(&rows);
        for (id, from, to) in &moves {
            match to {
                Some(to) => sqlx::query("UPDATE mh_code_ref SET path = $3 WHERE memory_id = $1 AND path = $2").bind(id).bind(from).bind(to).execute(&mut *tx).await?,
                None => sqlx::query("DELETE FROM mh_code_ref WHERE memory_id = $1 AND path = $2").bind(id).bind(from).execute(&mut *tx).await?,
            };
        }
        tx.commit().await?;
        if !moves.is_empty() {
            tracing::info!(rows = moves.len(), "schema upgrade: code reference paths put in canonical form");
        }
        // The count only: a path may say more about a repository than a log should hold.
        let skipped = memhouse_core::staleness::uncanonical_paths(&rows);
        if skipped > 0 {
            tracing::warn!(
                rows = skipped,
                "schema upgrade: code references whose path has no canonical form (it leaves the repository with `..`, or is too long) were left as stored; they match no file report (docs/schema.md)"
            );
        }
        Ok(())
    }

    async fn backfill_v2(&self, embedder: &str, config: &str) -> anyhow::Result<()> {
        loop {
            let n = sqlx::query(
                "UPDATE mh_memory SET \
                   prov_agent = CASE WHEN source LIKE 'enrich:%' THEN 'enrich' ELSE source END, \
                   policy_version = $3, \
                   extractor = CASE WHEN metadata ->> 'derived' = 'true' THEN metadata ->> 'extractor' END, \
                   extractor_config = CASE WHEN metadata ->> 'derived' = 'true' THEN metadata ->> 'prompt_version' END, \
                   embedder = CASE WHEN embedding IS NOT NULL THEN coalesce(embedder, $1) END, \
                   embedder_config = CASE WHEN embedding IS NOT NULL THEN $2 END \
                 WHERE id IN (SELECT id FROM mh_memory WHERE policy_version IS NULL LIMIT 5000)",
            )
            .bind(embedder)
            .bind(config)
            .bind(memhouse_core::format::LEGACY_POLICY)
            .execute(&self.pool)
            .await?
            .rows_affected();
            if n == 0 {
                break;
            }
        }
        // v1 stamped supersessions and status changes with the database's clock, which can trail
        // the application's by milliseconds; raise those stamps to the record's own times so
        // every record satisfies the format's ordering rules.
        sqlx::query(
            "UPDATE mh_memory SET updated_at = greatest(updated_at, created_at), valid_to = greatest(valid_to, valid_from) \
             WHERE updated_at < created_at OR valid_to < valid_from",
        )
        .execute(&self.pool)
        .await?;
        // The version is stamped by `migrate`, after every backfill: one that was interrupted
        // runs again at the next start.
        Ok(())
    }

    /// Insert records with every column; `skip_existing` ignores ids already present. Returns
    /// the ids inserted.
    async fn write_rows(&self, rows: &[WriteRow<'_>], skip_existing: bool) -> anyhow::Result<Vec<Uuid>> {
        self.ensure_partitions(rows.iter().filter_map(|w| self.epart_of(w.r.kind, w.r.created_at))).await?;
        let mut tx = self.pool.begin().await?;
        // One tenant's rows are written under that tenant's row-level security (TR-DB-03).
        if let Some(first) = rows.first().filter(|f| rows.iter().all(|w| w.r.tenant == f.r.tenant)) {
            self.scope_tx(&mut tx, &first.r.tenant, None).await?;
        }
        // Not while the last step of an erasure of one of these tenants counts what is left.
        let mut tenants: Vec<&str> = rows.iter().map(|w| w.r.tenant.as_str()).collect();
        tenants.sort_unstable();
        tenants.dedup();
        for tenant in tenants {
            sqlx::query(governance::TENANT_ERASE_SHARED).bind(tenant).execute(&mut *tx).await?;
        }
        let inserted = self.write_rows_in(&mut tx, rows, skip_existing).await?;
        tx.commit().await?;
        Ok(inserted)
    }

    /// `write_rows` inside a transaction the caller commits.
    async fn write_rows_in(&self, tx: &mut sqlx::PgConnection, rows: &[WriteRow<'_>], skip_existing: bool) -> anyhow::Result<Vec<Uuid>> {
        let embedder = self.embedder.lock().unwrap().clone();
        let config = self.embedder_config.lock().unwrap().clone();
        let mut inserted = vec![];
        let partitioned = self.partitioned.load(std::sync::atomic::Ordering::Relaxed);
        // A partitioned table has no unique index over every partition for `ON CONFLICT (id)`
        // to name: ids already present are left out here, in the same transaction.
        let present: std::collections::HashSet<Uuid> = if skip_existing && partitioned {
            // One import at a time: nothing but this lock stands between the look and the
            // insert, since no index covers an id over every partition.
            sqlx::query("SELECT pg_advisory_xact_lock(7270004)").execute(&mut *tx).await?;
            let ids: Vec<Uuid> = rows.iter().map(|w| w.r.id).collect();
            // An id is unique over every tenant: under row-level security the look is made in
            // the service scope, or another tenant's row of the same id (in another month's
            // partition, where no key would refuse it) would not be seen. The transaction's
            // own scope is put back before anything is written.
            let scope: Option<String> = if self.rls {
                let was = sqlx::query_scalar("SELECT coalesce(current_setting('memhouse.scope', true), '')").fetch_one(&mut *tx).await?;
                sqlx::query("SELECT set_config('memhouse.scope', 'service', true)").execute(&mut *tx).await?;
                Some(was)
            } else {
                None
            };
            let found = sqlx::query_scalar("SELECT id FROM mh_memory WHERE id = ANY($1)").bind(&ids).fetch_all(&mut *tx).await;
            if let Some(was) = scope {
                sqlx::query("SELECT set_config('memhouse.scope', $1, true)").bind(was).execute(&mut *tx).await?;
            }
            found?.into_iter().collect()
        } else {
            Default::default()
        };
        // An id given twice in one batch is written once (the first of them), as a table with
        // a key over every row would have it: two months' partitions would take both.
        // A write that is not an import refuses an id given twice, as the key did before the
        // table was partitioned: nothing of the batch is written.
        if partitioned && !skip_existing {
            let mut seen = std::collections::HashSet::new();
            if let Some(twice) = rows.iter().find(|w| !seen.insert(w.r.id)) {
                anyhow::bail!("record id {} is given twice in one write", twice.r.id);
            }
        }
        let fresh = first_of_each(rows.iter().filter(|w| !present.contains(&w.r.id)), |w| w.r.id, partitioned);
        for chunk in fresh.chunks(400) {
            let mut qb = sqlx::QueryBuilder::new(
                "INSERT INTO mh_memory (id, tenant, subject, kind, status, content, content_hash, embedding, embedding_alt, alt_hash, embedder, embedder_config, \
                 session_id, turn_ref, occurred_at, valid_from, valid_to, expires_at, supersedes, superseded_by, labels, tags, \
                 scope_org, scope_team, scope_agent, scope_user, scope_session, source, confidence, \
                 prov_agent, prov_user, policy_version, request_key, extractor, extractor_config, metadata, created_at, updated_at, \
                 language, ts_config, stale_since, epart) ",
            );
            let text_search = self.text_search.lock().unwrap().clone();
            qb.push_values(chunk.iter().copied(), |mut b, w| {
                let r = w.r;
                let has_vec = w.embedding.is_some();
                b.push_bind(r.id)
                    .push_bind(&r.tenant)
                    .push_bind(&r.subject)
                    .push_bind(r.kind.as_str())
                    .push_bind(r.status.as_str())
                    .push_bind(&r.content)
                    .push_bind(&r.content_hash)
                    .push_bind(w.embedding.clone())
                    .push_unseparated("::vector")
                    .push_bind(w.alt.clone())
                    .push_unseparated("::vector")
                    .push_bind(w.alt.as_ref().and(r.alt_hash.clone()))
                    .push_bind(embedder.clone().filter(|_| has_vec))
                    .push_bind(config.clone().filter(|_| has_vec))
                    .push_bind(&r.session_id)
                    .push_bind(&r.turn_ref)
                    .push_bind(r.occurred_at)
                    .push_bind(r.valid_from)
                    .push_bind(r.valid_to)
                    .push_bind(r.expires_at)
                    .push_bind(r.supersedes)
                    .push_bind(r.superseded_by)
                    .push_bind(&r.labels)
                    .push_bind(&r.tags)
                    .push_bind(&r.scope.org)
                    .push_bind(&r.scope.team)
                    .push_bind(&r.scope.agent)
                    .push_bind(&r.scope.user)
                    .push_bind(&r.scope.session)
                    .push_bind(&r.source)
                    .push_bind(r.confidence)
                    .push_bind(&r.provenance.agent)
                    .push_bind(&r.provenance.user)
                    .push_bind(&r.provenance.policy_version)
                    .push_bind(&r.provenance.request_key)
                    .push_bind(&r.provenance.extractor)
                    .push_bind(&r.provenance.extractor_config)
                    .push_bind(&r.metadata)
                    .push_bind(r.created_at)
                    .push_bind(r.updated_at)
                    .push_bind(&r.language)
                    // NULL keeps the `english` index every record has; another configuration
                    // gets its own (`tsv_lang`, filled by a trigger).
                    .push_bind(r.language.as_ref().and_then(|l| text_search.iter().find(|(code, _)| code == l)).map(|(_, cfg)| cfg.clone()).filter(|cfg| cfg != "english"))
                    // An imported record is as stale as its references say (TPL-04).
                    .push_bind(r.code_refs.iter().filter_map(|c| c.stale_since).min())
                    // Episodic memory goes to the partition of its month (TR-DB-04).
                    .push_bind(self.epart_of(r.kind, r.created_at));
            });
            if skip_existing {
                qb.push(if partitioned { " ON CONFLICT DO NOTHING" } else { " ON CONFLICT (id) DO NOTHING" });
            }
            qb.push(" RETURNING id");
            let ids: Vec<Uuid> = qb.build_query_scalar().fetch_all(&mut *tx).await?;
            inserted.extend(ids);
        }
        let done: std::collections::HashSet<Uuid> = inserted.iter().copied().collect();
        // The rows that were written, not every row given: the representations of a second
        // row of an id that was left out are not attached to the first.
        for w in fresh.iter().copied().filter(|w| done.contains(&w.r.id)) {
            let r = w.r;
            if let Some(st) = &r.structured {
                sqlx::query("INSERT INTO mh_structured (memory_id, tenant, subject, record_type, attrs) VALUES ($1, $2, $3, $4, $5)")
                    .bind(r.id)
                    .bind(&r.tenant)
                    .bind(&r.subject)
                    .bind(&st.record_type)
                    .bind(&st.attrs)
                    .execute(&mut *tx)
                    .await?;
            }
            for c in &r.code_refs {
                sqlx::query("INSERT INTO mh_code_ref (memory_id, tenant, subject, path, blob_hash, stale_since, seen_hash) VALUES ($1, $2, $3, $4, $5, $6, $7)")
                    .bind(r.id)
                    .bind(&r.tenant)
                    .bind(&r.subject)
                    .bind(&c.path)
                    .bind(&c.blob_hash)
                    .bind(c.stale_since)
                    .bind(&c.seen_hash)
                    .execute(&mut *tx)
                    .await?;
            }
            consolidation::link(tx, r).await?;
        }
        Ok(inserted)
    }

    /// A subject's jobs are read in order, so those that still gather rounds before `job` are due
    /// no later than it: one conversation's quiet time does not hold up another's full chunk. A
    /// job another ingest is adding to just then is passed over, so that neither waits for the
    /// other; a claim takes it all the same once `job` is due.
    async fn due_before(&self, tx: &mut sqlx::PgConnection, tenant: &str, subject: &str, job: i64) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE mh_enrich_job j SET run_after = o.run_after FROM mh_enrich_job o WHERE o.id = $3 AND j.run_after > o.run_after AND j.id IN \
               (SELECT c.id FROM mh_enrich_job c WHERE c.tenant = $1 AND c.subject = $2 AND c.id < $3 AND c.status = 'pending' AND c.attempts = 0 \
                  AND c.deferred_reason IS NULL AND c.error IS NULL FOR UPDATE SKIP LOCKED)",
        )
        .bind(tenant)
        .bind(subject)
        .bind(job)
        .execute(&mut *tx)
        .await?;
        Ok(())
    }

    /// One audit event inside the caller's transaction (the chain lock is held until it commits).
    async fn audit_in(&self, tx: &mut sqlx::PgConnection, tenant: &str, a: &memhouse_core::intake::AuditEntry) -> anyhow::Result<()> {
        let (actor, action, subject, memory_id) = (a.actor.as_str(), a.action.as_str(), a.subject.as_deref(), a.memory_id);
        let detail = a.detail.to_string();
        let at = Utc::now().trunc_subsecs(6);
        sqlx::query("SELECT pg_advisory_xact_lock(7270001)").execute(&mut *tx).await?;
        let prev: Option<String> = sqlx::query_scalar("SELECT hash FROM mh_audit ORDER BY id DESC LIMIT 1").fetch_optional(&mut *tx).await?;
        let prev = prev.unwrap_or_else(|| "genesis".into());
        let hash = audit_hash(&prev, &at, actor, action, tenant, subject, memory_id, &detail);
        sqlx::query("INSERT INTO mh_audit (at, actor, action, tenant, subject, memory_id, detail, prev_hash, hash) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(at)
            .bind(actor)
            .bind(action)
            .bind(tenant)
            .bind(subject)
            .bind(memory_id)
            .bind(&detail)
            .bind(&prev)
            .bind(&hash)
            .execute(&mut *tx)
            .await?;
        Ok(())
    }

    /// The record lines of new memories (the shape `write_rows` takes).
    fn lines_of(records: &[NewMemory]) -> Vec<RecordLine> {
        records
            .iter()
            .map(|n| {
                let m = &n.memory;
                RecordLine {
                    id: m.id,
                    tenant: m.tenant.clone(),
                    subject: m.subject.clone(),
                    kind: m.kind,
                    status: m.status,
                    content: m.content.clone(),
                    content_hash: n.content_hash.clone(),
                    session_id: m.session_id.clone(),
                    turn_ref: m.turn_ref.clone(),
                    occurred_at: m.occurred_at,
                    valid_from: m.valid_from,
                    valid_to: m.valid_to,
                    expires_at: m.expires_at,
                    supersedes: m.supersedes,
                    superseded_by: None,
                    labels: m.labels.clone(),
                    tags: m.tags.clone(),
                    scope: m.scope.clone(),
                    source: m.source.clone(),
                    confidence: m.confidence,
                    provenance: m.provenance.clone(),
                    language: m.language.clone(),
                    alt_hash: n.alt.as_ref().map(|(h, _)| h.clone()),
                    structured: n.structured.clone(),
                    code_refs: n.code_refs.clone(),
                    metadata: m.metadata.clone(),
                    created_at: m.created_at,
                    updated_at: m.created_at,
                }
            })
            .collect()
    }
}

/// The SQL that supersedes `$2` by `$3` (see `set_superseded`).
/// Serializes, per tenant and subject, the writes that add a promotion link with the deletions
/// that follow those links (MEM-05). A deletion's cascade reads one snapshot: without this, a
/// promotion of a dependent that commits while the cascade waits on a row would be missed.
/// `$1` is the tenant, `$2` the subject; held until the transaction ends.
/// (With the tenant's erasure lock, shared: a write of the tenant is not in progress while
/// the last step of a tenant erasure counts what is left and records the erasure as complete.)
pub const SUBJECT_LOCK_SQL: &str = "SELECT pg_advisory_xact_lock_shared(7270006, hashtext($1)), pg_advisory_xact_lock(7270002, hashtext($1 || chr(31) || $2))";

/// The tenant's erasure lock as the last step of a tenant erasure takes it: exclusively,
/// until its transaction ends (`$1` is the tenant). Every write of the tenant's rows holds
/// it shared, a template command's commit and a suite's registration included. Public for
/// a check that holds it where an erasure would, and sees that such a write waits.
pub const TENANT_ERASE_LOCK_SQL: &str = governance::TENANT_ERASE_EXCLUSIVE;

const SUPERSEDE_SQL: &str = "UPDATE mh_memory SET status = 'superseded', superseded_by = $3, \
     valid_to = least(COALESCE(valid_to, 'infinity'), greatest(COALESCE((SELECT n.valid_from FROM mh_memory n WHERE n.tenant = $1 AND n.id = $3), now()), valid_from)), \
     updated_at = greatest(now(), created_at) \
     WHERE tenant = $1 AND id = $2 AND status = 'committed'";

fn proposal_of(payload: serde_json::Value) -> anyhow::Result<memhouse_core::intake::Proposal> {
    serde_json::from_value(payload).map_err(|e| anyhow::anyhow!("unreadable intake proposal: {e}"))
}

#[async_trait]
impl memhouse_core::IntakeQueue for PgStore {
    fn name(&self) -> &'static str {
        "postgres"
    }

    #[tracing::instrument(name = "db.intake_enqueue", skip_all, fields(db.system = "postgresql", db.operation = "INSERT"))]
    async fn enqueue(&self, p: &memhouse_core::intake::Proposal) -> anyhow::Result<()> {
        let first = p.records.first().map(|r| &r.memory);
        let embedder = self.embedder.lock().unwrap().clone();
        let mut tx = self.pool.begin().await?;
        // A promotion is queued under its subject's lock with its sources checked (MEM-05): a
        // deletion that ran since they were read either sees this row and removes it, or has
        // already removed a source, and then nothing is queued.
        let sources: Vec<Uuid> = p.records.iter().flat_map(|r| memhouse_core::intake::promoted_from(&r.memory)).collect();
        if !sources.is_empty() {
            sqlx::query(SUBJECT_LOCK_SQL).bind(&p.tenant).bind(&p.subject).execute(&mut *tx).await?;
            let there: i64 =
                sqlx::query_scalar("SELECT count(DISTINCT id) FROM mh_memory WHERE tenant = $1 AND id = ANY($2)").bind(&p.tenant).bind(&sources).fetch_one(&mut *tx).await?;
            let distinct: std::collections::HashSet<&Uuid> = sources.iter().collect();
            if there as usize != distinct.len() {
                return Err(memhouse_core::error::conflict("a source of the promotion was deleted; nothing was queued"));
            }
        }
        // Durable on return: the insert commits with synchronous_commit (TR-LT-05).
        let r = sqlx::query(
            "INSERT INTO mh_intake (id, tenant, subject, record_ids, agent, acting_user, source, scope_agent, scope_user, payload, enqueued_at, embedder) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(p.id)
        .bind(&p.tenant)
        .bind(&p.subject)
        .bind(p.record_ids())
        .bind(&p.actor)
        .bind(&p.user)
        .bind(&p.source)
        .bind(first.and_then(|m| m.scope.agent.clone()))
        .bind(first.and_then(|m| m.scope.user.clone()))
        .bind(serde_json::to_value(p)?)
        .bind(p.enqueued_at)
        .bind(embedder)
        .execute(&mut *tx)
        .await;
        match r {
            Ok(_) => Ok(tx.commit().await?),
            Err(e) if e.to_string().contains("is now embedded with") => Err(memhouse_core::error::conflict(e.to_string())),
            Err(e) => Err(e.into()),
        }
    }

    #[tracing::instrument(name = "db.intake_claim", skip_all, fields(db.system = "postgresql", db.operation = "UPDATE"))]
    async fn claim(&self, limit: usize, lease_secs: u64, subject: Option<(&str, &str)>) -> anyhow::Result<Vec<memhouse_core::intake::IntakeJob>> {
        // The oldest unfinished proposal of each subject only, so one subject's writes take effect
        // in the order they were acknowledged; SKIP LOCKED lets workers claim different subjects.
        let rows = sqlx::query(
            "UPDATE mh_intake j SET status = 'running', attempts = j.attempts + 1, locked_until = now() + make_interval(secs => $2) \
             WHERE j.id IN (SELECT c.id FROM mh_intake c \
               WHERE ((c.status = 'pending' AND c.run_after <= now()) OR (c.status = 'running' AND c.locked_until < now())) \
                 AND (($3::text IS NULL AND position($5 in c.tenant) = 0) OR (c.tenant = $3 AND c.subject = $4)) \
                 AND NOT EXISTS (SELECT 1 FROM mh_intake o WHERE o.tenant = c.tenant AND o.subject = c.subject \
                                 AND o.status IN ('pending', 'running') AND o.seq < c.seq) \
               ORDER BY c.seq LIMIT $1 FOR UPDATE SKIP LOCKED) \
             RETURNING j.payload, j.attempts",
        )
        .bind(limit as i64)
        .bind(lease_secs as f64)
        .bind(subject.map(|s| s.0))
        .bind(subject.map(|s| s.1))
        // An evaluation's scratch tenant runs a pinned policy that only the replaying engine
        // knows: its proposals are claimed by that engine alone, by tenant and subject.
        .bind(memhouse_core::eval::SCRATCH_MARK)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                let payload: Option<serde_json::Value> = r.try_get("payload")?;
                Ok(memhouse_core::intake::IntakeJob {
                    proposal: proposal_of(payload.ok_or_else(|| anyhow::anyhow!("a claimed proposal has no content"))?)?,
                    attempts: r.try_get("attempts")?,
                })
            })
            .collect()
    }

    async fn finish(&self, id: Uuid, outcome: &serde_json::Value) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE mh_intake SET status = 'done', finished_at = now(), locked_until = NULL, payload = NULL, outcome = $2 WHERE id = $1 AND status IN ('pending', 'running')",
        )
        .bind(id)
        .bind(outcome)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn fail(&self, id: Uuid, attempt: i32, error: &str, dead: bool, keep_payload: bool) -> anyhow::Result<()> {
        // Backoff 0.5, 1, 2, 4 ... seconds, at most 30. A proposal that will be retried keeps its
        // content whatever `keep_payload` says (found by the queue's conformance kit: without it
        // the retry had nothing to run). Only the attempt that holds the claim: a
        // worker whose lease expired must not reset a proposal another worker now runs.
        sqlx::query(
            "UPDATE mh_intake SET status = CASE WHEN $3 THEN 'dead' ELSE 'pending' END, locked_until = NULL, error = $2, \
               run_after = now() + make_interval(secs => least(power(2, attempts) * 0.25, 30)), \
               finished_at = CASE WHEN $3 THEN now() END, payload = CASE WHEN $4 OR NOT $3 THEN payload END \
             WHERE id = $1 AND status IN ('pending', 'running') AND attempts = $5",
        )
        .bind(id)
        .bind(error)
        .bind(dead)
        .bind(keep_payload)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn pending(&self, tenant: &str, record_id: Uuid) -> anyhow::Result<Option<Memory>> {
        let row = sqlx::query(
            "SELECT status, payload, error FROM mh_intake WHERE tenant = $1 AND record_ids @> ARRAY[$2]::uuid[] \
             AND status IN ('pending', 'running', 'dead') AND payload IS NOT NULL ORDER BY seq DESC LIMIT 1",
        )
        .bind(tenant)
        .bind(record_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let status: String = row.try_get("status")?;
        let p = proposal_of(row.try_get("payload")?)?;
        Ok(p.records.into_iter().find(|r| r.memory.id == record_id).map(|r| {
            let mut m = r.memory;
            if status == "dead" {
                m.status = MemoryStatus::Quarantined;
                m.metadata["quarantine_reasons"] = serde_json::json!(["intake_failed"]);
            }
            m
        }))
    }

    async fn holds(&self, p: &memhouse_core::intake::Proposal) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mh_intake WHERE id = $1 AND status IN ('pending', 'running') AND payload IS NOT NULL AND record_ids @> $2)")
            .bind(p.id)
            .bind(p.record_ids())
            .fetch_one(&self.pool)
            .await?)
    }

    async fn pending_proposal(&self, tenant: &str, record_id: Uuid) -> anyhow::Result<Option<Uuid>> {
        Ok(sqlx::query_scalar("SELECT id FROM mh_intake WHERE tenant = $1 AND record_ids @> ARRAY[$2]::uuid[] AND status IN ('pending', 'running') LIMIT 1")
            .bind(tenant)
            .bind(record_id)
            .fetch_optional(&self.pool)
            .await?)
    }

    async fn pending_commitments(&self, tenant: &str, object: &memhouse_core::commitment::CommitmentRef, own_subject: Option<&str>) -> anyhow::Result<Vec<Memory>> {
        // Compared here, not after reading: a sync asks this for every object that settles,
        // and only what concerns the object is read. A `ref` is queued in its object form.
        let held: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT r.value -> 'memory' FROM mh_intake q, jsonb_array_elements(q.payload -> 'records') WITH ORDINALITY r(value, n) \
             WHERE q.tenant = $1 AND q.status IN ('pending', 'running') AND q.payload IS NOT NULL AND r.value #>> '{memory,kind}' = 'commitment' \
             AND ((r.value #>> '{memory,metadata,commitment,ref,provider}' = $2 AND r.value #>> '{memory,metadata,commitment,ref,object}' = $3 \
                   AND r.value #>> '{memory,metadata,commitment,ref,id}' = $4) \
                  OR (q.subject = $5 AND r.value #> '{memory,metadata,commitment,ref}' IS NULL)) \
             ORDER BY q.seq, r.n",
        )
        .bind(tenant)
        .bind(&object.provider)
        .bind(&object.object)
        .bind(&object.id)
        .bind(own_subject)
        .fetch_all(&self.pool)
        .await?;
        held.into_iter().map(|m| serde_json::from_value(m).map_err(|e| anyhow::anyhow!("unreadable record of an intake proposal: {e}"))).collect()
    }

    async fn unfinished(&self, id: Uuid) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mh_intake WHERE id = $1 AND status IN ('pending', 'running'))").bind(id).fetch_one(&self.pool).await?)
    }

    async fn subject_unfinished(&self, tenant: &str, subject: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mh_intake WHERE tenant = $1 AND subject = $2 AND status IN ('pending', 'running'))")
            .bind(tenant)
            .bind(subject)
            .fetch_one(&self.pool)
            .await?)
    }

    async fn outcome(&self, id: Uuid) -> anyhow::Result<Option<serde_json::Value>> {
        Ok(sqlx::query_scalar("SELECT outcome FROM mh_intake WHERE (id = $1 OR record_ids @> ARRAY[$1]::uuid[]) AND outcome IS NOT NULL LIMIT 1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    async fn status(&self, tenant: Option<&str>) -> anyhow::Result<IntakeStatus> {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT status, count(*) FROM mh_intake WHERE ($1::text IS NULL OR tenant = $1) GROUP BY status").bind(tenant).fetch_all(&self.pool).await?;
        let mut st = IntakeStatus::default();
        for (s, n) in rows {
            match s.as_str() {
                "pending" => st.pending = n,
                "running" => st.running = n,
                "done" => st.done = n,
                _ => st.dead = n,
            }
        }
        st.oldest_pending_secs = sqlx::query_scalar(
            "SELECT extract(epoch FROM now() - min(enqueued_at))::float8 FROM mh_intake WHERE ($1::text IS NULL OR tenant = $1) AND status IN ('pending', 'running')",
        )
        .bind(tenant)
        .fetch_one(&self.pool)
        .await?;
        Ok(st)
    }

    async fn prune(&self, done_older_than_secs: u64) -> anyhow::Result<u64> {
        Ok(sqlx::query("DELETE FROM mh_intake WHERE status = 'done' AND finished_at < now() - make_interval(secs => $1)")
            .bind(done_older_than_secs as f64)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    async fn discard(&self, tenant: &str, scope: ForgetScope, value: &str) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        let n = self.discard_in(&mut tx, tenant, scope, value).await?;
        tx.commit().await?;
        Ok(n)
    }

    async fn discard_for(&self, tenant: &str, scope: ForgetScope, value: &str, request: Uuid) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        self.deletion_fence(&mut tx, tenant, request).await?;
        let n = self.discard_in(&mut tx, tenant, scope, value).await?;
        tx.commit().await?;
        Ok(n)
    }
}

impl PgStore {
    /// `IntakeQueue::discard`, on the caller's transaction.
    async fn discard_in(&self, tx: &mut sqlx::PgConnection, tenant: &str, scope: ForgetScope, value: &str) -> anyhow::Result<u64> {
        if scope == ForgetScope::Record {
            // One record leaves its proposal; the other records stay queued (or kept for the
            // operator). The update waits for an insert holding the row, which then has no payload.
            let id: Uuid = value.parse()?;
            return self.discard_record(&mut *tx, tenant, id).await;
        }
        let filter = match scope {
            ForgetScope::Subject => "subject = $2",
            ForgetScope::Tenant => "$2 = $2",
            ForgetScope::User => "(acting_user = $2 OR scope_user = $2)",
            ForgetScope::Agent => "(agent = $2 OR scope_agent = $2)",
            ForgetScope::Source => "source = $2",
            // A queued write has not met the gate yet: none is held as untrusted.
            ForgetScope::Untrusted => return Ok(0),
            ForgetScope::Record => unreachable!("handled above"),
        };
        let gone: Vec<(String, Vec<Uuid>)> = sqlx::query_as(trusted_sql!(
            "DELETE FROM mh_intake WHERE tenant = $1 AND {filter} AND (payload IS NOT NULL OR status IN ('pending', 'running')) RETURNING subject, record_ids"
        ))
        .bind(tenant)
        .bind(value)
        .fetch_all(&mut *tx)
        .await?;
        if !matches!(scope, ForgetScope::Subject | ForgetScope::Tenant) {
            for (subject, ids) in &gone {
                self.ledger_discarded(&mut *tx, tenant, subject, ids).await?;
            }
        }
        Ok(gone.len() as u64)
    }
}

// The statements of the policy and suite methods, on the caller's transaction:
// `template_commit` runs the same ones inside its own (TPL-01). Each caller holds the
// tenant's lock (`template::tenant_lock`), so a template command and an operator's own
// policy or suite change are one after the other.

/// Store a spec as the tenant's next version, `proposed`.
pub(crate) async fn policy_propose_on(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    name: &str,
    spec: &serde_json::Value,
    spec_hash: &str,
    by: &str,
    note: Option<&str>,
) -> anyhow::Result<memhouse_core::policy::PolicySpecRecord> {
    let sql = trusted_sql!(
        "INSERT INTO mh_policy_spec (tenant, version, name, spec, spec_hash, status, note, proposed_by) \
         SELECT $1, coalesce(max(version), 0) + 1, $2, $3, $4, 'proposed', $5, $6 FROM mh_policy_spec WHERE tenant = $1 \
         RETURNING {SPEC_COLS}"
    );
    let r = sqlx::query(sql).bind(tenant).bind(name).bind(spec).bind(spec_hash).bind(note).bind(by).fetch_one(&mut *tx).await?;
    row_to_spec(&r)
}

/// Whether a version of the tenant is stored, and an error if its spec is for another layer
/// than `layer` (POL-06: a spec belongs to one layer, by its `scope`, and is approved and
/// activated only there). The spec is read in the caller's transaction, by the derivation
/// the engine uses.
async fn spec_in_layer_on(tx: &mut sqlx::PgConnection, tenant: &str, layer: &str, version: u32) -> anyhow::Result<bool> {
    let spec: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT spec FROM mh_policy_spec WHERE tenant = $1 AND version = $2").bind(tenant).bind(version as i32).fetch_optional(&mut *tx).await?;
    let Some(spec) = spec else { return Ok(false) };
    let own = memhouse_core::policy::layer_key_of(&spec);
    if own != layer {
        return Err(memhouse_core::policy::wrong_layer(version, &own, layer));
    }
    Ok(true)
}

/// Mark a `proposed` version approved and activate it in a layer (the empty key: the
/// tenant-wide policy); false, with nothing written, if it was not `proposed`. A version
/// whose spec is for another layer is an error.
pub(crate) async fn policy_approve_on(tx: &mut sqlx::PgConnection, tenant: &str, layer: &str, version: u32, approver: &str, compiled: &str) -> anyhow::Result<bool> {
    if !spec_in_layer_on(tx, tenant, layer, version).await? {
        return Ok(false);
    }
    let n = sqlx::query("UPDATE mh_policy_spec SET status = 'approved', approved_by = $3, approved_at = now() WHERE tenant = $1 AND version = $2 AND status = 'proposed'")
        .bind(tenant)
        .bind(version as i32)
        .bind(approver)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Ok(false);
    }
    sqlx::query("INSERT INTO mh_policy_activation (tenant, version, compiled, action, by_whom, layer) VALUES ($1, $2, $3, 'approve', $4, $5)")
        .bind(tenant)
        .bind(version as i32)
        .bind(compiled)
        .bind(approver)
        .bind(layer)
        .execute(&mut *tx)
        .await?;
    Ok(true)
}

/// Activate an approved version in a layer, or nothing (`None`: the default policy for the
/// tenant-wide layer); the guard refuses any other. A version whose spec is for another
/// layer is an error; activating nothing names no spec.
pub(crate) async fn policy_activate_on(tx: &mut sqlx::PgConnection, tenant: &str, layer: &str, version: Option<u32>, compiled: &str, action: &str, by: &str) -> anyhow::Result<()> {
    if let Some(v) = version {
        spec_in_layer_on(tx, tenant, layer, v).await?;
    }
    sqlx::query("INSERT INTO mh_policy_activation (tenant, version, compiled, action, by_whom, layer) VALUES ($1, $2, $3, $4, $5, $6)")
        .bind(tenant)
        .bind(version.map(|v| v as i32))
        .bind(compiled)
        .bind(action)
        .bind(by)
        .bind(layer)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// The version each layer's last activation activated, by layer key (the empty key: the
/// tenant-wide policy), for the layers that have one: a layer whose last activation
/// activated nothing (the default policy, or no layer) is left out, as is one with no
/// activation.
pub(crate) async fn policy_active_bases_on(tx: &mut sqlx::PgConnection, tenant: &str) -> anyhow::Result<Vec<(String, memhouse_core::template_install::PolicyBase)>> {
    let rows: Vec<(String, i64, i32)> = sqlx::query_as(
        "SELECT layer, id, version FROM mh_policy_activation WHERE tenant = $1 AND version IS NOT NULL \
         AND id IN (SELECT max(id) FROM mh_policy_activation WHERE tenant = $1 GROUP BY layer) ORDER BY layer",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    // Checked, as the tenant-wide base below: a stored number that is no version is an error
    // of the read, not another version.
    rows.into_iter()
        .map(|(layer, activation, v)| match u32::try_from(v) {
            Ok(version) if version > 0 => Ok((layer, memhouse_core::template_install::PolicyBase { activation, version: Some(version) })),
            _ => Err(anyhow::anyhow!("a policy activation of tenant {tenant} in layer {layer:?} names version {v}, which is not a policy version")),
        })
        .collect()
}

/// The last activation of the tenant-wide policy (the org layer), its id and the version
/// it activated (`None` for the default policy); `None` for a tenant with no such activation.
pub(crate) async fn policy_base_on(tx: &mut sqlx::PgConnection, tenant: &str) -> anyhow::Result<Option<memhouse_core::template_install::PolicyBase>> {
    policy_last_on(tx, tenant, "").await
}

/// The last activation of one layer, as [`policy_base_on`] reads the tenant-wide one's.
pub(crate) async fn policy_last_on(tx: &mut sqlx::PgConnection, tenant: &str, layer: &str) -> anyhow::Result<Option<memhouse_core::template_install::PolicyBase>> {
    let last: Option<(i64, Option<i32>)> = sqlx::query_as("SELECT id, version FROM mh_policy_activation WHERE tenant = $1 AND layer = $2 ORDER BY id DESC LIMIT 1")
        .bind(tenant)
        .bind(layer)
        .fetch_optional(&mut *tx)
        .await?;
    last.map(|(activation, version)| {
        let version =
            version.map(|v| u32::try_from(v).map_err(|_| anyhow::anyhow!("policy activation {activation} names version {v}, which is not a policy version"))).transpose()?;
        Ok(memhouse_core::template_install::PolicyBase { activation, version })
    })
    .transpose()
}

/// Mark the regression gate's replays of a change as passed, in the change's transaction. One
/// that an erasure has removed stays removed.
pub(crate) async fn gate_passed_on(tx: &mut sqlx::PgConnection, tenant: &str, replays: &[Uuid]) -> anyhow::Result<()> {
    if !replays.is_empty() {
        sqlx::query("UPDATE mh_eval_run SET run = jsonb_set(run, '{gate_passed}', 'true') WHERE tenant = $1 AND id = ANY($2)").bind(tenant).bind(replays).execute(&mut *tx).await?;
    }
    Ok(())
}

pub(crate) async fn suite_put_on(tx: &mut sqlx::PgConnection, st: &memhouse_core::eval::StoredSuite) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO mh_eval_suite (tenant, name, hash, suite, created_by, created_at) VALUES ($1,$2,$3,$4,$5,$6) \
         ON CONFLICT (tenant, name) DO UPDATE SET hash = EXCLUDED.hash, suite = EXCLUDED.suite, created_by = EXCLUDED.created_by, created_at = EXCLUDED.created_at",
    )
    .bind(&st.tenant)
    .bind(&st.name)
    .bind(&st.hash)
    .bind(serde_json::to_value(&st.suite)?)
    .bind(&st.created_by)
    .bind(st.created_at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub(crate) async fn suite_delete_on(tx: &mut sqlx::PgConnection, tenant: &str, name: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query("DELETE FROM mh_eval_suite WHERE tenant = $1 AND name = $2").bind(tenant).bind(name).execute(&mut *tx).await?.rows_affected() > 0)
}

/// The hash of the suite a tenant has registered under a name, if it has one.
pub(crate) async fn suite_hash_on(tx: &mut sqlx::PgConnection, tenant: &str, name: &str) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT hash FROM mh_eval_suite WHERE tenant = $1 AND name = $2").bind(tenant).bind(name).fetch_optional(&mut *tx).await?)
}

/// The condition on `mh_memory m` that leaves out what the worker rejected for a policy that
/// changed while the write was queued (`intake::REJECTED_FOR`): the mark on the record and the
/// same field in its own audit event, which `mh_audit_reject_idx` finds by the record. `detail` is compact JSON
/// kept as text, in which a quote inside a value is escaped, so the text is found as a key only.
/// Not an EXISTS: the planner may answer one by hashing the action's events of every tenant.
macro_rules! not_for_now {
    () => {
        "NOT (status = 'rejected' AND metadata->>'rejected_for' IS NOT NULL AND (\
               SELECT a.id FROM mh_audit a WHERE a.tenant = m.tenant AND a.action = 'memory.reject' AND a.memory_id = m.id AND strpos(a.detail, '\"rejected_for\":') > 0 LIMIT 1) IS NOT NULL)"
    };
}

/// Refuse a write whose caller was judged by other teams than the ones stored now. The write's
/// transaction holds the tenant's lock, as `PgStore::principal_put_if` says.
async fn teams_hold_on(tx: &mut sqlx::PgConnection, tenant: &str, held: &[memhouse_core::policy::HeldTeam]) -> anyhow::Result<()> {
    for h in held {
        let stored: Option<Option<String>> =
            sqlx::query_scalar("SELECT team FROM mh_principal WHERE id = $1 AND tenant = $2").bind(&h.principal).bind(tenant).fetch_optional(&mut *tx).await?;
        if !h.holds(stored.as_ref().map(|t| t.as_deref())) {
            return Err(memhouse_core::policy::team_changed(&h.principal));
        }
    }
    Ok(())
}

async fn key_put_on(c: &mut sqlx::PgConnection, k: &memhouse_core::identity::ApiKey) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO mh_api_key (id, principal_id, hash, scopes, expires_at, revoked_at, created_at, created_by) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)")
        .bind(&k.id)
        .bind(&k.principal_id)
        .bind(&k.hash)
        .bind(&k.scopes)
        .bind(k.expires_at)
        .bind(k.revoked_at)
        .bind(k.created_at)
        .bind(&k.created_by)
        .execute(c)
        .await?;
    Ok(())
}

async fn key_end_on(c: &mut sqlx::PgConnection, id: &str, expire_at: Option<chrono::DateTime<chrono::Utc>>) -> anyhow::Result<bool> {
    let r = match expire_at {
        None => sqlx::query("UPDATE mh_api_key SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL").bind(id).execute(c).await?,
        Some(at) => {
            sqlx::query("UPDATE mh_api_key SET expires_at = least(COALESCE(expires_at, 'infinity'), $2) WHERE id = $1 AND revoked_at IS NULL").bind(id).bind(at).execute(c).await?
        }
    };
    Ok(r.rows_affected() > 0)
}

impl PgStore {
    /// `migrate`, for a process that holds the migration's lock.
    async fn migrate_alone(&self, dim: usize, embedder_id: &str) -> anyhow::Result<()> {
        let mine = EmbeddingIdentity { embedder: embedder_id.to_string(), dim, passage_prefix: self.passage_prefix.clone() };
        if let Some(db) = self.identity_of("").await? {
            // Databases from before the prefix was recorded take the configured one.
            let prefix_known = self.meta("passage_prefix").await?.is_some();
            let same = db.embedder == mine.embedder && db.dim == mine.dim && (!prefix_known || db.passage_prefix == mine.passage_prefix);
            if !same {
                let unfinished = self.identity_of("reembed_target_").await?.is_some_and(|t| t == mine);
                anyhow::bail!(
                    "this database's memories are embedded with {db}, but the configuration says {mine}. {}",
                    if unfinished {
                        "A re-embedding to it is unfinished: run `memhouse reembed` to complete it."
                    } else {
                        "Run `memhouse reembed` to re-embed every memory with the configured model, or go back to the previous [embedding] settings."
                    }
                );
            }
        }
        let stored_version: Option<u32> = self.meta("schema_version").await?.map(|v| v.parse()).transpose()?;
        if let Some(v) = stored_version.filter(|v| *v > SCHEMA_VERSION) {
            anyhow::bail!("this database has schema version {v}, newer than this build ({SCHEMA_VERSION}); upgrade MemHouse");
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(schema_v1_ddl(dim))).execute(&self.pool).await?;
        check_pgvector(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V2_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V3_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V4_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V5_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V6_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V7_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V8_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V9_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V10_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(SCHEMA_V11_DDL).execute(&self.pool).await?;
        // v12 (G22): legal holds, deletion requests and job runs; then, where the configuration
        // asks for them, monthly episodic partitions.
        self.migrate_v12().await?;
        // v13 (G23): context providers and the external-id map.
        sqlx::raw_sql(provider::SCHEMA_V13_DDL).execute(&self.pool).await?;
        // v14 (G24): template installs.
        sqlx::raw_sql(template::SCHEMA_V14_DDL).execute(&self.pool).await?;
        // v15 (G25): the usage meter and tenant budgets.
        sqlx::raw_sql(economics::SCHEMA_V15_DDL).execute(&self.pool).await?;
        // v16 (G25): which event has which summary.
        sqlx::raw_sql(consolidation::SCHEMA_V16_DDL).execute(&self.pool).await?;
        // v17 (G24): policy layers.
        sqlx::raw_sql(SCHEMA_V17_DDL).execute(&self.pool).await?;
        // v18 (G39): what a legal hold keeps of a deletion request.
        sqlx::raw_sql(governance::SCHEMA_V18_DDL).execute(&self.pool).await?;
        sqlx::raw_sql(governance::SCHEMA_V18_HANDOFF).execute(&self.pool).await?;
        // v19 (G39): what a ledger row needs beside its ids.
        sqlx::raw_sql(governance::SCHEMA_V19_DDL).execute(&self.pool).await?;
        // v20 (G27): relationships between principals and subjects.
        sqlx::raw_sql(SCHEMA_V20_DDL).execute(&self.pool).await?;
        // Row-level security, where the configuration asks for it (G22).
        self.rls_install().await?;
        for (k, v) in [
            ("schema_version", SCHEMA_VERSION.to_string()),
            ("embedding_dim", dim.to_string()),
            ("embedder", embedder_id.to_string()),
            ("passage_prefix", self.passage_prefix.clone()),
        ] {
            sqlx::query("INSERT INTO mh_meta(key, value) VALUES ($1, $2) ON CONFLICT (key) DO NOTHING").bind(k).bind(v).execute(&self.pool).await?;
        }
        let config = mine.config_hash();
        if stored_version.is_some_and(|v| v < 2) {
            self.backfill_v2(embedder_id, &config).await?;
        }
        // v3 to v9 only add tables, columns and indexes. From version 10 a code reference is
        // matched by its path in one form (TPL-04): rows written before are put in it.
        if stored_version.is_some_and(|v| v < 10) {
            self.canonical_code_paths().await?;
        }
        // The lists v18 replaces go with the version that no longer needs them, not before.
        let mut tx = self.pool.begin().await?;
        sqlx::raw_sql(governance::SCHEMA_V18_LISTS).execute(&mut *tx).await?;
        sqlx::query("UPDATE mh_meta SET value = $1 WHERE key = 'schema_version' AND value::int < $2")
            .bind(SCHEMA_VERSION.to_string())
            .bind(SCHEMA_VERSION as i32)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        *self.embedder.lock().unwrap() = Some(embedder_id.to_string());
        *self.embedder_config.lock().unwrap() = Some(config);
        Ok(())
    }
}

/// The parameters 1 to 6 of every statement on the relationships a filter names.
const RELATIONSHIP_CHANGE: &str = "SELECT coalesce(max(changed), 0) FROM mh_relationship WHERE tenant = $1";

/// Only the named fields, so that an index can serve them: `? IS NULL OR …` reads every
/// relationship of the tenant.
fn relationship_match(f: &RelationshipFilter) -> String {
    let mut sql = "tenant = $1".to_string();
    for (named, one) in [
        (f.id.is_some(), " AND id = $2"),
        (f.source.is_some(), " AND source = $3"),
        (f.relation.is_some(), " AND relation = $4"),
        (f.object.is_some(), " AND object = $5"),
        (f.consent.is_some(), " AND consent = $6"),
    ] {
        if named {
            sql.push_str(one);
        }
    }
    sql
}

/// The tenant's newest change of relationships, with the tenant's changes locked until the
/// transaction ends: they are numbered in the order they are committed. Taken before the audit
/// chain's lock.
async fn relationship_change(tx: &mut sqlx::PgConnection, tenant: &str) -> anyhow::Result<i64> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('mh_relationship:' || $1, 0))").bind(tenant).execute(&mut *tx).await?;
    Ok(sqlx::query_scalar(RELATIONSHIP_CHANGE).bind(tenant).fetch_one(&mut *tx).await?)
}

fn relationship(r: &sqlx::postgres::PgRow) -> anyhow::Result<Relationship> {
    Ok(Relationship {
        id: r.try_get("id")?,
        tenant: r.try_get("tenant")?,
        source: r.try_get("source")?,
        relation: r.try_get("relation")?,
        object: r.try_get("object")?,
        valid_from: r.try_get("valid_from")?,
        valid_to: r.try_get("valid_to")?,
        purpose: r.try_get("purpose")?,
        consent: r.try_get("consent")?,
        created_by: r.try_get("created_by")?,
        created_at: r.try_get("created_at")?,
        ended_at: r.try_get("ended_at")?,
        changed: r.try_get::<i64, _>("changed")? as u64,
    })
}

#[async_trait]
impl Store for PgStore {
    async fn migrate(&self, dim: usize, embedder_id: &str) -> anyhow::Result<()> {
        // One process at a time: `IF NOT EXISTS` does not stop two that start together on an empty
        // database from creating the same table (DEP-05, DEP-08). The lock has a connection of its
        // own, so it takes none of this process's pool, and it is a transaction's, so it also holds
        // behind a pooler that shares sessions. A process that waits asks again in a new
        // transaction and holds none in between: behind a pooler, any number of them leaves the
        // migration its server connection (ADR 0006). The transaction writes nothing.
        let mut guard = sqlx::PgConnection::connect_with(&self.pool.connect_options()).await?;
        let mut waiting = false;
        loop {
            // No time limit of the server's may end the transaction, and the lock, under the
            // migration. PostgreSQL knows `transaction_timeout` from version 17.
            sqlx::raw_sql(
                "BEGIN ISOLATION LEVEL READ COMMITTED; SET LOCAL statement_timeout = 0; SET LOCAL idle_in_transaction_session_timeout = 0; \
                 SELECT set_config('transaction_timeout', '0', true) WHERE current_setting('server_version_num')::int >= 170000",
            )
            .execute(&mut guard)
            .await?;
            if sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(7270010)").fetch_one(&mut guard).await? {
                break;
            }
            sqlx::raw_sql("ROLLBACK").execute(&mut guard).await?;
            if !waiting {
                tracing::info!("another process is preparing the database schema; waiting for it");
                waiting = true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let migrated = self.migrate_alone(dim, embedder_id).await;
        // The lock ends with the connection in any case; a failure to close it changes nothing.
        let _ = sqlx::raw_sql("COMMIT").execute(&mut guard).await;
        let _ = guard.close().await;
        migrated
    }

    #[tracing::instrument(name = "db.insert", skip_all, fields(db.system = "postgresql", db.operation = "INSERT", rows = records.len()))]
    async fn insert(&self, records: &[NewMemory]) -> anyhow::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let lines = Self::lines_of(records);
        let rows: Vec<WriteRow> = lines
            .iter()
            .zip(records)
            .map(|(r, n)| WriteRow { r, embedding: n.embedding.as_ref().map(|v| vec_literal(v)), alt: n.alt.as_ref().map(|(_, v)| vec_literal(v)) })
            .collect();
        self.write_rows(&rows, false).await?;
        Ok(())
    }

    fn intake_queue(&self) -> Option<std::sync::Arc<dyn memhouse_core::IntakeQueue>> {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn set_languages(&self, text_search: &[(String, String)]) {
        *self.text_search.lock().unwrap() = text_search.to_vec();
    }

    async fn check_text_search(&self, configs: &[String]) -> anyhow::Result<()> {
        let known: Vec<String> = sqlx::query_scalar("SELECT cfgname::text FROM pg_ts_config").fetch_all(&self.pool).await?;
        if let Some(c) = configs.iter().find(|c| !known.contains(c)) {
            anyhow::bail!("the database has no text-search configuration {c:?}, which an enabled language pack names (text_search); it has: {}", known.join(", "));
        }
        Ok(())
    }

    #[tracing::instrument(name = "db.apply_intake", skip_all, fields(db.system = "postgresql", db.operation = "INSERT", rows = w.records.len()))]
    async fn apply_intake(&self, w: &memhouse_core::intake::IntakeWrite) -> anyhow::Result<bool> {
        self.ensure_partitions(w.records.iter().filter_map(|n| self.epart_of(n.memory.kind, n.memory.created_at))).await?;
        let mut tx = self.pool.begin().await?;
        self.scope_tx(&mut tx, &w.tenant, None).await?;
        // Shared with every other write of the tenant, exclusive to the last step of a tenant
        // erasure: that step does not count the tenant's records while this one is being written.
        sqlx::query(governance::TENANT_ERASE_SHARED).bind(&w.tenant).execute(&mut *tx).await?;
        // A promotion takes its subject's lock before any row lock (the order a deletion takes
        // them in), so the two never wait on each other.
        // So does a revision with code references: no observation of the subject's files runs
        // between the read of its predecessor's references below and the commit (TPL-04).
        let revises_code = |n: &NewMemory| n.refs_from.is_some() || (n.memory.supersedes.is_some() && (n.refs_inherited || !n.code_refs.is_empty()));
        if let Some(first) = w.records.first().filter(|_| !w.requires.is_empty() || w.records.iter().any(revises_code)) {
            sqlx::query(SUBJECT_LOCK_SQL).bind(&w.tenant).bind(&first.memory.subject).execute(&mut *tx).await?;
        }
        if let Some(pid) = w.proposal {
            // Locks the proposal: an erasure that deletes it waits for this insert, then removes
            // what it wrote; a proposal already erased writes nothing.
            let row: Option<(String, Vec<Uuid>)> = sqlx::query_as("SELECT status, record_ids FROM mh_intake WHERE id = $1 FOR UPDATE").bind(pid).fetch_optional(&mut *tx).await?;
            let Some((status, queued)) = row else { return Ok(false) };
            if status == "done" {
                return Ok(false);
            }
            // A record forgotten while this attempt ran left the proposal: retry with what is left.
            anyhow::ensure!(w.records.iter().all(|r| queued.contains(&r.memory.id)), "a record of proposal {pid} was forgotten while it was being written");
        }
        if let Some((job, attempt)) = w.enriches {
            // Locks the job: it is not claimed again before these facts are committed.
            let held: Option<i64> = sqlx::query_scalar("SELECT id FROM mh_enrich_job WHERE id = $1 AND status = 'running' AND attempts = $2 FOR UPDATE")
                .bind(job)
                .bind(attempt)
                .fetch_optional(&mut *tx)
                .await?;
            if held.is_none() {
                return Ok(false);
            }
        }
        if !w.consolidates.is_empty() && !self.sources_unchanged(&mut tx, w).await? {
            return Ok(false);
        }
        if !w.records.is_empty() {
            // Exactly once in effect (TR-IN-03): the record ids are the proposal's idempotency key.
            let ids: Vec<Uuid> = w.records.iter().map(|r| r.memory.id).collect();
            // A proposal's records are written in one transaction, so they are all there or none.
            let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory WHERE tenant = $1 AND id = ANY($2)").bind(&w.tenant).bind(&ids).fetch_one(&mut *tx).await?;
            anyhow::ensure!(seen == 0 || seen as usize == ids.len(), "{seen} of the proposal's {} records are already stored", ids.len());
            if seen > 0 {
                if let Some(pid) = w.proposal {
                    sqlx::query("UPDATE mh_intake SET status = 'done', finished_at = now(), locked_until = NULL, payload = NULL WHERE id = $1").bind(pid).execute(&mut *tx).await?;
                    tx.commit().await?;
                }
                return Ok(false);
            }
            // A revision's references are judged against its predecessor's as they are now,
            // not as they were when the revision was made (a committed one and a candidate
            // alike: a candidate is observed like any record from here on).
            let mut records = std::borrow::Cow::Borrowed(&w.records);
            for i in 0..w.records.len() {
                let n = &w.records[i];
                // A record that takes another's place without revising it: that record's
                // references, exactly as they are now (under the subject's lock, like a revision's).
                if let Some(of) = n.refs_from {
                    let copied: Vec<CodeRef> = sqlx::query(
                        "SELECT c.path, c.blob_hash, c.stale_since, c.seen_hash FROM mh_code_ref c JOIN mh_memory m ON m.id = c.memory_id \
                         WHERE m.tenant = $1 AND c.memory_id = $2 ORDER BY c.path",
                    )
                    .bind(&w.tenant)
                    .bind(of)
                    .fetch_all(&mut *tx)
                    .await?
                    .iter()
                    .map(row_to_code_ref)
                    .collect::<anyhow::Result<_>>()?;
                    records.to_mut()[i].code_refs = copied;
                    continue;
                }
                let Some(old) = n.memory.supersedes.filter(|_| revises_code(n)) else { continue };
                let predecessor: Vec<CodeRef> = sqlx::query(
                    "SELECT c.path, c.blob_hash, c.stale_since, c.seen_hash FROM mh_code_ref c JOIN mh_memory m ON m.id = c.memory_id \
                     WHERE m.tenant = $1 AND c.memory_id = $2 ORDER BY c.path",
                )
                .bind(&w.tenant)
                .bind(old)
                .fetch_all(&mut *tx)
                .await?
                .iter()
                .map(row_to_code_ref)
                .collect::<anyhow::Result<_>>()?;
                let now = memhouse_core::staleness::successor_refs(&n.code_refs, n.refs_inherited, &predecessor, Utc::now().trunc_subsecs(6));
                if now != n.code_refs {
                    records.to_mut()[i].code_refs = now;
                }
            }
            let lines = Self::lines_of(&records);
            let rows: Vec<WriteRow> = lines
                .iter()
                .zip(records.iter())
                .map(|(r, n)| WriteRow { r, embedding: n.embedding.as_ref().map(|v| vec_literal(v)), alt: n.alt.as_ref().map(|(_, v)| vec_literal(v)) })
                .collect();
            self.write_rows_in(&mut tx, &rows, false).await?;
        }
        if !w.requires.is_empty() {
            // The sources of a promotion, locked until this commits: a `forget` of one waits,
            // then finds and removes what was promoted from it; one already gone stops the insert.
            let there: i64 = sqlx::query_scalar("SELECT count(*) FROM (SELECT 1 FROM mh_memory WHERE tenant = $1 AND id = ANY($2) FOR SHARE) s")
                .bind(&w.tenant)
                .bind(&w.requires)
                .fetch_one(&mut *tx)
                .await?;
            anyhow::ensure!(there as usize == w.requires.len(), "a source of a promotion was deleted while it was being written");
        }
        for (old, new) in &w.supersede {
            let n = sqlx::query(SUPERSEDE_SQL).bind(&w.tenant).bind(old).bind(new).execute(&mut *tx).await?.rows_affected();
            // The pipeline checked it was current; another write got there first: retry the
            // proposal, which then sees the new state.
            anyhow::ensure!(n == 1, "memory {old} stopped being current while {new} was being written");
        }
        // A held record is changed only by a write that carries its labels, as the pipeline
        // matched them (`Held::labels`): checked again here, where it is written, since a
        // relabel may have come in between. The pipeline stores the confirming or repeating
        // record in the same write; for one that is not in it there are no labels to compare.
        let labels_of = |by: &Uuid| w.records.iter().find(|n| n.memory.id == *by).map(|n| n.memory.labels.clone());
        for (plan, by) in &w.confirm {
            // Still a held, unexpired plan at commit time; otherwise retry, which then sees it.
            let n = sqlx::query(
                "UPDATE mh_memory SET status = 'committed', expires_at = NULL, metadata = (metadata - 'held') || jsonb_build_object('confirmed_by', $3::text), \
                 updated_at = greatest(now(), created_at) WHERE tenant = $1 AND id = $2 AND status = 'candidate' AND metadata ->> 'held' = 'plan' \
                 AND (expires_at IS NULL OR expires_at > now()) AND ($4::text[] IS NULL OR (labels @> $4::text[] AND labels <@ $4::text[]))",
            )
            .bind(&w.tenant)
            .bind(plan)
            .bind(by.to_string())
            .bind(labels_of(by))
            .execute(&mut *tx)
            .await?
            .rows_affected();
            anyhow::ensure!(n == 1, "plan {plan} stopped being a held candidate while {by} was being written");
        }
        for (held, by, commit) in &w.signals {
            // Still a held, unexpired signal at commit time; otherwise retry, which then sees it.
            let n = sqlx::query(
                "UPDATE mh_memory SET status = CASE WHEN $4 THEN 'committed' ELSE status END, expires_at = CASE WHEN $4 THEN NULL ELSE expires_at END, \
                 metadata = (CASE WHEN $4 THEN metadata - 'held' ELSE metadata END) \
                   || jsonb_build_object('signals', coalesce((metadata ->> 'signals')::int, 1) + 1, 'last_signal', $3::text), \
                 updated_at = greatest(now(), created_at) WHERE tenant = $1 AND id = $2 AND status = 'candidate' AND metadata ->> 'held' = 'signal' \
                 AND (expires_at IS NULL OR expires_at > now()) AND ($5::text[] IS NULL OR (labels @> $5::text[] AND labels <@ $5::text[]))",
            )
            .bind(&w.tenant)
            .bind(held)
            .bind(by.to_string())
            .bind(commit)
            .bind(labels_of(by))
            .execute(&mut *tx)
            .await?
            .rows_affected();
            anyhow::ensure!(n == 1, "signal {held} stopped being a held candidate while {by} was being written");
        }
        if let Some((subject, session, rounds)) = &w.enrich {
            let new: Vec<&Memory> = w.records.iter().map(|r| &r.memory).filter(|m| rounds.contains(&m.id)).collect();
            // The conversation's last job, if it still waits for more: a job that is due stays due,
            // however late a worker comes. The lock makes a
            // claim pass it over, or this insert see that it was claimed and start another.
            let waiting: Option<(i64, Vec<Uuid>, f64)> = match &w.gather {
                Some(_) => {
                    sqlx::query_as(
                        "SELECT id, round_ids, greatest(extract(epoch FROM now() - enqueued_at), 0)::float8 FROM mh_enrich_job \
                         WHERE tenant = $1 AND subject = $2 AND session_id = $3 AND status = 'pending' AND attempts = 0 AND deferred_reason IS NULL AND error IS NULL \
                           AND run_after > now() ORDER BY id DESC LIMIT 1 FOR UPDATE",
                    )
                    .bind(&w.tenant)
                    .bind(subject)
                    .bind(session)
                    .fetch_optional(&mut *tx)
                    .await?
                }
                None => None,
            };
            let mut joined = false;
            if let (Some(g), Some((job, ids, waited))) = (&w.gather, &waiting) {
                let rows = sqlx::query(trusted_sql!("SELECT {COLS} FROM mh_memory m WHERE m.tenant = $1 AND m.id = ANY($2)")).bind(&w.tenant).bind(ids).fetch_all(&mut *tx).await?;
                let there: Vec<Memory> = rows.iter().map(row_to_memory).collect::<anyhow::Result<_>>()?;
                joined = g.joins(&there, &new);
                // Full, or the next rounds do not go with it: nothing more joins it, so it is due.
                let due = if joined { g.due_in(&there.iter().chain(new.iter().copied()).collect::<Vec<_>>(), waited.ceil() as u64) } else { 0 };
                sqlx::query(
                    "UPDATE mh_enrich_job SET round_ids = round_ids || $2::uuid[], run_after = least(now() + make_interval(secs => $3), \
                       (SELECT min(o.run_after) FROM mh_enrich_job o WHERE o.tenant = $4 AND o.subject = $5 AND o.id > $1 AND o.status = 'pending')) WHERE id = $1",
                )
                .bind(job)
                .bind(if joined { rounds.as_slice() } else { &[] })
                .bind(due as f64)
                .bind(&w.tenant)
                .bind(subject)
                .execute(&mut *tx)
                .await?;
                self.due_before(&mut tx, &w.tenant, subject, *job).await?;
            }
            if !joined {
                let job: i64 = sqlx::query_scalar(
                    "INSERT INTO mh_enrich_job (tenant, subject, session_id, round_ids, run_after) VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5)) RETURNING id",
                )
                .bind(&w.tenant)
                .bind(subject)
                .bind(session)
                .bind(rounds)
                .bind(w.gather.as_ref().map_or(0, |g| g.due_in(&new, 0)) as f64)
                .fetch_one(&mut *tx)
                .await?;
                self.due_before(&mut tx, &w.tenant, subject, job).await?;
            }
        }
        if let Some(pid) = w.proposal {
            sqlx::query(
                "UPDATE mh_intake SET status = CASE WHEN $2::text IS NULL THEN 'done' ELSE 'dead' END, finished_at = now(), locked_until = NULL, \
                 payload = NULL, outcome = $3, error = $2 WHERE id = $1",
            )
            .bind(pid)
            .bind(&w.dead)
            .bind(&w.outcome)
            .execute(&mut *tx)
            .await?;
        }
        // Last: the chain lock is held only for the commit.
        for a in &w.audit {
            self.audit_in(&mut tx, &w.tenant, a).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    #[tracing::instrument(name = "db.structured_lookup", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn structured_lookup(&self, q: &SearchQuery, record_type: Option<&str>, attrs: Option<&serde_json::Value>, values: &[String]) -> anyhow::Result<Vec<Hit>> {
        let p = Probe::of(q);
        // The recall filters (status, labels, validity, scope) with the recall's own parameters,
        // then the exact match on the structured row.
        let filters = search_filters(Variant::of(q));
        let sql = format!(
            "SELECT {COLS}, 1.0::float8 AS score, NULL::int AS krk, NULL::int AS vrk, NULL::float8 AS sim, 0 AS probe \
             FROM mh_structured s JOIN mh_memory m ON m.id = s.memory_id \
             WHERE s.tenant = $1 AND s.subject = $2 AND m.tenant = $1 AND m.subject = $2 \
             {filters} \
             AND ($28::text IS NULL OR s.record_type = $28) AND ($29::jsonb IS NULL OR s.attrs @> $29) \
             AND (cardinality($30::text[]) = 0 OR EXISTS (SELECT 1 FROM jsonb_each_text(s.attrs) e WHERE lower(e.value) = ANY($30))) \
             ORDER BY m.created_at DESC, m.id LIMIT $15"
        );
        let lower: Vec<String> = values.iter().map(|v| v.to_lowercase()).collect();
        let rows = search_query(sql, q, &p.tsq, p.kinds.clone(), p.use_kw, p.use_vec)
            .bind(record_type)
            .bind(attrs)
            .bind(lower)
            .fetch_all(&mut *self.scoped(&q.tenant, Some(&q.subject)).await?)
            .await?;
        rows.iter().map(row_to_hit).collect()
    }

    async fn nearest_held(&self, tenant: &str, subject: &str, embedding: &[f32], limit: usize, which: &memhouse_core::traits::Held<'_>) -> anyhow::Result<Vec<(Uuid, f32)>> {
        let (held, kind, scope) = (which.reason, which.kind, which.scope);
        let rows: Vec<(Uuid, f64)> = sqlx::query_as(
            "SELECT id, 1 - (embedding <=> $3::vector) AS sim FROM mh_memory \
             WHERE tenant = $1 AND subject = $2 AND status = 'candidate' AND embedding IS NOT NULL \
             AND metadata ->> 'held' = $5 AND (expires_at IS NULL OR expires_at > now()) \
             AND ($6::text IS NULL OR kind = $6) \
             AND scope_org IS NOT DISTINCT FROM $7 AND scope_team IS NOT DISTINCT FROM $8 AND scope_agent IS NOT DISTINCT FROM $9 \
             AND scope_user IS NOT DISTINCT FROM $10 AND scope_session IS NOT DISTINCT FROM $11 \
             AND (NOT $12::bool OR metadata ->> 'counted' IS NOT DISTINCT FROM $13) \
             AND labels @> $14::text[] AND labels <@ $14::text[] \
             ORDER BY embedding <=> $3::vector LIMIT $4",
        )
        .bind(tenant)
        .bind(subject)
        .bind(vec_literal(embedding))
        .bind(limit as i64)
        .bind(held)
        .bind(kind.map(|k| k.as_str()))
        .bind(&scope.org)
        .bind(&scope.team)
        .bind(&scope.agent)
        .bind(&scope.user)
        .bind(&scope.session)
        .bind(which.counted.is_some())
        .bind(which.counted.flatten())
        .bind(which.labels)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id, s)| (id, s as f32)).collect())
    }

    #[tracing::instrument(name = "db.search", skip_all, fields(db.system = "postgresql", db.operation = "SELECT", probes = 1))]
    async fn search(&self, q: &SearchQuery) -> anyhow::Result<Vec<Hit>> {
        self.search_one(q).await
    }

    #[tracing::instrument(name = "db.search", skip_all, fields(db.system = "postgresql", db.operation = "SELECT", probes = qs.len()))]
    async fn search_many(&self, qs: &[SearchQuery]) -> anyhow::Result<Vec<Vec<Hit>>> {
        if qs.len() == 1 {
            return Ok(vec![self.search_one(&qs[0]).await?]);
        }
        self.ensure_current().await?;
        let probes: Vec<Probe> = qs.iter().map(Probe::of).collect();
        // Each probe in its own form: the org partition of a recall is read under a decision
        // and grants of its own. Only the columns must be the same for all of them.
        let vectors = qs.iter().any(|q| q.with_vectors);
        let variants: Vec<Variant> = qs.iter().map(|q| Variant { vectors, ..Variant::of(q) }).collect();
        let sql = multi_search_sql(&variants, &self.ts());
        // Planned for its values, like the statement of one probe (`search_query`).
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false);
        for (q, p) in qs.iter().zip(&probes) {
            query = bind_search(query, q, &p.tsq, p.kinds.clone(), p.use_kw, p.use_vec);
        }
        let mut out: Vec<Vec<Hit>> = vec![vec![]; qs.len()];
        // The probes of one recall are of one tenant and subject.
        let mut conn = match qs.first() {
            Some(q) if qs.iter().all(|o| o.tenant == q.tenant && o.subject == q.subject) => self.scoped(&q.tenant, Some(&q.subject)).await?,
            _ => self.pool.acquire().await?,
        };
        for r in query.fetch_all(&mut *conn).await? {
            let i: i32 = r.try_get("probe")?;
            out[i as usize].push(row_to_hit(&r)?);
        }
        Ok(out)
    }

    fn statements_per_recall(&self, _probes: usize) -> usize {
        1
    }

    #[tracing::instrument(name = "db.search_unfiltered", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn search_unfiltered(&self, q: &SearchQuery) -> anyhow::Result<Vec<Hit>> {
        let p = Probe::of(q);
        let sql = search_sql_with(false, Variant::default(), &self.ts());
        // Under row-level security the statement runs narrowed to its tenant and subject (TR-DB-03).
        let mut conn = self.scoped(&q.tenant, Some(&q.subject)).await?;
        let rows = search_query(sql, q, &p.tsq, p.kinds.clone(), p.use_kw, p.use_vec).fetch_all(&mut *conn).await?;
        rows.iter().map(row_to_hit).collect()
    }

    async fn search_plan(&self, q: &SearchQuery) -> anyhow::Result<Option<serde_json::Value>> {
        // Fresh statistics, so the plan is the one the planner would pick on this data.
        sqlx::query("ANALYZE mh_memory").execute(&self.pool).await?;
        let use_kw = q.mode != RetrievalMode::Dense;
        let use_vec = q.mode != RetrievalMode::Keyword && q.embedding.is_some();
        let tsq = if use_kw { or_query(&q.text) } else { String::new() };
        let kinds: Option<Vec<String>> = q.kinds.as_ref().map(|ks| ks.iter().map(|k| k.as_str().to_string()).collect());
        let sql = format!("EXPLAIN (FORMAT JSON) {}", search_sql(Variant::of(q), &self.ts()));
        let row = search_query(sql, q, &tsq, kinds, use_kw, use_vec).fetch_one(&self.pool).await?;
        Ok(Some(row.try_get::<serde_json::Value, _>(0)?))
    }

    #[tracing::instrument(name = "db.get", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn get(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<Memory>> {
        let row = sqlx::query(trusted_sql!("SELECT {COLS} FROM mh_memory m WHERE m.tenant = $1 AND m.id = $2"))
            .bind(tenant)
            .bind(id)
            .fetch_optional(&mut *self.scoped(tenant, None).await?)
            .await?;
        row.map(|r| row_to_memory(&r)).transpose()
    }

    #[tracing::instrument(name = "db.list", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn list(&self, q: &ListQuery) -> anyhow::Result<Vec<Memory>> {
        let kinds: Option<Vec<String>> = q.kinds.as_ref().map(|ks| ks.iter().map(|k| k.as_str().to_string()).collect());
        let rows = sqlx::query(trusted_sql!(
            "SELECT {COLS} FROM mh_memory m WHERE m.tenant = $1 AND ($2::text IS NULL OR m.subject = $2) \
             AND ($3::text[] IS NULL OR m.kind = ANY($3)) AND ($4 OR m.status = 'committed') \
             AND ($7::timestamptz IS NULL OR (m.created_at, m.id) < ($7, $8)) \
             AND NOT (m.labels && $9::text[]) \
             AND ($10::text IS NULL OR m.scope_org IS NULL OR m.scope_org = $10) \
             AND ($11::text IS NULL OR m.scope_team IS NULL OR m.scope_team = $11) \
             AND ($12::text IS NULL OR m.scope_agent IS NULL OR m.scope_agent = $12 \
                  OR (m.scope_agent || chr(31) || '*') = ANY($15::text[]) OR (m.scope_agent || chr(31) || m.kind) = ANY($15::text[])) \
             AND ($13::text IS NULL OR m.scope_user IS NULL OR m.scope_user = $13) \
             AND ($14::text IS NULL OR m.scope_session IS NULL OR m.scope_session = $14 OR ($14 = $17 AND m.kind <> 'working')) \
             AND ($16::text IS NULL OR m.scope_session = $16) \
             AND ($18::text[] IS NULL OR m.tags && $18) \
             AND ($19::timestamptz IS NULL OR (m.valid_from <= $19 AND (m.valid_to IS NULL OR m.valid_to > $19) AND (m.expires_at IS NULL OR m.expires_at > $19))) \
             AND (NOT $20::bool OR m.stale_since IS NULL) \
             AND ($21::timestamptz IS NULL OR (m.occurred_at >= $21 AND m.occurred_at < $22)) \
             ORDER BY m.created_at DESC, m.id DESC LIMIT $5 OFFSET $6"
        ))
        .bind(&q.tenant)
        .bind(&q.subject)
        .bind(kinds)
        .bind(q.include_inactive)
        .bind(q.limit as i64)
        .bind(q.offset as i64)
        .bind(q.before.map(|b| b.0))
        .bind(q.before.map(|b| b.1))
        .bind(&q.denied_labels)
        .bind(&q.scope.org)
        .bind(&q.scope.team)
        .bind(&q.scope.agent)
        .bind(&q.scope.user)
        .bind(&q.scope.session)
        .bind(&q.shared_agents)
        .bind(&q.session)
        .bind(memhouse_core::access::NOBODY)
        .bind(&q.tags)
        .bind(q.live_at)
        .bind(q.fresh_only)
        .bind(q.occurred.map(|r| bound(r.0)))
        .bind(q.occurred.map(|r| bound(r.1)))
        .fetch_all(&mut *self.scoped(&q.tenant, q.subject.as_deref()).await?)
        .await?;
        rows.iter().map(row_to_memory).collect()
    }

    #[tracing::instrument(name = "db.find_by_hash", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn find_by_hash(&self, tenant: &str, subject: &str, hash: &str) -> anyhow::Result<Option<Uuid>> {
        // Ordered: without it the row returned is whichever the scan meets first, and an
        // update of the held record (a counted repeat) moves it behind its rejected repeats.
        Ok(sqlx::query_scalar(concat!(
            "SELECT id FROM mh_memory m WHERE tenant = $1 AND subject = $2 AND content_hash = $3 AND status <> 'superseded' AND ",
            not_for_now!(),
            " \
             ORDER BY CASE WHEN status = 'committed' THEN 0 WHEN status = 'candidate' THEN 1 ELSE 2 END, created_at, id LIMIT 1"
        ))
        .bind(tenant)
        .bind(subject)
        .bind(hash)
        .fetch_optional(&self.pool)
        .await?)
    }

    #[tracing::instrument(name = "db.existing_hashes", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn existing_hashes(&self, tenant: &str, subject: &str, hashes: &[String]) -> anyhow::Result<std::collections::HashSet<String>> {
        if hashes.is_empty() {
            return Ok(Default::default());
        }
        let v: Vec<String> = sqlx::query_scalar(concat!("SELECT content_hash FROM mh_memory m WHERE tenant = $1 AND subject = $2 AND content_hash = ANY($3) AND ", not_for_now!()))
            .bind(tenant)
            .bind(subject)
            .bind(hashes)
            .fetch_all(&self.pool)
            .await?;
        Ok(v.into_iter().collect())
    }

    #[tracing::instrument(name = "db.nearest", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn nearest_many(&self, tenant: &str, subject: &str, kind: MemoryKind, embedding: &[f32], n: usize, scope: &Scope) -> anyhow::Result<Vec<(Uuid, f32)>> {
        let rows: Vec<(Uuid, f64)> = sqlx::query_as(
            "SELECT id, 1 - (embedding <=> $4::vector) AS sim FROM mh_memory \
             WHERE tenant = $1 AND subject = $2 AND kind = $3 AND status = 'committed' AND embedding IS NOT NULL \
             AND scope_org IS NOT DISTINCT FROM $6 AND scope_team IS NOT DISTINCT FROM $7 AND scope_agent IS NOT DISTINCT FROM $8 \
             AND scope_user IS NOT DISTINCT FROM $9 AND scope_session IS NOT DISTINCT FROM $10 \
             ORDER BY embedding <=> $4::vector LIMIT $5",
        )
        .bind(tenant)
        .bind(subject)
        .bind(kind.as_str())
        .bind(vec_literal(embedding))
        .bind(n as i64)
        .bind(&scope.org)
        .bind(&scope.team)
        .bind(&scope.agent)
        .bind(&scope.user)
        .bind(&scope.session)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id, s)| (id, s as f32)).collect())
    }

    async fn nearest(&self, tenant: &str, subject: &str, kind: MemoryKind, embedding: &[f32]) -> anyhow::Result<Option<(Uuid, f32)>> {
        let row = sqlx::query(
            "SELECT id, 1 - (embedding <=> $4::vector) AS sim FROM mh_memory \
             WHERE tenant = $1 AND subject = $2 AND kind = $3 AND status = 'committed' AND embedding IS NOT NULL \
             ORDER BY embedding <=> $4::vector LIMIT 1",
        )
        .bind(tenant)
        .bind(subject)
        .bind(kind.as_str())
        .bind(vec_literal(embedding))
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(r) => Some((r.try_get("id")?, r.try_get::<f64, _>("sim")? as f32)),
            None => None,
        })
    }

    #[tracing::instrument(name = "db.set_superseded", skip_all, fields(db.system = "postgresql", db.operation = "UPDATE"))]
    async fn set_superseded(&self, tenant: &str, id: Uuid, by: Uuid) -> anyhow::Result<bool> {
        // A version stops being true when its successor starts (even if it had a later end of its
        // own), so as-of recall finds exactly one version at any time. The successor's time comes
        // from the same clock as the version's own, not the database's.
        let r = sqlx::query(SUPERSEDE_SQL).bind(tenant).bind(id).bind(by).execute(&self.pool).await?;
        Ok(r.rows_affected() > 0)
    }

    #[tracing::instrument(name = "db.set_status", skip_all, fields(db.system = "postgresql", db.operation = "UPDATE"))]
    async fn set_status(&self, tenant: &str, id: Uuid, status: MemoryStatus) -> anyhow::Result<bool> {
        // Only the transitions of the lifecycle (CORE-02); anything else changes nothing.
        let from: Vec<&str> = MemoryStatus::sources_of(status).iter().map(|s| s.as_str()).collect();
        // greatest(): the database's clock may trail the application's, which set created_at.
        let r = sqlx::query("UPDATE mh_memory SET status = $3, updated_at = greatest(now(), created_at) WHERE tenant = $1 AND id = $2 AND status = ANY($4)")
            .bind(tenant)
            .bind(id)
            .bind(status.as_str())
            .bind(&from)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    #[tracing::instrument(name = "db.delete", skip_all, fields(db.system = "postgresql", db.operation = "DELETE"))]
    async fn delete(&self, tenant: &str, id: Uuid, actor: &str) -> anyhow::Result<bool> {
        // In the service scope, like every deletion: the cascade crosses subjects (promotions)
        // and removes rows of the content-addressed caches, which no tenant's session can see.
        let mut tx = self.pool.begin().await?;
        // A record under a legal hold stays, and so does a held record derived from it (GOV-09).
        let Some(deleted) = self.delete_in(&mut tx, tenant, id, true, true).await? else {
            return Ok(false);
        };
        self.ledger_deleted(&mut tx, tenant, id, &deleted, actor).await?;
        tx.commit().await?;
        Ok(true)
    }

    #[tracing::instrument(name = "db.delete_subject", skip_all, fields(db.system = "postgresql", db.operation = "DELETE"))]
    async fn delete_subject(&self, tenant: &str, subject: &str, actor: &str, purge_cache: bool) -> anyhow::Result<u64> {
        self.delete_subject_for(tenant, subject, actor, purge_cache, None).await
    }

    async fn purge_older_than(&self, tenant: &str, kind: MemoryKind, days: u32) -> anyhow::Result<u64> {
        Ok(self.purge_by(tenant, &memhouse_core::governance::PurgeSpec::older_than(kind, days)).await?.records)
    }

    async fn purge(&self, tenant: &str, spec: &memhouse_core::governance::PurgeSpec) -> anyhow::Result<memhouse_core::governance::PurgeOutcome> {
        self.purge_by(tenant, spec).await
    }

    async fn legal_hold_put(&self, h: &memhouse_core::governance::LegalHold, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<()> {
        self.hold_put(h, audit).await
    }

    async fn legal_hold_release(&self, tenant: &str, id: Uuid, by: &str, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<bool> {
        self.hold_release(tenant, id, by, audit).await
    }

    async fn legal_holds(&self, tenant: &str, active_only: bool) -> anyhow::Result<Vec<memhouse_core::governance::LegalHold>> {
        self.holds(tenant, active_only).await
    }

    async fn legal_hold_get(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<memhouse_core::governance::LegalHold>> {
        self.hold_one(tenant, id).await
    }

    async fn provider_put(&self, p: &memhouse_core::provider::ProviderRecord, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<()> {
        self.provider_save(p, audit).await
    }

    async fn provider_configure(
        &self,
        p: &memhouse_core::provider::ProviderRecord,
        same_account: bool,
        audit: &memhouse_core::intake::AuditEntry,
    ) -> anyhow::Result<memhouse_core::provider::ProviderRecord> {
        self.provider_change(p, same_account, audit).await
    }

    async fn provider_set_enabled(
        &self,
        tenant: &str,
        name: &str,
        enabled: bool,
        now: chrono::DateTime<chrono::Utc>,
        audit: &memhouse_core::intake::AuditEntry,
    ) -> anyhow::Result<Option<memhouse_core::provider::ProviderRecord>> {
        self.provider_enable(tenant, name, enabled, now, audit).await
    }

    async fn provider_get(&self, tenant: &str, name: &str) -> anyhow::Result<Option<memhouse_core::provider::ProviderRecord>> {
        self.provider_one(tenant, name).await
    }

    async fn providers(&self, tenant: Option<&str>) -> anyhow::Result<Vec<memhouse_core::provider::ProviderRecord>> {
        self.provider_list(tenant).await
    }

    async fn provider_delete(&self, tenant: &str, name: &str, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<bool> {
        self.provider_remove(tenant, name, audit).await
    }

    async fn provider_claim_due(&self, now: chrono::DateTime<chrono::Utc>, lease_secs: u64) -> anyhow::Result<Option<memhouse_core::provider::ProviderRecord>> {
        self.provider_claim(now, lease_secs).await
    }

    async fn provider_lease(&self, tenant: &str, name: &str, now: chrono::DateTime<chrono::Utc>, lease_secs: u64) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
        self.provider_take(tenant, name, now, lease_secs).await
    }

    async fn provider_progress(
        &self,
        tenant: &str,
        name: &str,
        state: &memhouse_core::provider::SyncState,
        next_due_at: Option<chrono::DateTime<chrono::Utc>>,
        held: chrono::DateTime<chrono::Utc>,
        release: bool,
        lease_secs: u64,
    ) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
        self.provider_state(tenant, name, state, next_due_at, held, release, lease_secs).await
    }

    async fn external_ids_put(&self, rows: &[memhouse_core::provider::ExternalId]) -> anyhow::Result<()> {
        self.external_save(rows, None).await
    }

    async fn external_ids_put_leased(&self, rows: &[memhouse_core::provider::ExternalId], held: chrono::DateTime<chrono::Utc>) -> anyhow::Result<()> {
        self.external_save(rows, Some(held)).await
    }

    async fn external_ids_of(&self, tenant: &str, provider: &str, object: &str, external_id: &str) -> anyhow::Result<Vec<memhouse_core::provider::ExternalId>> {
        self.external_of_object(tenant, provider, object, external_id).await
    }

    async fn external_ids_page(&self, tenant: &str, provider: &str, after: Option<(&str, &str, &str)>, limit: usize) -> anyhow::Result<Vec<memhouse_core::provider::ExternalId>> {
        self.external_page(tenant, provider, after, limit).await
    }

    async fn external_id_counts(&self, tenant: &str, provider: &str) -> anyhow::Result<Vec<(memhouse_core::provider::ExternalStatus, u64)>> {
        self.external_counts(tenant, provider).await
    }

    async fn external_objects(&self, tenant: &str, provider: &str, object: &str, after: Option<&str>, limit: usize) -> anyhow::Result<Vec<String>> {
        self.external_live_objects(tenant, provider, object, after, limit).await
    }

    async fn commitments(&self, q: &memhouse_core::commitment::CommitmentQuery) -> anyhow::Result<Vec<Memory>> {
        let statuses: Vec<&str> = q.statuses.iter().map(|s| s.as_str()).collect();
        let part = |r: &Option<memhouse_core::commitment::CommitmentRef>, f: fn(&memhouse_core::commitment::CommitmentRef) -> &String| r.as_ref().map(|r| f(r).clone());
        // The mark is the JSON value `true`, not a text that reads "true": compared as JSON.
        // The due date is a text of one fixed form (`commitment::stamp`): compared byte by
        // byte it orders as the times do, whatever the database's collation.
        let rows = sqlx::query(trusted_sql!(
            "SELECT {COLS} FROM mh_memory m WHERE m.tenant = $1 AND m.kind = 'commitment' AND m.status = ANY($2) \
             AND m.metadata->'commitment'->'held' = 'true'::jsonb \
             AND ($3::text IS NULL OR m.subject = $3) \
             AND ($4::text IS NULL OR (m.metadata->'commitment'->'ref'->>'provider' = $4 AND m.metadata->'commitment'->'ref'->>'object' = $5 \
                  AND m.metadata->'commitment'->'ref'->>'id' = $6)) \
             AND ($7::text IS NULL OR (m.metadata->'commitment'->'fulfilled_by'->>'provider' = $7 AND m.metadata->'commitment'->'fulfilled_by'->>'object' = $8 \
                  AND m.metadata->'commitment'->'fulfilled_by'->>'id' = $9)) \
             AND (NOT $10 OR m.metadata->'commitment'->'ref' IS NULL) \
             AND ($11::text IS NULL OR (m.metadata->'commitment'->>'due_at') COLLATE \"C\" < $11) \
             AND ($13::text IS NULL OR m.status <> 'expired' OR (m.metadata->'commitment'->>'expired_reason' = 'due' \
                  AND (m.metadata->'commitment'->>'expired_at') COLLATE \"C\" >= $13 AND coalesce(m.metadata->'commitment'->'unaccepted', 'false'::jsonb) <> 'true'::jsonb)) \
             AND ($14::text IS NULL OR (coalesce(m.metadata->'commitment'->>'due_at', '') COLLATE \"C\", m.id) > ($14 COLLATE \"C\", $15::uuid)) \
             AND ($16::timestamptz IS NULL OR (m.occurred_at >= $16 AND m.occurred_at < $17)) \
             ORDER BY coalesce(m.metadata->'commitment'->>'due_at', '') COLLATE \"C\", m.id LIMIT $12"
        ))
        .bind(&q.tenant)
        .bind(&statuses)
        .bind(&q.subject)
        .bind(part(&q.reference, |r| &r.provider))
        .bind(part(&q.reference, |r| &r.object))
        .bind(part(&q.reference, |r| &r.id))
        .bind(part(&q.fulfilled_by, |r| &r.provider))
        .bind(part(&q.fulfilled_by, |r| &r.object))
        .bind(part(&q.fulfilled_by, |r| &r.id))
        .bind(q.unlinked)
        .bind(q.due_before.map(memhouse_core::commitment::stamp))
        .bind(q.limit.clamp(1, 10_000) as i64)
        .bind(q.overdue_since.map(memhouse_core::commitment::stamp))
        .bind(q.after.as_ref().map(|(due, _)| due.clone()))
        .bind(q.after.as_ref().map(|(_, id)| *id))
        .bind(q.occurred.map(|r| bound(r.0)))
        .bind(q.occurred.map(|r| bound(r.1)))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_memory).collect()
    }

    async fn commitments_apply(
        &self,
        tenant: &str,
        changes: &[memhouse_core::commitment::CommitmentChange],
        fence: Option<&memhouse_core::commitment::ProviderFence>,
    ) -> anyhow::Result<Vec<Uuid>> {
        let mut tx = self.pool.begin().await?;
        // First the lock a tenant erasure takes exclusively before it removes the tenant's
        // rows, the provider's among them: taken after the provider's row it could wait for an
        // erasure that waits for that row.
        sqlx::query(governance::TENANT_ERASE_SHARED).bind(tenant).execute(&mut *tx).await?;
        if let Some(f) = fence {
            // The provider's row is locked for the transaction: its lease cannot be taken
            // or the provider removed between this look and the writes below.
            let ours = sqlx::query("SELECT 1 FROM mh_provider WHERE tenant = $1 AND name = $2 AND lease_until = $3 FOR SHARE")
                .bind(tenant)
                .bind(&f.provider)
                .bind(f.lease)
                .fetch_optional(&mut *tx)
                .await?;
            if ours.is_none() {
                return Err(memhouse_core::error::conflict(format!("the lease on provider {} is no longer held: no commitment was settled", f.provider)));
            }
        }
        // Subjects are locked in one order, whatever order the changes came in, so two of
        // these transactions never wait for each other.
        let ids: Vec<Uuid> = changes.iter().map(|c| c.id).collect();
        let mut subjects: Vec<(String, Uuid)> =
            sqlx::query_as("SELECT subject, id FROM mh_memory WHERE tenant = $1 AND id = ANY($2)").bind(tenant).bind(&ids).fetch_all(&mut *tx).await?;
        subjects.sort();
        let mut planned = vec![];
        for (subject, id) in subjects {
            let Some(c) = changes.iter().find(|c| c.id == id) else { continue };
            sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(&subject).execute(&mut *tx).await?;
            // The record as it is now, under its row lock: what the change was planned on is
            // compared with this, not with what was read before the transaction.
            let row: Option<(String, String, Vec<String>, serde_json::Value)> =
                sqlx::query_as("SELECT kind, status, labels, metadata FROM mh_memory WHERE tenant = $1 AND id = $2 FOR UPDATE")
                    .bind(tenant)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((kind, status, labels, metadata)) = row else { continue };
            let (Some(kind), Some(status)) = (MemoryKind::parse(&kind), MemoryStatus::parse(&status)) else { continue };
            if c.applies(kind, status, &labels, &metadata) {
                planned.push((c, metadata));
            }
        }
        if planned.iter().filter(|(c, _)| c.together).count() != changes.iter().filter(|c| c.together).count() {
            planned.retain(|(c, _)| !c.together);
        }
        let mut done = vec![];
        let mut events = vec![];
        for (c, metadata) in planned {
            sqlx::query("UPDATE mh_memory SET status = $3, metadata = $4, updated_at = greatest(now(), created_at) WHERE tenant = $1 AND id = $2")
                .bind(tenant)
                .bind(c.id)
                .bind(c.to.as_str())
                .bind(c.metadata(metadata))
                .execute(&mut *tx)
                .await?;
            done.push(c.id);
            events.push(&c.audit);
        }
        // The events last: the first one takes the audit chain's lock until the commit, and a
        // writer that holds the lock of a subject still to come may be waiting for it.
        for audit in events {
            self.audit_in(&mut tx, tenant, audit).await?;
        }
        tx.commit().await?;
        Ok(done)
    }

    async fn template_commit(&self, commit: &memhouse_core::template_install::TemplateCommit) -> anyhow::Result<()> {
        self.template_commit_tx(commit).await
    }

    async fn template_install_active(&self, tenant: &str) -> anyhow::Result<Option<memhouse_core::template_install::TemplateInstall>> {
        self.template_active(tenant).await
    }

    async fn template_install_get(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<memhouse_core::template_install::TemplateInstall>> {
        self.template_one(tenant, id).await
    }

    async fn template_installs(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<memhouse_core::template_install::TemplateInstall>> {
        self.template_list(tenant, limit).await
    }

    async fn erase_for(
        &self,
        tenant: &str,
        what: memhouse_core::governance::Erase<'_>,
        actor: &str,
        step: &memhouse_core::governance::DeletionStep<'_>,
    ) -> anyhow::Result<Option<memhouse_core::governance::Erasure>> {
        Ok(Some(self.erase_requested(tenant, what, actor, step).await?))
    }

    async fn deletion_held(&self, tenant: &str, step: &memhouse_core::governance::DeletionStep<'_>) -> anyhow::Result<u64> {
        self.held_for(tenant, step).await
    }

    async fn deletion_pending(&self, tenant: &str, request: Uuid, limit: usize) -> anyhow::Result<Vec<memhouse_core::governance::PendingErasure>> {
        self.pending_of(tenant, request, limit).await
    }

    async fn deletion_progress(&self, tenant: &str, id: Uuid, deleted: u64) -> anyhow::Result<Option<memhouse_core::governance::DeletionRequest>> {
        self.deletion_add(tenant, id, deleted).await
    }

    async fn deletions_open(&self, tenant: &str, after: Option<(DateTime<Utc>, Uuid)>, limit: usize) -> anyhow::Result<Vec<memhouse_core::governance::DeletionRequest>> {
        self.deletion_open(tenant, after, limit).await
    }

    async fn record_held(&self, tenant: &str, id: Uuid) -> anyhow::Result<bool> {
        self.held_record(tenant, id).await
    }

    async fn held_count(&self, tenant: &str, scope: ForgetScope, value: &str) -> anyhow::Result<u64> {
        self.held(tenant, scope, value).await
    }

    async fn deletion_put(&self, d: &memhouse_core::governance::DeletionRequest) -> anyhow::Result<()> {
        self.deletion_store(d, None).await
    }

    async fn deletion_record(&self, d: &memhouse_core::governance::DeletionRequest, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<()> {
        self.deletion_store(d, Some(audit)).await
    }

    async fn deletion_get(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<memhouse_core::governance::DeletionRequest>> {
        self.deletion_one(tenant, id).await
    }

    async fn deletions(
        &self,
        tenant: &str,
        status: Option<memhouse_core::governance::DeletionStatus>,
        limit: usize,
    ) -> anyhow::Result<Vec<memhouse_core::governance::DeletionRequest>> {
        self.deletion_list(tenant, status, limit).await
    }

    async fn canaries(&self, tenant: &str, scope: ForgetScope, value: &str, limit: usize) -> anyhow::Result<Vec<memhouse_core::governance::Canary>> {
        self.canaries_of(tenant, scope, value, limit).await
    }

    async fn canary_probe(&self, tenant: &str, canaries: &[memhouse_core::governance::Canary]) -> anyhow::Result<memhouse_core::governance::CanaryReport> {
        self.probe(tenant, canaries).await
    }

    async fn job_begin(&self, tenant: &str, job: &str) -> anyhow::Result<memhouse_core::governance::JobRun> {
        self.job_open(tenant, job).await
    }

    async fn job_count(&self, run: Uuid, step: &str) -> anyhow::Result<u64> {
        self.job_counted(run, step).await
    }

    async fn job_step_done(&self, run: Uuid, step: &str, audit: Option<&memhouse_core::intake::AuditEntry>) -> anyhow::Result<bool> {
        self.job_step(run, step, audit).await
    }

    async fn job_finish(&self, run: Uuid) -> anyhow::Result<()> {
        sqlx::query("UPDATE mh_job_run SET finished_at = now(), updated_at = now() WHERE id = $1 AND finished_at IS NULL").bind(run).execute(&self.pool).await?;
        // Finished runs are a short history, not a log: the audit events are the record.
        // Housekeeping: a failure here must not make a finished pass look failed.
        let _ = sqlx::query("DELETE FROM mh_job_run WHERE finished_at < now() - interval '30 days'").execute(&self.pool).await;
        Ok(())
    }

    async fn audit_head(&self) -> anyhow::Result<Option<memhouse_core::governance::AuditHead>> {
        self.head().await
    }

    async fn audit_hash_at(&self, id: i64) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT hash FROM mh_audit WHERE id = $1").bind(id).fetch_optional(&self.pool).await?)
    }

    async fn audit_after(&self, after: i64, limit: usize) -> anyhow::Result<Vec<AuditEvent>> {
        let rows = sqlx::query("SELECT * FROM mh_audit WHERE id > $1 ORDER BY id LIMIT $2").bind(after).bind(limit as i64).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_audit).collect()
    }

    async fn audit_of_action(&self, tenant: &str, action: &str, before: Option<i64>, limit: usize) -> anyhow::Result<Vec<AuditEvent>> {
        let rows = sqlx::query("SELECT * FROM mh_audit WHERE tenant = $1 AND action = $2 AND id < $3 ORDER BY id DESC LIMIT $4")
            .bind(tenant)
            .bind(action)
            .bind(before.unwrap_or(i64::MAX))
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_audit).collect()
    }

    async fn audit_find(&self, tenant: &str, action: &str, key: &str, value: &str) -> anyhow::Result<bool> {
        // `detail` is JSON kept as text. It is read here as `audit_log` reads it, by the same
        // parser, not cast in the database: Postgres' `jsonb` refuses text the writer accepts.
        // No filter on the raw text: a value is stored escaped (a quote, a newline), and a
        // search for its plain spelling would leave out the very event that holds it.
        // Read a page at a time, newest first, and stopped at the first match: the whole
        // history of the action is not held in memory for one lookup.
        let mut before = i64::MAX;
        loop {
            let page: Vec<(i64, String)> = sqlx::query_as("SELECT id, detail FROM mh_audit WHERE tenant = $1 AND action = $2 AND id < $3 ORDER BY id DESC LIMIT 500")
                .bind(tenant)
                .bind(action)
                .bind(before)
                .fetch_all(&self.pool)
                .await?;
            let Some((last, _)) = page.last() else { return Ok(false) };
            before = *last;
            if page.iter().any(|(_, d)| serde_json::from_str::<serde_json::Value>(d).is_ok_and(|v| v.get(key).and_then(|x| x.as_str()) == Some(value))) {
                return Ok(true);
            }
        }
    }

    async fn state_get(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.meta(&format!("state.{key}")).await
    }

    async fn state_put(&self, key: &str, value: &str) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO mh_meta (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value")
            .bind(format!("state.{key}"))
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    fn keeps_state(&self) -> bool {
        true
    }

    async fn state_cas(&self, key: &str, expect: Option<&str>, value: &str) -> anyhow::Result<bool> {
        let key = format!("state.{key}");
        let n = match expect {
            None => sqlx::query("INSERT INTO mh_meta (key, value) VALUES ($1, $2) ON CONFLICT (key) DO NOTHING").bind(&key).bind(value).execute(&self.pool).await?,
            Some(e) => sqlx::query("UPDATE mh_meta SET value = $2 WHERE key = $1 AND value = $3").bind(&key).bind(value).bind(e).execute(&self.pool).await?,
        };
        Ok(n.rows_affected() > 0)
    }

    async fn ledger_export(&self) -> anyhow::Result<Vec<memhouse_core::governance::LedgerEntry>> {
        self.ledger().await
    }

    async fn ledger_apply(
        &self,
        entries: &[memhouse_core::governance::LedgerEntry],
        actor: &str,
        tenant: &str,
        detail: serde_json::Value,
    ) -> anyhow::Result<memhouse_core::governance::Reapplied> {
        self.ledger_replay(entries, actor, tenant, detail).await
    }

    async fn rls_status(&self) -> anyhow::Result<Option<serde_json::Value>> {
        Ok(Some(self.rls().await?))
    }

    async fn episodic_partitions(&self) -> anyhow::Result<Option<Vec<String>>> {
        Ok(if self.partitioned.load(std::sync::atomic::Ordering::Relaxed) { Some(self.partitions().await?) } else { None })
    }

    #[tracing::instrument(name = "db.embed_cache_get", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn embed_cache_get(&self, model: &str, hashes: &[String]) -> anyhow::Result<Vec<(String, Vec<f32>)>> {
        if hashes.is_empty() {
            return Ok(vec![]);
        }
        let rows = sqlx::query("SELECT hash, embedding FROM mh_embed_cache WHERE model = $1 AND hash = ANY($2)").bind(model).bind(hashes).fetch_all(&self.pool).await?;
        rows.iter().map(|r| Ok((r.try_get("hash")?, r.try_get("embedding")?))).collect()
    }

    #[tracing::instrument(name = "db.embed_cache_put", skip_all, fields(db.system = "postgresql", db.operation = "INSERT"))]
    async fn embed_cache_put(&self, model: &str, items: &[(String, Vec<f32>)]) -> anyhow::Result<()> {
        for chunk in items.chunks(500) {
            let mut qb = sqlx::QueryBuilder::new("INSERT INTO mh_embed_cache (model, hash, embedding) ");
            qb.push_values(chunk, |mut b, (h, v)| {
                b.push_bind(model).push_bind(h).push_bind(v);
            });
            qb.push(" ON CONFLICT DO NOTHING");
            qb.build().execute(&self.pool).await?;
        }
        Ok(())
    }

    #[tracing::instrument(name = "db.audit", skip_all, fields(db.system = "postgresql", db.operation = "INSERT"))]
    async fn audit(&self, actor: &str, action: &str, tenant: &str, subject: Option<&str>, memory_id: Option<Uuid>, detail: serde_json::Value) -> anyhow::Result<()> {
        let detail = detail.to_string();
        let at = Utc::now().trunc_subsecs(6);
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(7270001)").execute(&mut *tx).await?;
        let prev: Option<String> = sqlx::query_scalar("SELECT hash FROM mh_audit ORDER BY id DESC LIMIT 1").fetch_optional(&mut *tx).await?;
        let prev = prev.unwrap_or_else(|| "genesis".into());
        let hash = audit_hash(&prev, &at, actor, action, tenant, subject, memory_id, &detail);
        sqlx::query("INSERT INTO mh_audit (at, actor, action, tenant, subject, memory_id, detail, prev_hash, hash) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(at)
            .bind(actor)
            .bind(action)
            .bind(tenant)
            .bind(subject)
            .bind(memory_id)
            .bind(&detail)
            .bind(&prev)
            .bind(&hash)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn audit_log(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<AuditEvent>> {
        let rows = sqlx::query("SELECT * FROM mh_audit WHERE tenant = $1 ORDER BY id DESC LIMIT $2").bind(tenant).bind(limit as i64).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_audit).collect()
    }

    async fn audit_verify(&self) -> anyhow::Result<(u64, Option<i64>)> {
        use futures::TryStreamExt;
        let mut rows = sqlx::query("SELECT * FROM mh_audit ORDER BY id").fetch(&self.pool);
        let mut prev = "genesis".to_string();
        let mut n = 0u64;
        while let Some(r) = rows.try_next().await? {
            n += 1;
            let id: i64 = r.try_get("id")?;
            let stored_prev: String = r.try_get("prev_hash")?;
            let stored: String = r.try_get("hash")?;
            let subject: Option<String> = r.try_get("subject")?;
            let h = audit_hash(
                &prev,
                &r.try_get("at")?,
                &r.try_get::<String, _>("actor")?,
                &r.try_get::<String, _>("action")?,
                &r.try_get::<String, _>("tenant")?,
                subject.as_deref(),
                r.try_get("memory_id")?,
                &r.try_get::<String, _>("detail")?,
            );
            if stored_prev != prev || h != stored {
                return Ok((n, Some(id)));
            }
            prev = stored;
        }
        Ok((n, None))
    }

    async fn stats(&self, tenant: &str) -> anyhow::Result<Stats> {
        let r = sqlx::query(
            "SELECT count(*) AS total, count(*) FILTER (WHERE status = 'committed') AS committed, \
             count(*) FILTER (WHERE status = 'quarantined') AS quarantined, count(*) FILTER (WHERE status = 'superseded') AS superseded, \
             count(DISTINCT subject) AS subjects FROM mh_memory WHERE tenant = $1",
        )
        .bind(tenant)
        .fetch_one(&self.pool)
        .await?;
        let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_audit WHERE tenant = $1").bind(tenant).fetch_one(&self.pool).await?;
        let by_kind: Vec<(String, i64)> = sqlx::query_as("SELECT kind, count(*) FROM mh_memory WHERE tenant = $1 AND status = 'committed' GROUP BY kind ORDER BY 2 DESC")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        Ok(Stats {
            memories: r.try_get("total")?,
            committed: r.try_get("committed")?,
            quarantined: r.try_get("quarantined")?,
            superseded: r.try_get("superseded")?,
            subjects: r.try_get("subjects")?,
            audit_events: audit,
            by_kind,
        })
    }

    async fn subjects(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<(String, i64)>> {
        Ok(sqlx::query_as("SELECT subject, count(*) FROM mh_memory WHERE tenant = $1 AND status = 'committed' GROUP BY subject ORDER BY max(created_at) DESC LIMIT $2")
            .bind(tenant)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?)
    }

    async fn subjects_sampled(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT subject FROM mh_memory WHERE tenant = $1 AND status <> 'quarantined' AND kind <> 'working' GROUP BY subject ORDER BY max(created_at) DESC LIMIT $2",
        )
        .bind(tenant)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn representations(&self, tenant: &str, id: Uuid) -> anyhow::Result<(Option<Structured>, Vec<CodeRef>)> {
        let structured = sqlx::query("SELECT s.record_type, s.attrs FROM mh_structured s JOIN mh_memory m ON m.id = s.memory_id WHERE m.tenant = $1 AND s.memory_id = $2")
            .bind(tenant)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| -> anyhow::Result<Structured> { Ok(Structured { record_type: r.try_get("record_type")?, attrs: r.try_get("attrs")? }) })
            .transpose()?;
        let code_refs =
            sqlx::query("SELECT c.path, c.blob_hash, c.stale_since, c.seen_hash FROM mh_code_ref c JOIN mh_memory m ON m.id = c.memory_id WHERE m.tenant = $1 AND c.memory_id = $2 ORDER BY c.path")
                .bind(tenant)
                .bind(id)
                .fetch_all(&self.pool)
                .await?
                .iter()
                .map(row_to_code_ref)
                .collect::<anyhow::Result<Vec<_>>>()?;
        Ok((structured, code_refs))
    }

    #[tracing::instrument(name = "db.recall_put", skip_all, fields(db.system = "postgresql", db.operation = "INSERT"))]
    async fn recall_put(&self, r: &RecallRecord) -> anyhow::Result<()> {
        // Ordered against an erasure of its subject or tenant (GOV-07): the write waits for one
        // in progress (the same locks), and an explanation of a recall made before an erasure
        // is not stored after it. The erasure's ledger row is the mark; five seconds cover
        // the moment between that row and its commit, and the difference between two clocks.
        let mut tx = self.pool.begin().await?;
        sqlx::query(governance::TENANT_ERASE_SHARED).bind(&r.tenant).execute(&mut *tx).await?;
        sqlx::query(SUBJECT_LOCK_SQL).bind(&r.tenant).bind(&r.subject).execute(&mut *tx).await?;
        // The same for the user it was made for, whose erasure has no ledger row of its own:
        // `recalls_delete` leaves a mark. What is written before that, it removes.
        if let Some(user) = &r.user {
            sqlx::query("SELECT pg_advisory_xact_lock_shared(7270009, hashtext($1 || chr(31) || $2))").bind(&r.tenant).bind(user).execute(&mut *tx).await?;
            let erased: Option<String> =
                sqlx::query_scalar("SELECT value FROM mh_meta WHERE key = $1").bind(format!("state.{}", recalls_erased_key(&r.tenant, user))).fetch_optional(&mut *tx).await?;
            if erased.map(|at| at.parse::<i64>()).transpose()?.is_some_and(|at| at + 5_000_000 >= r.at.timestamp_micros()) {
                return Ok(());
            }
        }
        sqlx::query(
            "INSERT INTO mh_recall (id, tenant, subject, principal, acting_user, at, body) SELECT $1, $2, $3, $4, $5, $6, $7 \
             WHERE NOT EXISTS (SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = $2 AND ((l.scope = 'subject' AND l.subject = $3) OR l.scope = 'tenant') \
                               AND l.at + interval '5 seconds' >= $6) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(r.recall_id)
        .bind(&r.tenant)
        .bind(&r.subject)
        .bind(&r.principal)
        .bind(&r.user)
        .bind(r.at)
        .bind(serde_json::to_value(r)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn recall_get(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<RecallRecord>> {
        let body: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT body FROM mh_recall WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&self.pool).await?;
        Ok(body.map(serde_json::from_value).transpose()?)
    }

    async fn recall_erased(&self, r: &RecallRecord) -> anyhow::Result<bool> {
        // What `recall_put` compares with.
        let user = r.user.as_deref().map(|u| format!("state.{}", recalls_erased_key(&r.tenant, u)));
        let mark: Option<String> = sqlx::query_scalar("SELECT value FROM mh_meta WHERE key = $1").bind(user).fetch_optional(&self.pool).await?;
        if mark.map(|at| at.parse::<i64>()).transpose()?.is_some_and(|at| at + 5_000_000 >= r.at.timestamp_micros()) {
            return Ok(true);
        }
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = $1 AND ((l.scope = 'subject' AND l.subject = $2) OR l.scope = 'tenant') \
                            AND l.at + interval '5 seconds' >= $3)",
        )
        .bind(&r.tenant)
        .bind(&r.subject)
        .bind(r.at)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn recalls_recent(&self, tenant: &str, since: chrono::DateTime<chrono::Utc>, limit: usize) -> anyhow::Result<Vec<RecallRecord>> {
        let bodies: Vec<serde_json::Value> = sqlx::query_scalar("SELECT body FROM mh_recall WHERE tenant = $1 AND at >= $2 ORDER BY at DESC, id DESC LIMIT $3")
            .bind(tenant)
            .bind(since)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        bodies.into_iter().map(|b| Ok(serde_json::from_value(b)?)).collect()
    }

    async fn recalls_delete(&self, tenant: &str, user: Option<&str>, older_than_days: Option<u32>) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        // Waits for an explanation of the user's recall that is being written, so that it is
        // removed here; one written afterwards finds the mark (`recall_put`). The mark is the
        // moment of the erasure itself: a request can be carried out long after it was made, and
        // stays open while a legal hold keeps some of what it matches.
        if let Some(user) = user {
            sqlx::query("SELECT pg_advisory_xact_lock(7270009, hashtext($1 || chr(31) || $2))").bind(tenant).bind(user).execute(&mut *tx).await?;
            if older_than_days.is_none() {
                sqlx::query(
                    "INSERT INTO mh_meta (key, value) VALUES ($1, (extract(epoch FROM clock_timestamp()) * 1000000)::bigint::text) \
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                )
                .bind(format!("state.{}", recalls_erased_key(tenant, user)))
                .execute(&mut *tx)
                .await?;
            }
        }
        let r = sqlx::query("DELETE FROM mh_recall WHERE tenant = $1 AND ($2::text IS NULL OR acting_user = $2) AND ($3::int IS NULL OR at < now() - make_interval(days => $3))")
            .bind(tenant)
            .bind(user)
            .bind(older_than_days.map(|d| d as i32))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(r.rows_affected())
    }

    async fn set_labels(&self, tenant: &str, id: Uuid, labels: &[String]) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE mh_memory SET labels = $3, updated_at = greatest(now(), created_at) WHERE tenant = $1 AND id = $2")
            .bind(tenant)
            .bind(id)
            .bind(labels)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    async fn set_status_many(&self, tenant: &str, ids: &[Uuid], status: MemoryStatus) -> anyhow::Result<u64> {
        let from: Vec<&str> = MemoryStatus::sources_of(status).iter().map(|s| s.as_str()).collect();
        let r = sqlx::query("UPDATE mh_memory SET status = $3, updated_at = greatest(now(), created_at) WHERE tenant = $1 AND id = ANY($2) AND status = ANY($4)")
            .bind(tenant)
            .bind(ids)
            .bind(status.as_str())
            .bind(&from)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    async fn principal_get(&self, id: &str) -> anyhow::Result<Option<memhouse_core::identity::Principal>> {
        sqlx::query("SELECT * FROM mh_principal WHERE id = $1").bind(id).fetch_optional(&self.pool).await?.as_ref().map(row_to_principal).transpose()
    }

    async fn principal_put(&self, p: &memhouse_core::identity::Principal) -> anyhow::Result<()> {
        self.principal_put_if(p, &[]).await
    }

    async fn principal_put_if(&self, p: &memhouse_core::identity::Principal, if_teams: &[memhouse_core::policy::HeldTeam]) -> anyhow::Result<()> {
        // Under the tenant's lock, which a policy commit holds while it reads an agent's team
        // again and writes (`PolicyCommit::if_teams`): a change of team is whole before that
        // read or after that commit, never between the two. The lock is the first thing this
        // transaction takes and the statement below takes no other, so the order of locks is
        // the one every other holder uses (`template::tenant_lock`).
        let mut tx = self.pool.begin().await?;
        template::tenant_lock(&mut tx, &p.tenant).await?;
        teams_hold_on(&mut tx, &p.tenant, if_teams).await?;
        sqlx::query(
            "INSERT INTO mh_principal (id, tenant, kind, name, subjects, kinds, denied_labels, org, team, can_commit, act_as, disabled_at, created_at, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
             ON CONFLICT (id) DO UPDATE SET name = $4, subjects = $5, kinds = $6, denied_labels = $7, org = $8, team = $9, can_commit = $10, act_as = $11, disabled_at = $12 \
             WHERE mh_principal.tenant = $2 AND mh_principal.kind = $3",
        )
        .bind(&p.id)
        .bind(&p.tenant)
        .bind(p.kind.as_str())
        .bind(&p.name)
        .bind(&p.subjects)
        .bind(p.kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>())
        .bind(&p.denied_labels)
        .bind(&p.org)
        .bind(&p.team)
        .bind(p.can_commit)
        .bind(p.act_as)
        .bind(p.disabled_at)
        .bind(p.created_at)
        .bind(&p.created_by)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn principal_disable_if(
        &self,
        tenant: &str,
        id: &str,
        disabled_at: Option<chrono::DateTime<chrono::Utc>>,
        if_teams: &[memhouse_core::policy::HeldTeam],
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        template::tenant_lock(&mut tx, tenant).await?;
        teams_hold_on(&mut tx, tenant, if_teams).await?;
        let r = sqlx::query("UPDATE mh_principal SET disabled_at = $3 WHERE id = $1 AND tenant = $2").bind(id).bind(tenant).bind(disabled_at).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(r.rows_affected() > 0)
    }

    async fn principals(&self, tenant: Option<&str>) -> anyhow::Result<Vec<memhouse_core::identity::Principal>> {
        sqlx::query("SELECT * FROM mh_principal WHERE $1::text IS NULL OR tenant = $1 ORDER BY id").bind(tenant).fetch_all(&self.pool).await?.iter().map(row_to_principal).collect()
    }

    async fn api_key_get(&self, id: &str) -> anyhow::Result<Option<memhouse_core::identity::ApiKey>> {
        sqlx::query("SELECT * FROM mh_api_key WHERE id = $1").bind(id).fetch_optional(&self.pool).await?.as_ref().map(row_to_key).transpose()
    }

    async fn api_key_put(&self, k: &memhouse_core::identity::ApiKey) -> anyhow::Result<()> {
        key_put_on(&mut *self.pool.acquire().await?, k).await
    }

    async fn api_key_end(&self, id: &str, expire_at: Option<chrono::DateTime<chrono::Utc>>) -> anyhow::Result<bool> {
        key_end_on(&mut *self.pool.acquire().await?, id, expire_at).await
    }

    async fn credential_commit(&self, c: &memhouse_core::identity::CredentialCommit<'_>) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        template::tenant_lock(&mut tx, c.tenant).await?;
        teams_hold_on(&mut tx, c.tenant, c.if_teams).await?;
        if let Some((id, expire_at)) = c.end {
            if !key_end_on(&mut tx, id, expire_at).await? {
                return Ok(false);
            }
        }
        if let Some(key) = c.put {
            key_put_on(&mut tx, key).await?;
        }
        for a in &c.audit {
            self.audit_in(&mut tx, c.tenant, a).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn api_keys(&self, principal: Option<&str>) -> anyhow::Result<Vec<memhouse_core::identity::ApiKey>> {
        sqlx::query("SELECT * FROM mh_api_key WHERE $1::text IS NULL OR principal_id = $1 ORDER BY principal_id, created_at")
            .bind(principal)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(row_to_key)
            .collect()
    }

    async fn session_put(&self, s: &memhouse_core::identity::Session) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO mh_session (id, tenant, principal_id, key_id, key_check, created_at, expires_at, last_seen_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)")
            .bind(&s.id)
            .bind(&s.tenant)
            .bind(&s.principal_id)
            .bind(&s.key_id)
            .bind(&s.key_check)
            .bind(s.created_at)
            .bind(s.expires_at)
            .bind(s.last_seen_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn session_get(&self, id: &str) -> anyhow::Result<Option<memhouse_core::identity::Session>> {
        sqlx::query("SELECT * FROM mh_session WHERE id = $1").bind(id).fetch_optional(&self.pool).await?.as_ref().map(row_to_session).transpose()
    }

    async fn session_touch(&self, id: &str, at: DateTime<Utc>) -> anyhow::Result<()> {
        sqlx::query("UPDATE mh_session SET last_seen_at = greatest(last_seen_at, $2) WHERE id = $1").bind(id).bind(at).execute(&self.pool).await?;
        Ok(())
    }

    async fn session_delete(&self, id: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query("DELETE FROM mh_session WHERE id = $1").bind(id).execute(&self.pool).await?.rows_affected() > 0)
    }

    async fn sessions_purge(&self, now: DateTime<Utc>, idle_before: Option<DateTime<Utc>>) -> anyhow::Result<u64> {
        Ok(sqlx::query("DELETE FROM mh_session WHERE expires_at <= $1 OR ($2::timestamptz IS NOT NULL AND last_seen_at <= $2)")
            .bind(now)
            .bind(idle_before)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    async fn review_queue(
        &self,
        tenant: &str,
        statuses: &[MemoryStatus],
        subject: Option<&str>,
        before: Option<(DateTime<Utc>, Uuid)>,
        limit: usize,
    ) -> anyhow::Result<Vec<Memory>> {
        let statuses: Vec<&str> = statuses.iter().map(|s| s.as_str()).collect();
        let rows = sqlx::query(trusted_sql!(
            "SELECT {COLS} FROM mh_memory m WHERE m.tenant = $1 AND m.status = ANY($2) AND ($3::text IS NULL OR m.subject = $3) \
             AND ($4::timestamptz IS NULL OR (m.created_at, m.id) < ($4, $5)) ORDER BY m.created_at DESC, m.id DESC LIMIT $6"
        ))
        .bind(tenant)
        .bind(&statuses)
        .bind(subject)
        .bind(before.map(|b| b.0))
        .bind(before.map(|b| b.1))
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_memory).collect()
    }

    async fn usage(&self, tenant: &str) -> anyhow::Result<StoreUsage> {
        let records: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory").fetch_one(&self.pool).await?;
        let largest_subject: Option<(String, i64)> =
            sqlx::query_as("SELECT subject, count(*) FROM mh_memory WHERE tenant = $1 GROUP BY subject ORDER BY 2 DESC, 1 LIMIT 1").bind(tenant).fetch_optional(&self.pool).await?;
        let writes_last_hour: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory WHERE created_at > now() - interval '1 hour'").fetch_one(&self.pool).await?;
        let bytes: i64 = sqlx::query_scalar("SELECT pg_database_size(current_database())").fetch_one(&self.pool).await?;
        Ok(StoreUsage { records, largest_subject, bytes: Some(bytes.max(0) as u64), writes_last_hour })
    }

    async fn signing_key(&self, kid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(sqlx::query_scalar("SELECT secret FROM mh_signing_key WHERE id = $1").bind(kid).fetch_optional(&self.pool).await?)
    }

    async fn signing_key_current(&self) -> anyhow::Result<(String, Vec<u8>)> {
        let q = "SELECT id, secret FROM mh_signing_key WHERE retired_at IS NULL ORDER BY created_at, id LIMIT 1";
        if let Some(r) = sqlx::query_as::<_, (String, Vec<u8>)>(q).fetch_optional(&self.pool).await? {
            return Ok(r);
        }
        let (id, secret) = memhouse_core::identity::new_signing_secret();
        // Two processes may race here; both keys stay valid, the oldest wins from then on.
        sqlx::query("INSERT INTO mh_signing_key (id, secret) VALUES ($1, $2) ON CONFLICT DO NOTHING").bind(&id).bind(&secret).execute(&self.pool).await?;
        Ok(sqlx::query_as::<_, (String, Vec<u8>)>("SELECT id, secret FROM mh_signing_key WHERE retired_at IS NULL ORDER BY created_at, id LIMIT 1").fetch_one(&self.pool).await?)
    }

    async fn forget_matches(&self, tenant: &str, scope: ForgetScope, value: &str, limit: usize) -> anyhow::Result<Vec<Uuid>> {
        let cond = forget_condition(scope)?;
        // What a legal hold keeps is not offered for deletion (GOV-09).
        let held = memhouse_core::governance::HELD_SQL;
        Ok(sqlx::query_scalar(trusted_sql!("SELECT m.id FROM mh_memory m WHERE m.tenant = $1 AND {cond} AND NOT {held} ORDER BY m.id LIMIT $3"))
            .bind(tenant)
            .bind(value)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?)
    }

    async fn forget_count(&self, tenant: &str, scope: ForgetScope, value: &str) -> anyhow::Result<u64> {
        let cond = match scope {
            ForgetScope::Tenant => "true",
            ForgetScope::Subject => "m.subject = $2",
            s => forget_condition(s)?,
        };
        let n: i64 = sqlx::query_scalar(trusted_sql!("SELECT count(*) FROM mh_memory m WHERE m.tenant = $1 AND ($2::text IS NOT NULL) AND {cond}"))
            .bind(tenant)
            .bind(value)
            .fetch_one(&self.pool)
            .await?;
        Ok(n as u64)
    }

    async fn delete_tenant(&self, tenant: &str, actor: &str) -> anyhow::Result<u64> {
        Ok(self.erase_tenant(tenant, actor).await?.deleted)
    }

    async fn erase_tenant(&self, tenant: &str, actor: &str) -> anyhow::Result<TenantErasure> {
        self.erase_tenant_for(tenant, actor, None).await
    }

    async fn get_many(&self, tenant: &str, ids: &[Uuid]) -> anyhow::Result<Vec<Memory>> {
        let rows = sqlx::query(trusted_sql!("SELECT {COLS} FROM mh_memory m WHERE m.tenant = $1 AND m.id = ANY($2)"))
            .bind(tenant)
            .bind(ids)
            .fetch_all(&mut *self.scoped(tenant, None).await?)
            .await?;
        rows.iter().map(row_to_memory).collect()
    }

    async fn enrich_enqueue(&self, tenant: &str, subject: &str, session_id: &str, round_ids: &[Uuid]) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar("INSERT INTO mh_enrich_job (tenant, subject, session_id, round_ids) VALUES ($1, $2, $3, $4) RETURNING id")
            .bind(tenant)
            .bind(subject)
            .bind(session_id)
            .bind(round_ids)
            .fetch_one(&self.pool)
            .await?)
    }

    // A claim keeps when the job was first due, which its lag is measured from. A job that was
    // tried or put back before that time was kept (by an older version) counts from its enqueueing.
    // A job that still gathers is due as soon as a later one of its subject is, also when
    // `due_before` had to pass it over: they are read in order.
    async fn enrich_claim(&self, limit: usize, lease_secs: i64) -> anyhow::Result<Vec<EnrichJob>> {
        let rows = sqlx::query(
            "UPDATE mh_enrich_job j SET status = 'running', attempts = j.attempts + 1, deferred_reason = NULL, \
               outcome = coalesce(j.outcome, jsonb_build_object('due_at', (extract(epoch FROM \
                 CASE WHEN j.attempts = 0 AND j.error IS NULL AND j.deferred_reason IS NULL THEN least(j.run_after, (SELECT min(n.run_after) FROM mh_enrich_job n \
                   WHERE n.tenant = j.tenant AND n.subject = j.subject AND n.id > j.id AND n.status = 'pending')) ELSE j.enqueued_at END) * 1000000)::bigint)), \
               locked_until = now() + make_interval(secs => $2) \
             WHERE j.id IN (SELECT c.id FROM mh_enrich_job c \
               WHERE ((c.status = 'pending' AND (c.run_after <= now() OR (c.attempts = 0 AND c.error IS NULL AND c.deferred_reason IS NULL AND EXISTS (SELECT 1 FROM mh_enrich_job n \
                                 WHERE n.tenant = c.tenant AND n.subject = c.subject AND n.id > c.id AND n.status = 'pending' AND n.run_after <= now())))) \
                      OR (c.status = 'running' AND c.locked_until < now())) \
                 AND position($3 in c.tenant) = 0 \
                 AND NOT EXISTS (SELECT 1 FROM mh_enrich_job o WHERE o.tenant = c.tenant AND o.subject = c.subject \
                                 AND o.status IN ('pending', 'running') AND o.id < c.id) \
               ORDER BY c.id LIMIT $1 FOR UPDATE SKIP LOCKED) \
             RETURNING j.id, j.tenant, j.subject, j.session_id, j.round_ids, j.attempts",
        )
        .bind(limit as i64)
        .bind(lease_secs as f64)
        // An evaluation's scratch tenant is extracted by the replaying engine alone, which
        // claims by tenant and subject and counts the spend in the replay's own counter.
        .bind(memhouse_core::eval::SCRATCH_MARK)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EnrichJob {
                    id: r.try_get("id")?,
                    tenant: r.try_get("tenant")?,
                    subject: r.try_get("subject")?,
                    session_id: r.try_get("session_id")?,
                    round_ids: r.try_get("round_ids")?,
                    attempts: r.try_get("attempts")?,
                })
            })
            .collect()
    }

    async fn enrich_claim_for(&self, tenant: &str, subject: &str, limit: usize, lease_secs: i64) -> anyhow::Result<Vec<EnrichJob>> {
        let rows = sqlx::query(
            "UPDATE mh_enrich_job j SET status = 'running', attempts = j.attempts + 1, deferred_reason = NULL, \
               outcome = coalesce(j.outcome, jsonb_build_object('due_at', (extract(epoch FROM \
                 CASE WHEN j.attempts = 0 AND j.error IS NULL AND j.deferred_reason IS NULL THEN least(j.run_after, (SELECT min(n.run_after) FROM mh_enrich_job n \
                   WHERE n.tenant = j.tenant AND n.subject = j.subject AND n.id > j.id AND n.status = 'pending')) ELSE j.enqueued_at END) * 1000000)::bigint)), \
               locked_until = now() + make_interval(secs => $2) \
             WHERE j.id IN (SELECT c.id FROM mh_enrich_job c \
               WHERE c.tenant = $3 AND c.subject = $4 \
                 AND ((c.status = 'pending' AND (c.run_after <= now() OR (c.attempts = 0 AND c.error IS NULL AND c.deferred_reason IS NULL AND EXISTS (SELECT 1 FROM mh_enrich_job n \
                                 WHERE n.tenant = c.tenant AND n.subject = c.subject AND n.id > c.id AND n.status = 'pending' AND n.run_after <= now())))) \
                      OR (c.status = 'running' AND c.locked_until < now())) \
                 AND NOT EXISTS (SELECT 1 FROM mh_enrich_job o WHERE o.tenant = c.tenant AND o.subject = c.subject \
                                 AND o.status IN ('pending', 'running') AND o.id < c.id) \
               ORDER BY c.id LIMIT $1 FOR UPDATE SKIP LOCKED) \
             RETURNING j.id, j.tenant, j.subject, j.session_id, j.round_ids, j.attempts",
        )
        .bind(limit as i64)
        .bind(lease_secs as f64)
        .bind(tenant)
        .bind(subject)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EnrichJob {
                    id: r.try_get("id")?,
                    tenant: r.try_get("tenant")?,
                    subject: r.try_get("subject")?,
                    session_id: r.try_get("session_id")?,
                    round_ids: r.try_get("round_ids")?,
                    attempts: r.try_get("attempts")?,
                })
            })
            .collect()
    }

    async fn enrich_finish(&self, id: i64, attempt: i32, cache_key: Option<&str>, outcome: &EnrichOutcome) -> anyhow::Result<()> {
        // The lag is measured in the database so it is not skewed by the worker's clock, and from
        // when the job was first due (kept by its first claim): gathering rounds is not lag. That
        // time is in microseconds, as the SQLite store keeps it: a migration copies it as it is.
        sqlx::query(
            // The keys recorded when the answers were cached stand (there may be more than this one).
            "UPDATE mh_enrich_job SET status = 'done', finished_at = now(), locked_until = NULL, cache_key = coalesce(cache_key, $2), \
             outcome = jsonb_set($3::jsonb, '{lag_ms}', to_jsonb((extract(epoch FROM now()) - coalesce((outcome->>'due_at')::numeric / 1000000, extract(epoch FROM enqueued_at))) * 1000)) \
             WHERE id = $1 AND status = 'running' AND attempts = $4",
        )
        .bind(id)
        .bind(cache_key)
        .bind(serde_json::to_value(outcome)?)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn enrich_fail(&self, id: i64, attempt: i32, error: &str, max_attempts: i32) -> anyhow::Result<()> {
        // Only by the worker whose claim it is: one that outlived its lease must not reopen a
        // job another worker has claimed, completed or put back since.
        sqlx::query(
            "UPDATE mh_enrich_job SET error = $2, locked_until = NULL, \
               status = CASE WHEN attempts >= $3 THEN 'failed' ELSE 'pending' END, \
               run_after = now() + make_interval(secs => 2 ^ attempts) WHERE id = $1 AND status = 'running' AND attempts = $4",
        )
        .bind(id)
        .bind(error)
        .bind(max_attempts)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn enrich_release(&self, id: i64, attempt: i32, reason: &str, delay_secs: i64) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE mh_enrich_job SET error = $2, locked_until = NULL, status = 'pending', attempts = greatest(attempts - 1, 0), \
               run_after = now() + make_interval(secs => $3) WHERE id = $1 AND status = 'running' AND attempts = $4",
        )
        .bind(id)
        .bind(reason)
        .bind(delay_secs as f64)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn enrich_status(&self, tenant: &str, subject: Option<&str>) -> anyhow::Result<EnrichStatus> {
        // A job the budget or the quota put back waits under a name of its own (ECON-06).
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT CASE WHEN status = 'pending' AND deferred_reason IS NOT NULL THEN 'deferred' ELSE status END, count(*) FROM mh_enrich_job \
             WHERE tenant = $1 AND ($2::text IS NULL OR subject = $2) GROUP BY 1",
        )
        .bind(tenant)
        .bind(subject)
        .fetch_all(&self.pool)
        .await?;
        // Rounds that wait for more of their conversation (`gather_*`) are not late, and once
        // their job is due it is late from then on.
        let oldest: Option<f64> = sqlx::query_scalar(
            "SELECT (extract(epoch FROM now()) - min(CASE WHEN status = 'pending' AND attempts = 0 AND error IS NULL AND outcome IS NULL THEN extract(epoch FROM run_after) \
               ELSE coalesce((outcome->>'due_at')::numeric / 1000000, extract(epoch FROM enqueued_at)) END))::float8 FROM mh_enrich_job WHERE tenant = $1 AND ($2::text IS NULL OR subject = $2) AND status IN ('pending', 'running') AND deferred_reason IS NULL \
             AND NOT (status = 'pending' AND attempts = 0 AND error IS NULL AND run_after > now())",
        )
        .bind(tenant)
        .bind(subject)
        .fetch_one(&self.pool)
        .await?;
        let mut st = EnrichStatus { oldest_pending_secs: oldest, ..Default::default() };
        for (s, n) in rows {
            match s.as_str() {
                "pending" => st.pending = n,
                "deferred" => st.deferred = n,
                "running" => st.running = n,
                "done" => st.done = n,
                _ => st.failed += n,
            }
        }
        Ok(st)
    }

    async fn enrich_defer(&self, id: i64, attempt: i32, until: DateTime<Utc>, reason: &str, budget_at: Option<DateTime<Utc>>) -> anyhow::Result<()> {
        self.enrich_put_back(id, attempt, until, reason, budget_at).await
    }

    async fn usage_add(&self, rows: &[memhouse_core::economics::UsageDelta], storage: &[memhouse_core::economics::StorageSample]) -> anyhow::Result<()> {
        self.usage_add_rows(rows, storage).await
    }

    async fn usage_rows(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<memhouse_core::economics::UsageDelta>> {
        self.usage_read(tenant, from, to).await
    }

    async fn usage_sums(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<memhouse_core::economics::UsageDelta>> {
        self.usage_sum_read(tenant, from, to).await
    }

    async fn usage_storage(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<memhouse_core::economics::StorageSample>> {
        self.usage_storage_read(tenant, from, to).await
    }

    async fn usage_since(&self, tenant: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
        self.usage_first(tenant).await
    }

    async fn tenant_storage(&self, tenant: &str) -> anyhow::Result<(i64, i64)> {
        self.storage_of(tenant).await
    }

    async fn budget_get(&self, tenant: &str) -> anyhow::Result<Option<memhouse_core::economics::TenantBudget>> {
        self.budget_one(tenant).await
    }

    async fn budgets(&self) -> anyhow::Result<Vec<memhouse_core::economics::TenantBudget>> {
        self.budget_all().await
    }

    async fn budget_set(&self, change: &memhouse_core::economics::BudgetChange) -> anyhow::Result<memhouse_core::economics::TenantBudget> {
        self.budget_change(change).await
    }

    async fn budget_period(&self, tenant: &str, period_start: DateTime<Utc>) -> anyhow::Result<Option<memhouse_core::economics::BudgetPeriod>> {
        self.budget_period_one(tenant, period_start).await
    }

    async fn budget_periods(&self, period_start: DateTime<Utc>) -> anyhow::Result<Vec<memhouse_core::economics::BudgetPeriod>> {
        self.budget_period_all(period_start).await
    }

    async fn budget_reserved(&self, tenant: &str, period_start: DateTime<Utc>) -> anyhow::Result<i64> {
        self.budget_reserved_sum(tenant, period_start).await
    }

    async fn budget_reserve(&self, req: &memhouse_core::economics::ReserveRequest) -> anyhow::Result<memhouse_core::economics::ReserveOutcome> {
        self.budget_take(req).await
    }

    async fn budget_settle(&self, id: Uuid, how: memhouse_core::economics::Settlement) -> anyhow::Result<bool> {
        self.budget_end(id, how).await
    }

    async fn budget_expire(&self, now: DateTime<Utc>) -> anyhow::Result<u64> {
        self.budget_lapse(now).await
    }

    async fn consolidation_groups(&self, tenant: &str, before: DateTime<Utc>, min: usize, limit: usize) -> anyhow::Result<Vec<memhouse_core::consolidation::DueGroup>> {
        self.due_groups(tenant, before, min, limit).await
    }

    async fn consolidation_sources(&self, tenant: &str, key: &memhouse_core::consolidation::GroupKey, before: DateTime<Utc>, limit: usize) -> anyhow::Result<Vec<Memory>> {
        self.due_sources(tenant, key, before, limit).await
    }

    async fn consolidation_backlog(&self, tenant: &str, before: DateTime<Utc>, min: usize) -> anyhow::Result<memhouse_core::consolidation::Backlog> {
        self.due_backlog(tenant, before, min).await
    }

    async fn consolidation_counts(&self, tenant: &str) -> anyhow::Result<memhouse_core::consolidation::Counts> {
        self.summary_counts(tenant).await
    }

    async fn consolidation_keep_out(
        &self,
        tenant: &str,
        key: &memhouse_core::consolidation::GroupKey,
        events: &[memhouse_core::consolidation::ReadEvent],
        why: memhouse_core::consolidation::KeepOut,
        audit: &memhouse_core::intake::AuditEntry,
    ) -> anyhow::Result<bool> {
        self.keep_out(tenant, key, events, why, audit).await
    }

    async fn consolidation_drop_withdrawn(&self, tenant: &str, limit: usize) -> anyhow::Result<u64> {
        self.drop_withdrawn(tenant, limit).await
    }

    async fn consolidation_rollback(&self, tenant: &str, id: Uuid, by: &str, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<memhouse_core::consolidation::Rollback> {
        self.roll_back(tenant, id, by, audit).await
    }

    async fn consolidation_allow(&self, tenant: &str, subject: Option<&str>, by: &str) -> anyhow::Result<u64> {
        self.allow_again(tenant, subject, by).await
    }

    async fn budget_mark(
        &self,
        tenant: &str,
        period_start: DateTime<Utc>,
        period_end: DateTime<Utc>,
        mark: memhouse_core::economics::Mark,
        audit: &memhouse_core::intake::AuditEntry,
    ) -> anyhow::Result<bool> {
        self.budget_mark_once(tenant, period_start, period_end, mark, audit).await
    }

    async fn enrich_outcomes(&self, tenant: &str, subject: &str) -> anyhow::Result<Vec<EnrichOutcome>> {
        let rows: Vec<(serde_json::Value,)> = sqlx::query_as("SELECT outcome FROM mh_enrich_job WHERE tenant = $1 AND subject = $2 AND status = 'done' AND outcome IS NOT NULL")
            .bind(tenant)
            .bind(subject)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().filter_map(|(v,)| serde_json::from_value(v).ok()).collect())
    }

    async fn llm_cache_get(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT response FROM mh_llm_cache WHERE key = $1").bind(key).fetch_optional(&self.pool).await?)
    }

    async fn llm_cache_put(&self, key: &str, model: &str, text: &str) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO mh_llm_cache (key, model, response) VALUES ($1, $2, $3) ON CONFLICT (key) DO NOTHING")
            .bind(key)
            .bind(model)
            .bind(text)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn llm_cache_put_for(&self, job: i64, key: &str, model: &str, text: &str) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        // The job's row is locked from here to the commit: a deletion of any of its rounds
        // either removed it already (nothing is cached), or waits and then finds this key on it.
        let job = sqlx::query(
            "UPDATE mh_enrich_job SET cache_key = CASE WHEN cache_key IS NULL THEN $2 WHEN $2 = ANY(string_to_array(cache_key, ',')) THEN cache_key ELSE cache_key || ',' || $2 END \
             WHERE id = $1",
        )
        .bind(job)
        .bind(key)
        .execute(&mut *tx)
        .await?;
        if job.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("INSERT INTO mh_llm_cache (key, model, response) VALUES ($1, $2, $3) ON CONFLICT (key) DO NOTHING").bind(key).bind(model).bind(text).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn export_records(&self, tenant: &str, subject: Option<&str>, after: Option<Uuid>, limit: usize) -> anyhow::Result<Vec<RecordLine>> {
        let rows = sqlx::query(trusted_sql!(
            "SELECT {COLS}, m.content_hash, m.superseded_by, m.updated_at, m.alt_hash, s.record_type, s.attrs, \
               coalesce((SELECT jsonb_agg(jsonb_strip_nulls(jsonb_build_object('path', c.path, 'blob_hash', c.blob_hash, 'stale_since', c.stale_since, 'seen_hash', c.seen_hash)) ORDER BY c.path) \
                         FROM mh_code_ref c WHERE c.memory_id = m.id), '[]'::jsonb) AS code_refs \
             FROM mh_memory m LEFT JOIN mh_structured s ON s.memory_id = m.id \
             WHERE m.tenant = $1 AND ($2::text IS NULL OR m.subject = $2) AND {} \
             ORDER BY m.id LIMIT $4",
            // Said outright, so a page starts at its place in the primary key whatever plan is
            // cached: with `$3 IS NULL OR m.id > $3` a generic plan walks the key from its start.
            if after.is_some() { "m.id > $3::uuid" } else { "$3::uuid IS NULL" }
        ))
        .bind(tenant)
        .bind(subject)
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_record).collect()
    }

    async fn export_links(&self, tenant: &str, subject: Option<&str>) -> anyhow::Result<Vec<Link>> {
        let rows = sqlx::query(
            "SELECT tenant, subject, linked_subject, link_type, memory_id, created_by, created_at FROM mh_link \
             WHERE tenant = $1 AND ($2::text IS NULL OR subject = $2) ORDER BY subject, linked_subject, link_type",
        )
        .bind(tenant)
        .bind(subject)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_link).collect()
    }

    async fn export_policies(&self) -> anyhow::Result<Vec<PolicyLine>> {
        let rows = sqlx::query("SELECT version, body, created_at FROM mh_policy ORDER BY version").fetch_all(&self.pool).await?;
        rows.iter().map(|r| Ok(PolicyLine { version: r.try_get("version")?, body: r.try_get("body")?, created_at: r.try_get("created_at")? })).collect()
    }

    async fn import_records(&self, rows: &[ImportRow]) -> anyhow::Result<u64> {
        let w: Vec<WriteRow> =
            rows.iter().map(|i| WriteRow { r: &i.record, embedding: i.embedding.as_ref().map(|v| vec_literal(v)), alt: i.alt.as_ref().map(|(_, v)| vec_literal(v)) }).collect();
        Ok(self.write_rows(&w, true).await?.len() as u64)
    }

    async fn policy_put(&self, p: &PolicyLine) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO mh_policy (version, body, created_at) VALUES ($1, $2, $3) ON CONFLICT (version) DO NOTHING")
            .bind(&p.version)
            .bind(&p.body)
            .bind(p.created_at.trunc_subsecs(6))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn policy_body(&self, version: &str) -> anyhow::Result<Option<serde_json::Value>> {
        Ok(sqlx::query_scalar("SELECT body FROM mh_policy WHERE version = $1").bind(version).fetch_optional(&self.pool).await?)
    }

    async fn policy_propose_commit(&self, p: &memhouse_core::policy::PolicyProposal) -> anyhow::Result<memhouse_core::policy::PolicySpecRecord> {
        // The version and its audit events, or neither: an error drops the transaction.
        let mut tx = self.pool.begin().await?;
        template::tenant_lock(&mut tx, &p.tenant).await?;
        if let Some((layer, version)) = &p.if_active {
            let last = policy_last_on(&mut tx, &p.tenant, layer).await?;
            if last.and_then(|b| b.version) != *version {
                return Err(memhouse_core::policy::activation_changed(layer, last));
            }
        }
        let rec = policy_propose_on(&mut tx, &p.tenant, &p.name, &p.spec, &p.spec_hash, &p.by, p.note.as_deref()).await?;
        for a in p.audit_for(rec.version) {
            self.audit_in(&mut tx, &p.tenant, &a).await?;
        }
        tx.commit().await?;
        Ok(rec)
    }

    async fn policy_spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<memhouse_core::policy::PolicySpecRecord>> {
        let sql = trusted_sql!("SELECT {SPEC_COLS} FROM mh_policy_spec WHERE tenant = $1 AND version = $2");
        let r = sqlx::query(sql).bind(tenant).bind(version as i32).fetch_optional(&self.pool).await?;
        r.as_ref().map(row_to_spec).transpose()
    }

    async fn policy_specs(&self, tenant: &str) -> anyhow::Result<Vec<memhouse_core::policy::PolicySpecRecord>> {
        let sql = trusted_sql!("SELECT {SPEC_COLS} FROM mh_policy_spec WHERE tenant = $1 ORDER BY version");
        sqlx::query(sql).bind(tenant).fetch_all(&self.pool).await?.iter().map(row_to_spec).collect()
    }

    async fn policy_commit(&self, c: &memhouse_core::policy::PolicyCommit) -> anyhow::Result<bool> {
        use memhouse_core::policy::LayerChange;
        let tenant = c.tenant.as_str();
        // Under the tenant's lock, as `template_commit`: the conditions are read and the rows
        // written with no other policy write of the tenant in between, and an error (a
        // failed audit insert included) drops the transaction with all of it.
        let mut tx = self.pool.begin().await?;
        template::tenant_lock(&mut tx, tenant).await?;
        // Under the lock, which every suite and policy write takes: nothing changes between what
        // the regression gate read and the approval.
        if let (Some(gate), LayerChange::Approve { version }) = (&c.gate, &c.change) {
            let now: Vec<(String, String)> = sqlx::query_as("SELECT name, hash FROM mh_eval_suite WHERE tenant = $1").bind(tenant).fetch_all(&mut *tx).await?;
            if !memhouse_core::template_install::same_suites(&gate.suites, &now) {
                return Err(memhouse_core::policy::gate_inputs_changed(*version, "the set of the tenant's registered suites"));
            }
            if let Some(base) = gate.compared_with {
                if policy_base_on(&mut tx, tenant).await? != base {
                    return Err(memhouse_core::policy::gate_inputs_changed(*version, "the running policy"));
                }
            }
        }
        if let Some(expected) = &c.if_last {
            let last = policy_last_on(&mut tx, tenant, &c.layer).await?;
            if last != *expected {
                return Err(memhouse_core::policy::activation_changed(&c.layer, last));
            }
        }
        if let Some(expected) = &c.if_layers {
            if !memhouse_core::policy::same_layers(expected, &policy_active_bases_on(&mut tx, tenant).await?) {
                return Err(memhouse_core::policy::layers_changed());
            }
        }
        // The agents' teams, read again here, under the tenant's lock: `principal_put` takes
        // the same lock, so an update of the principal is whole before this read or waits
        // until this transaction ends, and the activation is written under the team read.
        for (principal, expected) in &c.if_teams {
            let stored: Option<Option<String>> =
                sqlx::query_scalar("SELECT team FROM mh_principal WHERE id = $1 AND tenant = $2").bind(principal).bind(tenant).fetch_optional(&mut *tx).await?;
            if !memhouse_core::policy::team_is(stored.flatten().as_deref(), expected.as_deref()) {
                return Err(memhouse_core::policy::team_changed(principal));
            }
        }
        match &c.change {
            LayerChange::Approve { version } => {
                if !policy_approve_on(&mut tx, tenant, &c.layer, *version, &c.by, &c.compiled).await? {
                    return Ok(false);
                }
            }
            LayerChange::Activate { version, action } => policy_activate_on(&mut tx, tenant, &c.layer, *version, &c.compiled, action, &c.by).await?,
        }
        for a in &c.audit {
            self.audit_in(&mut tx, tenant, a).await?;
        }
        gate_passed_on(&mut tx, tenant, c.gate.as_ref().map_or(&[], |g| &g.replays)).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn policy_active(&self, tenant: &str) -> anyhow::Result<Option<memhouse_core::policy::PolicySpecRecord>> {
        let sql = trusted_sql!(
            "SELECT {} FROM (SELECT version FROM mh_policy_activation WHERE tenant = $1 AND layer = '' ORDER BY id DESC LIMIT 1) a \
             JOIN mh_policy_spec s ON s.tenant = $1 AND s.version = a.version",
            SPEC_COLS.split(", ").map(|c| format!("s.{c}")).collect::<Vec<_>>().join(", ")
        );
        let r = sqlx::query(sql).bind(tenant).fetch_optional(&self.pool).await?;
        r.as_ref().map(row_to_spec).transpose()
    }

    async fn policy_active_layers_at(&self, tenant: &str) -> anyhow::Result<Vec<(i64, memhouse_core::policy::PolicySpecRecord)>> {
        // The last activation of each layer, with its id, and the spec it activated, in one
        // statement; one that activated nothing (a rollback to the default) has no version
        // and drops out of the join.
        let sql = trusted_sql!(
            "SELECT {}, a.id AS activation_id FROM mh_policy_activation a JOIN mh_policy_spec s ON s.tenant = a.tenant AND s.version = a.version \
             WHERE a.tenant = $1 AND a.id IN (SELECT max(id) FROM mh_policy_activation WHERE tenant = $1 GROUP BY layer) ORDER BY s.version",
            SPEC_COLS.split(", ").map(|c| format!("s.{c}")).collect::<Vec<_>>().join(", ")
        );
        sqlx::query(sql).bind(tenant).fetch_all(&self.pool).await?.iter().map(|r| Ok((r.try_get("activation_id")?, row_to_spec(r)?))).collect()
    }

    async fn policy_history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<memhouse_core::policy::PolicyActivation>> {
        let rows = sqlx::query("SELECT id, tenant, version, compiled, action, by_whom, at FROM mh_policy_activation WHERE tenant = $1 AND layer = $3 ORDER BY id DESC LIMIT $2")
            .bind(tenant)
            .bind(limit as i64)
            .bind(layer)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|r| {
                let version: Option<i32> = r.try_get("version")?;
                Ok(memhouse_core::policy::PolicyActivation {
                    id: r.try_get("id")?,
                    tenant: r.try_get("tenant")?,
                    version: version
                        .map(u32::try_from)
                        .transpose()
                        .map_err(|_| anyhow::anyhow!("a policy activation of tenant {tenant} names a version that is not a policy version"))?,
                    compiled: r.try_get("compiled")?,
                    action: r.try_get("action")?,
                    by: r.try_get("by_whom")?,
                    at: r.try_get("at")?,
                })
            })
            .collect()
    }

    async fn link_put(&self, l: &Link) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO mh_link (tenant, subject, linked_subject, link_type, memory_id, created_by, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT DO NOTHING",
        )
        .bind(&l.tenant)
        .bind(&l.subject)
        .bind(&l.linked_subject)
        .bind(&l.link_type)
        .bind(l.memory_id)
        .bind(&l.created_by)
        .bind(l.created_at.trunc_subsecs(6))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn link_create(&self, l: &Link, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<Link> {
        let mut tx = self.pool.begin().await?;
        // An erasure of a subject takes its lock before it removes the links of and to it. In one
        // order, so that two links in opposite directions don't wait for each other.
        let mut both = [&l.subject, &l.linked_subject];
        both.sort();
        for subject in both {
            sqlx::query(SUBJECT_LOCK_SQL).bind(&l.tenant).bind(subject).execute(&mut *tx).await?;
        }
        let new = sqlx::query(
            "INSERT INTO mh_link (tenant, subject, linked_subject, link_type, memory_id, created_by, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT DO NOTHING",
        )
        .bind(&l.tenant)
        .bind(&l.subject)
        .bind(&l.linked_subject)
        .bind(&l.link_type)
        .bind(l.memory_id)
        .bind(&l.created_by)
        .bind(l.created_at)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !new {
            let row = sqlx::query(
                "SELECT tenant, subject, linked_subject, link_type, memory_id, created_by, created_at FROM mh_link \
                 WHERE tenant = $1 AND subject = $2 AND linked_subject = $3 AND link_type = $4",
            )
            .bind(&l.tenant)
            .bind(&l.subject)
            .bind(&l.linked_subject)
            .bind(&l.link_type)
            .fetch_one(&mut *tx)
            .await?;
            return row_to_link(&row);
        }
        self.audit_in(&mut tx, &l.tenant, audit).await?;
        tx.commit().await?;
        Ok(l.clone())
    }

    async fn link_delete(&self, tenant: &str, subject: &str, linked_subject: &str, link_type: &str, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let gone = sqlx::query("DELETE FROM mh_link WHERE tenant = $1 AND subject = $2 AND linked_subject = $3 AND link_type = $4")
            .bind(tenant)
            .bind(subject)
            .bind(linked_subject)
            .bind(link_type)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        if gone {
            self.audit_in(&mut tx, tenant, audit).await?;
            tx.commit().await?;
        }
        Ok(gone)
    }

    async fn links(&self, tenant: &str, subject: &str) -> anyhow::Result<Vec<Link>> {
        self.export_links(tenant, Some(subject)).await
    }

    #[tracing::instrument(name = "db.request_get", skip_all, fields(db.system = "postgresql", db.operation = "SELECT"))]
    async fn request_get(&self, tenant: &str, key: &str) -> anyhow::Result<Option<(String, serde_json::Value)>> {
        Ok(sqlx::query_as("SELECT request_hash, response FROM mh_request_key WHERE tenant = $1 AND key = $2").bind(tenant).bind(key).fetch_optional(&self.pool).await?)
    }

    #[tracing::instrument(name = "db.request_put", skip_all, fields(db.system = "postgresql", db.operation = "INSERT"))]
    async fn request_put(&self, tenant: &str, key: &str, subject: &str, operation: &str, request_hash: &str, response: &serde_json::Value) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO mh_request_key (tenant, key, subject, operation, request_hash, response) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING")
            .bind(tenant)
            .bind(key)
            .bind(subject)
            .bind(operation)
            .bind(request_hash)
            .bind(response)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn session_extend(&self, tenant: &str, subject: &str, session: &str, until: DateTime<Utc>) -> anyhow::Result<u64> {
        Ok(sqlx::query(
            "UPDATE mh_memory SET expires_at = $4, updated_at = greatest(now(), created_at) WHERE tenant = $1 AND subject = $2 AND scope_session = $3 \
             AND kind = 'working' AND status = 'committed' AND metadata ->> 'ttl' = 'session' AND expires_at < $4 AND expires_at > now()",
        )
        .bind(tenant)
        .bind(subject)
        .bind(session)
        .bind(until)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    async fn eval_suite_put(&self, st: &memhouse_core::eval::StoredSuite) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        template::tenant_lock(&mut tx, &st.tenant).await?;
        suite_put_on(&mut tx, st).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn eval_tenants(&self) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT DISTINCT tenant FROM mh_eval_suite ORDER BY tenant").fetch_all(&self.pool).await?)
    }

    async fn eval_suites(&self, tenant: &str) -> anyhow::Result<Vec<memhouse_core::eval::StoredSuite>> {
        let rows =
            sqlx::query("SELECT tenant, name, hash, suite, created_by, created_at FROM mh_eval_suite WHERE tenant = $1 ORDER BY name").bind(tenant).fetch_all(&self.pool).await?;
        rows.iter()
            .map(|r| {
                Ok(memhouse_core::eval::StoredSuite {
                    tenant: r.try_get("tenant")?,
                    name: r.try_get("name")?,
                    hash: r.try_get("hash")?,
                    suite: serde_json::from_value(r.try_get("suite")?)?,
                    created_by: r.try_get("created_by")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }

    async fn eval_suite_delete(&self, tenant: &str, name: &str) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        template::tenant_lock(&mut tx, tenant).await?;
        let gone = suite_delete_on(&mut tx, tenant, name).await?;
        tx.commit().await?;
        Ok(gone)
    }

    async fn eval_run_put(&self, r: &memhouse_core::eval::EvalRun) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO mh_eval_run (id, tenant, suite, suite_hash, policy_version, trigger, run, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
            .bind(r.id)
            .bind(&r.tenant)
            .bind(&r.suite)
            .bind(&r.suite_hash)
            .bind(&r.policy_version)
            .bind(r.trigger.as_str())
            .bind(serde_json::to_value(r)?)
            .bind(r.created_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn eval_reference(&self, tenant: &str, suite: &str, suite_hash: &str, scoring: u32) -> anyhow::Result<Option<memhouse_core::eval::EvalRun>> {
        let row = sqlx::query(
            "SELECT run FROM mh_eval_run WHERE tenant = $1 AND suite = $2 AND suite_hash = $3 AND (run ->> 'gate_passed') IS DISTINCT FROM 'false' \
             AND coalesce((run -> 'fingerprint' ->> 'scoring')::bigint, 0) = $4 AND NOT starts_with(policy_version, $5) ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(tenant)
        .bind(suite)
        .bind(suite_hash)
        .bind(i64::from(scoring))
        // Not a replay under a policy merged from several layers (POL-06).
        .bind(memhouse_core::policy::LAYERED_PREFIX)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| Ok(serde_json::from_value(r.try_get("run")?)?)).transpose()
    }

    async fn eval_runs(&self, tenant: &str, suite: Option<&str>, limit: usize) -> anyhow::Result<Vec<memhouse_core::eval::EvalRun>> {
        let rows = sqlx::query("SELECT run FROM mh_eval_run WHERE tenant = $1 AND ($2::text IS NULL OR suite = $2) ORDER BY created_at DESC, id DESC LIMIT $3")
            .bind(tenant)
            .bind(suite)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(|r| Ok(serde_json::from_value(r.try_get("run")?)?)).collect()
    }

    async fn grant_put(&self, g: &Grant, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<()> {
        let kinds: Vec<&str> = g.kinds.iter().map(|k| k.as_str()).collect();
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO mh_grant (id, tenant, grantor, grantee, subjects, kinds, created_by, created_at, expires_at, revoked_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(g.id)
            .bind(&g.tenant)
            .bind(&g.grantor)
            .bind(&g.grantee)
            .bind(&g.subjects)
            .bind(&kinds)
            .bind(&g.created_by)
            .bind(g.created_at)
            .bind(g.expires_at)
            .bind(g.revoked_at)
            .execute(&mut *tx)
            .await?;
        self.audit_in(&mut tx, &g.tenant, audit).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn relationship_put(&self, r: &Relationship, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        // As every other write of the tenant: an erasure of the tenant waits for this one and
        // removes it, or this one comes after it.
        sqlx::query(governance::TENANT_ERASE_SHARED).bind(&r.tenant).execute(&mut *tx).await?;
        let changed = relationship_change(&mut tx, &r.tenant).await? + 1;
        sqlx::query(
            "INSERT INTO mh_relationship (id, tenant, source, relation, object, valid_from, valid_to, purpose, consent, created_by, created_at, ended_at, changed) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
        )
        .bind(r.id)
        .bind(&r.tenant)
        .bind(&r.source)
        .bind(&r.relation)
        .bind(&r.object)
        .bind(r.valid_from)
        .bind(r.valid_to)
        .bind(&r.purpose)
        .bind(&r.consent)
        .bind(&r.created_by)
        .bind(r.created_at)
        .bind(r.ended_at)
        .bind(changed)
        .execute(&mut *tx)
        .await?;
        let mut audit = audit.clone();
        audit.detail["changed"] = changed.into();
        self.audit_in(&mut tx, &r.tenant, &audit).await?;
        tx.commit().await?;
        Ok(changed as u64)
    }

    async fn relationships(&self, tenant: &str, f: &RelationshipFilter, ended: bool, cursor: Option<Uuid>, limit: usize) -> anyhow::Result<Vec<Relationship>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT * FROM mh_relationship WHERE {}{}{} ORDER BY id DESC LIMIT $8",
            relationship_match(f),
            if ended { "" } else { " AND ended_at IS NULL" },
            if cursor.is_some() { " AND id < $7" } else { "" }
        )))
        .bind(tenant)
        .bind(f.id)
        .bind(&f.source)
        .bind(&f.relation)
        .bind(&f.object)
        .bind(&f.consent)
        .bind(cursor)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(relationship).collect()
    }

    async fn relationships_end(&self, tenant: &str, f: &RelationshipFilter, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<RelationshipsEnded> {
        let mut tx = self.pool.begin().await?;
        let before = relationship_change(&mut tx, tenant).await?;
        let n = sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE mh_relationship SET ended_at = now(), changed = $7 WHERE {} AND ended_at IS NULL", relationship_match(f))))
            .bind(tenant)
            .bind(f.id)
            .bind(&f.source)
            .bind(&f.relation)
            .bind(&f.object)
            .bind(&f.consent)
            .bind(before + 1)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Ok(RelationshipsEnded { ended: 0, changed: before as u64 });
        }
        let mut audit = audit.clone();
        audit.detail["ended"] = n.into();
        audit.detail["changed"] = (before + 1).into();
        self.audit_in(&mut tx, tenant, &audit).await?;
        tx.commit().await?;
        Ok(RelationshipsEnded { ended: n, changed: before as u64 + 1 })
    }

    async fn relationships_reaching(&self, tenant: &str, principal: &str, subject: &str, at: DateTime<Utc>) -> anyhow::Result<Vec<Relationship>> {
        let rows = sqlx::query(
            // `OFFSET 0` keeps every look a lookup by name in an index, also while the table has no
            // statistics yet: a join was planned as a read of all the tenant's relationships.
            "WITH RECURSIVE held(name, depth) AS ( \
               SELECT $2::text, 0 UNION \
               SELECT m.object, h.depth + 1 FROM held h CROSS JOIN LATERAL ( \
                 SELECT r.object FROM mh_relationship r WHERE r.tenant = $1 AND r.source = h.name AND r.relation = $5 \
                   AND r.ended_at IS NULL AND r.valid_from <= $4 AND (r.valid_to IS NULL OR r.valid_to > $4) OFFSET 0) m WHERE h.depth < $6), \
             groups AS MATERIALIZED (SELECT DISTINCT name FROM held) \
             SELECT m.* FROM groups g CROSS JOIN LATERAL ( \
               SELECT r.* FROM mh_relationship r WHERE r.tenant = $1 AND r.source = g.name AND r.relation = $5 \
                 AND r.ended_at IS NULL AND r.valid_from <= $4 AND (r.valid_to IS NULL OR r.valid_to > $4) OFFSET 0) m \
             UNION ALL \
             SELECT m.* FROM groups g CROSS JOIN LATERAL ( \
               SELECT r.* FROM mh_relationship r WHERE r.tenant = $1 AND r.source = g.name AND r.object = $3 AND r.relation <> $5 \
                 AND r.ended_at IS NULL AND r.valid_from <= $4 AND (r.valid_to IS NULL OR r.valid_to > $4) OFFSET 0) m",
        )
        .bind(tenant)
        .bind(principal)
        .bind(subject)
        .bind(at)
        .bind(MEMBER)
        .bind(MAX_MEMBERSHIPS as i32)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(relationship).collect()
    }

    async fn relationships_changed(&self, tenant: &str) -> anyhow::Result<u64> {
        let n: i64 = sqlx::query_scalar(RELATIONSHIP_CHANGE).bind(tenant).fetch_one(&self.pool).await?;
        Ok(n as u64)
    }

    async fn promotion_merge(
        &self,
        tenant: &str,
        id: Uuid,
        sources: &[Uuid],
        kinds: &[String],
        labels: &[String],
        audit: &memhouse_core::intake::AuditEntry,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        // The subject's lock first, then the record's row: the order a deletion takes them in.
        let Some(subject): Option<String> =
            sqlx::query_scalar("SELECT subject FROM mh_memory WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&mut *tx).await?
        else {
            return Ok(false);
        };
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(&subject).execute(&mut *tx).await?;
        // As for a new promotion: the sources are locked, so a `forget` of one waits and then
        // finds this record through the link added here. All of them, those it names already in either
        // link too (the trigger on the update locks the same), and before the record's own row: the
        // order in which an erasure of one of them takes the locks.
        let before: Vec<Uuid> = sqlx::query_scalar(
            "SELECT l.id FROM mh_memory m CROSS JOIN LATERAL (SELECT mh_memory_links(m.metadata -> 'promoted_from') UNION SELECT mh_memory_links(m.metadata -> 'source_ids')) AS l(id) \
              WHERE m.tenant = $1 AND m.id = $2",
        )
        .bind(tenant)
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let locked: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM mh_memory WHERE tenant = $1 AND id = ANY($2) ORDER BY id FOR SHARE")
            .bind(tenant)
            .bind(before.iter().chain(sources).copied().collect::<Vec<_>>())
            .fetch_all(&mut *tx)
            .await?;
        anyhow::ensure!(sources.iter().all(|s| locked.contains(s)), "a source of a promotion was deleted while it was being written");
        // It must (still) be a promotion.
        let row: Option<(serde_json::Value, Vec<String>)> =
            sqlx::query_as("SELECT metadata, labels FROM mh_memory WHERE tenant = $1 AND id = $2 FOR UPDATE").bind(tenant).bind(id).fetch_optional(&mut *tx).await?;
        let Some((mut metadata, mut all_labels)) = row.filter(|(m, _)| m.get("promoted_from").is_some_and(|f| f.is_array())) else { return Ok(false) };
        // Sources and their kinds are parallel lists: merged as pairs, a source once.
        let strings = |v: Option<&serde_json::Value>| -> Vec<String> { v.and_then(|a| a.as_array()).into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect() };
        let mut from = strings(metadata.get("promoted_from"));
        let mut from_kinds = strings(metadata.get("promoted_from_kinds"));
        from_kinds.resize(from.len(), String::new());
        for (i, source) in sources.iter().enumerate() {
            let source = source.to_string();
            if !from.contains(&source) {
                from.push(source);
                from_kinds.push(kinds.get(i).cloned().unwrap_or_default());
            }
        }
        metadata["promoted_from"] = serde_json::json!(from);
        metadata["promoted_from_kinds"] = serde_json::json!(from_kinds);
        all_labels.extend(labels.iter().cloned());
        all_labels.sort();
        all_labels.dedup();
        sqlx::query("UPDATE mh_memory SET metadata = $3, labels = $4, updated_at = greatest(now(), created_at) WHERE tenant = $1 AND id = $2")
            .bind(tenant)
            .bind(id)
            .bind(&metadata)
            .bind(&all_labels)
            .execute(&mut *tx)
            .await?;
        self.audit_in(&mut tx, tenant, audit).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn grants(&self, tenant: &str, grantee: Option<&str>) -> anyhow::Result<Vec<Grant>> {
        let rows = sqlx::query(
            "SELECT id, tenant, grantor, grantee, subjects, kinds, created_by, created_at, expires_at, revoked_at FROM mh_grant \
             WHERE tenant = $1 AND ($2::text IS NULL OR (grantee = $2 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()))) \
             ORDER BY created_at DESC, id DESC LIMIT CASE WHEN $2::text IS NULL THEN 1000 END",
        )
        .bind(tenant)
        .bind(grantee)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                let kinds: Vec<String> = r.try_get("kinds")?;
                Ok(Grant {
                    id: r.try_get("id")?,
                    tenant: r.try_get("tenant")?,
                    grantor: r.try_get("grantor")?,
                    grantee: r.try_get("grantee")?,
                    subjects: r.try_get("subjects")?,
                    kinds: kinds.iter().filter_map(|k| MemoryKind::parse(k)).collect(),
                    created_by: r.try_get("created_by")?,
                    created_at: r.try_get("created_at")?,
                    expires_at: r.try_get("expires_at")?,
                    revoked_at: r.try_get("revoked_at")?,
                })
            })
            .collect()
    }

    async fn grant_revoke(&self, tenant: &str, id: Uuid, audit: &memhouse_core::intake::AuditEntry) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let n = sqlx::query("UPDATE mh_grant SET revoked_at = now() WHERE tenant = $1 AND id = $2 AND revoked_at IS NULL")
            .bind(tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Ok(false);
        }
        self.audit_in(&mut tx, tenant, audit).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn expire_due(&self, tenant: &str) -> anyhow::Result<u64> {
        let from: Vec<&str> = MemoryStatus::sources_of(MemoryStatus::Expired).iter().map(|s| s.as_str()).collect();
        Ok(sqlx::query("UPDATE mh_memory SET status = 'expired', updated_at = greatest(now(), created_at) WHERE tenant = $1 AND expires_at <= now() AND status = ANY($2)")
            .bind(tenant)
            .bind(&from)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    async fn structured_query(&self, tenant: &str, subject: &str, record_type: &str, attrs: &serde_json::Value) -> anyhow::Result<Vec<(Uuid, serde_json::Value)>> {
        Ok(sqlx::query_as(
            "SELECT s.memory_id, s.attrs FROM mh_structured s JOIN mh_memory m ON m.id = s.memory_id \
             WHERE s.tenant = $1 AND s.subject = $2 AND s.record_type = $3 AND s.attrs @> $4 AND m.status = 'committed' ORDER BY s.memory_id",
        )
        .bind(tenant)
        .bind(subject)
        .bind(record_type)
        .bind(attrs)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn stale_code_refs(&self, tenant: &str, subject: &str, path: &str, blob_hash: &str) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(
            "SELECT c.memory_id FROM mh_code_ref c JOIN mh_memory m ON m.id = c.memory_id \
             WHERE c.tenant = $1 AND c.subject = $2 AND c.path = $3 AND c.blob_hash <> $4 AND m.status = 'committed' ORDER BY c.memory_id",
        )
        .bind(tenant)
        .bind(subject)
        .bind(path)
        .bind(blob_hash)
        .fetch_all(&self.pool)
        .await?)
    }

    #[tracing::instrument(name = "db.code_refs_observe", skip_all, fields(db.system = "postgresql", db.operation = "UPDATE", files = files.len()))]
    async fn code_refs_observe(
        &self,
        tenant: &str,
        subject: &str,
        files: &[FileState],
        at: DateTime<Utc>,
        audit: &memhouse_core::traits::ObservationAudit<'_>,
    ) -> anyhow::Result<Vec<RefChange>> {
        let paths = memhouse_core::staleness::paths_of(files);
        if paths.is_empty() {
            return Ok(vec![]);
        }
        let mut tx = self.pool.begin().await?;
        // One observation of a subject at a time, and never during the insert of a revision
        // that carries references (`apply_intake` takes the same lock): that insert reads
        // the predecessor's references, and an observation between its read and its commit
        // would see neither the predecessor (superseded) nor the successor (not yet there).
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(subject).execute(&mut *tx).await?;
        // The records first, in id order, each statement on its own snapshot: a second
        // observation of a record waits here, and then reads the references the first one
        // committed. Taken after the references, the record lock would come too late: the
        // aggregate that sets `stale_since` would run on a snapshot from before the other
        // observation's commit and write over its result.
        let before: std::collections::HashMap<Uuid, bool> = sqlx::query_as::<_, (Uuid, Option<DateTime<Utc>>)>(
            "SELECT m.id, m.stale_since FROM mh_memory m \
             WHERE m.tenant = $1 AND m.subject = $2 AND m.status IN ('committed', 'candidate') \
               AND EXISTS (SELECT 1 FROM mh_code_ref c WHERE c.memory_id = m.id AND c.path = ANY($3)) \
             ORDER BY m.id FOR UPDATE OF m",
        )
        .bind(tenant)
        .bind(subject)
        .bind(&paths)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(id, since)| (id, since.is_some()))
        .collect();
        let locked: Vec<Uuid> = before.keys().copied().collect();
        let rows: Vec<memhouse_core::staleness::RefRow> = sqlx::query(
            "SELECT c.memory_id, c.path, c.blob_hash, c.stale_since, c.seen_hash FROM mh_code_ref c \
             WHERE c.memory_id = ANY($1) AND c.path = ANY($2) ORDER BY c.memory_id, c.path FOR UPDATE OF c",
        )
        .bind(&locked)
        .bind(&paths)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|r| Ok(memhouse_core::staleness::RefRow { id: r.try_get("memory_id")?, code: row_to_code_ref(r)? }))
        .collect::<anyhow::Result<_>>()?;
        let updates = memhouse_core::staleness::plan(&rows, files, at);
        if updates.is_empty() {
            return Ok(vec![]);
        }
        // A row whose path changes is removed and written again, after every removal: moved
        // in place, `a` to `b` would meet the row of `b` that the same batch moves to `c`.
        for u in updates.iter().filter(|u| u.now.as_ref().is_none_or(|c| c.path != u.path)) {
            sqlx::query("DELETE FROM mh_code_ref WHERE memory_id = $1 AND path = $2").bind(u.id).bind(&u.path).execute(&mut *tx).await?;
        }
        for u in &updates {
            let Some(c) = &u.now else { continue };
            if c.path == u.path {
                sqlx::query("UPDATE mh_code_ref SET stale_since = $3, seen_hash = $4 WHERE memory_id = $1 AND path = $2")
                    .bind(u.id)
                    .bind(&u.path)
                    .bind(c.stale_since)
                    .bind(&c.seen_hash)
                    .execute(&mut *tx)
                    .await?;
            } else {
                sqlx::query("INSERT INTO mh_code_ref (memory_id, tenant, subject, path, blob_hash, stale_since, seen_hash) VALUES ($1, $2, $3, $4, $5, $6, $7)")
                    .bind(u.id)
                    .bind(tenant)
                    .bind(subject)
                    .bind(&c.path)
                    .bind(&c.blob_hash)
                    .bind(c.stale_since)
                    .bind(&c.seen_hash)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let mut ids: Vec<Uuid> = updates.iter().map(|u| u.id).collect();
        ids.sort();
        ids.dedup();
        let stale: std::collections::HashMap<Uuid, Option<DateTime<Utc>>> = sqlx::query_as(RESTALE_SQL).bind(tenant).bind(&ids).fetch_all(&mut *tx).await?.into_iter().collect();
        let changes: Vec<RefChange> = updates
            .into_iter()
            .filter_map(|u| u.change)
            .map(|mut c| {
                c.stale = stale.get(&c.id).is_some_and(|s| s.is_some());
                c.was_stale = before.get(&c.id).copied().unwrap_or(false);
                c
            })
            .collect();
        // With the changes, or not at all: a change without its audit event could not be
        // audited later, since a repeated observation finds nothing left to change.
        for entry in audit(&changes) {
            self.audit_in(&mut tx, tenant, &entry).await?;
        }
        tx.commit().await?;
        Ok(changes)
    }

    async fn code_refs_at(&self, tenant: &str, subject: &str, paths: &[String]) -> anyhow::Result<Vec<(Uuid, CodeRef)>> {
        sqlx::query(
            "SELECT c.memory_id, c.path, c.blob_hash, c.stale_since, c.seen_hash FROM mh_code_ref c \
             WHERE c.tenant = $1 AND c.subject = $2 AND c.path = ANY($3) ORDER BY c.memory_id, c.path",
        )
        .bind(tenant)
        .bind(subject)
        .bind(paths)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| Ok((r.try_get("memory_id")?, row_to_code_ref(r)?)))
        .collect()
    }

    #[tracing::instrument(name = "db.code_refs_revalidate", skip_all, fields(db.system = "postgresql", db.operation = "UPDATE"))]
    async fn code_refs_revalidate(
        &self,
        tenant: &str,
        id: Uuid,
        refs: Option<&[CodeRef]>,
        audit: &memhouse_core::traits::RevalidationAudit<'_>,
    ) -> anyhow::Result<Option<Vec<CodeRef>>> {
        const REFS: &str = "SELECT c.path, c.blob_hash, c.stale_since, c.seen_hash FROM mh_code_ref c JOIN mh_memory m ON m.id = c.memory_id \
             WHERE m.tenant = $1 AND c.memory_id = $2 ORDER BY c.path";
        let mut tx = self.pool.begin().await?;
        let Some(status) =
            sqlx::query_scalar::<_, String>("SELECT status FROM mh_memory WHERE tenant = $1 AND id = $2 FOR UPDATE").bind(tenant).bind(id).fetch_optional(&mut *tx).await?
        else {
            return Ok(None);
        };
        // Under the lock: a record superseded since the caller read it is not revalidated.
        memhouse_core::staleness::revalidated_status(id, &status)?;
        let stored: Vec<CodeRef> = sqlx::query(REFS).bind(tenant).bind(id).fetch_all(&mut *tx).await?.iter().map(row_to_code_ref).collect::<anyhow::Result<_>>()?;
        let written = memhouse_core::staleness::revalidated(&stored, refs)?;
        for c in &written {
            // Not stale, except where the file was seen with another hash than the one
            // confirmed (`staleness::revalidated`).
            sqlx::query("UPDATE mh_code_ref SET blob_hash = $3, stale_since = $4, seen_hash = $5 WHERE memory_id = $1 AND path = $2")
                .bind(id)
                .bind(&c.path)
                .bind(&c.blob_hash)
                .bind(c.stale_since)
                .bind(&c.seen_hash)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(RESTALE_SQL).bind(tenant).bind(vec![id]).execute(&mut *tx).await?;
        let after: Vec<CodeRef> = sqlx::query(REFS).bind(tenant).bind(id).fetch_all(&mut *tx).await?.iter().map(row_to_code_ref).collect::<anyhow::Result<_>>()?;
        // The event says what this transaction read and wrote, and is written with it.
        for entry in audit(&stored, &written, &after) {
            self.audit_in(&mut tx, tenant, &entry).await?;
        }
        tx.commit().await?;
        Ok(Some(after))
    }

    async fn embedding_identity(&self) -> anyhow::Result<(Option<EmbeddingIdentity>, Option<EmbeddingIdentity>)> {
        Ok((self.identity_of("").await?, self.identity_of("reembed_target_").await?))
    }

    async fn current_embedder(&self) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT value FROM mh_meta WHERE key = 'embedder'").fetch_optional(&self.pool).await?)
    }

    async fn reembed_estimate(&self) -> anyhow::Result<ReembedEstimate> {
        let (records, second_vectors, characters): (i64, i64, i64) =
            sqlx::query_as("SELECT count(*), count(alt_hash), coalesce(sum(length(content)), 0)::bigint FROM mh_memory WHERE embedding IS NOT NULL").fetch_one(&self.pool).await?;
        let done: i64 = if self.has_next_columns().await? && self.meta("reembed_target_embedder").await?.is_some() {
            sqlx::query_scalar("SELECT count(*) FROM mh_memory WHERE embedding IS NOT NULL AND embedding_next IS NOT NULL").fetch_one(&self.pool).await?
        } else {
            0
        };
        Ok(ReembedEstimate { records: records as u64, second_vectors: second_vectors as u64, characters: characters as u64, done: done as u64 })
    }

    async fn reembed_begin(&self, target: &EmbeddingIdentity) -> anyhow::Result<()> {
        let version: u32 = self.meta("schema_version").await?.unwrap_or_default().parse().unwrap_or(0);
        anyhow::ensure!(
            version == SCHEMA_VERSION,
            "the database is at schema version {version}; start MemHouse once with the previous [embedding] settings to upgrade it to {SCHEMA_VERSION}, then re-embed"
        );
        match self.identity_of("reembed_target_").await? {
            Some(t) if t == *target => return Ok(()),
            Some(t) => anyhow::bail!("an unfinished re-embedding to {t} exists; abort it first"),
            None => {}
        }
        let mut tx = self.alone().await?;
        // Leftovers of a run that crashed before recording its target.
        sqlx::query(sqlx::AssertSqlSafe(drop_next_columns())).execute(&mut *tx).await?;
        let dim = target.dim;
        sqlx::query(trusted_sql!(
            "ALTER TABLE mh_memory ADD COLUMN embedding_next vector({dim}), ADD COLUMN embedding_alt_next vector({dim}), \
             ADD COLUMN alt_hash_next text, ADD COLUMN embedder_next text, ADD COLUMN embedder_config_next text"
        ))
        .execute(&mut *tx)
        .await?;
        for (k, v) in [
            ("reembed_target_embedder", target.embedder.clone()),
            ("reembed_target_embedding_dim", dim.to_string()),
            ("reembed_target_passage_prefix", target.passage_prefix.clone()),
        ] {
            sqlx::query("INSERT INTO mh_meta(key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value").bind(k).bind(v).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn reembed_pending(&self, after: Option<Uuid>, limit: usize) -> anyhow::Result<Vec<ReembedRow>> {
        let rows = sqlx::query(
            "SELECT id, content, metadata -> 'vector_chars' AS vector_chars, alt_hash \
             FROM mh_memory WHERE embedding IS NOT NULL AND embedding_next IS NULL \
             AND ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2",
        )
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                // The text a vector is made from: for a round with a long reply its first
                // part, cut by the function every other path cuts it with
                // (`engine::vector_part`), whatever `vector_chars` an import brought.
                let content: String = r.try_get("content")?;
                let metadata = serde_json::json!({ "vector_chars": r.try_get::<Option<serde_json::Value>, _>("vector_chars")? });
                let part = memhouse_core::engine::vector_part(&content, &metadata).to_string();
                Ok(ReembedRow { id: r.try_get("id")?, content: part, alt_hash: r.try_get("alt_hash")? })
            })
            .collect()
    }

    async fn reembed_write(&self, target: &EmbeddingIdentity, rows: &[ReembedVectors]) -> anyhow::Result<()> {
        if rows.iter().any(|r| r.embedding.len() != target.dim || r.alt.as_ref().is_some_and(|(_, v)| v.len() != target.dim)) {
            anyhow::bail!("re-embedding produced vectors that are not {}-dimensional", target.dim);
        }
        let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
        let emb: Vec<String> = rows.iter().map(|r| vec_literal(&r.embedding)).collect();
        let alt: Vec<Option<String>> = rows.iter().map(|r| r.alt.as_ref().map(|(_, v)| vec_literal(v))).collect();
        let hash: Vec<Option<String>> = rows.iter().map(|r| r.alt.as_ref().map(|(h, _)| h.clone())).collect();
        sqlx::query(
            "UPDATE mh_memory m SET embedding_next = u.e::vector, embedding_alt_next = u.a::vector, alt_hash_next = u.h, embedder_next = $5, embedder_config_next = $6 \
             FROM unnest($1::uuid[], $2::text[], $3::text[], $4::text[]) AS u(id, e, a, h) WHERE m.id = u.id",
        )
        .bind(&ids)
        .bind(&emb)
        .bind(&alt)
        .bind(&hash)
        .bind(&target.embedder)
        .bind(target.config_hash())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn reembed_cutover(&self, target: &EmbeddingIdentity, terms: &memhouse_core::reembed::SwitchTerms) -> anyhow::Result<Option<u64>> {
        for wait in lock_waits() {
            match self.try_cutover(target, terms).await? {
                Cutover::Done => return Ok(None),
                Cutover::Pending(n) => return Ok(Some(n)),
                Cutover::Busy => tokio::time::sleep(wait).await,
            }
        }
        Err(kept_busy())
    }

    async fn adopt(&self, to: &EmbeddingIdentity) -> anyhow::Result<()> {
        let held = self.identity_of("").await?;
        anyhow::ensure!(held.as_ref() == Some(to), "this database's memories are embedded with {}, not {to}", held.map(|h| h.to_string()).unwrap_or_else(|| "no model".into()));
        // `migrate` never ran on this connection: what it reads of the schema is read here, or
        // episodic records would miss their month's partition (TR-DB-04).
        self.partitioned.store(self.memory_is_partitioned().await?, std::sync::atomic::Ordering::Relaxed);
        *self.embedder.lock().unwrap() = Some(to.embedder.clone());
        *self.embedder_config.lock().unwrap() = Some(to.config_hash());
        Ok(())
    }

    async fn reembed_abort(&self) -> anyhow::Result<bool> {
        let mut tx = self.alone().await?;
        sqlx::query(sqlx::AssertSqlSafe(drop_next_columns())).execute(&mut *tx).await?;
        let removed = sqlx::query("DELETE FROM mh_meta WHERE key LIKE 'reembed_target_%'").execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(removed > 0)
    }

    async fn export_vectors(&self, tenant: &str, ids: &[Uuid]) -> anyhow::Result<Vec<memhouse_core::migrate::RecordVectors>> {
        self.vectors_of(tenant, ids).await
    }

    async fn migration_summary(&self) -> anyhow::Result<memhouse_core::migrate::Summary> {
        self.summary().await
    }

    async fn migration_dump(&self, table: &str, after: Option<&serde_json::Value>, limit: usize) -> anyhow::Result<Vec<serde_json::Value>> {
        self.dump(table, after, limit).await
    }

    async fn migration_load(&self, table: &str, rows: &[serde_json::Value]) -> anyhow::Result<u64> {
        self.load(table, rows).await
    }

    async fn migration_loaded(&self) -> anyhow::Result<()> {
        // Autovacuum would get to it in its own time; the verification and the server's first
        // recalls come before that.
        sqlx::raw_sql("ANALYZE").execute(&self.pool).await?;
        Ok(())
    }

    async fn migration_marker(&self) -> anyhow::Result<Option<serde_json::Value>> {
        self.marker().await
    }

    async fn set_migration_marker(&self, marker: &serde_json::Value) -> anyhow::Result<()> {
        self.set_marker(marker).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_given_twice_in_a_batch_is_written_once() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        // The first of each id, in order; untouched where a key over every row does the work.
        assert_eq!(first_of_each([(a, "jan"), (b, "jan"), (a, "feb")].into_iter(), |i| i.0, true), vec![(a, "jan"), (b, "jan")]);
        assert_eq!(first_of_each([(a, "jan"), (a, "feb")].into_iter(), |i| i.0, false).len(), 2);
    }

    #[test]
    fn urls_are_printed_without_credentials() {
        assert_eq!(redact_url("postgres://h/db?p%61ssword=s3cret&sslmode=require"), "postgres://h/db?p%61ssword=***&sslmode=require"); // secret-scan: allow (fake fixture)
        assert_eq!(redact_url("postgres://memhouse:s3cret@db.internal:5432/memhouse"), "postgres://***@db.internal:5432/memhouse"); // secret-scan: allow (fake fixture)
        assert_eq!(
            redact_url("postgres://db.internal/memhouse?sslmode=require&password=s3cret&sslpassword=k3y"),
            "postgres://db.internal/memhouse?sslmode=require&password=***&sslpassword=***"
        );
        assert_eq!(redact_url("postgres://u:p@ss@h/db?application_name=x"), "postgres://***@h/db?application_name=x"); // secret-scan: allow (fake fixture)
                                                                                                                       // An `@` after the authority is no separator: the host stays, and no part of a password does.
        assert_eq!(redact_url("postgres://h/db?password=p@ss"), "postgres://h/db?password=***"); // secret-scan: allow (fake fixture)
        assert_eq!(redact_url("postgres://u:pw@h:5433/db?application_name=x@y"), "postgres://***@h:5433/db?application_name=x@y"); // secret-scan: allow (fake fixture)
        assert_eq!(redact_url("postgres://u:pw@h/d@b#frag@ment"), "postgres://***@h/d@b#frag@ment"); // secret-scan: allow (fake fixture)
        assert_eq!(redact_url("postgres://u:pw@h"), "postgres://***@h"); // secret-scan: allow (fake fixture)
        assert_eq!(redact_url("sqlite:/var/lib/memhouse.db"), "sqlite:/var/lib/memhouse.db");
    }

    #[test]
    fn a_vector_is_read_from_its_wire_form_exactly() {
        let values = [0.25f32, -1.5, f32::MIN_POSITIVE, 3.0e-9];
        let mut wire = vec![0, 4, 0, 0];
        wire.extend(values.iter().flat_map(|x| x.to_be_bytes()));
        assert_eq!(vector_from_wire(&wire).unwrap(), values);
        assert_eq!(vector_from_wire(&[0, 0, 0, 0]).unwrap(), Vec::<f32>::new());
        // A length that does not match the dimension is an error, not a shorter vector.
        assert!(vector_from_wire(&wire[..wire.len() - 1]).is_err());
        assert!(vector_from_wire(&[0, 4]).is_err());
    }

    /// G38: the returned rows are fetched by id alone, and the subject filter stays on them.
    #[test]
    fn the_top_rows_are_fetched_by_primary_key_inside_the_subject() {
        for sql in
            [search_sql(Variant::default(), &[]), search_sql_with(false, Variant::default(), &[]), multi_search_sql(&[Variant { vectors: true, ..Default::default() }; 2], &[])]
        {
            let fetches: Vec<&str> = sql.match_indices("FROM mh_memory x WHERE ").map(|(i, _)| sql[i..].lines().next().unwrap()).collect();
            assert!(!fetches.is_empty());
            for f in fetches {
                assert!(f.starts_with("FROM mh_memory x WHERE x.id = f.id OFFSET 0) y WHERE y.tenant = $"), "{f}");
                assert!(f.contains(" AND y.subject = $"), "{f}");
            }
        }
    }

    #[test]
    fn or_query_is_safe() {
        assert_eq!(or_query("What's my dog's name? (it's & | !)"), "dog | it | my | name | what");
        assert_eq!(or_query("!!!"), "");
    }
}
