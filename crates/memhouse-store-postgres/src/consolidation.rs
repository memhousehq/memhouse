// SPDX-License-Identifier: Apache-2.0
//! Consolidation on Postgres (G25, schema v16; MEM-06): the table that says which event has
//! which summary. Every value from a caller is bound.

use crate::{row_to_memory, PgStore, COLS, SUBJECT_LOCK_SQL};
use chrono::{DateTime, Utc};
use memhouse_core::consolidation::{Backlog, Counts, DueGroup, GroupKey, KeepOut, Rollback, AGENT, MARK};
use memhouse_core::format::RecordLine;
use memhouse_core::governance::HELD_SQL;
use memhouse_core::intake::{AuditEntry, IntakeWrite};
use memhouse_core::types::*;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// Schema v16 (G25). Expand-only: one new table and two triggers; nothing a version 15 build
/// reads is changed. Identifiers only, no content.
///
/// One row per event, naming the summary that stands for it, or, without one, why it is kept
/// out of later runs. The key is what makes two summaries of one event impossible. The rows go
/// with the event or with the summary on every path that deletes either (dropping a partition
/// fires no trigger: `drop_due_partitions` deletes them). An event that is no longer what its
/// summary was made from withdraws the summary with the change itself, whichever statement
/// makes it; no record leaves `expired` or `rejected`.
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
CREATE OR REPLACE FUNCTION mh_memory_consolidation_ad() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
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
     WHERE tenant = NEW.tenant AND id = s AND status IN ('committed', 'quarantined');
  END IF;
  RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER mh_memory_consolidation_ad AFTER DELETE ON mh_memory
  FOR EACH ROW WHEN (OLD.kind = 'episodic') EXECUTE FUNCTION mh_memory_consolidation_ad();
CREATE OR REPLACE TRIGGER mh_memory_consolidation_au AFTER UPDATE OF status, labels, valid_to, expires_at, stale_since ON mh_memory
  FOR EACH ROW WHEN (NEW.kind = 'episodic' AND (NEW.status, NEW.labels, NEW.valid_to, NEW.expires_at, NEW.stale_since)
    IS DISTINCT FROM (OLD.status, OLD.labels, OLD.valid_to, OLD.expires_at, OLD.stale_since)) EXECUTE FUNCTION mh_memory_consolidation_au();
"#;

/// An event that may be summarised, over `m` (`$1` is the tenant).
const ELIGIBLE: &str = "m.tenant = $1 AND m.kind = 'episodic' AND m.status = 'committed' AND m.expires_at IS NULL AND m.valid_to IS NULL AND m.stale_since IS NULL \
    AND m.metadata -> 'source_ids' IS NULL AND NOT EXISTS (SELECT 1 FROM mh_consolidation k WHERE k.tenant = m.tenant AND k.source_id = m.id)";
const GROUP: &str = "m.subject, m.session_id, m.scope_org, m.scope_team, m.scope_agent, m.scope_user, m.scope_session, m.labels, m.source, m.prov_user";

/// The rows of a summary that was just inserted, also by an import: they follow from the
/// record. One whose events already have another summary, or are kept out, is withdrawn.
pub(crate) async fn link(tx: &mut PgConnection, r: &RecordLine) -> anyhow::Result<()> {
    if r.kind != MemoryKind::Episodic || !r.metadata.get(MARK).is_some_and(|v| v.is_object()) {
        return Ok(());
    }
    let sources: Vec<Uuid> = r.metadata.get("source_ids").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()?.parse().ok()).collect();
    let linked = sqlx::query("INSERT INTO mh_consolidation (tenant, source_id, subject, summary_id, at) SELECT $1, s, $3, $4, $5 FROM unnest($2::uuid[]) s ON CONFLICT DO NOTHING")
        .bind(&r.tenant)
        .bind(&sources)
        .bind(&r.subject)
        .bind(r.id)
        .bind(r.created_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if (linked as usize) < sources.len() {
        sqlx::query("UPDATE mh_memory SET status = 'expired' WHERE tenant = $1 AND id = $2 AND status = 'committed'").bind(&r.tenant).bind(r.id).execute(&mut *tx).await?;
    }
    Ok(())
}

/// A summary deleted by its id: its events are not summarised again by the next run.
pub(crate) async fn forgotten(tx: &mut PgConnection, tenant: &str, id: Uuid) -> anyhow::Result<()> {
    mark(tx, tenant, id, KeepOut::Forgotten, None).await
}

