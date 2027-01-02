// SPDX-License-Identifier: Apache-2.0
//! Governance II on Postgres (G22, schema v12): legal holds, the deletion workflow's requests,
//! durable job runs, retention by rule with partition-drop for monthly episodic partitions
//! (TR-DB-04), row-level security as a second line (TR-DB-03), the audit head and the deletion
//! ledger as it is exported and re-applied (TR-WF-03).
//!
//! Statements are built from this file's constants, column names of `ScopeLevel::column` and
//! numbers; every value from a caller is bound.

use crate::{PgStore, SUBJECT_LOCK_SQL};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use memhouse_core::consolidation::ledger_effect;
use memhouse_core::engine::{content_hash, cut_vector_part};
use memhouse_core::governance::{
    AuditHead, Canary, CanaryReport, DeletionRequest, DeletionStatus, DeletionStep, Erase, Erasure, JobRun, LedgerEntry, LegalHold, PendingErasure, PurgeAge, PurgeOutcome,
    PurgeSpec, Reapplied, ScopeMatch, HELD_SQL, HOLDS_OF_SQL,
};
use memhouse_core::governance::{CountRow, KeptRow, RequestRow, RequestRowWhen, LEDGER_COUNT, LEDGER_KEPT, LEDGER_REQUEST};
use memhouse_core::intake::AuditEntry;
use memhouse_core::types::*;
use sqlx::{PgConnection, Row};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

/// Schema v12 (G22). Expand-only: three new tables and one nullable column on `mh_memory`;
/// nothing a version 11 build reads is changed (it still refuses to open the upgraded
/// database, by its stored version). `epart` is the month of an episodic
/// record, set by this build only on a database whose memory table is partitioned by it.
pub(crate) const SCHEMA_V12_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_legal_hold (
  id          uuid PRIMARY KEY,
  tenant      text NOT NULL,
  target_kind text NOT NULL CHECK (target_kind IN ('subject', 'user', 'agent', 'source', 'org', 'team', 'session', 'tenant')),
  target      text NOT NULL,
  reason      text NOT NULL,
  placed_by   text NOT NULL,
  placed_at   timestamptz NOT NULL,
  released_by text,
  released_at timestamptz
);
CREATE INDEX IF NOT EXISTS mh_legal_hold_active_idx ON mh_legal_hold (tenant) WHERE released_at IS NULL;

-- The deletion workflow (TR-WF-01): one row per forget, from the request to its certificate.
-- Identifiers, counts and hashes only.
CREATE TABLE IF NOT EXISTS mh_deletion_request (
  id           uuid PRIMARY KEY,
  tenant       text NOT NULL,
  scope        text NOT NULL,
  value        text NOT NULL,
  actor        text NOT NULL,
  requested_at timestamptz NOT NULL,
  status       text NOT NULL CHECK (status IN ('running', 'held', 'completed')),
  completed_at timestamptz,
  deleted      bigint NOT NULL DEFAULT 0,
  held         bigint NOT NULL DEFAULT 0,
  executions   int NOT NULL DEFAULT 0,
  canaries     jsonb NOT NULL DEFAULT '[]',
  certificate  jsonb
);
CREATE INDEX IF NOT EXISTS mh_deletion_request_open_idx ON mh_deletion_request (tenant, status) WHERE status <> 'completed';
CREATE INDEX IF NOT EXISTS mh_deletion_request_tenant_idx ON mh_deletion_request (tenant, requested_at DESC);

-- Durable job runs (TR-WF-02): at most one unfinished run per tenant and job.
CREATE TABLE IF NOT EXISTS mh_job_run (
  id          uuid PRIMARY KEY,
  tenant      text NOT NULL,
  job         text NOT NULL,
  state       jsonb NOT NULL DEFAULT '{}',
  started_at  timestamptz NOT NULL DEFAULT now(),
  updated_at  timestamptz NOT NULL DEFAULT now(),
  finished_at timestamptz
);
CREATE UNIQUE INDEX IF NOT EXISTS mh_job_run_open_idx ON mh_job_run (tenant, job) WHERE finished_at IS NULL;

ALTER TABLE mh_memory ADD COLUMN IF NOT EXISTS epart date;
"#;

/// The row triggers of the memory table. Run again after the table is converted to a
/// partitioned one: a trigger of the parent is cloned onto every partition.
const MEMORY_TRIGGERS_DDL: &str = r#"
CREATE OR REPLACE TRIGGER mh_memory_embedder_guard BEFORE INSERT ON mh_memory FOR EACH ROW EXECUTE FUNCTION mh_memory_embedder_guard();
CREATE OR REPLACE TRIGGER mh_memory_tsv_lang BEFORE INSERT OR UPDATE OF content, ts_config ON mh_memory
  FOR EACH ROW WHEN (NEW.ts_config IS NOT NULL) EXECUTE FUNCTION mh_memory_tsv_lang();
-- A partitioned table has no key other tables can reference, so what the foreign keys with
-- ON DELETE CASCADE did is done here: a record's structured form, code references and links
-- go with it.
CREATE OR REPLACE FUNCTION mh_memory_children() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  DELETE FROM mh_structured WHERE memory_id = OLD.id;
  DELETE FROM mh_code_ref WHERE memory_id = OLD.id;
  DELETE FROM mh_link WHERE memory_id = OLD.id;
  RETURN OLD;
END $$;
CREATE OR REPLACE TRIGGER mh_memory_children AFTER DELETE ON mh_memory FOR EACH ROW EXECUTE FUNCTION mh_memory_children();
"#;

/// Convert the plain memory table into one partitioned by `epart` (TR-DB-04), in place: the
/// table as it is becomes the partition of rows without a month (every record written so far,
/// and every record that is not episodic), so no row is moved or rewritten. Episodic records
/// written from now on go to a partition of their month.
const PARTITION_DDL: &str = r#"
DO $$
DECLARE r record; d text; defs text[] := '{}';
BEGIN
  LOCK TABLE mh_memory IN ACCESS EXCLUSIVE MODE;
  FOR r IN SELECT conrelid::regclass AS t, conname FROM pg_constraint WHERE confrelid = 'mh_memory'::regclass AND contype = 'f' LOOP
    EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', r.t, r.conname);
  END LOOP;
  FOR r IN SELECT c.relname AS name, pg_get_indexdef(i.indexrelid) AS def, i.indisprimary AS pk
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE i.indrelid = 'mh_memory'::regclass LOOP
    EXECUTE format('ALTER INDEX %I RENAME TO %I', r.name, replace(r.name, 'mh_memory_', 'mh_memory_rest_'));
    IF NOT r.pk THEN defs := defs || r.def; END IF;
  END LOOP;
  DROP TRIGGER IF EXISTS mh_memory_embedder_guard ON mh_memory;
  DROP TRIGGER IF EXISTS mh_memory_tsv_lang ON mh_memory;
  DROP TRIGGER IF EXISTS mh_memory_consolidation_ad ON mh_memory;
  DROP TRIGGER IF EXISTS mh_memory_consolidation_au ON mh_memory;
  DROP TRIGGER IF EXISTS mh_memory_pending_ad ON mh_memory;
  DROP TRIGGER IF EXISTS mh_memory_pending_ai ON mh_memory;
  DROP TRIGGER IF EXISTS mh_memory_pending_au ON mh_memory;
  ALTER TABLE mh_memory RENAME TO mh_memory_rest;
  -- Proves to ATTACH that every row belongs to the partition of rows without a month.
  ALTER TABLE mh_memory_rest ADD CONSTRAINT mh_memory_rest_epart CHECK (epart IS NULL);
  CREATE TABLE mh_memory (LIKE mh_memory_rest INCLUDING DEFAULTS INCLUDING GENERATED INCLUDING STORAGE) PARTITION BY LIST (epart);
  ALTER TABLE mh_memory ATTACH PARTITION mh_memory_rest FOR VALUES IN (NULL);
  -- The indexes again, on the parent: each takes the table's own index as its part.
  FOREACH d IN ARRAY defs LOOP
    EXECUTE d;
  END LOOP;
END $$;
"#;

/// Take erased rounds out of the extraction jobs no worker has claimed yet, so that the other
/// rounds gathered in them (`[enrich] gather_tokens`) are still read. Run before the statement that
/// removes the jobs which read, or are reading, one of `ids`; a job left with no round goes there.
async fn spare_waiting(tx: &mut sqlx::PgConnection, tenant: &str, ids: &[Uuid]) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE mh_enrich_job SET round_ids = ARRAY(SELECT r FROM unnest(round_ids) WITH ORDINALITY u(r, n) WHERE r <> ALL($2::uuid[]) ORDER BY n) \
         WHERE tenant = $1 AND round_ids && $2::uuid[] AND NOT round_ids <@ $2::uuid[] AND status = 'pending' AND attempts = 0 AND cache_key IS NULL",
    )
    .bind(tenant)
    .bind(ids)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// The tables row-level security covers (TR-DB-03): every table that holds memory content or
/// what is derived from it, by tenant and subject.
pub(crate) const RLS_TABLES: [&str; 9] = ["mh_memory", "mh_structured", "mh_code_ref", "mh_link", "mh_recall", "mh_intake", "mh_request_key", "mh_enrich_job", "mh_consolidation"];
/// Content-addressed caches: no tenant to key on, so only the service reads them.
pub(crate) const RLS_SERVICE_TABLES: [&str; 2] = ["mh_embed_cache", "mh_llm_cache"];

/// What a pooled connection is set to between uses: the service's own scope, in which the
/// statements' own tenant and subject filters are the only line.
pub(crate) const RLS_RESET_SQL: &str = "SELECT set_config('memhouse.scope', 'service', false), set_config('memhouse.tenant', '', false), set_config('memhouse.subject', '', false)";

/// The policy expression of a table with `tenant` and `subject` columns: a row is visible to a
/// session narrowed to its tenant (and, if the session names one, its subject), or to the
/// service scope, which only the role that owns the tables can take. Each setting is read in
/// a scalar subquery, so it is evaluated once per statement, not once per row, and the tenant
/// comparison can still use an index.
const RLS_USING: &str = "((tenant = (SELECT current_setting('memhouse.tenant', true)) \
       AND ((SELECT coalesce(current_setting('memhouse.subject', true), '')) = '' OR subject = (SELECT current_setting('memhouse.subject', true)))) \
     OR ((SELECT current_setting('memhouse.scope', true)) = 'service' AND (SELECT mh_rls_service())))";
const RLS_SERVICE_USING: &str = "((SELECT current_setting('memhouse.scope', true)) = 'service' AND (SELECT mh_rls_service()))";
/// Changed whenever the policies or `mh_rls_service` change: a database whose marker differs
/// has them installed again at the next start.
const RLS_VERSION: &str = "1";

/// Taken shared by every transaction that deletes with regard to legal holds, and exclusive
/// by the placement of a hold (`$1` is the tenant): a hold is either committed before a
/// deletion reads the holds, or placed after the deletion has committed, never in between.
/// Taken shared by a write of a recall explanation and exclusively by the last step of a
/// tenant erasure, which removes the tenant's explanations.
pub(crate) const TENANT_ERASE_SHARED: &str = "SELECT pg_advisory_xact_lock_shared(7270006, hashtext($1))";
pub(crate) const TENANT_ERASE_EXCLUSIVE: &str = "SELECT pg_advisory_xact_lock(7270006, hashtext($1))";
pub(crate) const HOLD_GUARD_SHARED: &str = "SELECT pg_advisory_xact_lock_shared(7270005, hashtext($1))";
const HOLD_GUARD_EXCLUSIVE: &str = "SELECT pg_advisory_xact_lock(7270005, hashtext($1))";

/// What `delete_in` removed.
pub(crate) struct Deleted {
    pub subject: String,
    /// The ids that went: the record, if it was still there, and its dependents.
    pub ids: Vec<Uuid>,
    /// A dependent stayed because a legal hold matches it, or one that was kept below an earlier record
    /// with this id was not followed: a replay re-applies what went record by record.
    pub kept_held: bool,
    /// How many of them count for the deletion request it was made for; 0 without one.
    pub counted: u64,
}

fn month_of(t: DateTime<Utc>) -> NaiveDate {
    NaiveDate::from_ymd_opt(t.year(), t.month(), 1).expect("the first of a month")
}

fn partition_name(month: NaiveDate) -> String {
    format!("mh_memory_e{:04}{:02}", month.year(), month.month())
}

/// The month a partition holds, from its name.
fn partition_month(name: &str) -> Option<NaiveDate> {
    let ym = name.strip_prefix("mh_memory_e")?;
    if ym.len() != 6 || !ym.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    NaiveDate::from_ymd_opt(ym[..4].parse().ok()?, ym[4..].parse().ok()?, 1)
}

fn next_month(m: NaiveDate) -> NaiveDate {
    if m.month() == 12 { NaiveDate::from_ymd_opt(m.year() + 1, 1, 1) } else { NaiveDate::from_ymd_opt(m.year(), m.month() + 1, 1) }.expect("the first of a month")
}

/// The rule of a purge as SQL over the alias `m`, with its values: `$1` is the tenant, `$2`
/// the kind, `$3` the days; scope values follow from `$4`.
fn purge_filter(spec: &PurgeSpec) -> (String, Vec<String>) {
    let mut sql = match spec.age {
        PurgeAge::OlderThanDays(_) => "m.created_at < now() - make_interval(days => $3)".to_string(),
        PurgeAge::Expired => "m.expires_at IS NOT NULL AND m.expires_at < now() AND $3 >= 0".to_string(),
    };
    let mut values = vec![];
    if let Some(ScopeMatch { level, value }) = &spec.scope {
        values.push(value.clone());
        sql.push_str(&format!(" AND m.{} = ${}", level.column(), values.len() + 3));
    }
    for ScopeMatch { level, value } in &spec.except {
        values.push(value.clone());
        sql.push_str(&format!(" AND (m.{col} IS NULL OR m.{col} <> ${n})", col = level.column(), n = values.len() + 3));
    }
    (sql, values)
}

/// The most days a rule's age is taken as: about 2,700 years, older than any record, and small
/// enough for the database's and this process's time arithmetic. A larger number means the
/// same thing (nothing is that old) and must not wrap into a cutoff in the future.
const MAX_AGE_DAYS: u32 = 1_000_000;

fn days_of(spec: &PurgeSpec) -> i32 {
    match spec.age {
        PurgeAge::OlderThanDays(d) => d.min(MAX_AGE_DAYS) as i32,
        PurgeAge::Expired => 0,
    }
}

fn hold_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<LegalHold> {
    Ok(LegalHold {
        id: r.try_get("id")?,
        tenant: r.try_get("tenant")?,
        target_kind: r.try_get("target_kind")?,
        target: r.try_get("target")?,
        reason: r.try_get("reason")?,
        placed_by: r.try_get("placed_by")?,
        placed_at: r.try_get("placed_at")?,
        released_by: r.try_get("released_by")?,
        released_at: r.try_get("released_at")?,
    })
}

fn deletion_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<DeletionRequest> {
    let scope: String = r.try_get("scope")?;
    let status: String = r.try_get("status")?;
    let certificate: Option<serde_json::Value> = r.try_get("certificate")?;
    Ok(DeletionRequest {
        id: r.try_get("id")?,
        tenant: r.try_get("tenant")?,
        scope: serde_json::from_value(serde_json::Value::String(scope))?,
        value: r.try_get("value")?,
        actor: r.try_get("actor")?,
        requested_at: r.try_get("requested_at")?,
        status: DeletionStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown deletion status '{status}' in the database"))?,
        completed_at: r.try_get("completed_at")?,
        deleted: r.try_get::<i64, _>("deleted")?.max(0) as u64,
        held: r.try_get::<i64, _>("held")?.max(0) as u64,
        executions: r.try_get::<i32, _>("executions")?.max(0) as u32,
        canaries: serde_json::from_value(r.try_get("canaries")?)?,
        certificate: certificate.map(serde_json::from_value).transpose()?,
    })
}

/// A process of an earlier version that still runs keeps writing the lists that `mh_deletion_kept`
/// replaces (`SCHEMA_V18_LISTS`). What it writes is taken into the table in its own transaction. It
/// follows the ids of its last list whatever has them by now, so an id of the list proves no more here than there: known
/// to be below the root is a record that names it, or another one erased in the same transaction (whose
/// ledger rows come after the list, so this runs when the transaction commits), and what was promoted from
/// such a one. Any other is `undecided`. The
/// list stays for that process to read, and the next start removes it. Installed once, and
/// before the lists are taken over, so that no list falls between the two.
pub(crate) const SCHEMA_V18_HANDOFF: &str = r#"
CREATE OR REPLACE FUNCTION mh_deletion_kept_list() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  of_tenant text := substr(NEW.key, 21, length(NEW.key) - 57);
  root uuid := right(NEW.key, 36)::uuid;
  scope_was text := coalesce(current_setting('memhouse.scope', true), '');
