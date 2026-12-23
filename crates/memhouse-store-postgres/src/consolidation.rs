// SPDX-License-Identifier: Apache-2.0
//! Consolidation on Postgres (G25, schema v16; MEM-06): the table that says which event has
//! which summary. Every value from a caller is bound.

use crate::{row_to_memory, PgStore, COLS, SUBJECT_LOCK_SQL};
use chrono::{DateTime, Utc};
use memhouse_core::consolidation::{marks_summary, unmark_audit, unmarked, Backlog, Counts, DueGroup, GroupKey, KeepOut, ReadEvent, Rollback, AGENT, LEDGER_ALLOWED, MARK};
use memhouse_core::format::RecordLine;
use memhouse_core::governance::{LedgerEntry, HELD_SQL};
use memhouse_core::intake::{AuditEntry, IntakeWrite};
use memhouse_core::types::*;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// Schema v16 (G25). Expand-only: one new table, an index and two triggers; nothing a version 15
/// build reads is changed. Identifiers only, no content.
///
/// One row per event, naming the summary that stands for it, or, without one, why it is kept
/// out of later runs. The key is what makes two summaries of one event impossible. The rows go
/// with the event or with the summary on every path that deletes either (dropping a partition
/// fires no trigger: `drop_due_partitions` deletes them). An event that is no longer what its
/// summary was made from withdraws the summary with the change itself, whichever statement
/// makes it; no record leaves `expired` or `rejected`. So does an event that is deleted: a
/// summary that a legal hold keeps is then stored, and no longer recalled.
pub(crate) const SCHEMA_V16_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_consolidation (
  tenant     text NOT NULL,
  source_id  uuid NOT NULL,
  subject    text NOT NULL,
  summary_id uuid,
  reason     text,
  by_whom    text,
  at         timestamptz NOT NULL,
  PRIMARY KEY (tenant, source_id),
  CHECK ((summary_id IS NULL) = (reason IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS mh_consolidation_summary_idx ON mh_consolidation (tenant, summary_id) WHERE summary_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS mh_memory_withdrawn_idx ON mh_memory (tenant) WHERE kind = 'episodic' AND status IN ('expired', 'rejected') AND prov_agent = 'consolidate'
  AND jsonb_typeof(metadata -> 'consolidation' -> 'sources') = 'number' AND jsonb_typeof(metadata -> 'source_ids') = 'array';
CREATE OR REPLACE FUNCTION mh_memory_consolidation_ad() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  UPDATE mh_memory SET status = CASE status WHEN 'quarantined' THEN 'rejected' ELSE 'expired' END, updated_at = greatest(now(), created_at)
   WHERE tenant = OLD.tenant AND status IN ('committed', 'quarantined', 'candidate')
     AND id = (SELECT summary_id FROM mh_consolidation WHERE tenant = OLD.tenant AND source_id = OLD.id);
  DELETE FROM mh_consolidation WHERE tenant = OLD.tenant AND source_id = OLD.id;
  DELETE FROM mh_consolidation WHERE tenant = OLD.tenant AND summary_id = OLD.id;
  RETURN OLD;
END $$;
CREATE OR REPLACE FUNCTION mh_memory_consolidation_au() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE s uuid;
BEGIN
  SELECT summary_id INTO s FROM mh_consolidation WHERE tenant = NEW.tenant AND source_id = NEW.id;
  IF s IS NOT NULL THEN
    UPDATE mh_memory SET status = CASE status WHEN 'quarantined' THEN 'rejected' ELSE 'expired' END, updated_at = greatest(now(), created_at)
     WHERE tenant = NEW.tenant AND id = s AND status IN ('committed', 'quarantined', 'candidate');
  END IF;
  RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER mh_memory_consolidation_ad AFTER DELETE ON mh_memory
  FOR EACH ROW WHEN (OLD.kind = 'episodic') EXECUTE FUNCTION mh_memory_consolidation_ad();
CREATE OR REPLACE TRIGGER mh_memory_consolidation_au AFTER UPDATE OF status, labels, valid_to, expires_at, stale_since ON mh_memory
  FOR EACH ROW WHEN (NEW.kind = 'episodic' AND (NEW.status, NEW.labels, NEW.valid_to, NEW.expires_at, NEW.stale_since)
    IS DISTINCT FROM (OLD.status, OLD.labels, OLD.valid_to, OLD.expires_at, OLD.stale_since)) EXECUTE FUNCTION mh_memory_consolidation_au();
"#;

/// What a source of a summary is for as long as the summary stands, over `m`.
const LIVE: &str = "(m.status = 'committed' AND m.expires_at IS NULL AND m.valid_to IS NULL AND m.stale_since IS NULL)";
/// An event that may be summarised, over `m` (`$1` is the tenant).
const ELIGIBLE: &str = "m.tenant = $1 AND m.kind = 'episodic' AND m.status = 'committed' AND m.expires_at IS NULL AND m.valid_to IS NULL AND m.stale_since IS NULL \
    AND m.metadata -> 'source_ids' IS NULL AND NOT EXISTS (SELECT 1 FROM mh_consolidation k WHERE k.tenant = m.tenant AND k.source_id = m.id)";
const GROUP: &str = "m.subject, m.session_id, m.scope_org, m.scope_team, m.scope_agent, m.scope_user, m.scope_session, m.labels, m.source, m.prov_user";

/// That an event `m` has the access key of its summary `o`: everything that decides who may
/// read it, or which erasure or hold matches it ([`GROUP`], by which the job makes batches).
const SAME_KEY: &str = "(m.subject = o.subject AND m.labels = o.labels AND m.session_id IS NOT DISTINCT FROM o.session_id AND m.scope_org IS NOT DISTINCT FROM o.scope_org AND m.scope_team IS NOT DISTINCT FROM o.scope_team AND m.scope_agent IS NOT DISTINCT FROM o.scope_agent AND m.scope_user IS NOT DISTINCT FROM o.scope_user AND m.scope_session IS NOT DISTINCT FROM o.scope_session AND m.source IS NOT DISTINCT FROM o.source AND m.prov_user IS NOT DISTINCT FROM o.prov_user)";

/// That an event `m` is still the version the model read: joined to one row per event of
/// [`read_arrays`], bound from `$n`.
fn as_read(n: usize) -> String {
    format!(
        "JOIN unnest(${n}::uuid[], ${}::text[], ${}::timestamptz[], ${}::timestamptz[]) AS e(id, content, occurred_at, created_at) \
         ON e.id = m.id AND e.content = m.content AND e.occurred_at IS NOT DISTINCT FROM m.occurred_at AND e.created_at = m.created_at",
        n + 1,
        n + 2,
        n + 3
    )
}

type ReadArrays<'a> = (Vec<Uuid>, Vec<&'a str>, Vec<Option<DateTime<Utc>>>, Vec<DateTime<Utc>>);

fn read_arrays(events: &[ReadEvent]) -> ReadArrays<'_> {
    let mut a: ReadArrays = Default::default();
    for e in events {
        a.0.push(e.id);
        a.1.push(&e.content);
        a.2.push(e.occurred_at);
        a.3.push(e.created_at);
    }
    a
}

/// The rows of a summary that was just inserted, also by an import: they follow from the
/// record. One is withdrawn in the same transaction, so it is never recalled, when any of its
/// events has another summary, is kept out, is not there, or is no longer what a summary with
/// its labels may stand for. While a database is being migrated into this one nothing follows
/// from the record: the source's own rows are copied after it, and they differ where a hold
/// kept a summary without its event.
pub(crate) async fn link(tx: &mut PgConnection, r: &RecordLine) -> anyhow::Result<()> {
    if !marks_summary(r.kind, &r.provenance, &r.metadata) {
        return Ok(());
    }
    if crate::transfer::copying(tx).await? {
        return Ok(());
    }
    let sources: Vec<Uuid> = r.metadata.get("source_ids").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()?.parse().ok()).collect();
    // An event that is not there gets no row: nothing would ever remove it. Nor does a record of
    // another kind, whose changes would not withdraw the summary, or one with another access key: what becomes of this summary is not to say anything about it.
    let linked = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO mh_consolidation (tenant, source_id, subject, summary_id, at) SELECT m.tenant, m.id, $3, $4, $5 \
         FROM mh_memory m JOIN mh_memory o ON o.tenant = m.tenant AND o.id = $4 WHERE m.tenant = $1 AND m.id = ANY($2) AND m.kind = 'episodic' AND {SAME_KEY} ON CONFLICT DO NOTHING"
    )))
    .bind(&r.tenant)
    .bind(&sources)
    .bind(&r.subject)
    .bind(r.id)
    .bind(r.created_at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // Locked until the transaction ends: a change to an event waits for the links, then
    // withdraws the summary through them.
    let sound: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM (SELECT 1 FROM mh_memory m JOIN mh_memory o ON o.tenant = m.tenant AND o.id = $2 \
         WHERE m.tenant = $1 AND m.id = ANY($3) AND m.kind = 'episodic' AND {SAME_KEY} AND {LIVE} ORDER BY m.id FOR SHARE OF m) s"
    )))
    .bind(&r.tenant)
    .bind(r.id)
    .bind(&sources)
    .fetch_one(&mut *tx)
    .await?;
    if sources.is_empty() || (linked as usize) < sources.len() || (sound as usize) < sources.len() {
        sqlx::query(
            "UPDATE mh_memory SET status = CASE status WHEN 'quarantined' THEN 'rejected' ELSE 'expired' END \
             WHERE tenant = $1 AND id = $2 AND status IN ('committed', 'quarantined', 'candidate')",
        )
        .bind(&r.tenant)
        .bind(r.id)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// A summary deleted by its id: its events are not summarised again by the next run. A
/// deletion that is only re-applied after a restore writes no ledger rows: it brings its own.
pub(crate) async fn forgotten(tx: &mut PgConnection, tenant: &str, id: Uuid, replay: bool) -> anyhow::Result<()> {
    mark(tx, tenant, id, KeepOut::Forgotten, None, !replay).await
}

async fn mark(tx: &mut PgConnection, tenant: &str, id: Uuid, why: KeepOut, by: Option<&str>, ledger: bool) -> anyhow::Result<()> {
    let marked: Vec<(Uuid, String)> = sqlx::query_as(
        "UPDATE mh_consolidation SET summary_id = NULL, reason = $3, by_whom = $4, at = clock_timestamp() WHERE tenant = $1 AND summary_id = $2 RETURNING source_id, subject",
    )
    .bind(tenant)
    .bind(id)
    .bind(why.as_str())
    .bind(by)
    .fetch_all(&mut *tx)
    .await?;
    if ledger {
        ledger_rows(tx, tenant, &marked, &why.ledger_scope(), by.unwrap_or(AGENT)).await?;
    }
    Ok(())
}

/// One row per event in the deletion ledger: a restore keeps out, or allows, the same events.
/// Stamped as it is written, not with the start of the transaction: a replay applies rows by
/// time, and of two transactions on one event the later writer has to come last.
async fn ledger_rows(tx: &mut PgConnection, tenant: &str, events: &[(Uuid, String)], scope: &str, actor: &str) -> anyhow::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let (ids, subjects): (Vec<Uuid>, Vec<&str>) = events.iter().map(|(i, s)| (*i, s.as_str())).unzip();
    sqlx::query(
        "INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor) SELECT clock_timestamp(), $1, s, i, $4, $5 FROM unnest($2::uuid[], $3::text[]) AS t(i, s)",
    )
    .bind(tenant)
    .bind(&ids)
    .bind(&subjects)
    .bind(scope)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Re-apply such a row: the event is kept out for `reason`, or allowed. One that the backup
/// does not hold needs no mark.
pub(crate) async fn reapply(tx: &mut PgConnection, e: &LedgerEntry, id: Uuid, reason: Option<&str>) -> anyhow::Result<()> {
    match reason {
        Some(reason) => {
            sqlx::query(
                "INSERT INTO mh_consolidation (tenant, source_id, subject, reason, by_whom, at) SELECT m.tenant, m.id, m.subject, $3, $4, $5 FROM mh_memory m \
                 WHERE m.tenant = $1 AND m.id = $2 \
                 ON CONFLICT (tenant, source_id) DO UPDATE SET summary_id = NULL, reason = excluded.reason, by_whom = excluded.by_whom, at = excluded.at",
            )
            .bind(&e.tenant)
            .bind(id)
            .bind(reason)
            .bind(&e.actor)
            .bind(e.at)
            .execute(&mut *tx)
            .await?
        }
        None => sqlx::query("DELETE FROM mh_consolidation WHERE tenant = $1 AND source_id = $2 AND summary_id IS NULL").bind(&e.tenant).bind(id).execute(&mut *tx).await?,
    };
    Ok(())
}

/// Whether an active hold matches this summary, under the guard a hold is placed under. Asked
/// before its rows are touched: a hold on one of its sources is found through them.
async fn held_now(tx: &mut PgConnection, tenant: &str, id: Uuid) -> anyhow::Result<bool> {
    sqlx::query(crate::governance::HOLD_GUARD_SHARED).bind(tenant).execute(&mut *tx).await?;
    let held: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {HELD_SQL} FROM mh_memory m WHERE m.tenant = $1 AND m.id = $2")))
        .bind(tenant)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    Ok(held.unwrap_or(false))
}

async fn sources_of(tx: &mut PgConnection, tenant: &str, id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT source_id FROM mh_consolidation WHERE tenant = $1 AND summary_id = $2 ORDER BY source_id").bind(tenant).bind(id).fetch_all(&mut *tx).await?)
}

impl PgStore {
    /// Whether every source of this summary is still an event it may be made from, as the model
    /// read it and with the summary's labels. The rows are locked until the transaction ends: a change to one waits for the
    /// summary, then withdraws it.
    pub(crate) async fn sources_unchanged(&self, tx: &mut PgConnection, w: &IntakeWrite) -> anyhow::Result<bool> {
        let [n] = w.records.as_slice() else { anyhow::bail!("a consolidation writes one summary") };
        let (ids, texts, occurred, created) = read_arrays(&w.consolidates);
        // One summary at a time over a subject: the caller holds the subject's lock, so the
        // table read here has every row another worker has written.
        let there: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM (SELECT 1 FROM mh_memory m {} WHERE {ELIGIBLE} AND m.subject = $2 AND m.labels = $3 FOR SHARE OF m) s",
            as_read(4)
        )))
        .bind(&w.tenant)
        .bind(&n.memory.subject)
        .bind(&n.memory.labels)
        .bind(ids)
        .bind(texts)
        .bind(occurred)
        .bind(created)
        .fetch_one(&mut *tx)
        .await?;
        Ok(there as usize == w.consolidates.len() && w.requires.len() == w.consolidates.len())
    }

    /// Part of the upgrade to version 16: a record an older build stored that looks like a
    /// summary is an ordinary one, and stays so (`unmarked`).
    pub(crate) async fn unmark_older_records(&self) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM mh_memory m WHERE m.prov_agent = $1 AND m.kind = 'episodic' AND m.metadata ? $2 ORDER BY m.id FOR UPDATE"
        )))
        .bind(AGENT)
        .bind(MARK)
        .fetch_all(&mut *tx)
        .await?;
        for m in rows.iter().map(row_to_memory) {
            let m = m?;
            let Some(metadata) = unmarked(m.kind, &m.provenance, &m.metadata) else { continue };
            sqlx::query("UPDATE mh_memory SET metadata = $3 WHERE tenant = $1 AND id = $2").bind(&m.tenant).bind(m.id).bind(metadata).execute(&mut *tx).await?;
            self.audit_in(&mut tx, &m.tenant, &unmark_audit(&m.subject, m.id)).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn due_groups(&self, tenant: &str, before: DateTime<Utc>, min: usize, limit: usize) -> anyhow::Result<Vec<DueGroup>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {GROUP}, count(*) AS n, min(m.created_at) AS oldest FROM mh_memory m WHERE {ELIGIBLE} AND m.created_at < $2 \
             GROUP BY {GROUP} HAVING count(*) >= $3 ORDER BY oldest, m.subject, m.session_id LIMIT $4"
        )))
        .bind(tenant)
        .bind(before)
        .bind(min as i64)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(DueGroup {
                    key: GroupKey {
                        subject: r.try_get("subject")?,
                        session_id: r.try_get("session_id")?,
                        scope: Scope {
                            org: r.try_get("scope_org")?,
                            team: r.try_get("scope_team")?,
                            agent: r.try_get("scope_agent")?,
                            user: r.try_get("scope_user")?,
                            session: r.try_get("scope_session")?,
                        },
                        labels: r.try_get("labels")?,
                        source: r.try_get("source")?,
                        prov_user: r.try_get("prov_user")?,
                    },
                    records: r.try_get::<i64, _>("n")? as u64,
                    oldest: r.try_get("oldest")?,
                })
            })
            .collect()
    }

    pub(crate) async fn due_sources(&self, tenant: &str, k: &GroupKey, before: DateTime<Utc>, limit: usize) -> anyhow::Result<Vec<Memory>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM mh_memory m WHERE {ELIGIBLE} AND m.created_at < $2 AND m.subject = $3 AND m.session_id IS NOT DISTINCT FROM $4 \
             AND m.scope_org IS NOT DISTINCT FROM $5 AND m.scope_team IS NOT DISTINCT FROM $6 AND m.scope_agent IS NOT DISTINCT FROM $7 \
             AND m.scope_user IS NOT DISTINCT FROM $8 AND m.scope_session IS NOT DISTINCT FROM $9 AND m.labels = $10 AND m.source = $11 \
             AND m.prov_user IS NOT DISTINCT FROM $12 ORDER BY m.created_at, m.id LIMIT $13"
        )))
        .bind(tenant)
        .bind(before)
        .bind(&k.subject)
        .bind(&k.session_id)
        .bind(&k.scope.org)
        .bind(&k.scope.team)
        .bind(&k.scope.agent)
        .bind(&k.scope.user)
        .bind(&k.scope.session)
        .bind(&k.labels)
        .bind(&k.source)
        .bind(&k.prov_user)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_memory).collect()
    }

    pub(crate) async fn due_backlog(&self, tenant: &str, before: DateTime<Utc>, min: usize) -> anyhow::Result<Backlog> {
        let (records, oldest): (i64, Option<DateTime<Utc>>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT coalesce(sum(n), 0)::bigint, min(oldest) FROM (SELECT count(*) AS n, min(m.created_at) AS oldest FROM mh_memory m \
             WHERE {ELIGIBLE} AND m.created_at < $2 GROUP BY {GROUP} HAVING count(*) >= $3) g"
        )))
        .bind(tenant)
        .bind(before)
        .bind(min as i64)
        .fetch_one(&self.pool)
        .await?;
        Ok(Backlog { records: records as u64, oldest })
    }

    pub(crate) async fn summary_counts(&self, tenant: &str) -> anyhow::Result<Counts> {
        let (summaries, sources, kept_out): (i64, i64, i64) =
            sqlx::query_as("SELECT count(DISTINCT summary_id), count(summary_id), count(*) - count(summary_id) FROM mh_consolidation WHERE tenant = $1")
                .bind(tenant)
                .fetch_one(&self.pool)
                .await?;
        Ok(Counts { summaries: summaries as u64, sources: sources as u64, kept_out: kept_out as u64 })
    }

    pub(crate) async fn keep_out(&self, tenant: &str, key: &GroupKey, events: &[ReadEvent], why: KeepOut, audit: &AuditEntry) -> anyhow::Result<bool> {
        let (ids, texts, occurred, created) = read_arrays(events);
        let mut tx = self.pool.begin().await?;
        // Only while every one is still due, as it was read: one that was deleted, replaced or
        // relabelled meanwhile is another batch's. The subject's lock is the one a deletion takes, and the
        // rows are locked, so none changes in between.
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(&key.subject).execute(&mut *tx).await?;
        let kept = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO mh_consolidation (tenant, source_id, subject, reason, by_whom, at) SELECT m.tenant, m.id, m.subject, $3, $4, now() FROM mh_memory m {} \
             WHERE {ELIGIBLE} AND m.subject = $2 AND m.labels = $5 FOR SHARE OF m ON CONFLICT DO NOTHING",
            as_read(6)
        )))
        .bind(tenant)
        .bind(&key.subject)
        .bind(why.as_str())
        .bind(&audit.actor)
        .bind(&key.labels)
        .bind(&ids)
        .bind(texts)
        .bind(occurred)
        .bind(created)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if kept as usize != ids.len() {
            return Ok(false);
        }
        // A backup from before this holds no mark: the ledger brings it back (TR-WF-03).
        let events: Vec<(Uuid, String)> = ids.iter().map(|id| (*id, key.subject.clone())).collect();
        ledger_rows(&mut tx, tenant, &events, &why.ledger_scope(), &audit.actor).await?;
        self.audit_in(&mut tx, tenant, audit).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Found by the summary's own mark (`marks_summary`, in the words of its partial index): one
    /// that a hold kept has no links left once its events are gone.
    pub(crate) async fn drop_withdrawn(&self, tenant: &str, limit: usize) -> anyhow::Result<u64> {
        const WITHDRAWN: &str = "m.tenant = $1 AND m.kind = 'episodic' AND m.status IN ('expired', 'rejected') AND m.prov_agent = 'consolidate' \
            AND jsonb_typeof(m.metadata -> 'consolidation' -> 'sources') = 'number' AND jsonb_typeof(m.metadata -> 'source_ids') = 'array'";
        let found: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT m.id, m.subject FROM mh_memory m WHERE {WITHDRAWN} AND NOT {HELD_SQL} LIMIT $2")))
            .bind(tenant)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        let mut gone = 0;
        // One transaction each: a summary's locks are never held while waiting for another's.
        for (id, subject) in found {
            let mut tx = self.pool.begin().await?;
            sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(&subject).execute(&mut *tx).await?;
            let status: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT m.status FROM mh_memory m WHERE {WITHDRAWN} AND m.id = $2")))
                .bind(tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
            let Some(status) = status else { continue };
            // A hold placed since then keeps it.
            if held_now(&mut tx, tenant, id).await? {
                continue;
            }
            let sources = sources_of(&mut tx, tenant, id).await?;
            if status == "rejected" {
                mark(&mut tx, tenant, id, KeepOut::Refused, None, true).await?;
            } else {
                sqlx::query("DELETE FROM mh_consolidation WHERE tenant = $1 AND summary_id = $2").bind(tenant).bind(id).execute(&mut *tx).await?;
            }
            let Some(mut deleted) = self.delete_in(&mut tx, tenant, id, true, true).await? else { continue };
            // Exact rows: a replay after a restore removes these records and marks nothing. The
            // events of a rejected one have ledger rows of their own.
            deleted.kept_held = true;
            self.ledger_deleted(&mut tx, tenant, id, &deleted, AGENT).await?;
            let detail = serde_json::json!({ "source_ids": sources, "status": status });
            let audit = AuditEntry { actor: AGENT.into(), action: "consolidation.withdraw".into(), subject: Some(subject), memory_id: Some(id), detail };
            self.audit_in(&mut tx, tenant, &audit).await?;
            tx.commit().await?;
            gone += 1;
        }
        Ok(gone)
    }

    pub(crate) async fn roll_back(&self, tenant: &str, id: Uuid, by: &str, audit: &AuditEntry) -> anyhow::Result<Rollback> {
        let mut tx = self.pool.begin().await?;
        let subject: Option<String> = sqlx::query_scalar("SELECT subject FROM mh_memory WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&mut *tx).await?;
        let Some(subject) = subject else { return Ok(Rollback::NotFound) };
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(&subject).execute(&mut *tx).await?;
        let sources = sources_of(&mut tx, tenant, id).await?;
        if sources.is_empty() {
            return Ok(Rollback::NotFound);
        }
        if held_now(&mut tx, tenant, id).await? {
            return Ok(Rollback::Held);
        }
        mark(&mut tx, tenant, id, KeepOut::RolledBack, Some(by), true).await?;
        let Some(deleted) = self.delete_in(&mut tx, tenant, id, true, true).await? else { return Ok(Rollback::Held) };
        self.ledger_deleted(&mut tx, tenant, id, &deleted, by).await?;
        let mut detail = audit.detail.clone();
        detail["source_ids"] = serde_json::json!(sources);
        self.audit_in(&mut tx, tenant, &AuditEntry { subject: Some(subject), detail, ..audit.clone() }).await?;
        tx.commit().await?;
        Ok(Rollback::Done { sources: sources.len() as u64 })
    }

    pub(crate) async fn allow_again(&self, tenant: &str, subject: Option<&str>, by: &str) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        let allowed: Vec<(Uuid, String)> =
            sqlx::query_as("DELETE FROM mh_consolidation WHERE tenant = $1 AND summary_id IS NULL AND ($2::text IS NULL OR subject = $2) RETURNING source_id, subject")
                .bind(tenant)
                .bind(subject)
                .fetch_all(&mut *tx)
                .await?;
        let n = allowed.len() as u64;
        if n > 0 {
            ledger_rows(&mut tx, tenant, &allowed, LEDGER_ALLOWED, by).await?;
            let audit = AuditEntry {
                actor: by.into(),
                action: "consolidation.allow".into(),
                subject: subject.map(String::from),
                memory_id: None,
                detail: serde_json::json!({ "records": n }),
            };
            self.audit_in(&mut tx, tenant, &audit).await?;
        }
        tx.commit().await?;
        Ok(n)
    }
}