async fn mark(tx: &mut PgConnection, tenant: &str, id: Uuid, why: KeepOut, by: Option<&str>) -> anyhow::Result<()> {
    sqlx::query("UPDATE mh_consolidation SET summary_id = NULL, reason = $3, by_whom = $4, at = now() WHERE tenant = $1 AND summary_id = $2")
        .bind(tenant)
        .bind(id)
        .bind(why.as_str())
        .bind(by)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

async fn sources_of(tx: &mut PgConnection, tenant: &str, id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT source_id FROM mh_consolidation WHERE tenant = $1 AND summary_id = $2 ORDER BY source_id").bind(tenant).bind(id).fetch_all(&mut *tx).await?)
}

impl PgStore {
    /// Whether every source of this summary is still an event it may be made from, with its
    /// labels. The rows are locked until the transaction ends: a change to one waits for the
    /// summary, then withdraws it.
    pub(crate) async fn sources_unchanged(&self, tx: &mut PgConnection, w: &IntakeWrite) -> anyhow::Result<bool> {
        let [n] = w.records.as_slice() else { anyhow::bail!("a consolidation writes one summary") };
        // One summary at a time over a subject: the caller holds the subject's lock, so the
        // table read here has every row another worker has written.
        let there: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM (SELECT 1 FROM mh_memory m WHERE {ELIGIBLE} AND m.id = ANY($2) AND m.subject = $3 AND m.labels = $4 FOR SHARE OF m) s"
        )))
        .bind(&w.tenant)
        .bind(&w.requires)
        .bind(&n.memory.subject)
        .bind(&n.memory.labels)
        .fetch_one(&mut *tx)
        .await?;
        Ok(!w.requires.is_empty() && there as usize == w.requires.len())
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

    pub(crate) async fn keep_out(&self, tenant: &str, subject: &str, ids: &[Uuid], why: KeepOut, audit: &AuditEntry) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        // Only events that are still stored: one deleted meanwhile leaves no row behind. The
        // subject's lock is the one a deletion takes, so none is deleted in between.
        sqlx::query(SUBJECT_LOCK_SQL).bind(tenant).bind(subject).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO mh_consolidation (tenant, source_id, subject, reason, by_whom, at) SELECT m.tenant, m.id, m.subject, $4, $5, now() FROM mh_memory m \
             WHERE m.tenant = $1 AND m.subject = $2 AND m.id = ANY($3) FOR SHARE ON CONFLICT DO NOTHING",
        )
        .bind(tenant)
        .bind(subject)
        .bind(ids)
        .bind(why.as_str())
        .bind(&audit.actor)
        .execute(&mut *tx)
        .await?;
        self.audit_in(&mut tx, tenant, audit).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn drop_withdrawn(&self, tenant: &str, limit: usize) -> anyhow::Result<u64> {
        const WITHDRAWN: &str = "m.tenant = $1 AND m.status IN ('expired', 'rejected')";
        let found: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT m.id, m.subject FROM mh_consolidation k JOIN mh_memory m ON m.id = k.summary_id WHERE k.tenant = $1 AND {WITHDRAWN} AND NOT {HELD_SQL} LIMIT $2"
        )))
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
            let sources = sources_of(&mut tx, tenant, id).await?;
            if status == "rejected" {
                mark(&mut tx, tenant, id, KeepOut::Refused, None).await?;
            } else {
                sqlx::query("DELETE FROM mh_consolidation WHERE tenant = $1 AND summary_id = $2").bind(tenant).bind(id).execute(&mut *tx).await?;
            }
            // A hold placed since then keeps it: nothing of this is committed.
            let Some(mut deleted) = self.delete_in(&mut tx, tenant, id, true, true).await? else { continue };
            // Exact rows: a replay after a restore removes these records and marks nothing.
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
        mark(&mut tx, tenant, id, KeepOut::RolledBack, Some(by)).await?;
        // Reads the holds under their guard; nothing above is committed when one matches.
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
        let n = sqlx::query("DELETE FROM mh_consolidation WHERE tenant = $1 AND summary_id IS NULL AND ($2::text IS NULL OR subject = $2)")
            .bind(tenant)
            .bind(subject)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n > 0 {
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