BEGIN
  PERFORM set_config('memhouse.scope', 'service', true);
  INSERT INTO mh_deletion_kept (tenant, root_id, memory_id, undecided)
    SELECT m.tenant, root, m.id,
           EXISTS (SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = m.tenant AND l.memory_id = m.id AND l.scope <> 'kept')
           OR NOT EXISTS (
             SELECT 1 FROM (SELECT mh_memory_links(m.metadata -> 'source_ids') UNION SELECT mh_memory_links(m.metadata -> 'promoted_from')) AS named(id)
              WHERE named.id = root
                 OR EXISTS (SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = m.tenant AND l.memory_id = named.id AND l.scope <> 'kept' AND l.xmin = pg_current_xact_id()::xid))
      FROM jsonb_array_elements_text(NEW.value::jsonb) AS t(id) JOIN mh_memory m ON m.id = t.id::uuid
     WHERE m.tenant = of_tenant
     FOR KEY SHARE OF m
    ON CONFLICT (root_id, memory_id) DO UPDATE SET undecided = false WHERE mh_deletion_kept.undecided AND NOT EXCLUDED.undecided;
  LOOP
    WITH RECURSIVE below(memory_id, undecided) AS (
      SELECT k.memory_id, k.undecided FROM mh_deletion_kept k WHERE k.tenant = of_tenant AND k.root_id = root
      UNION
      SELECT m.id, b.undecided FROM below b JOIN mh_memory m ON m.tenant = of_tenant AND m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? b.memory_id::text)
    INSERT INTO mh_deletion_kept (tenant, root_id, memory_id, undecided)
      SELECT of_tenant, root, m.id, b.undecided
        FROM (SELECT memory_id, bool_and(undecided) AS undecided FROM below GROUP BY memory_id) b JOIN mh_memory m ON m.tenant = of_tenant AND m.id = b.memory_id
       WHERE m.id <> root
      FOR KEY SHARE OF m
      ON CONFLICT (root_id, memory_id) DO UPDATE SET undecided = false WHERE mh_deletion_kept.undecided AND NOT EXCLUDED.undecided;
    EXIT WHEN NOT FOUND;
  END LOOP;
  PERFORM set_config('memhouse.scope', scope_was, true);
  RETURN NULL;
END $$;
DO $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'mh_meta'::regclass AND tgname = 'mh_deletion_kept_list') THEN
    CREATE CONSTRAINT TRIGGER mh_deletion_kept_list AFTER INSERT OR UPDATE ON mh_meta DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
      WHEN (left(NEW.key, 20) = 'state.deletion.kept.') EXECUTE FUNCTION mh_deletion_kept_list();
  END IF;
END $$;
"#;

/// Takes the lists over that earlier versions kept in `mh_meta`. In one transaction with the
/// schema version: a process of an earlier version can't read the table, so it must not be able
/// to start on a database whose lists are gone.
pub(crate) const SCHEMA_V18_LISTS: &str = r#"
-- The lists of earlier versions: `state.deletion.kept.<tenant>.<root id>`, a JSON array of ids.
-- An id outlived its record there, so another record may have it by now. Known to be the one that was
-- kept is a record that was itself never erased (a ledger row `kept` says the
-- opposite) and names the root, and what was promoted from such a
-- one. (Another id of the list says nothing by itself: it may be another record's by now, or have gone.)
-- Any other may be another record, and an erasure can't be undone: it is taken over as `undecided`. (Also one that names a record the ledger has as erased, with the root or later: the
-- ledger does not say by which of the forgets, and one transaction may hold several.) No erasure follows such a
-- row, no request for the root is completed over it, and it is named at every start, until an
-- operator has looked. (The records are locked: one that is being deleted meanwhile is waited for,
-- or waits, and its trigger then finds the row written here.)
-- (Every tenant's records are looked at, also where row-level security is on.)
SELECT set_config('memhouse.scope', 'service', true);
-- First, the ids in the links of records stored before are written the way a cascade looks for them, as
-- a write puts them now (`canonical_links`): one in capitals or in braces was never found.
-- (This runs at every start: a row that is right already is not written.)
UPDATE mh_memory m SET metadata = mh_canonical_links(m.metadata)
 WHERE (m.metadata ->> 'source_ids' ~ '[A-F{]|urn:|[0-9a-f]{32}' OR m.metadata ->> 'promoted_from' ~ '[A-F{]|urn:|[0-9a-f]{32}')
   AND mh_canonical_links(m.metadata) <> m.metadata;
WITH k AS MATERIALIZED (
  SELECT substr(key, 21, length(key) - 57) AS tenant, right(key, 36)::uuid AS root_id, jsonb_array_elements_text(value::jsonb)::uuid AS memory_id
    FROM mh_meta WHERE left(key, 20) = 'state.deletion.kept.')
INSERT INTO mh_deletion_kept (tenant, root_id, memory_id, undecided)
  SELECT k.tenant, k.root_id, k.memory_id,
         EXISTS (SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = k.tenant AND l.memory_id = k.memory_id AND l.scope <> 'kept')
         OR NOT EXISTS (
           SELECT 1 FROM (SELECT mh_memory_links(m.metadata -> 'source_ids') UNION SELECT mh_memory_links(m.metadata -> 'promoted_from')) AS named(id)
            WHERE named.id = k.root_id)
    FROM k JOIN mh_memory m ON m.tenant = k.tenant AND m.id = k.memory_id
  FOR UPDATE OF m
  ON CONFLICT (root_id, memory_id) DO NOTHING;
DELETE FROM mh_meta WHERE left(key, 20) = 'state.deletion.kept.';
-- What was promoted from a kept record, in the list or after it was written, as `mh_memory_pending_ai`
-- does from now on: as undecided as the least doubtful way that leads to it. (Again until nothing is found:
-- one that was being written has committed when its source is locked.)
DO $$
BEGIN
  LOOP
WITH RECURSIVE below(tenant, root_id, memory_id, undecided) AS (
  SELECT tenant, root_id, memory_id, undecided FROM mh_deletion_kept
  UNION
  SELECT b.tenant, b.root_id, m.id, b.undecided FROM below b
    JOIN mh_memory m ON m.tenant = b.tenant AND m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? b.memory_id::text)
INSERT INTO mh_deletion_kept (tenant, root_id, memory_id, undecided)
  SELECT b.tenant, b.root_id, m.id, b.undecided
    FROM (SELECT tenant, root_id, memory_id, bool_and(undecided) AS undecided FROM below GROUP BY tenant, root_id, memory_id) b
    JOIN mh_memory m ON m.tenant = b.tenant AND m.id = b.memory_id
   WHERE m.id <> b.root_id
  FOR UPDATE OF m
  ON CONFLICT (root_id, memory_id) DO UPDATE SET undecided = false WHERE mh_deletion_kept.undecided AND NOT EXCLUDED.undecided;
    EXIT WHEN NOT FOUND;
  END LOOP;
END $$;
DO $$
DECLARE u record;
BEGIN
  FOR u IN SELECT k.tenant, k.root_id, k.memory_id FROM mh_deletion_kept k WHERE k.undecided LOOP
    RAISE WARNING 'record % of tenant % may have been kept by a legal hold below the erased record %, or be another record with its id: it is not erased with it, and a deletion request for the erased record stays open until this is decided (docs/operations.md, Upgrades)', u.memory_id, u.tenant, u.root_id;
  END LOOP;
END $$;
"#;

/// Schema v18 (G39, GOV-09). Expand-only: two new tables. `mh_deletion_pending` has a record a
/// legal hold kept while the record it was derived or promoted from was erased for a deletion
/// request: the request is open until the row's record is gone, and the row goes with it.
/// `mh_deletion_kept` leads from an erased record to what a hold kept below it, for any erasure
/// (before v18 a list of ids in `mh_meta`, which outlived its records). Identifiers only.
pub(crate) const SCHEMA_V18_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_deletion_pending (
  tenant     text NOT NULL,
  request_id uuid NOT NULL,
  memory_id  uuid NOT NULL,
  root_id    uuid NOT NULL,
  noted_at   timestamptz NOT NULL,
  PRIMARY KEY (request_id, memory_id)
);
CREATE INDEX IF NOT EXISTS mh_deletion_pending_memory_idx ON mh_deletion_pending (memory_id);
CREATE TABLE IF NOT EXISTS mh_deletion_kept (
  tenant     text NOT NULL,
  root_id    uuid NOT NULL,
  memory_id  uuid NOT NULL,
  -- Whether the record may be another one with the id of the one that was kept: `SCHEMA_V18_LISTS`.
  undecided  boolean NOT NULL DEFAULT false,
  PRIMARY KEY (root_id, memory_id)
);
CREATE INDEX IF NOT EXISTS mh_deletion_kept_memory_idx ON mh_deletion_kept (memory_id);
-- Both go with their record, whichever way that goes: an import may bring another record under the
-- same id later, and no deletion must take that one. (Dropping a partition fires no trigger:
-- `drop_due_partitions` deletes them.)
-- But first the notes are handed on. An open request that noted a record, or that matches it and waits for
-- its hold, would have erased what is derived or promoted from it too. If another erasure or retention
-- takes the record first, what led from the request to what is left below goes with it, and the request
-- would be completed with that still there (GOV-09). So whatever is left of what a deletion of the
-- record reaches (`delete_step`) is noted under the request. Not for the request that this transaction
-- erases for: it notes what it leaves itself. (`mh_deletion_kept` needs no such step: what is promoted
-- from a kept record has the same rows since it was written.)
-- Once for a statement, because one statement may take a record and what is below it in any order.
CREATE OR REPLACE FUNCTION mh_memory_pending_ad() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  scope_was text := coalesce(current_setting('memhouse.scope', true), '');
  erasing uuid := nullif(current_setting('memhouse.erasing', true), '')::uuid;
BEGIN
  IF NOT EXISTS (SELECT 1 FROM gone) THEN
    RETURN NULL;
  END IF;
  -- What is left may be of another subject than the one row-level security narrows this session to.
  PERFORM set_config('memhouse.scope', 'service', true);
  -- (Each again until nothing is found, as in `mh_memory_pending_ai`.)
  IF EXISTS (SELECT 1 FROM mh_deletion_request d WHERE d.tenant IN (SELECT DISTINCT tenant FROM gone) AND d.status <> 'completed' AND d.id IS DISTINCT FROM erasing) THEN
  LOOP
  WITH RECURSIVE claim AS (
    SELECT g.tenant, p.request_id, g.id, p.root_id, p.noted_at FROM gone g JOIN mh_deletion_pending p ON p.tenant = g.tenant AND p.memory_id = g.id
    UNION
    SELECT g.tenant, d.id, g.id, g.id, now() FROM gone g JOIN mh_deletion_request d ON d.tenant = g.tenant AND d.status <> 'completed' AND CASE d.scope
      WHEN 'record' THEN lower(d.value) = g.id::text
      WHEN 'user' THEN d.value IN (g.prov_user, g.scope_user)
      WHEN 'agent' THEN d.value IN (g.prov_agent, g.scope_agent)
      WHEN 'source' THEN d.value = g.source
      WHEN 'untrusted' THEN g.status = 'candidate' AND g.metadata ->> 'held' = 'untrusted_source' AND d.value IN ('*', g.source)
      -- An erasure of a subject or of the tenant takes what matches it, and nothing below that.
      ELSE false END
  ), below AS (
    SELECT tenant, request_id, id, root_id, noted_at, true AS facts FROM claim WHERE request_id IS DISTINCT FROM erasing
    UNION
    SELECT b.tenant, b.request_id, n.id, b.root_id, b.noted_at, false FROM below b CROSS JOIN LATERAL (
      SELECT m.id FROM mh_memory m WHERE m.tenant = b.tenant
         AND ((b.facts AND m.metadata -> 'source_ids' ? b.id::text) OR (m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? b.id::text))
      UNION ALL
      SELECT g.id FROM gone g WHERE g.tenant = b.tenant
         AND ((b.facts AND g.metadata -> 'source_ids' ? b.id::text) OR g.metadata -> 'promoted_from' ? b.id::text)) n)
  INSERT INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at)
    SELECT b.tenant, b.request_id, m.id, b.root_id, b.noted_at FROM below b JOIN mh_memory m ON m.tenant = b.tenant AND m.id = b.id
    FOR UPDATE OF m
    ON CONFLICT (request_id, memory_id) DO NOTHING;
    EXIT WHEN NOT FOUND;
  END LOOP;
  END IF;
  DELETE FROM mh_deletion_pending p USING gone g WHERE p.memory_id = g.id AND p.tenant = g.tenant;
  DELETE FROM mh_deletion_kept k USING gone g WHERE k.memory_id = g.id AND k.tenant = g.tenant;
  PERFORM set_config('memhouse.scope', scope_was, true);
  RETURN NULL;
END $$;
CREATE OR REPLACE TRIGGER mh_memory_pending_ad AFTER DELETE ON mh_memory REFERENCING OLD TABLE AS gone FOR EACH STATEMENT EXECUTE FUNCTION mh_memory_pending_ad();
-- The id a link spells, in any form an id is read in (`Uuid::parse_str`), or null.
CREATE OR REPLACE FUNCTION mh_link_id(name text) RETURNS uuid LANGUAGE sql IMMUTABLE AS $$
  SELECT CASE WHEN name ~* '^([0-9a-f]{32}|((urn:uuid:)?[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12})|\{[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}\})$'
              THEN regexp_replace(name, '^urn:uuid:', '', 'i')::uuid END
$$;
-- The metadata with the ids in its links written as `canonical_links` writes them. Of two keys that
-- spell one id, one gets that form and the other stays: together they would lose a value.
CREATE OR REPLACE FUNCTION mh_canonical_links(metadata jsonb) RETURNS jsonb LANGUAGE sql IMMUTABLE AS $$
  SELECT metadata || coalesce(jsonb_object_agg(l.key, CASE jsonb_typeof(l.value)
             WHEN 'string' THEN coalesce(to_jsonb(mh_link_id(l.value #>> '{}')), l.value)
             WHEN 'array' THEN (SELECT coalesce(jsonb_agg(CASE WHEN jsonb_typeof(e.v) = 'string' THEN coalesce(to_jsonb(mh_link_id(e.v #>> '{}')), e.v) ELSE e.v END ORDER BY e.n), '[]')
                                  FROM jsonb_array_elements(l.value) WITH ORDINALITY AS e(v, n))
             WHEN 'object' THEN (SELECT coalesce(jsonb_object_agg(CASE WHEN o.n = 1 THEN coalesce(o.id::text, o.key) ELSE o.key END, o.value), '{}')
                                   FROM (SELECT e.key, e.value, mh_link_id(e.key) AS id,
                                                row_number() OVER (PARTITION BY mh_link_id(e.key) ORDER BY e.key = mh_link_id(e.key)::text DESC, e.key COLLATE "C") AS n
                                           FROM jsonb_each(l.value) AS e) AS o)
             ELSE l.value END), '{}')
    FROM jsonb_each(metadata) AS l WHERE l.key IN ('source_ids', 'promoted_from')
$$;
-- The records a link of the metadata names. (An array, but a cascade also follows the keys of an
-- object, or one string.)
CREATE OR REPLACE FUNCTION mh_memory_links(link jsonb) RETURNS SETOF uuid LANGUAGE sql IMMUTABLE AS $$
  SELECT mh_link_id(named.id) FROM jsonb_array_elements_text(CASE jsonb_typeof(link)
      WHEN 'array' THEN link
      WHEN 'object' THEN (SELECT coalesce(jsonb_agg(key), '[]') FROM jsonb_object_keys(link) AS key)
      WHEN 'string' THEN jsonb_build_array(link)
      ELSE '[]' END) AS named(id)
   WHERE mh_link_id(named.id) IS NOT NULL
$$;
-- What is derived or promoted from a noted record comes under the same notes, whoever writes it, and
-- with it what names it already (an import brings records in any order). Another erasure may take the
-- noted record while a hold keeps the new one: the note goes with its record, and the request would
-- then be completed with the new one still there (GOV-09).
CREATE OR REPLACE FUNCTION mh_memory_pending_ai() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  promoted uuid[] := ARRAY(SELECT mh_memory_links(NEW.metadata -> 'promoted_from'));
  sources uuid[] := promoted || ARRAY(SELECT mh_memory_links(NEW.metadata -> 'source_ids'));
  scope text := coalesce(current_setting('memhouse.scope', true), '');
BEGIN
  -- A source may be of another subject than the one row-level security narrows this session to.
  PERFORM set_config('memhouse.scope', 'service', true);
  -- Before the notes are looked for: an erasure locks what it goes through and what it notes, so it
  -- either waits until this transaction ends, and then sees this record, or it was first, and its
  -- notes are there to copy (or the source has gone, and they with it).
  PERFORM 1 FROM mh_memory WHERE tenant = NEW.tenant AND id = ANY(sources) ORDER BY id FOR KEY SHARE;
  IF NOT EXISTS (SELECT 1 FROM mh_deletion_pending WHERE tenant = NEW.tenant AND memory_id = ANY(sources))
     AND NOT EXISTS (SELECT 1 FROM mh_deletion_kept WHERE tenant = NEW.tenant AND memory_id = ANY(promoted)) THEN
    PERFORM set_config('memhouse.scope', scope, true);
    RETURN NULL;
  END IF;
  -- (Each again until nothing is found: what is written meanwhile below one of them.)
  LOOP
  WITH RECURSIVE below(id) AS (
    SELECT NEW.id
    UNION
    SELECT m.id FROM below b JOIN mh_memory m ON m.tenant = NEW.tenant AND (m.metadata -> 'source_ids' ? b.id::text OR (m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? b.id::text)))
  INSERT INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at)
    SELECT p.tenant, p.request_id, m.id, p.root_id, p.noted_at FROM below b JOIN mh_memory m ON m.tenant = NEW.tenant AND m.id = b.id
      JOIN mh_deletion_pending p ON p.tenant = NEW.tenant AND p.memory_id = ANY(sources) AND p.memory_id <> m.id
    FOR UPDATE OF m
    ON CONFLICT (request_id, memory_id) DO NOTHING;
    EXIT WHEN NOT FOUND;
  END LOOP;
  LOOP
  WITH RECURSIVE below(id) AS (
    SELECT NEW.id
    UNION
    SELECT m.id FROM below b JOIN mh_memory m ON m.tenant = NEW.tenant AND m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? b.id::text)
  INSERT INTO mh_deletion_kept (tenant, root_id, memory_id, undecided)
    SELECT NEW.tenant, k.root_id, m.id, k.undecided FROM below b JOIN mh_memory m ON m.tenant = NEW.tenant AND m.id = b.id
      JOIN (SELECT root_id, bool_and(undecided) AS undecided FROM mh_deletion_kept WHERE tenant = NEW.tenant AND memory_id = ANY(promoted) GROUP BY root_id) k
        ON k.root_id <> m.id
    FOR UPDATE OF m
    -- (It is decided now, if one way that leads to it is.)
    ON CONFLICT (root_id, memory_id) DO UPDATE SET undecided = false WHERE mh_deletion_kept.undecided AND NOT EXCLUDED.undecided;
    EXIT WHEN NOT FOUND;
  END LOOP;
  PERFORM set_config('memhouse.scope', scope, true);
  RETURN NULL;
END $$;
CREATE OR REPLACE TRIGGER mh_memory_pending_ai AFTER INSERT ON mh_memory
  FOR EACH ROW WHEN (NEW.metadata ? 'source_ids' OR NEW.metadata ? 'promoted_from') EXECUTE FUNCTION mh_memory_pending_ai();
-- An update only if it changes a link. It holds the record's lock already, and an erasure locks a source
-- before what is below it: an update that waited for its sources without need (a confirmation) could
-- wait for an erasure that waits for it. One that adds a link locks the sources first (`promotion_merge`).
CREATE OR REPLACE TRIGGER mh_memory_pending_au AFTER UPDATE OF metadata ON mh_memory
  FOR EACH ROW WHEN (NEW.metadata -> 'source_ids' IS DISTINCT FROM OLD.metadata -> 'source_ids' OR NEW.metadata -> 'promoted_from' IS DISTINCT FROM OLD.metadata -> 'promoted_from')
  EXECUTE FUNCTION mh_memory_pending_ai();
-- No process completes a request while a record noted under it is still there, whatever holds were
-- released or placed since it looked. In the database, and not in the statement that completes,
-- because a process of an earlier version that still runs during a rolling upgrade knows nothing
-- of the notes. The update is skipped: that process then writes no certificate and no event
-- either, and the request stays open for the next pass. (The function runs once the row is
-- locked, and sees what was committed until then.) The same when another execution has counted an
-- erasure since the certificate was made up: a certificate says what its request says.
CREATE OR REPLACE FUNCTION mh_deletion_unfinished() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM mh_deletion_pending p JOIN mh_memory m ON m.tenant = p.tenant AND m.id = p.memory_id
              WHERE p.tenant = NEW.tenant AND p.request_id = NEW.id)
     OR (NEW.certificate ->> 'records_deleted')::bigint < NEW.deleted OR (NEW.certificate ->> 'executions')::bigint < NEW.executions THEN
    RETURN NULL;
  END IF;
  -- What an earlier version left below the record a forget by id names has no note under the request,
  -- only its link to that record: a process of that version does not read the link once its own list
  -- has been taken over, and must not call the request done. Nor may any process while it is
  -- undecided whether a record is what a hold kept: it may be derived from the erased one.
  IF NEW.scope = 'record' AND EXISTS (SELECT 1 FROM mh_deletion_kept k JOIN mh_memory m ON m.tenant = k.tenant AND m.id = k.memory_id
                                       WHERE k.tenant = NEW.tenant AND k.root_id = NEW.value::uuid) THEN
    RETURN NULL;
  END IF;
  RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER mh_deletion_unfinished BEFORE UPDATE ON mh_deletion_request
  FOR EACH ROW WHEN (NEW.status = 'completed' AND OLD.status <> 'completed') EXECUTE FUNCTION mh_deletion_unfinished();
"#;

/// Schema v19 (G39, TR-WF-03). Expand-only: what a ledger row needs beside its ids, absent on
/// every row from before, and an index that finds the rows of one deletion request.
pub(crate) const SCHEMA_V19_DDL: &str = r#"
ALTER TABLE mh_deletion_ledger ADD COLUMN IF NOT EXISTS detail jsonb;
CREATE INDEX IF NOT EXISTS mh_deletion_ledger_request_idx ON mh_deletion_ledger (tenant, memory_id) WHERE scope = 'request';
-- Every record noted under a request goes to the ledger with the note, whoever writes it (`note_pending`,
-- `mh_memory_pending_ad`, `mh_memory_pending_ai`), and so does the request, if the ledger has nothing of it
-- yet: a backup taken before knows neither. The details are a `KeptRow` and a `RequestRow`: the
-- columns have the names of their fields. (Not a note that comes with its row, in a
-- replay or a migration.)
CREATE OR REPLACE FUNCTION mh_deletion_pending_ledger() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF coalesce(current_setting('memhouse.ledger_given', true), '') <> '' THEN
    RETURN NULL;
  END IF;
  INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor, detail)
    SELECT clock_timestamp(), n.tenant, m.subject, m.id, 'kept', 'deletion',
           jsonb_build_object('request', n.request_id, 'root', n.root_id)
      FROM noted n JOIN mh_memory m ON m.tenant = n.tenant AND m.id = n.memory_id;
  INSERT INTO mh_deletion_ledger (at, tenant, memory_id, scope, actor, detail)
    SELECT clock_timestamp(), r.tenant, r.id, 'request', r.actor, jsonb_build_object('request', to_jsonb(r), 'holds', (
             SELECT coalesce(jsonb_agg(to_jsonb(h) ORDER BY h.placed_at, h.id), '[]') FROM mh_legal_hold h
              WHERE h.tenant = r.tenant AND (h.released_at IS NULL OR h.released_at >= r.requested_at)))
      FROM mh_deletion_request r WHERE r.id IN (SELECT request_id FROM noted)
       AND NOT EXISTS (SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = r.tenant AND l.memory_id = r.id AND l.scope = 'request');
  RETURN NULL;
END $$;
CREATE OR REPLACE TRIGGER mh_deletion_pending_ledger AFTER INSERT ON mh_deletion_pending
  REFERENCING NEW TABLE AS noted FOR EACH STATEMENT EXECUTE FUNCTION mh_deletion_pending_ledger();
"#;

/// Whether a deleted row `m` counts for a deletion request: it matches the request's scope
/// (`$n` is the value, null without a request) or was noted under it (`$n+1` is its id).
fn counted_condition(step: Option<&DeletionStep<'_>>, n: usize) -> String {
    let cond = match step {
        // One, whatever goes with the record: counted by `delete_for`.
        None => "false",
        Some(s) if s.scope == ForgetScope::Record => "false",
        Some(s) => scope_condition(s.scope),
    };
    format!(
        "(${n}::text IS NOT NULL AND (coalesce({}, false) OR EXISTS (SELECT 1 FROM mh_deletion_pending p WHERE p.request_id = ${} AND p.memory_id = m.id)))",
        cond.replace("$2", &format!("${n}::text")),
        n + 1
    )
}

/// The ids a link of the metadata names, in each form that a cascade follows (`mh_memory_links`).
fn link_names(link: &serde_json::Value) -> impl Iterator<Item = &str> {
    let listed = link.as_array().into_iter().flatten().filter_map(|v| v.as_str());
    listed.chain(link.as_object().into_iter().flat_map(|o| o.keys().map(String::as_str))).chain(link.as_str())
}

/// Whether the request asked for the row `m` itself and it goes now (parameters as `counted_condition`).
fn owed_condition(step: Option<&DeletionStep<'_>>, n: usize, respect_holds: bool) -> String {
    let held = if respect_holds { format!(" AND NOT {HELD_SQL}") } else { String::new() };
    format!("({}{held})", counted_condition(step, n))
}

/// The condition of a forget scope over the alias `m` (`$2` is the value).
fn scope_condition(scope: ForgetScope) -> &'static str {
    match scope {
        // The record, what names it as a source, and what a deletion of it left behind under
        // a legal hold further down (`mh_deletion_kept`, see `delete_step`).
        ForgetScope::Record => {
            "(m.id = ($2::text)::uuid OR m.metadata -> 'source_ids' ? $2 OR (m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? $2) \
              OR m.id IN (SELECT k.memory_id FROM mh_deletion_kept k WHERE k.tenant = $1 AND k.root_id = ($2::text)::uuid AND NOT k.undecided))"
        }
        ForgetScope::Subject => "m.subject = $2",
        ForgetScope::Tenant => "$2::text IS NOT NULL",
        ForgetScope::User => "(m.prov_user = $2 OR m.scope_user = $2)",
        ForgetScope::Agent => "(m.prov_agent = $2 OR m.scope_agent = $2)",
        ForgetScope::Source => "m.source = $2",
        ForgetScope::Untrusted => "(m.status = 'candidate' AND m.metadata ->> 'held' = 'untrusted_source' AND ($2 = '*' OR m.source = $2))",
    }
}

/// The rows a `forget` by user, agent, source or untrusted source matches, over `m`.
pub(crate) fn forget_condition(scope: ForgetScope) -> anyhow::Result<&'static str> {
    match scope {
        ForgetScope::User | ForgetScope::Agent | ForgetScope::Source | ForgetScope::Untrusted => Ok(scope_condition(scope)),
        s => anyhow::bail!("no row condition for forget by {}", s.as_str()),
    }
}

impl PgStore {
    /// Narrow a transaction to one tenant (and subject) for row-level security (TR-DB-03): the
    /// settings last until the transaction ends. Nothing to do when RLS is off.
    pub(crate) async fn scope_tx(&self, tx: &mut PgConnection, tenant: &str, subject: Option<&str>) -> anyhow::Result<()> {
        if self.rls {
            sqlx::query("SELECT set_config('memhouse.scope', '', true), set_config('memhouse.tenant', $1, true), set_config('memhouse.subject', $2, true)")
                .bind(tenant)
                .bind(subject.unwrap_or(""))
                .execute(&mut *tx)
                .await?;
        }
        Ok(())
    }

    /// A connection narrowed to one tenant (and subject): what the read paths run their
    /// statement on, so a statement that lost its own filter still reads nothing else. The
    /// pool resets the settings when the connection is released.
    pub(crate) async fn scoped(&self, tenant: &str, subject: Option<&str>) -> anyhow::Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        let mut c = self.pool.acquire().await?;
        if self.rls {
            sqlx::query("SELECT set_config('memhouse.scope', '', false), set_config('memhouse.tenant', $1, false), set_config('memhouse.subject', $2, false)")
                .bind(tenant)
                .bind(subject.unwrap_or(""))
                .execute(&mut *c)
                .await?;
        }
        Ok(c)
    }

    pub(crate) async fn memory_is_partitioned(&self) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT coalesce((SELECT relkind = 'p' FROM pg_class WHERE oid = to_regclass('mh_memory')), false)").fetch_one(&self.pool).await?)
    }

    /// The v12 step of `migrate`: the new tables, then what the configuration asks for.
    pub(crate) async fn migrate_v12(&self) -> anyhow::Result<()> {
        sqlx::raw_sql(SCHEMA_V12_DDL).execute(&self.pool).await?;
        let mut partitioned = self.memory_is_partitioned().await?;
        if self.want_partitions && !partitioned {
            // One transaction: either the table is partitioned with its indexes and triggers,
            // or it is as it was.
            let mut tx = self.pool.begin().await?;
            // Locked before it is asked: a process that turns the policies on meanwhile waits, and
            // then finds the new parent.
            sqlx::raw_sql("LOCK TABLE mh_memory IN ACCESS EXCLUSIVE MODE").execute(&mut *tx).await?;
            let secured = Self::memory_is_secured(&mut tx).await?;
            sqlx::raw_sql(PARTITION_DDL).execute(&mut *tx).await?;
            if secured {
                // The new parent is a table of its own: without this every row could be read
                // through it until the policies are installed again, or for good where the option
                // was turned off since (TR-DB-03).
                self.rls_on(&mut tx, "mh_memory", RLS_USING).await?;
            }
            sqlx::raw_sql(MEMORY_TRIGGERS_DDL).execute(&mut *tx).await?;
            // The triggers of v16 on the new parent, so no change is made without them.
            sqlx::raw_sql(crate::consolidation::SCHEMA_V16_DDL).execute(&mut *tx).await?;
            // And that of v18.
            sqlx::raw_sql(SCHEMA_V18_DDL).execute(&mut *tx).await?;
            tx.commit().await?;
            partitioned = true;
            tracing::info!("schema: the memory table is now partitioned by month for episodic memory (TR-DB-04); existing rows were left where they are");
        } else if partitioned {
            sqlx::raw_sql(MEMORY_TRIGGERS_DDL).execute(&self.pool).await?;
        }
        self.partitioned.store(partitioned, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Policies on every memory table, enabled and forced (the owner is bound by them too).
    /// Installed once: a start that finds them in place changes nothing, so an ordinary start
    /// (and every command-line call) takes no lock on the memory tables for them. The last step
    /// of `migrate`'s schema changes: by then every table it names is there.
    pub(crate) async fn rls_install(&self) -> anyhow::Result<()> {
        if !self.rls {
            return Ok(());
        }
        let status = self.rls().await?;
        if status["enabled_on_every_memory_table"] == true && self.meta("rls_version").await?.as_deref() == Some(RLS_VERSION) {
            return Ok(());
        }
        // Only the role that owns the tables, or a member of it, may take the service scope.
        // The owner is read from the catalog when the function runs: whichever role last
        // started the service or ran a command, the answer is the same.
        sqlx::raw_sql(
            "DO $do$ BEGIN EXECUTE format('CREATE OR REPLACE FUNCTION mh_rls_service() RETURNS boolean LANGUAGE sql STABLE AS %L', \
               format('SELECT pg_has_role(current_user, (SELECT relowner FROM pg_class WHERE oid = %L::regclass), ''USAGE'')', quote_ident(current_schema()) || '.mh_meta')); END $do$;",
        )
        .execute(&self.pool)
        .await?;
        let mut tables: Vec<(String, &str)> = RLS_TABLES.iter().map(|t| (t.to_string(), RLS_USING)).collect();
        tables.extend(RLS_SERVICE_TABLES.iter().map(|t| (t.to_string(), RLS_SERVICE_USING)));
        if self.partitioned.load(std::sync::atomic::Ordering::Relaxed) {
            tables.push(("mh_memory_rest".into(), RLS_USING));
        }
        let mut c = self.pool.acquire().await?;
        for (table, using) in tables {
            self.rls_on(&mut c, &table, using).await?;
        }
        // A partition can be read by its own name: it carries the policy too. Listed when the
        // parent has it: one that another process makes from then on follows the parent. On the
        // same connection: the pool may have no other.
        for p in self.partitions_on(&mut c).await? {
            self.rls_on(&mut c, &p, RLS_USING).await?;
        }
        sqlx::query("INSERT INTO mh_meta (key, value) VALUES ('rls_version', $1) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value")
            .bind(RLS_VERSION)
            .execute(&mut *c)
            .await?;
        Ok(())
    }

    /// Whether the memory table has row-level security, whatever this process's own option says:
    /// turning the option off leaves the policies in place.
    async fn memory_is_secured(c: &mut PgConnection) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT coalesce((SELECT relrowsecurity FROM pg_class WHERE oid = to_regclass('mh_memory')), false)").fetch_one(&mut *c).await?)
    }

    async fn rls_on(&self, c: &mut PgConnection, table: &str, using: &str) -> anyhow::Result<()> {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP POLICY IF EXISTS mh_isolation ON {table}; \
             CREATE POLICY mh_isolation ON {table} USING {using} WITH CHECK {using}; \
             ALTER TABLE {table} ENABLE ROW LEVEL SECURITY; ALTER TABLE {table} FORCE ROW LEVEL SECURITY;"
        )))
        .execute(&mut *c)
        .await?;
        Ok(())
    }

    /// The monthly partitions, oldest first.
    pub(crate) async fn partitions(&self) -> anyhow::Result<Vec<String>> {
        if !self.partitioned.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(vec![]);
        }
        self.partitions_on(&mut *self.pool.acquire().await?).await
    }

    /// `partitions`, for a caller that holds a connection already.
    async fn partitions_on(&self, c: &mut PgConnection) -> anyhow::Result<Vec<String>> {
        if !self.partitioned.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(vec![]);
        }
        let mut names: Vec<String> =
            sqlx::query_scalar("SELECT c.relname::text FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE i.inhparent = to_regclass('mh_memory')")
                .fetch_all(&mut *c)
                .await?;
        names.retain(|n| partition_month(n).is_some());
        names.sort();
        Ok(names)
    }

    /// The partition month of a record: its month for episodic memory on a partitioned table,
    /// none otherwise.
    pub(crate) fn epart_of(&self, kind: MemoryKind, created_at: DateTime<Utc>) -> Option<NaiveDate> {
        (kind == MemoryKind::Episodic && self.partitioned.load(std::sync::atomic::Ordering::Relaxed)).then(|| month_of(created_at))
    }

    /// Make sure the partitions of these months exist, before the insert that needs them and in
    /// a transaction of their own: a partition created inside an insert that is rolled back
    /// would be gone while this process still believed in it.
    pub(crate) async fn ensure_partitions(&self, months: impl IntoIterator<Item = NaiveDate>) -> anyhow::Result<()> {
        let recent = month_of(Utc::now() - chrono::Duration::days(45));
        let mut todo: Vec<NaiveDate> = vec![];
        {
            let known = self.known_partitions.lock().unwrap();
            for m in months {
                // An old month may have been dropped by retention in another process: asked every time.
                if (m < recent || !known.contains(&m)) && !todo.contains(&m) {
                    todo.push(m);
                }
            }
        }
        for m in todo {
            let name = partition_name(m);
            let mut tx = self.pool.begin().await?;
            // One creator at a time: two concurrent CREATE TABLE IF NOT EXISTS of one name collide.
            sqlx::query("SELECT pg_advisory_xact_lock(7270003)").execute(&mut *tx).await?;
            let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL").bind(&name).fetch_one(&mut *tx).await?;
            if !exists {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE TABLE {name} PARTITION OF mh_memory (PRIMARY KEY (id)) FOR VALUES IN ('{}')", m.format("%Y-%m-%d"))))
                    .execute(&mut *tx)
                    .await?;
                // As the parent has it: a partition can be read by its own name.
                if Self::memory_is_secured(&mut tx).await? {
                    self.rls_on(&mut tx, &name, RLS_USING).await?;
                }
            }
            tx.commit().await?;
            self.known_partitions.lock().unwrap().insert(m);
        }
        Ok(())
    }

    /// Delete one record with its cascade inside the caller's transaction: its cached vectors,
    /// the facts derived from it and, with `promotions`, what was promoted from it (and from
    /// those in turn), queued promotions of any of them, and the extraction jobs that read it
    /// with their cached answers. With `respect_holds` a held record stays, and so does a held
    /// dependent. A record that is gone already still has its remaining dependents removed (a
    /// deletion a hold interrupted is finished this way). Returns the subject and how many
    /// records went, or none when nothing did.
    pub(crate) async fn delete_in(&self, tx: &mut PgConnection, tenant: &str, id: Uuid, promotions: bool, respect_holds: bool) -> anyhow::Result<Option<Deleted>> {
        self.delete_step(tx, tenant, id, promotions, respect_holds, None, true).await
    }

    /// `delete_in` for a deletion request (G39): says how many of the records that went count
    /// for it, and notes under it what a hold kept below them. What a hold kept below an erased record is followed only by a forget that names
    /// its id (`by_id`): a record that goes for another reason, because its source is erased or its own hold
    /// ended, may have the id of that one by now, and what was kept below the first is not below it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn delete_step(
        &self,
        tx: &mut PgConnection,
        tenant: &str,
        id: Uuid,
        promotions: bool,
        respect_holds: bool,
        step: Option<&DeletionStep<'_>>,
        by_id: bool,
    ) -> anyhow::Result<Option<Deleted>> {
        let (step_value, step_request) = (step.map(|s| s.value), step.map(|s| s.request));
        let mut counted = 0;
        let ids = id.to_string();
        if respect_holds {
            sqlx::query(HOLD_GUARD_SHARED).bind(tenant).execute(&mut *tx).await?;
        }
        let found: Option<(String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT m.subject, {HELD_SQL} FROM mh_memory m WHERE m.tenant = $1 AND m.id = $2")))
            .bind(tenant)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        // Descendants an earlier, interrupted deletion of this record left under a legal hold.
        // Their parents went then, so no link leads from this record to them any more: they
        // are in `mh_deletion_kept` as long as they are there (GOV-09).
        let promoted = if promotions { "OR (m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? $2)" } else { "" };
        let kept = if by_id { "OR m.id IN (SELECT k.memory_id FROM mh_deletion_kept k WHERE k.tenant = $1 AND k.root_id = ($2::text)::uuid AND NOT k.undecided)" } else { "" };
        let dependents_of = format!("(m.metadata -> 'source_ids' ? $2 {promoted} {kept})");
        // A replay of the ledger could not tell either: it re-applies this one record by record.
        let not_followed: bool =
            !by_id && sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mh_deletion_kept WHERE tenant = $1 AND root_id = $2)").bind(tenant).bind(id).fetch_one(&mut *tx).await?;
        let subject = match &found {
            Some((_, true)) if respect_holds => return Ok(None),
            Some((s, _)) => s.clone(),
            None => {
                let of: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT m.subject FROM mh_memory m WHERE m.tenant = $1 AND {dependents_of} LIMIT 1")))
                    .bind(tenant)
                    .bind(&ids)
                    .fetch_optional(&mut *tx)
                    .await?;
                match of {
                    Some(s) => s,
                    None => return Ok(None),
                }
            }
        };
        // No promotion in this subject is in flight while its links are followed below.
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(&subject).execute(&mut *tx).await?;
        let mut removed: Vec<Uuid> = vec![];
        if found.is_some() {
            if promotions {
                // Only a replay of the ledger passes the holds by.
                crate::consolidation::forgotten(tx, tenant, id, !respect_holds).await?;
            }
            let counts = counted_condition(step, 3);
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM mh_memory m WHERE m.tenant = $1 AND m.id = $2 RETURNING m.content, m.alt_hash, m.metadata, {counts} AS counts"
            )))
            .bind(tenant)
            .bind(id)
            .bind(step_value)
            .bind(step_request)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = row {
                removed.push(id);
                counted += row.try_get::<bool, _>("counts")? as u64;
                let content: String = row.try_get("content")?;
                let alt_hash: Option<String> = row.try_get("alt_hash")?;
                // Also drop the cached embeddings of this content (every representation goes, TR-WF-01).
                sqlx::query("DELETE FROM mh_embed_cache WHERE hash = encode(sha256(convert_to($1 || $2, 'UTF8')), 'hex') OR hash = $3")
                    .bind(&self.passage_prefix)
                    .bind(&content)
                    .bind(alt_hash)
                    .execute(&mut *tx)
                    .await?;
                self.purge_part_vectors(tx, &[(content, row.try_get("metadata")?)]).await?;
            }
        }
        // Facts derived from this record and records promoted from it (MEM-05) go with it, and
        // so does everything promoted from those in turn (a note promoted to a fact, the fact to
        // a procedure), with their cached vectors.
        let recurse = if promotions {
            // One that the request asked for itself, and that goes here as a promotion of another, is
            // followed like this one, with its facts: once it has gone, nothing else leads to them.
            let owed = owed_condition(step, 3, respect_holds);
            format!(
                "UNION SELECT m.id, {owed} FROM dep JOIN mh_memory m ON m.tenant = $1 AND ((m.metadata ? 'promoted_from' AND m.metadata -> 'promoted_from' ? dep.id::text) \
                   OR (dep.owed AND m.metadata -> 'source_ids' ? dep.id::text))"
            )
        } else {
            String::new()
        };
        let dep =
            format!("WITH RECURSIVE dep(id, owed) AS (SELECT m.id, {} FROM mh_memory m WHERE m.tenant = $1 AND {dependents_of} {recurse})", owed_condition(step, 3, respect_holds));
        // Locked first, and looked for again until there is no more: what is being written from one of
        // these holds a lock on it (`mh_memory_pending_ai`), and has committed when this one is given.
        let mut below: HashSet<Uuid> = HashSet::new();
        loop {
            let found: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "{dep} SELECT m.id FROM mh_memory m WHERE m.tenant = $1 AND m.id IN (SELECT id FROM dep) ORDER BY m.id FOR UPDATE"
            )))
            .bind(tenant)
            .bind(&ids)
            .bind(step_value)
            .bind(step_request)
            .fetch_all(&mut *tx)
            .await?;
            if found.iter().all(|f| below.contains(f)) {
                break;
            }
            below = found.into_iter().collect();
        }
        let keep_held = if respect_holds { format!("AND NOT {HELD_SQL}") } else { String::new() };
        let held_below: Vec<Uuid> = if respect_holds {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("{dep} SELECT m.id FROM mh_memory m WHERE m.tenant = $1 AND m.id IN (SELECT id FROM dep) AND {HELD_SQL}")))
                .bind(tenant)
                .bind(&ids)
                .bind(step_value)
                .bind(step_request)
                .fetch_all(&mut *tx)
                .await?
        } else {
            vec![]
        };
        let counts = counted_condition(step, 3);
        let dependents: Vec<(Uuid, String, Option<String>, serde_json::Value, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{dep} DELETE FROM mh_memory m WHERE m.tenant = $1 AND m.id IN (SELECT id FROM dep) {keep_held} RETURNING m.id, m.content, m.alt_hash, m.metadata, {counts}"
        )))
        .bind(tenant)
        .bind(&ids)
        .bind(step_value)
        .bind(step_request)
        .fetch_all(&mut *tx)
        .await?;
        removed.extend(dependents.iter().map(|(d, ..)| *d));
        counted += dependents.iter().filter(|(.., counts)| *counts).count() as u64;
        // What a hold still keeps below this record stays within reach of the next attempt,
        // whatever went between it and the record. Not a record that went after all, because its
        // hold ended between the two statements: only a process of an earlier version can end one
        // then (see `hold_release`), but a row without its record could lead to another with its id.
        let gone: HashSet<Uuid> = removed.iter().copied().collect();
        let held_below: Vec<Uuid> = held_below.into_iter().filter(|i| !gone.contains(i)).collect();
        let kept_held = !held_below.is_empty();
        // A replay of the ledger knows of no request, and would not come past a promotion to its facts.
        let owed: std::collections::HashSet<String> = dependents.iter().filter(|(.., counts)| *counts).map(|(d, ..)| d.to_string()).collect();
        let past_promotions = dependents.iter().any(|(.., m, _)| link_names(&m["source_ids"]).any(|s| owed.contains(s)));
        if kept_held {
            sqlx::query("INSERT INTO mh_deletion_kept (tenant, root_id, memory_id) SELECT $1, $2, i FROM unnest($3::uuid[]) AS t(i) ON CONFLICT (root_id, memory_id) DO UPDATE SET undecided = false")
                .bind(tenant)
                .bind(id)
                .bind(&held_below)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(step) = step {
            // By any forget, not only one by id: what a hold keeps here may match the request
            // by no field of its own, and with this record goes what led to it (GOV-09). Also when
            // nothing goes this time: an earlier version erased the record and noted nothing.
            self.note_pending(tx, tenant, step.request, id, &held_below).await?;
        }
        if removed.is_empty() {
            return Ok(None);
        }
        if step.is_some_and(|s| s.scope == ForgetScope::Record) {
            counted = 1;
        }
        // The cached vectors of each dependent that went: the one of its text (or of the part
        // of it its vector was made from) and the alternative one, which only the deleted row
        // named.
        let contents: Vec<&str> = dependents.iter().flat_map(|(_, c, _, m, _)| std::iter::once(c.as_str()).chain(cut_vector_part(c, m))).collect();
        let alt_hashes: Vec<&str> = dependents.iter().filter_map(|(_, _, a, ..)| a.as_deref()).collect();
        sqlx::query("DELETE FROM mh_embed_cache WHERE hash IN (SELECT encode(sha256(convert_to($1 || c, 'UTF8')), 'hex') FROM unnest($2::text[]) c) OR hash = ANY($3)")
            .bind(&self.passage_prefix)
            .bind(&contents)
            .bind(&alt_hashes)
            .execute(&mut *tx)
            .await?;
        if promotions {
            // Promotions of this record, or of anything that went with it, that are still queued
            // (or set aside with their payload): gone with it on every erasure path, single or
            // bulk, so none is readable by its id or written later.
            let gone: Vec<String> = std::iter::once(id).chain(dependents.iter().map(|(d, ..)| *d)).map(|u| u.to_string()).collect();
            sqlx::query(
                "DELETE FROM mh_intake q WHERE q.tenant = $1 AND q.payload IS NOT NULL AND EXISTS ( \
                   SELECT 1 FROM jsonb_array_elements(q.payload -> 'records') r, \
                                 jsonb_array_elements_text(CASE WHEN jsonb_typeof(r -> 'memory' -> 'metadata' -> 'promoted_from') = 'array' \
                                                                THEN r -> 'memory' -> 'metadata' -> 'promoted_from' ELSE '[]'::jsonb END) s \
                   WHERE s = ANY($2::text[]))",
            )
            .bind(tenant)
            .bind(&gone)
            .execute(&mut *tx)
            .await?;
        }
        // The extraction jobs that read the record or anything that went with it (a promotion
        // may itself be a round a job read), with their cached answers.
        let mut read: Vec<Uuid> = removed.clone();
        if !read.contains(&id) {
            read.push(id);
        }
        spare_waiting(tx, tenant, &read).await?;
        sqlx::query(
            "WITH j AS (DELETE FROM mh_enrich_job WHERE tenant = $1 AND round_ids && $2::uuid[] RETURNING cache_key) \
             DELETE FROM mh_llm_cache c USING j WHERE c.key = ANY(string_to_array(j.cache_key, ','))",
        )
        .bind(tenant)
        .bind(&read)
        .execute(&mut *tx)
        .await?;
        Ok(Some(Deleted { subject, ids: removed, kept_held: kept_held || not_followed || past_promotions, counted }))
    }

    /// Delete exactly one record and nothing it led to: how a ledger row of scope `record`
    /// (or `record-reset`, which leaves the caches) is re-applied. Such rows are written where
    /// the deletion's own cascade was cut short by a legal hold, so a replay must not run the
    /// cascade again and take what the hold kept.
    pub(crate) async fn delete_exact_in(&self, tx: &mut PgConnection, tenant: &str, id: Uuid, purge_cache: bool) -> anyhow::Result<u64> {
        let row = sqlx::query("DELETE FROM mh_memory WHERE tenant = $1 AND id = $2 RETURNING content, alt_hash, metadata").bind(tenant).bind(id).fetch_optional(&mut *tx).await?;
        let Some(row) = row else { return Ok(0) };
        if purge_cache {
            let content: String = row.try_get("content")?;
            sqlx::query("DELETE FROM mh_embed_cache WHERE hash = encode(sha256(convert_to($1 || $2, 'UTF8')), 'hex') OR hash = $3")
                .bind(&self.passage_prefix)
                .bind(&content)
                .bind(row.try_get::<Option<String>, _>("alt_hash")?)
                .execute(&mut *tx)
                .await?;
            self.purge_part_vectors(tx, &[(content, row.try_get("metadata")?)]).await?;
        }
        // The jobs that read it go on both paths, as they did when the record was deleted; a
        // reset leaves their cached answers, like the vectors.
        spare_waiting(tx, tenant, &[id]).await?;
        sqlx::query(
            "WITH j AS (DELETE FROM mh_enrich_job WHERE tenant = $1 AND round_ids @> ARRAY[$2]::uuid[] RETURNING cache_key) \
             DELETE FROM mh_llm_cache c USING j WHERE $3 AND c.key = ANY(string_to_array(j.cache_key, ','))",
        )
        .bind(tenant)
        .bind(id)
        .bind(purge_cache)
        .execute(&mut *tx)
        .await?;
        Ok(1)
    }

    /// The ledger rows of a deletion that `delete_in` carried out: one `memory` row, which a
    /// replay re-applies with the cascade, or, when a legal hold kept a dependent, a `record`
    /// row for each id that went, which a replay re-applies exactly. So too where the record itself
    /// had gone earlier: what led from it to them may have gone with that deletion, and a cascade
    /// from one of them would take what this one left. The record has its row there as well: its
    /// queued promotions went, and a replay finds them by its id (TR-WF-03).
    pub(crate) async fn ledger_deleted(&self, tx: &mut PgConnection, tenant: &str, id: Uuid, d: &Deleted, actor: &str) -> anyhow::Result<()> {
        if d.kept_held || !d.ids.contains(&id) {
            let itself = Some(id).filter(|id| !d.ids.contains(id));
            let ids: Vec<Uuid> = itself.into_iter().chain(d.ids.iter().copied()).collect();
            sqlx::query("INSERT INTO mh_deletion_ledger (tenant, subject, memory_id, scope, actor) SELECT $1, $2, i, 'record', $3 FROM unnest($4::uuid[]) AS t(i)")
                .bind(tenant)
                .bind(&d.subject)
                .bind(actor)
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("INSERT INTO mh_deletion_ledger (tenant, subject, memory_id, scope, actor) VALUES ($1, $2, $3, 'memory', $4)")
                .bind(tenant)
                .bind(&d.subject)
                .bind(id)
                .bind(actor)
                .execute(&mut *tx)
                .await?;
        }
        Ok(())
    }

    /// Erase a subject inside the caller's transaction, without the ledger row. With
    /// `respect_holds`, records an active hold matches stay, and with them the subject's links,
    /// remembered responses, recall explanations and queued writes: the erasure is finished
    /// when the hold is released. Returns the records removed, whether the erasure is
    /// complete, and (when it is not) the ids that went.
    pub(crate) async fn erase_subject_in(
        &self,
        tx: &mut PgConnection,
        tenant: &str,
        subject: &str,
        purge_cache: bool,
        respect_holds: bool,
    ) -> anyhow::Result<(u64, bool, Vec<Uuid>)> {
        if respect_holds {
            sqlx::query(HOLD_GUARD_SHARED).bind(tenant).execute(&mut *tx).await?;
        }
        let held: i64 = if respect_holds {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM mh_memory m WHERE m.tenant = $1 AND m.subject = $2 AND {HELD_SQL}")))
                .bind(tenant)
                .bind(subject)
                .fetch_one(&mut *tx)
                .await?
        } else {
            0
        };
        if held > 0 {
            if purge_cache {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM mh_embed_cache c USING mh_memory m WHERE m.tenant = $1 AND m.subject = $2 AND NOT {HELD_SQL} \
                     AND (c.hash = encode(sha256(convert_to($3 || m.content, 'UTF8')), 'hex') OR c.hash = m.alt_hash)"
                )))
                .bind(tenant)
                .bind(subject)
                .bind(&self.passage_prefix)
                .execute(&mut *tx)
                .await?;
                self.purge_subject_part_vectors(tx, tenant, subject, &format!("AND NOT {HELD_SQL}")).await?;
            }
            let ids: Vec<Uuid> =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("DELETE FROM mh_memory m WHERE m.tenant = $1 AND m.subject = $2 AND NOT {HELD_SQL} RETURNING m.id")))
                    .bind(tenant)
                    .bind(subject)
                    .fetch_all(&mut *tx)
                    .await?;
            spare_waiting(tx, tenant, &ids).await?;
            sqlx::query(
                "WITH j AS (DELETE FROM mh_enrich_job WHERE tenant = $1 AND subject = $2 AND round_ids && $3::uuid[] RETURNING cache_key) \
                 DELETE FROM mh_llm_cache c USING j WHERE $4 AND c.key = ANY(string_to_array(j.cache_key, ','))",
            )
            .bind(tenant)
            .bind(subject)
            .bind(&ids)
            .bind(purge_cache)
            .execute(&mut *tx)
            .await?;
            return Ok((ids.len() as u64, false, ids));
        }
        // Queued writes first: a proposal being inserted right now holds its row, so this waits
        // for it and the deletes below then see what it wrote (nothing lands after an erasure).
        sqlx::query("DELETE FROM mh_intake WHERE tenant = $1 AND subject = $2").bind(tenant).bind(subject).execute(&mut *tx).await?;
        // A record under a hold may have been committed since the count above (a write from a
        // held source that was in flight): the delete itself keeps what a hold matches, and
        // the erasure is then partial, as if the count had seen it.
        let keep = if respect_holds { format!("AND NOT {HELD_SQL}") } else { String::new() };
        if purge_cache {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM mh_embed_cache c USING mh_memory m WHERE m.tenant = $1 AND m.subject = $2 {keep} \
                 AND (c.hash = encode(sha256(convert_to($3 || m.content, 'UTF8')), 'hex') OR c.hash = m.alt_hash)"
            )))
            .bind(tenant)
            .bind(subject)
            .bind(&self.passage_prefix)
            .execute(&mut *tx)
            .await?;
            self.purge_subject_part_vectors(tx, tenant, subject, &keep).await?;
        }
        let gone: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("DELETE FROM mh_memory m WHERE m.tenant = $1 AND m.subject = $2 {keep} RETURNING m.id")))
            .bind(tenant)
            .bind(subject)
            .fetch_all(&mut *tx)
            .await?;
        let n = gone.len() as u64;
        if respect_holds {
            let left: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory WHERE tenant = $1 AND subject = $2").bind(tenant).bind(subject).fetch_one(&mut *tx).await?;
            if left > 0 {
                // The subject's links, remembered responses and explanations stay with what is held.
                spare_waiting(tx, tenant, &gone).await?;
                sqlx::query(
                    "WITH j AS (DELETE FROM mh_enrich_job WHERE tenant = $1 AND subject = $2 AND round_ids && $3::uuid[] RETURNING cache_key) \
                     DELETE FROM mh_llm_cache c USING j WHERE $4 AND c.key = ANY(string_to_array(j.cache_key, ','))",
                )
                .bind(tenant)
                .bind(subject)
                .bind(&gone)
                .bind(purge_cache)
                .execute(&mut *tx)
                .await?;
                return Ok((n, false, gone));
            }
        }
        // No explanation of the subject is being written while its explanations are removed
        // (`recall_put` takes the same lock). Taken here, after the queue: a write in
        // progress holds its queue row first and this lock second, and so does this.
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(subject).execute(&mut *tx).await?;
        // Links held by the subject and links to it from others, and remembered responses.
        sqlx::query("DELETE FROM mh_link WHERE tenant = $1 AND (subject = $2 OR linked_subject = $2)").bind(tenant).bind(subject).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM mh_request_key WHERE tenant = $1 AND subject = $2").bind(tenant).bind(subject).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM mh_recall WHERE tenant = $1 AND subject = $2").bind(tenant).bind(subject).execute(&mut *tx).await?;
        if purge_cache {
            sqlx::query(
                "WITH j AS (DELETE FROM mh_enrich_job WHERE tenant = $1 AND subject = $2 RETURNING cache_key) \
                 DELETE FROM mh_llm_cache c USING j WHERE c.key = ANY(string_to_array(j.cache_key, ','))",
            )
            .bind(tenant)
            .bind(subject)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("DELETE FROM mh_enrich_job WHERE tenant = $1 AND subject = $2").bind(tenant).bind(subject).execute(&mut *tx).await?;
        }
        Ok((n, true, vec![]))
    }

    /// What is left of a tenant without a record, removed once every subject is erased.
    pub(crate) async fn erase_tenant_rest(&self, tx: &mut PgConnection, tenant: &str) -> anyhow::Result<()> {
        // (A provider left behind would pull the tenant's data in again at its next sync.)
        for table in [
            "mh_intake",
            "mh_link",
            "mh_grant",
            "mh_relationship",
            "mh_eval_suite",
            "mh_eval_run",
            "mh_request_key",
            "mh_session",
            "mh_recall",
            "mh_external_id",
            "mh_provider",
            "mh_template_install",
            // The usage meter and the budget (G25): numbers of the tenant, no content.
            "mh_usage",
            "mh_usage_storage",
            "mh_budget_reservation",
            "mh_budget_period",
            "mh_tenant_budget",
            "mh_consolidation",
            // Notes of what a hold kept below an erased record: none is left to reach.
            "mh_deletion_pending",
            "mh_deletion_kept",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE tenant = $1"))).bind(tenant).execute(&mut *tx).await?;
        }
        sqlx::query(
            "WITH j AS (DELETE FROM mh_enrich_job WHERE tenant = $1 RETURNING cache_key) DELETE FROM mh_llm_cache c USING j WHERE c.key = ANY(string_to_array(j.cache_key, ','))",
        )
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
        // Notes of descendants a hold kept below a deleted record: none is left to reach.
        // The marks of its users' erasures: the tenant's own is in the ledger. A hash follows the
        // prefix, so that a tenant whose name goes on after a dot keeps its marks.
        sqlx::query("DELETE FROM mh_meta WHERE left(key, length($1)) = $1 AND length(key) = length($1) + 64")
            .bind(format!("state.recalls.erased.{tenant}."))
            .execute(&mut *tx)
            .await?;
        Ok(())
    }

    pub(crate) async fn active_holds(&self, tenant: &str) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar("SELECT count(*) FROM mh_legal_hold WHERE tenant = $1 AND released_at IS NULL").bind(tenant).fetch_one(&self.pool).await?)
    }

    /// The key a text's vector is cached under (`Engine::embed_passages`).
    fn cache_key(&self, text: &str) -> String {
        content_hash(&format!("{}{text}", self.passage_prefix))
    }

    /// Drop the cached vectors of records whose vector was made from the first part of their
    /// text (a round with a long reply, `metadata.vector_chars`): that vector is cached under
    /// the key of the part, which the deletes by the key of the content do not reach. The
    /// part is cut by the function that cut it when it was embedded, not by an SQL
    /// expression that would have to agree with it to the character.
    async fn purge_part_vectors(&self, tx: &mut PgConnection, records: &[(String, serde_json::Value)]) -> anyhow::Result<()> {
        let keys: Vec<String> = records.iter().filter_map(|(content, metadata)| cut_vector_part(content, metadata)).map(|part| self.cache_key(part)).collect();
        if !keys.is_empty() {
            sqlx::query("DELETE FROM mh_embed_cache WHERE hash = ANY($1)").bind(&keys).execute(&mut *tx).await?;
        }
        Ok(())
    }

    /// [`Self::purge_part_vectors`] for the records of a subject that are about to go
    /// (`keep` is the condition that leaves out what a hold keeps).
    async fn purge_subject_part_vectors(&self, tx: &mut PgConnection, tenant: &str, subject: &str, keep: &str) -> anyhow::Result<()> {
        let records: Vec<(String, serde_json::Value)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT m.content, m.metadata FROM mh_memory m WHERE m.tenant = $1 AND m.subject = $2 AND m.metadata ? 'vector_chars' {keep}"
        )))
        .bind(tenant)
        .bind(subject)
        .fetch_all(&mut *tx)
        .await?;
        self.purge_part_vectors(tx, &records).await
    }

    /// The cascade of a batch of purged records, inside the batch's transaction: their cached
    /// vectors, the facts derived from them (kept when a hold matches them), the jobs that read
    /// them with their cached extractions, and a `retention` ledger row for each. Returns the
    /// facts removed.
    async fn purge_cascade(&self, tx: &mut PgConnection, tenant: &str, ids: &[Uuid], subjects: &[String], contents: &[String], alt_hashes: &[String]) -> anyhow::Result<u64> {
        let id_strs: Vec<String> = ids.iter().map(|u| u.to_string()).collect();
        sqlx::query(
            "DELETE FROM mh_embed_cache WHERE hash IN (SELECT encode(sha256(convert_to($1 || c, 'UTF8')), 'hex') FROM unnest($2::text[]) c) \
             OR hash = ANY($3)",
        )
        .bind(&self.passage_prefix)
        .bind(contents)
        .bind(alt_hashes)
        .execute(&mut *tx)
        .await?;
        // A derived fact under a legal hold stays. The ledger must then say exactly what went
        // (`record` rows): a `retention` row is re-applied with the cascade, which would take
        // the kept fact on a restore.
        let kept: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM mh_memory m WHERE m.tenant = $1 AND m.metadata -> 'source_ids' ?| $2::text[] AND {HELD_SQL})"
        )))
        .bind(tenant)
        .bind(&id_strs)
        .fetch_one(&mut *tx)
        .await?;
        let fact_rows: Vec<(Uuid, String, Option<String>, Option<serde_json::Value>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "WITH d AS (DELETE FROM mh_memory m WHERE m.tenant = $1 AND m.metadata -> 'source_ids' ?| $2::text[] AND NOT {HELD_SQL} \
                        RETURNING m.id, m.subject, m.content, m.alt_hash, m.metadata), \
             c AS (DELETE FROM mh_embed_cache c USING d WHERE c.hash = encode(sha256(convert_to($3 || d.content, 'UTF8')), 'hex') OR c.hash = d.alt_hash) \
             SELECT id, subject, CASE WHEN metadata ? 'vector_chars' THEN content END, CASE WHEN metadata ? 'vector_chars' THEN metadata END FROM d"
        )))
        .bind(tenant)
        .bind(&id_strs)
        .bind(&self.passage_prefix)
        .fetch_all(&mut *tx)
        .await?;
        let parts: Vec<(String, serde_json::Value)> = fact_rows.iter().filter_map(|(_, _, c, m)| c.clone().zip(m.clone())).collect();
        self.purge_part_vectors(tx, &parts).await?;
        let fact_rows: Vec<(Uuid, String)> = fact_rows.into_iter().map(|(id, subject, ..)| (id, subject)).collect();
        let facts = fact_rows.len() as i64;
        let read: Vec<Uuid> = ids.iter().copied().chain(fact_rows.iter().map(|(i, _)| *i)).collect();
        spare_waiting(tx, tenant, &read).await?;
        sqlx::query(
            "WITH j AS (DELETE FROM mh_enrich_job WHERE tenant = $1 AND round_ids && $2::uuid[] RETURNING cache_key) \
             DELETE FROM mh_llm_cache c USING j WHERE c.key = ANY(string_to_array(j.cache_key, ','))",
        )
        .bind(tenant)
        .bind(&read)
        .execute(&mut *tx)
        .await?;
        let (mut ledger_subjects, mut ledger_ids) = (subjects.to_vec(), ids.to_vec());
        if kept {
            ledger_ids.extend(fact_rows.iter().map(|(i, _)| *i));
            ledger_subjects.extend(fact_rows.iter().map(|(_, s)| s.clone()));
        }
        sqlx::query(
            "INSERT INTO mh_deletion_ledger (tenant, subject, memory_id, scope, actor) \
             SELECT $1, s, i, $4, 'system' FROM unnest($2::text[], $3::uuid[]) AS t(s, i)",
        )
        .bind(tenant)
        .bind(&ledger_subjects)
        .bind(&ledger_ids)
        .bind(if kept { "record" } else { "retention" })
        .execute(&mut *tx)
        .await?;
        Ok(facts.max(0) as u64)
    }

    async fn count_run(&self, tx: &mut PgConnection, run: &Option<(Uuid, String)>, n: u64) -> anyhow::Result<()> {
        if let Some((id, step)) = run {
            sqlx::query(
                "UPDATE mh_job_run SET updated_at = now(), state = jsonb_set(jsonb_set(state, '{counts}', coalesce(state -> 'counts', '{}'::jsonb), true), \
                   ARRAY['counts', $2], to_jsonb(coalesce((state -> 'counts' ->> $2)::bigint, 0) + $3), true) WHERE id = $1",
            )
            .bind(id)
            .bind(step)
            .bind(n as i64)
            .execute(&mut *tx)
            .await?;
        }
        Ok(())
    }

    /// Drop whole the monthly partitions a rule has made due (TR-DB-04): every row is the
    /// tenant's, older than the rule's days, outside the rule's exceptions and under no hold.
    /// The cascade of its rows, their ledger rows, the run's count and the drop are one
    /// transaction, so a drop that is interrupted leaves the partition as it was. Returns
    /// (partitions dropped, records and derived facts removed).
    async fn drop_due_partitions(&self, tenant: &str, spec: &PurgeSpec) -> anyhow::Result<(u64, u64)> {
        let PurgeAge::OlderThanDays(days) = spec.age else { return Ok((0, 0)) };
        // A bounded pass keeps to its bound: a partition is one unbounded step, so a pass with
        // a batch limit purges by row.
        if spec.kind != MemoryKind::Episodic || spec.scope.is_some() || spec.max_batches.is_some() {
            return Ok((0, 0));
        }
        let cutoff = Utc::now() - chrono::Duration::days(days.min(MAX_AGE_DAYS) as i64);
        let (mut dropped, mut removed) = (0u64, 0u64);
        for name in self.partitions().await? {
            let Some(month) = partition_month(&name) else { continue };
            // Every day of the month is before the cutoff.
            if next_month(month).and_hms_opt(0, 0, 0).expect("midnight").and_utc() > cutoff {
                continue;
            }
            let mut tx = self.pool.begin().await?;
            sqlx::query(HOLD_GUARD_SHARED).bind(tenant).execute(&mut *tx).await?;
            // No write lands in the partition between the check and the drop.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("LOCK TABLE {name} IN ACCESS EXCLUSIVE MODE"))).execute(&mut *tx).await?;
            let mut except = String::new();
            let mut values = vec![];
            for ScopeMatch { level, value } in &spec.except {
                values.push(value.clone());
                except.push_str(&format!(" OR m.{} = ${}", level.column(), values.len() + 2));
            }
            let mut q = sqlx::query_as::<_, (i64, i64)>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*), count(*) FILTER (WHERE m.tenant <> $1 OR m.kind <> 'episodic' OR m.created_at >= $2 OR {HELD_SQL}{except}) FROM {name} m"
            )))
            .bind(tenant)
            .bind(cutoff);
            for v in &values {
                q = q.bind(v);
            }
            let (rows, kept) = q.fetch_one(&mut *tx).await?;
            if kept > 0 {
                // Something in it is not due: its due rows are deleted one by one instead.
                continue;
            }
            // No lower bound on the first page: the smallest id there is belongs to it too.
            let mut after: Option<Uuid> = None;
            let mut n = 0u64;
            loop {
                let batch = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT id, subject, content, alt_hash, metadata FROM {name} WHERE ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT 1000"
                )))
                .bind(after)
                .fetch_all(&mut *tx)
                .await?;
                let Some(last) = batch.last() else { break };
                after = Some(last.try_get("id")?);
                let mut ids = Vec::with_capacity(batch.len());
                let mut subjects = Vec::with_capacity(batch.len());
                let mut contents = Vec::with_capacity(batch.len());
                let mut alt_hashes = vec![];
                for r in &batch {
                    ids.push(r.try_get::<Uuid, _>("id")?);
                    subjects.push(r.try_get::<String, _>("subject")?);
                    let content: String = r.try_get("content")?;
                    // A round with a long reply: the text its vector is cached under goes too.
                    contents.extend(cut_vector_part(&content, &r.try_get("metadata")?).map(String::from));
                    contents.push(content);
                    if let Some(h) = r.try_get::<Option<String>, _>("alt_hash")? {
                        alt_hashes.push(h);
                    }
                }
                // Dropping a table fires no row trigger: what hangs on the rows goes here. First
                // a summary of one of them, which a hold may keep: it is not recalled any more.
                sqlx::query(
                    "UPDATE mh_memory SET status = CASE status WHEN 'quarantined' THEN 'rejected' ELSE 'expired' END, updated_at = greatest(now(), created_at) \
                     WHERE tenant = $1 AND status IN ('committed', 'quarantined', 'candidate') AND id IN (SELECT summary_id FROM mh_consolidation WHERE tenant = $1 AND source_id = ANY($2))",
                )
                .bind(tenant)
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
                for child in ["mh_structured", "mh_code_ref", "mh_link"] {
                    sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {child} WHERE memory_id = ANY($1)"))).bind(&ids).execute(&mut *tx).await?;
                }
                // Where a deletion may be waiting for one of the rows, they go one by one after all: the
                // trigger then hands on what the deletion would have erased below them (GOV-09).
                sqlx::query("DELETE FROM mh_memory WHERE tenant = $1 AND id = ANY($2) AND EXISTS (SELECT 1 FROM mh_deletion_request WHERE tenant = $1 AND status <> 'completed')")
                    .bind(tenant)
                    .bind(&ids)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM mh_deletion_pending WHERE tenant = $1 AND memory_id = ANY($2)").bind(tenant).bind(&ids).execute(&mut *tx).await?;
                sqlx::query("DELETE FROM mh_deletion_kept WHERE tenant = $1 AND memory_id = ANY($2)").bind(tenant).bind(&ids).execute(&mut *tx).await?;
                sqlx::query("DELETE FROM mh_consolidation WHERE tenant = $1 AND (source_id = ANY($2) OR summary_id = ANY($2))").bind(tenant).bind(&ids).execute(&mut *tx).await?;
                n += ids.len() as u64 + self.purge_cascade(&mut tx, tenant, &ids, &subjects, &contents, &alt_hashes).await?;
            }
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {name}"))).execute(&mut *tx).await?;
            self.count_run(&mut tx, &spec.run, n).await?;
            tx.commit().await?;
            self.known_partitions.lock().unwrap().remove(&month);
            tracing::info!(partition = %name, rows, "retention: dropped a monthly partition of episodic memory");
            dropped += 1;
            removed += n;
        }
        Ok((dropped, removed))
    }

    pub(crate) async fn purge_by(&self, tenant: &str, spec: &PurgeSpec) -> anyhow::Result<PurgeOutcome> {
        let mut out = PurgeOutcome { complete: true, ..Default::default() };
        if self.partitioned.load(std::sync::atomic::Ordering::Relaxed) {
            let (dropped, removed) = self.drop_due_partitions(tenant, spec).await?;
            out.partitions_dropped = dropped;
            out.records = removed;
        }
        let (filter, values) = purge_filter(spec);
        let days = days_of(spec);
        // Same cascade as `delete`, in batches so a large purge never holds one huge transaction.
        let sql = format!(
            "DELETE FROM mh_memory WHERE tenant = $1 AND id IN (SELECT m.id FROM mh_memory m WHERE m.tenant = $1 AND m.kind = $2 AND {filter} AND NOT {HELD_SQL} LIMIT 1000) \
             RETURNING id, subject, content, alt_hash, metadata"
        );
        let mut batches = 0usize;
        loop {
            if spec.max_batches.is_some_and(|max| batches >= max) {
                out.complete = false;
                break;
            }
            // In the service scope: the cascade also removes rows of the content-addressed
            // caches, which no tenant's session can see.
            let mut tx = self.pool.begin().await?;
            sqlx::query(HOLD_GUARD_SHARED).bind(tenant).execute(&mut *tx).await?;
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.clone())).bind(tenant).bind(spec.kind.as_str()).bind(days);
            for v in &values {
                q = q.bind(v);
            }
            let rows = q.fetch_all(&mut *tx).await?;
            if rows.is_empty() {
                break;
            }
            let mut ids = Vec::with_capacity(rows.len());
            let mut subjects = Vec::with_capacity(rows.len());
            let mut contents = Vec::with_capacity(rows.len());
            let mut alt_hashes = vec![];
            for r in &rows {
                ids.push(r.try_get::<Uuid, _>("id")?);
                subjects.push(r.try_get::<String, _>("subject")?);
                let content: String = r.try_get("content")?;
                // A round with a long reply: the text its vector is cached under goes too.
                contents.extend(cut_vector_part(&content, &r.try_get("metadata")?).map(String::from));
                contents.push(content);
                if let Some(h) = r.try_get::<Option<String>, _>("alt_hash")? {
                    alt_hashes.push(h);
                }
            }
            let n = rows.len() as u64 + self.purge_cascade(&mut tx, tenant, &ids, &subjects, &contents, &alt_hashes).await?;
            self.count_run(&mut tx, &spec.run, n).await?;
            tx.commit().await?;
            out.records += n;
            batches += 1;
        }
        if self.active_holds(tenant).await? > 0 {
            let mut q =
                sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM mh_memory m WHERE m.tenant = $1 AND m.kind = $2 AND {filter} AND {HELD_SQL}")))
                    .bind(tenant)
                    .bind(spec.kind.as_str())
                    .bind(days);
            for v in &values {
                q = q.bind(v);
            }
            out.held = q.fetch_one(&self.pool).await?.max(0) as u64;
        }
        Ok(out)
    }

    pub(crate) async fn hold_put(&self, h: &LegalHold, audit: &AuditEntry) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        // Waits for deletions of the tenant that are under way; later ones see the hold.
        sqlx::query(HOLD_GUARD_EXCLUSIVE).bind(&h.tenant).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mh_legal_hold (id, tenant, target_kind, target, reason, placed_by, placed_at) VALUES ($1, $2, $3, $4, $5, $6, $7)")
            .bind(h.id)
            .bind(&h.tenant)
            .bind(&h.target_kind)
            .bind(&h.target)
            .bind(&h.reason)
            .bind(&h.placed_by)
            .bind(h.placed_at)
            .execute(&mut *tx)
            .await?;
        self.ledger_hold_changed(&mut tx, &h.tenant, None).await?;
        self.audit_in(&mut tx, &h.tenant, audit).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn hold_release(&self, tenant: &str, id: Uuid, by: &str, audit: &AuditEntry) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        // Waits for deletions of the tenant that are under way, like `hold_put`: a deletion sees
        // the same holds from its first statement to its last.
        sqlx::query(HOLD_GUARD_EXCLUSIVE).bind(tenant).execute(&mut *tx).await?;
        let n = sqlx::query("UPDATE mh_legal_hold SET released_at = now(), released_by = $3 WHERE tenant = $1 AND id = $2 AND released_at IS NULL")
            .bind(tenant)
            .bind(id)
            .bind(by)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Ok(false);
        }
        self.ledger_hold_changed(&mut tx, tenant, Some(id)).await?;
        self.audit_in(&mut tx, tenant, audit).await?;
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn holds(&self, tenant: &str, active_only: bool) -> anyhow::Result<Vec<LegalHold>> {
        let rows = sqlx::query("SELECT * FROM mh_legal_hold WHERE tenant = $1 AND ($2 = false OR released_at IS NULL) ORDER BY placed_at DESC, id LIMIT 1000")
            .bind(tenant)
            .bind(active_only)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(hold_of).collect()
    }

    pub(crate) async fn hold_one(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<LegalHold>> {
        sqlx::query("SELECT * FROM mh_legal_hold WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&self.pool).await?.as_ref().map(hold_of).transpose()
    }

    /// Whether an active hold keeps this record itself.
    pub(crate) async fn held_record(&self, tenant: &str, id: Uuid) -> anyhow::Result<bool> {
        let held: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {HELD_SQL} FROM mh_memory m WHERE m.tenant = $1 AND m.id = $2")))
            .bind(tenant)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(held.unwrap_or(false))
    }

    pub(crate) async fn held(&self, tenant: &str, scope: ForgetScope, value: &str) -> anyhow::Result<u64> {
        // Without an active hold in the tenant nothing is held: no scan.
        if self.active_holds(tenant).await? == 0 {
            return Ok(0);
        }
        let cond = scope_condition(scope);
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM mh_memory m WHERE m.tenant = $1 AND {cond} AND {HELD_SQL}")))
            .bind(tenant)
            .bind(value)
            .fetch_one(&self.pool)
            .await?;
        Ok(n.max(0) as u64)
    }

    async fn note_pending(&self, tx: &mut PgConnection, tenant: &str, request: Uuid, root: Uuid, held: &[Uuid]) -> anyhow::Result<()> {
        if !held.is_empty() {
            // (In the ledger too, by `mh_deletion_pending_ledger`.)
            sqlx::query(
                "INSERT INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at) SELECT $1, $2, i, $3, clock_timestamp() FROM unnest($4::uuid[]) AS t(i) \
                 ON CONFLICT (request_id, memory_id) DO NOTHING",
            )
            .bind(tenant)
            .bind(request)
            .bind(root)
            .bind(held)
            .execute(&mut *tx)
            .await?;
        }
        Ok(())
    }

    /// Write the state of a deletion request, with the holds it may wait for, to the ledger.
    /// `released` is a hold being released, which the row has whatever the two clocks say.
    async fn ledger_request(&self, tx: &mut PgConnection, tenant: &str, id: Uuid, when: RequestRowWhen, released: Option<Uuid>) -> anyhow::Result<()> {
        let row = sqlx::query("SELECT * FROM mh_deletion_request WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&mut *tx).await?;
        let Some(request) = row.as_ref().map(deletion_of).transpose()? else { return Ok(()) };
        let newest: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT detail FROM mh_deletion_ledger WHERE tenant = $1 AND memory_id = $2 AND scope = 'request' ORDER BY id DESC LIMIT 1")
                .bind(tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if !when.due(newest.as_ref(), &request) {
            return Ok(());
        }
        let holds = sqlx::query("SELECT * FROM mh_legal_hold WHERE tenant = $1 AND (released_at IS NULL OR released_at >= $2 OR id = $3) ORDER BY placed_at, id")
            .bind(tenant)
            .bind(request.requested_at)
            .bind(released)
            .fetch_all(&mut *tx)
            .await?;
        let holds = holds.iter().map(hold_of).collect::<anyhow::Result<Vec<_>>>()?;
        sqlx::query("INSERT INTO mh_deletion_ledger (at, tenant, memory_id, scope, actor, detail) VALUES (clock_timestamp(), $1, $2, $3, $4, $5)")
            .bind(tenant)
            .bind(id)
            .bind(LEDGER_REQUEST)
            .bind(request.actor.clone())
            .bind(serde_json::to_value(RequestRow { request, holds })?)
            .execute(&mut *tx)
            .await?;
        Ok(())
    }

    /// A hold was placed or released: the open requests of the ledger may wait for other holds now.
    /// A release is also written for the completed ones whose rows have the hold as active, or a
    /// replay of those rows would place it again.
    async fn ledger_hold_changed(&self, tx: &mut PgConnection, tenant: &str, released: Option<Uuid>) -> anyhow::Result<()> {
        let requests: Vec<Uuid> = sqlx::query_scalar(
            "SELECT r.id FROM mh_deletion_request r WHERE r.tenant = $1 AND (r.status <> 'completed' OR EXISTS ( \
               SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = $1 AND l.memory_id = r.id AND l.scope = 'request' \
                  AND l.detail -> 'holds' @> jsonb_build_array(jsonb_build_object('id', $2::text)))) ORDER BY r.requested_at, r.id",
        )
        .bind(tenant)
        .bind(released.map(|id| id.to_string()))
        .fetch_all(&mut *tx)
        .await?;
        for id in requests {
            self.ledger_request(tx, tenant, id, RequestRowWhen::Known, released).await?;
        }
        Ok(())
    }

    /// Re-apply a `request` row: the request as it then was, and its holds. Returns the holds' ids.
    async fn request_reapply(&self, tx: &mut PgConnection, e: &LedgerEntry) -> anyhow::Result<Vec<Uuid>> {
        let RequestRow { request, holds } = e.detail_as()?;
        for h in &holds {
            // Placed since the backup, or released since: the later state wins, and a release is
            // never undone.
            sqlx::query(
                "INSERT INTO mh_legal_hold (id, tenant, target_kind, target, reason, placed_by, placed_at, released_by, released_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (id) DO UPDATE SET released_by = EXCLUDED.released_by, released_at = EXCLUDED.released_at \
                 WHERE mh_legal_hold.released_at IS NULL AND EXCLUDED.released_at IS NOT NULL",
            )
            .bind(h.id)
            .bind(&h.tenant)
            .bind(&h.target_kind)
            .bind(&h.target)
            .bind(&h.reason)
            .bind(&h.placed_by)
            .bind(h.placed_at)
            .bind(&h.released_by)
            .bind(h.released_at)
            .execute(&mut *tx)
            .await?;
        }
        if self.deletion_write(tx, &request).await? > 0 && request.status == DeletionStatus::Completed {
            if let Some(a) = e.certificate_event(&request) {
                self.audit_in(tx, &request.tenant, &a).await?;
            }
            sqlx::query("DELETE FROM mh_deletion_pending WHERE tenant = $1 AND request_id = $2").bind(&request.tenant).bind(request.id).execute(&mut *tx).await?;
        }
        Ok(holds.iter().map(|h| h.id).collect())
    }

    /// Take one record out of the queue (`IntakeQueue::discard`), with the promotions of it that
    /// are queued. One that was only queued gets its ledger row here, with the removal: there is no
    /// stored record whose deletion would write it, and a backup taken while it was queued still
    /// holds it (TR-WF-03).
    pub(crate) async fn discard_record(&self, tx: &mut PgConnection, tenant: &str, id: Uuid) -> anyhow::Result<u64> {
        let subjects: Vec<String> = sqlx::query_scalar(
            "UPDATE mh_intake SET record_ids = array_remove(record_ids, $2), \
               payload = jsonb_set(payload, '{records}', coalesce((SELECT jsonb_agg(r) FROM jsonb_array_elements(payload -> 'records') r \
                                                                     WHERE r -> 'memory' ->> 'id' <> $2::text), '[]'::jsonb)) \
             WHERE tenant = $1 AND record_ids @> ARRAY[$2] AND payload IS NOT NULL AND status IN ('pending', 'running', 'dead') RETURNING subject",
        )
        .bind(tenant)
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        if let Some(subject) = subjects.first() {
            self.ledger_discarded(tx, tenant, subject, &[id]).await?;
        }
        sqlx::query("DELETE FROM mh_intake WHERE tenant = $1 AND cardinality(record_ids) = 0 AND status IN ('pending', 'running', 'dead')").bind(tenant).execute(&mut *tx).await?;
        // A promotion of this record that is still queued (or set aside with its content)
        // goes with it (MEM-05): it is no longer readable by its id, and never written.
        // Each with a ledger row of its own: this record may stay under a legal hold, and then no
        // row of it would take the promotion from a restored queue.
        let promoted: Vec<(String, Vec<Uuid>)> = sqlx::query_as(
            "DELETE FROM mh_intake WHERE tenant = $1 AND payload IS NOT NULL \
             AND jsonb_path_exists(payload, '$.records[*].memory.metadata.promoted_from[*] ? (@ == $id)', jsonb_build_object('id', $2::text)) \
             RETURNING subject, record_ids",
        )
        .bind(tenant)
        .bind(id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        for (subject, ids) in &promoted {
            self.ledger_discarded(tx, tenant, subject, ids).await?;
        }
        Ok((subjects.len() + promoted.len()) as u64)
    }

    /// The ledger rows of queued records that were discarded and never stored: exact ones, since a
    /// discard erases nothing stored. (An import can bring a record that names one of these as its
    /// source; a replay leaves it, as the discard did.)
    pub(crate) async fn ledger_discarded(&self, tx: &mut PgConnection, tenant: &str, subject: &str, ids: &[Uuid]) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor) SELECT clock_timestamp(), $1, $2, i, 'record', 'intake.discard' FROM unnest($3::uuid[]) AS t(i) \
             WHERE NOT EXISTS (SELECT 1 FROM mh_memory m WHERE m.tenant = $1 AND m.id = i)",
        )
        .bind(tenant)
        .bind(subject)
        .bind(ids)
        .execute(&mut *tx)
        .await?;
        Ok(())
    }

    /// The first step of a transaction that erases for a request: refused once the request is
    /// completed, and the request is not completed until the transaction ends. So a completion
    /// sees every record noted by an erasure before it, and nothing is noted or erased after it. An
    /// execution that was stopped for longer than its lease, and goes on after another has finished
    /// the request, would otherwise erase what was written since: a later record of the same subject
    /// or source was never asked to go. A lease looked at before the transaction can't tell; the
    /// request's own row, locked in it, does.
    pub(crate) async fn deletion_fence(&self, tx: &mut PgConnection, tenant: &str, request: Uuid) -> anyhow::Result<()> {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM mh_deletion_request WHERE tenant = $1 AND id = $2 FOR NO KEY UPDATE")
            .bind(tenant)
            .bind(request)
            .fetch_optional(&mut *tx)
            .await?;
        anyhow::ensure!(status.as_deref() != Some("completed"), "deletion request {request} is completed: nothing more is erased for it");
        // What the erasures of this transaction leave is noted by them, not handed on (`mh_memory_pending_ad`).
        sqlx::query("SELECT set_config('memhouse.erasing', $1, true)").bind(request.to_string()).execute(&mut *tx).await?;
        Ok(())
    }

    /// Whether the record is still the one noted under the request; it then stays so until the
    /// transaction ends. The caller read the note earlier: the record may have gone since, its note
    /// with it, and an import may have brought another one under its id.
    ///
    /// The same for a record that the caller found by the scope of the request: whether it still matches.
    /// Not if there is none any more: another may come under its id at any moment, and what names the id
    /// may be of such a one. Nothing is lost by that: whatever took the record the caller found has
    /// noted under the request what it left below it (`mh_memory_pending_ad`). (Not for a forget that
    /// names the id.)
    async fn still_meant(&self, tx: &mut PgConnection, tenant: &str, id: Uuid, noted: bool, step: &DeletionStep<'_>) -> anyhow::Result<bool> {
        if !noted && step.scope == ForgetScope::Record {
            return Ok(true);
        }
        // The locks of `delete_step`, in its order, before the record's own.
        sqlx::query(HOLD_GUARD_SHARED).bind(tenant).execute(&mut *tx).await?;
        let subject: Option<String> = sqlx::query_scalar("SELECT subject FROM mh_memory WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&mut *tx).await?;
        let Some(subject) = subject else { return Ok(false) };
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(&subject).execute(&mut *tx).await?;
        // The note is looked for once the record is locked, by a statement of its own, which sees
        // what was committed until then. If the record has gone meanwhile there is nothing locked, and
        // that statement could see one that can still be replaced before `delete_step`: a later pass takes it.
        if sqlx::query("SELECT 1 FROM mh_memory WHERE tenant = $1 AND id = $2 FOR UPDATE").bind(tenant).bind(id).fetch_optional(&mut *tx).await?.is_none() {
            return Ok(false);
        }
        if !noted {
            let sql = format!("SELECT coalesce({}, false) FROM mh_memory m WHERE m.tenant = $1 AND m.id = $3", scope_condition(step.scope));
            return Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(tenant).bind(step.value).bind(id).fetch_one(&mut *tx).await?);
        }
        Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mh_deletion_pending WHERE tenant = $1 AND request_id = $2 AND memory_id = $3)")
            .bind(tenant)
            .bind(step.request)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?)
    }

    /// Add what an erasure removed to its request, in the erasure's transaction.
    pub(crate) async fn deletion_count(&self, tx: &mut PgConnection, tenant: &str, request: Uuid, n: u64) -> anyhow::Result<()> {
        if n > 0 {
            sqlx::query("UPDATE mh_deletion_request SET deleted = CASE WHEN scope = 'record' THEN greatest(deleted, $3) ELSE deleted + $3 END WHERE tenant = $1 AND id = $2 AND status <> 'completed'")
                .bind(tenant)
                .bind(request)
                .bind(n as i64)
                .execute(&mut *tx)
                .await?;
            self.ledger_count(tx, tenant, request).await?;
        }
        Ok(())
    }

    /// The count of an open request that the ledger has, after an erasure added to it.
    async fn ledger_count(&self, tx: &mut PgConnection, tenant: &str, request: Uuid) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO mh_deletion_ledger (at, tenant, memory_id, scope, actor, detail) \
             SELECT clock_timestamp(), r.tenant, r.id, $3, r.actor, jsonb_build_object('deleted', r.deleted) FROM mh_deletion_request r \
              WHERE r.tenant = $1 AND r.id = $2 AND r.status <> 'completed' \
                AND EXISTS (SELECT 1 FROM mh_deletion_ledger l WHERE l.tenant = $1 AND l.memory_id = $2 AND l.scope = 'request')",
        )
        .bind(tenant)
        .bind(request)
        .bind(LEDGER_COUNT)
        .execute(&mut *tx)
        .await?;
        Ok(())
    }

    /// `Store::erase_for`.
    pub(crate) async fn erase_requested(&self, tenant: &str, what: Erase<'_>, actor: &str, step: &DeletionStep<'_>) -> anyhow::Result<Erasure> {
        match what {
            Erase::Record(id) | Erase::Pending(id) => {
                let mut tx = self.pool.begin().await?;
                self.deletion_fence(&mut tx, tenant, step.request).await?;
                if !self.still_meant(&mut tx, tenant, id, matches!(what, Erase::Pending(_)), step).await? {
                    return Ok(Erasure { deleted: 0, complete: true, queued: false });
                }
                // The queue first: this waits for an insert of the record in progress, and the
                // delete then sees what it wrote. (A forget by source, user or agent has taken
                // its proposals out by then; a noted record is not the one the forget names.)
                let queued = step.scope == ForgetScope::Record && matches!(what, Erase::Record(_)) && self.discard_record(&mut tx, tenant, id).await? > 0;
                let deleted = self.delete_step(&mut tx, tenant, id, true, true, Some(step), step.names(id)).await?;
                if let Some(d) = &deleted {
                    self.ledger_deleted(&mut tx, tenant, id, d, actor).await?;
                }
                let counted = deleted.map_or(queued as u64, |d| d.counted);
                self.deletion_count(&mut tx, tenant, step.request, counted).await?;
                tx.commit().await?;
                Ok(Erasure { deleted: counted, complete: true, queued })
            }
            Erase::Subject(subject) => Ok(Erasure { deleted: self.delete_subject_for(tenant, subject, actor, true, Some(step.request)).await?, complete: true, queued: false }),
            Erase::Tenant => {
                let e = self.erase_tenant_for(tenant, actor, Some(step.request)).await?;
                Ok(Erasure { deleted: e.deleted, complete: e.complete, queued: false })
            }
        }
    }

    pub(crate) async fn held_for(&self, tenant: &str, step: &DeletionStep<'_>) -> anyhow::Result<u64> {
        if self.active_holds(tenant).await? == 0 {
            return Ok(0);
        }
        let cond = scope_condition(step.scope);
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM mh_memory m WHERE m.tenant = $1 AND ({cond} OR m.id IN (SELECT p.memory_id FROM mh_deletion_pending p WHERE p.request_id = $3)) AND {HELD_SQL}"
        )))
        .bind(tenant)
        .bind(step.value)
        .bind(step.request)
        .fetch_one(&self.pool)
        .await?;
        Ok(n.max(0) as u64)
    }

    pub(crate) async fn pending_of(&self, tenant: &str, request: Uuid, limit: usize) -> anyhow::Result<Vec<PendingErasure>> {
        let rows: Vec<(Uuid, Uuid, DateTime<Utc>, Vec<Uuid>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT * FROM (SELECT p.memory_id, p.root_id, p.noted_at, ARRAY(SELECT h.id {HOLDS_OF_SQL} ORDER BY h.placed_at, h.id) AS holds \
               FROM mh_deletion_pending p JOIN mh_memory m ON m.tenant = p.tenant AND m.id = p.memory_id WHERE p.tenant = $1 AND p.request_id = $2) q \
             ORDER BY cardinality(q.holds) > 0, q.memory_id LIMIT $3"
        )))
        .bind(tenant)
        .bind(request)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(memory_id, root_id, noted_at, holds)| PendingErasure { memory_id, root_id, noted_at, holds }).collect())
    }

    async fn deletion_write(&self, tx: &mut PgConnection, d: &DeletionRequest) -> anyhow::Result<u64> {
        Ok(sqlx::query(
            "INSERT INTO mh_deletion_request (id, tenant, scope, value, actor, requested_at, status, completed_at, deleted, held, executions, canaries, certificate) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
             ON CONFLICT (id) DO UPDATE SET status = EXCLUDED.status, completed_at = EXCLUDED.completed_at, held = EXCLUDED.held, certificate = EXCLUDED.certificate, \
               deleted = greatest(mh_deletion_request.deleted, EXCLUDED.deleted), executions = greatest(mh_deletion_request.executions, EXCLUDED.executions) \
             WHERE mh_deletion_request.status <> 'completed'",
        )
        .bind(d.id)
        .bind(&d.tenant)
        .bind(d.scope.as_str())
        .bind(&d.value)
        .bind(&d.actor)
        .bind(d.requested_at)
        .bind(d.status.as_str())
        .bind(d.completed_at)
        .bind(d.deleted as i64)
        .bind(d.held as i64)
        .bind(d.executions as i32)
        .bind(serde_json::to_value(&d.canaries)?)
        .bind(d.certificate.as_ref().map(serde_json::to_value).transpose()?)
        .execute(&mut *tx)
        .await?
        .rows_affected())
    }

    pub(crate) async fn deletion_store(&self, d: &DeletionRequest, audit: Option<&AuditEntry>) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if d.status == DeletionStatus::Completed {
            // Another erasure under way may be handing this request what it leaves (`mh_memory_pending_ad`),
            // which nothing sees before that commits. One that starts later finds the request completed.
            // The request's row first, as an erasure for it does (`deletion_fence`).
            sqlx::query("SELECT 1 FROM mh_deletion_request WHERE tenant = $1 AND id = $2 FOR NO KEY UPDATE").bind(&d.tenant).bind(d.id).execute(&mut *tx).await?;
            sqlx::query(HOLD_GUARD_EXCLUSIVE).bind(&d.tenant).execute(&mut *tx).await?;
        }
        let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mh_deletion_request WHERE id = $1)").bind(d.id).fetch_one(&mut *tx).await?;
        let new;
        let d = if known {
            d
        } else {
            // A new request waits for the erasures of the tenant that are under way, like `hold_put`. Each
            // erasure then either has ended before the request, whose matches no longer hold what it took,
            // or sees the request and notes under it what it leaves below a match (`mh_memory_pending_ad`).
            sqlx::query(HOLD_GUARD_EXCLUSIVE).bind(&d.tenant).execute(&mut *tx).await?;
            let mut d = d.clone();
            if d.scope != ForgetScope::Record {
                // Sampled before the wait: what is gone by now is not this request's to answer for.
                let ids: Vec<Uuid> = d.canaries.iter().map(|c| c.id).collect();
                let there: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM mh_memory WHERE tenant = $1 AND id = ANY($2)").bind(&d.tenant).bind(&ids).fetch_all(&mut *tx).await?;
                d.canaries.retain(|c| there.contains(&c.id));
            }
            new = d;
            &new
        };
        let written = self.deletion_write(&mut tx, d).await?;
        match d.status {
            DeletionStatus::Held if written > 0 => self.ledger_request(&mut tx, &d.tenant, d.id, RequestRowWhen::Changed, None).await?,
            // Only of a request a hold delayed: the ledger has it, and must not leave it open.
            DeletionStatus::Completed if written > 0 => self.ledger_request(&mut tx, &d.tenant, d.id, RequestRowWhen::Known, None).await?,
            _ => {}
        }
        // (Nothing is written, too, while a noted record is still there, or with a certificate that
        // counts less than the request: `mh_deletion_unfinished`.)
        if d.status == DeletionStatus::Completed && written > 0 {
            sqlx::query("DELETE FROM mh_deletion_pending WHERE tenant = $1 AND request_id = $2").bind(&d.tenant).bind(d.id).execute(&mut *tx).await?;
        }
        // The certificate's event is written with the completion, and only by the call that completes it.
        if let Some(a) = audit.filter(|_| written > 0) {
            self.audit_in(&mut tx, &d.tenant, a).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn deletion_one(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<DeletionRequest>> {
        sqlx::query("SELECT * FROM mh_deletion_request WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&self.pool).await?.as_ref().map(deletion_of).transpose()
    }

    pub(crate) async fn deletion_add(&self, tenant: &str, id: Uuid, deleted: u64) -> anyhow::Result<Option<DeletionRequest>> {
        // A sum in the database: two executions each add their own count, neither overwrites.
        let mut tx = self.pool.begin().await?;
        let row =
            sqlx::query("UPDATE mh_deletion_request SET deleted = CASE WHEN scope = 'record' THEN greatest(deleted, $3) ELSE deleted + $3 END, executions = executions + 1 WHERE tenant = $1 AND id = $2 AND status <> 'completed' RETURNING *")
                .bind(tenant)
                .bind(id)
                .bind(deleted as i64)
                .fetch_optional(&mut *tx)
                .await?;
        if deleted > 0 {
            self.ledger_count(&mut tx, tenant, id).await?;
        }
        tx.commit().await?;
        match row {
            Some(r) => Ok(Some(deletion_of(&r)?)),
            // Completed meanwhile (or unknown): as it is.
            None => self.deletion_one(tenant, id).await,
        }
    }

    pub(crate) async fn deletion_open(&self, tenant: &str, after: Option<(DateTime<Utc>, Uuid)>, limit: usize) -> anyhow::Result<Vec<DeletionRequest>> {
        let rows = sqlx::query(
            "SELECT * FROM mh_deletion_request WHERE tenant = $1 AND status <> 'completed' AND ($2::timestamptz IS NULL OR (requested_at, id) > ($2, $3)) \
             ORDER BY requested_at, id LIMIT $4",
        )
        .bind(tenant)
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(deletion_of).collect()
    }

    pub(crate) async fn deletion_list(&self, tenant: &str, status: Option<DeletionStatus>, limit: usize) -> anyhow::Result<Vec<DeletionRequest>> {
        let rows = sqlx::query("SELECT * FROM mh_deletion_request WHERE tenant = $1 AND ($2::text IS NULL OR status = $2) ORDER BY requested_at DESC, id LIMIT $3")
            .bind(tenant)
            .bind(status.map(|s| s.as_str()))
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(deletion_of).collect()
    }

    pub(crate) async fn canaries_of(&self, tenant: &str, scope: ForgetScope, value: &str, limit: usize) -> anyhow::Result<Vec<Canary>> {
        let cond = scope_condition(scope);
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT m.id, m.subject, encode(sha256(convert_to($3 || m.content, 'UTF8')), 'hex') AS vec_hash, m.alt_hash, \
                    CASE WHEN m.metadata ? 'vector_chars' THEN m.content END AS cut_content, m.metadata -> 'vector_chars' AS vector_chars \
             FROM mh_memory m WHERE m.tenant = $1 AND {cond} ORDER BY m.id LIMIT $4"
        )))
        .bind(tenant)
        .bind(value)
        .bind(&self.passage_prefix)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                let mut vector_hashes = vec![r.try_get::<String, _>("vec_hash")?];
                vector_hashes.extend(r.try_get::<Option<String>, _>("alt_hash")?);
                // A round with a long reply: the key its vector is cached under.
                if let Some(content) = r.try_get::<Option<String>, _>("cut_content")? {
                    let metadata = serde_json::json!({ "vector_chars": r.try_get::<Option<serde_json::Value>, _>("vector_chars")? });
                    vector_hashes.extend(cut_vector_part(&content, &metadata).map(|p| self.cache_key(p)));
                }
                Ok(Canary { id: r.try_get("id")?, subject: r.try_get("subject")?, vector_hashes })
            })
            .collect()
    }

    pub(crate) async fn probe(&self, tenant: &str, canaries: &[Canary]) -> anyhow::Result<CanaryReport> {
        if canaries.is_empty() {
            return Ok(CanaryReport::default());
        }
        let ids: Vec<Uuid> = canaries.iter().map(|c| c.id).collect();
        let id_strs: Vec<String> = ids.iter().map(|u| u.to_string()).collect();
        let hashes: Vec<String> = canaries.iter().flat_map(|c| c.vector_hashes.iter().cloned()).collect();
        let count = |sql: &'static str| sqlx::query_scalar::<_, i64>(sql);
        let records = count("SELECT count(*) FROM mh_memory WHERE tenant = $1 AND id = ANY($2)").bind(tenant).bind(&ids).fetch_one(&self.pool).await?;
        let representations = count(
            "SELECT (SELECT count(*) FROM mh_structured WHERE memory_id = ANY($1)) + (SELECT count(*) FROM mh_code_ref WHERE memory_id = ANY($1)) \
                  + (SELECT count(*) FROM mh_link WHERE memory_id = ANY($1))",
        )
        .bind(&ids)
        .fetch_one(&self.pool)
        .await?;
        let cached_vectors = count("SELECT count(*) FROM mh_embed_cache WHERE hash = ANY($1)").bind(&hashes).fetch_one(&self.pool).await?;
        let derived = count(
            "SELECT count(*) FROM mh_memory WHERE tenant = $1 AND (metadata -> 'source_ids' ?| $2::text[] OR (metadata ? 'promoted_from' AND metadata -> 'promoted_from' ?| $2::text[]))",
        )
        .bind(tenant)
        .bind(&id_strs)
        .fetch_one(&self.pool)
        .await?;
        let queued = count("SELECT count(*) FROM mh_intake WHERE tenant = $1 AND record_ids && $2::uuid[] AND (payload IS NOT NULL OR status IN ('pending', 'running'))")
            .bind(tenant)
            .bind(&ids)
            .fetch_one(&self.pool)
            .await?;
        let jobs = count("SELECT count(*) FROM mh_enrich_job WHERE tenant = $1 AND round_ids && $2::uuid[]").bind(tenant).bind(&ids).fetch_one(&self.pool).await?;
        let u = |n: i64| n.max(0) as u64;
        Ok(CanaryReport { records: u(records), representations: u(representations), cached_vectors: u(cached_vectors), derived: u(derived), queued: u(queued), jobs: u(jobs) })
    }

    pub(crate) async fn job_open(&self, tenant: &str, job: &str) -> anyhow::Result<JobRun> {
        let id = Uuid::new_v4();
        // The partial unique index makes the second of two racing passes take the first one's run.
        let created: Option<Uuid> = sqlx::query_scalar("INSERT INTO mh_job_run (id, tenant, job) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING RETURNING id")
            .bind(id)
            .bind(tenant)
            .bind(job)
            .fetch_optional(&self.pool)
            .await?;
        let r =
            sqlx::query("SELECT id, state, started_at FROM mh_job_run WHERE tenant = $1 AND job = $2 AND finished_at IS NULL").bind(tenant).bind(job).fetch_one(&self.pool).await?;
        Ok(JobRun { id: r.try_get("id")?, tenant: tenant.into(), job: job.into(), state: r.try_get("state")?, started_at: r.try_get("started_at")?, resumed: created.is_none() })
    }

    pub(crate) async fn job_counted(&self, run: Uuid, step: &str) -> anyhow::Result<u64> {
        let n: Option<i64> =
            sqlx::query_scalar("SELECT (state -> 'counts' ->> $2)::bigint FROM mh_job_run WHERE id = $1").bind(run).bind(step).fetch_optional(&self.pool).await?.flatten();
        Ok(n.unwrap_or(0).max(0) as u64)
    }

    pub(crate) async fn job_step(&self, run: Uuid, step: &str, audit: Option<&AuditEntry>) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let tenant: Option<String> = sqlx::query_scalar(
            "UPDATE mh_job_run SET updated_at = now(), state = jsonb_set(state, '{done}', coalesce(state -> 'done', '[]'::jsonb) || to_jsonb($2::text), true) \
             WHERE id = $1 AND NOT coalesce(state -> 'done', '[]'::jsonb) ? $2 RETURNING tenant",
        )
        .bind(run)
        .bind(step)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(tenant) = tenant else { return Ok(false) };
        if let Some(a) = audit {
            self.audit_in(&mut tx, &tenant, a).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn head(&self) -> anyhow::Result<Option<AuditHead>> {
        let r = sqlx::query("SELECT id, hash, at FROM mh_audit ORDER BY id DESC LIMIT 1").fetch_optional(&self.pool).await?;
        r.map(|r| Ok(AuditHead { id: r.try_get("id")?, hash: r.try_get("hash")?, at: r.try_get("at")? })).transpose()
    }

    pub(crate) async fn ledger(&self) -> anyhow::Result<Vec<LedgerEntry>> {
        let rows = sqlx::query("SELECT at, tenant, subject, memory_id, scope, actor, detail FROM mh_deletion_ledger ORDER BY id").fetch_all(&self.pool).await?;
        rows.iter()
            .map(|r| {
                Ok(LedgerEntry {
                    at: r.try_get("at")?,
                    tenant: r.try_get("tenant")?,
                    subject: r.try_get("subject")?,
                    memory_id: r.try_get("memory_id")?,
                    scope: r.try_get("scope")?,
                    actor: r.try_get("actor")?,
                    detail: r.try_get("detail")?,
                })
            })
            .collect()
    }

    /// Take one record out of every proposal that still holds it with its content; a proposal
    /// left without records goes, the other records stay queued. With `promotions`, queued
    /// promotions of the record go too.
    async fn unqueue_in(&self, tx: &mut PgConnection, tenant: &str, id: Uuid, promotions: bool) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE mh_intake SET record_ids = array_remove(record_ids, $2), \
               payload = jsonb_set(payload, '{records}', coalesce((SELECT jsonb_agg(r) FROM jsonb_array_elements(payload -> 'records') r \
                                                                     WHERE r -> 'memory' ->> 'id' <> $2::text), '[]'::jsonb)) \
             WHERE tenant = $1 AND record_ids @> ARRAY[$2] AND payload IS NOT NULL",
        )
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM mh_intake WHERE tenant = $1 AND cardinality(record_ids) = 0 AND status IN ('pending', 'running', 'dead')").bind(tenant).execute(&mut *tx).await?;
        if promotions {
            sqlx::query(
                "DELETE FROM mh_intake q WHERE q.tenant = $1 AND q.payload IS NOT NULL AND EXISTS ( \
                   SELECT 1 FROM jsonb_array_elements(q.payload -> 'records') r, \
                                 jsonb_array_elements_text(CASE WHEN jsonb_typeof(r -> 'memory' -> 'metadata' -> 'promoted_from') = 'array' \
                                                                THEN r -> 'memory' -> 'metadata' -> 'promoted_from' ELSE '[]'::jsonb END) s \
                   WHERE s = $2::text)",
            )
            .bind(tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        Ok(())
    }

    /// Re-apply a ledger to a restored database (TR-WF-03), in one transaction; a row already
    /// in the ledger is not applied twice. Legal holds do not stop it: the ledger says
    /// what was deleted, and a hold that the restore brought back is no reason to bring the
    /// data back with it.
    pub(crate) async fn ledger_replay(&self, entries: &[LedgerEntry], actor: &str, tenant: &str, mut detail: serde_json::Value) -> anyhow::Result<Reapplied> {
        anyhow::ensure!(detail.is_object() || detail.is_null(), "the detail of a restore is a JSON object");
        // The detail is part of it: one record can be noted under two requests at one time.
        type Key = (i64, String, Option<String>, Option<Uuid>, String, Option<serde_json::Value>);
        let key = |e: &LedgerEntry| -> Key { (e.at.timestamp_micros(), e.tenant.clone(), e.subject.clone(), e.memory_id, e.scope.clone(), e.detail.clone()) };
        let mut known: HashSet<Key> = self.ledger().await?.iter().map(key).collect();
        let mut rep = Reapplied { given: entries.len() as u64, ..Default::default() };
        let mut ordered: Vec<&LedgerEntry> = entries.iter().collect();
        ordered.sort_by_key(|e| e.at);
        // Refused before anything is applied: an unknown kind of deletion left out would be an erasure undone.
        let known_scope = |s: &str| {
            ["memory", "retention", "record", "record-reset", "subject", "subject-reset", "tenant", LEDGER_KEPT, LEDGER_REQUEST, LEDGER_COUNT].contains(&s)
                || ledger_effect(s).is_some()
        };
        if let Some(e) = ordered.iter().find(|e| !known_scope(&e.scope)) {
            anyhow::bail!("unknown deletion-ledger scope {:?} (row of {}); nothing was applied", e.scope, e.at.to_rfc3339());
        }
        // One transaction for the whole replay, its ledger rows, its audit events and the end
        // of the sessions: a restored database is never left with half its deletions, and a
        // row that cannot be applied leaves nothing applied.
        let mut tx = self.pool.begin().await?;
        // Erasures like any other: a new deletion request waits for them (`deletion_store`). Rows
        // that bring a request and its holds wait like those do. The rows of the requests first, as an
        // erasure for one does (`deletion_fence`), or the two would block each other.
        let requests: Vec<Uuid> = ordered.iter().filter(|e| [LEDGER_REQUEST, LEDGER_COUNT].contains(&e.scope.as_str())).filter_map(|e| e.memory_id).collect();
        sqlx::query("SELECT 1 FROM mh_deletion_request WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE").bind(&requests).execute(&mut *tx).await?;
        // Then each guard once, in one order and as strong as any of its rows needs: two transactions
        // that share one and then both want it alone would block each other. (By the guard's
        // own key: two tenants can have the same.)
        let (tenants, alone): (Vec<&str>, Vec<bool>) = ordered.iter().map(|e| (e.tenant.as_str(), e.scope == LEDGER_REQUEST)).unzip();
        let guards: Vec<(String, bool)> = sqlx::query_as(
            "SELECT min(g.tenant), bool_or(g.alone) FROM unnest($1::text[], $2::bool[]) AS g(tenant, alone) GROUP BY hashtext(g.tenant) ORDER BY hashtext(g.tenant)",
        )
        .bind(&tenants)
        .bind(&alone)
        .fetch_all(&mut *tx)
        .await?;
        for (tenant, alone) in guards {
            sqlx::query(if alone { HOLD_GUARD_EXCLUSIVE } else { HOLD_GUARD_SHARED }).bind(tenant).execute(&mut *tx).await?;
        }
        // Retention writes a row per record: one event per tenant says how many, not one each.
        // (By the row's own scope: an exact `record` or `record-reset` row is not a retention purge.)
        let mut retention: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
        for e in ordered {
            let k = key(e);
            if known.contains(&k) {
                rep.known += 1;
                continue;
            }
            let mut request_holds = vec![];
            let removed = match e.scope.as_str() {
                LEDGER_KEPT => {
                    let id = e.memory_id.ok_or_else(|| anyhow::anyhow!("a `{}` ledger row of {} without a memory id", e.scope, e.at.to_rfc3339()))?;
                    let row: KeptRow = e.detail_as()?;
                    // (Only of a record the backup has: a note stands for one that is there. Its
                    // ledger row is this one.)
                    sqlx::query("SELECT set_config('memhouse.ledger_given', 'on', true)").execute(&mut *tx).await?;
                    sqlx::query(
                        "INSERT INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at) \
                         SELECT $1, $2, $3, $4, $5 WHERE EXISTS (SELECT 1 FROM mh_memory WHERE tenant = $1 AND id = $3) ON CONFLICT (request_id, memory_id) DO NOTHING",
                    )
                    .bind(&e.tenant)
                    .bind(row.request)
                    .bind(id)
                    .bind(row.root)
                    .bind(e.at)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query("SELECT set_config('memhouse.ledger_given', '', true)").execute(&mut *tx).await?;
                    0
                }
                LEDGER_COUNT => {
                    let id = e.memory_id.ok_or_else(|| anyhow::anyhow!("a `{}` ledger row of {} without its request", e.scope, e.at.to_rfc3339()))?;
                    let CountRow { deleted } = e.detail_as()?;
                    sqlx::query("UPDATE mh_deletion_request SET deleted = greatest(deleted, $3) WHERE tenant = $1 AND id = $2 AND status <> 'completed'")
                        .bind(&e.tenant)
                        .bind(id)
                        .bind(deleted as i64)
                        .execute(&mut *tx)
                        .await?;
                    0
                }
                LEDGER_REQUEST => {
                    request_holds = self.request_reapply(&mut tx, e).await?;
                    0
                }
                s if ledger_effect(s).is_some() => {
                    let reason = ledger_effect(s).flatten();
                    let id = e.memory_id.ok_or_else(|| anyhow::anyhow!("a `{}` ledger row of {} without a memory id", e.scope, e.at.to_rfc3339()))?;
                    crate::consolidation::reapply(&mut tx, e, id, reason).await?;
                    0
                }
                "record" | "record-reset" => {
                    let id = e.memory_id.ok_or_else(|| anyhow::anyhow!("a `{}` ledger row of {} without a memory id", e.scope, e.at.to_rfc3339()))?;
                    let removed = self.delete_exact_in(&mut tx, &e.tenant, id, e.scope == "record").await?;
                    // Whether or not the backup holds the record itself: a copy of it still
                    // queued leaves its proposal, and so does a queued promotion of it (the
                    // deletion took both), or the restored queue would write them again.
                    self.unqueue_in(&mut tx, &e.tenant, id, true).await?;
                    removed
                }
                "memory" | "retention" => {
                    let id = e.memory_id.ok_or_else(|| anyhow::anyhow!("a `{}` ledger row of {} without a memory id", e.scope, e.at.to_rfc3339()))?;
                    // Retention keeps what was promoted from a purged record; a deletion does not.
                    let removed = self.delete_in(&mut tx, &e.tenant, id, e.scope == "memory", false).await?.map_or(0, |d| d.ids.len() as u64);
                    // The backup may hold the record still queued: it leaves its proposal, or the
                    // restored queue would write it again; so does a queued promotion of a deleted
                    // one, also when the backup does not hold the record itself.
                    self.unqueue_in(&mut tx, &e.tenant, id, e.scope == "memory").await?;
                    removed
                }
                "subject" | "subject-reset" => {
                    let subject = e.subject.as_deref().ok_or_else(|| anyhow::anyhow!("a `{}` ledger row of {} without a subject", e.scope, e.at.to_rfc3339()))?;
                    self.erase_subject_in(&mut tx, &e.tenant, subject, e.scope == "subject", false).await?.0
                }
                _ => {
                    let mut n = 0;
                    let subjects: Vec<String> = sqlx::query_scalar("SELECT DISTINCT subject FROM mh_memory WHERE tenant = $1").bind(&e.tenant).fetch_all(&mut *tx).await?;
                    for s in subjects {
                        n += self.erase_subject_in(&mut tx, &e.tenant, &s, true, false).await?.0;
                    }
                    self.erase_tenant_rest(&mut tx, &e.tenant).await?;
                    n
                }
            };
            sqlx::query("INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor, detail) VALUES ($1, $2, $3, $4, $5, $6, $7)")
                .bind(e.at)
                .bind(&e.tenant)
                .bind(&e.subject)
                .bind(e.memory_id)
                .bind(&e.scope)
                .bind(&e.actor)
                .bind(&e.detail)
                .execute(&mut *tx)
                .await?;
            if e.scope == LEDGER_REQUEST {
                // (`memory_id` of such a row is the request's.)
                let detail = serde_json::json!({ "scope": e.scope, "request": e.memory_id, "holds": request_holds, "deleted_at": e.at, "deleted_by": e.actor, "records": 0 });
                let a = AuditEntry { actor: actor.into(), action: "deletion.reapply".into(), subject: None, memory_id: None, detail };
                self.audit_in(&mut tx, &e.tenant, &a).await?;
            } else if e.scope == "retention" || e.scope == LEDGER_COUNT || e.scope.starts_with("record") || ledger_effect(&e.scope).is_some() {
                let t = retention.entry((e.tenant.clone(), e.scope.clone())).or_default();
                *t = (t.0 + 1, t.1 + removed);
            } else {
                let a = AuditEntry {
                    actor: actor.into(),
                    action: "deletion.reapply".into(),
                    subject: e.subject.clone(),
                    memory_id: e.memory_id,
                    detail: serde_json::json!({ "scope": e.scope, "deleted_at": e.at, "deleted_by": e.actor, "records": removed }),
                };
                self.audit_in(&mut tx, &e.tenant, &a).await?;
            }
            known.insert(k);
            rep.applied += 1;
            rep.records_removed += removed;
        }
        for ((t, scope), (entries, records)) in retention {
            let a = AuditEntry {
                actor: actor.into(),
                action: "deletion.reapply".into(),
                subject: None,
                memory_id: None,
                detail: serde_json::json!({ "scope": scope, "entries": entries, "records": records }),
            };
            self.audit_in(&mut tx, &t, &a).await?;
        }
        // A console session that was open when the backup was made may have been logged out
        // since: a restore brings none of them back (T3). Everyone logs in again.
        sqlx::query("DELETE FROM mh_session").execute(&mut *tx).await?;
        detail["ledger"] = serde_json::to_value(&rep)?;
        let a = AuditEntry { actor: actor.into(), action: "backup.restore".into(), subject: None, memory_id: None, detail };
        self.audit_in(&mut tx, tenant, &a).await?;
        tx.commit().await?;
        Ok(rep)
    }

    pub(crate) async fn rls(&self) -> anyhow::Result<serde_json::Value> {
        let mut names: Vec<String> = RLS_TABLES.iter().chain(RLS_SERVICE_TABLES.iter()).map(|t| t.to_string()).collect();
        names.extend(self.partitions().await?);
        if self.partitioned.load(std::sync::atomic::Ordering::Relaxed) {
            names.push("mh_memory_rest".into());
        }
        let rows: Vec<(String, bool, bool, i64)> = sqlx::query_as(
            "SELECT c.relname::text, c.relrowsecurity, c.relforcerowsecurity, (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid) \
             FROM pg_class c WHERE c.oid = ANY(SELECT to_regclass(n) FROM unnest($1::text[]) n) ORDER BY 1",
        )
        .bind(&names)
        .fetch_all(&self.pool)
        .await?;
        let (role, bypass): (String, bool) =
            sqlx::query_as("SELECT current_user::text, (SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname = current_user)").fetch_one(&self.pool).await?;
        let tables: Vec<serde_json::Value> =
            rows.iter().map(|(t, on, forced, policies)| serde_json::json!({ "table": t, "enabled": on, "forced": forced, "policies": policies })).collect();
        let all = !rows.is_empty() && rows.iter().all(|(_, on, forced, p)| *on && *forced && *p > 0);
        Ok(serde_json::json!({
            "configured": self.rls,
            "enabled_on_every_memory_table": all,
            "tables": tables,
            "service_role": role,
            // A superuser or a role with BYPASSRLS is not bound by any policy: the second line
            // then only stands for other roles.
            "service_role_bypasses": bypass,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_are_named_by_month() {
        let m = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        assert_eq!(partition_name(m), "mh_memory_e202611");
        assert_eq!(partition_month("mh_memory_e202611"), Some(m));
        assert_eq!(partition_month("mh_memory_rest"), None);
        assert_eq!(partition_month("mh_memory_e2026xx"), None);
        assert_eq!(next_month(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()), NaiveDate::from_ymd_opt(2027, 1, 1).unwrap());
        assert_eq!(month_of(DateTime::from_timestamp(1_795_000_000, 0).unwrap()).day(), 1);
    }

    #[test]
    fn a_purge_rule_binds_its_scope_values() {
        let mut spec = PurgeSpec::older_than(MemoryKind::Episodic, 30);
        spec.scope = Some(ScopeMatch { level: memhouse_core::governance::ScopeLevel::Team, value: "legal'; DROP".into() });
        spec.except = vec![ScopeMatch { level: memhouse_core::governance::ScopeLevel::User, value: "user:ana".into() }];
        let (sql, values) = purge_filter(&spec);
        assert_eq!(sql, "m.created_at < now() - make_interval(days => $3) AND m.scope_team = $4 AND (m.scope_user IS NULL OR m.scope_user <> $5)");
        assert_eq!(values, vec!["legal'; DROP".to_string(), "user:ana".to_string()]);
        assert!(!sql.contains("DROP"));
    }
}
