// SPDX-License-Identifier: Apache-2.0
//! Consolidation on the Lite store (G25, schema v16; MEM-06): the table that says which event
//! has which summary. The table and its triggers are in `schema::DDL`.

use crate::records::{audit_in, ledger_deleted};
use crate::util::*;
use crate::SqliteStore;
use chrono::{DateTime, Utc};
use memhouse_core::consolidation::{Backlog, Counts, DueGroup, GroupKey, KeepOut, Rollback, AGENT, MARK};
use memhouse_core::format::RecordLine;
use memhouse_core::governance::HELD_SQL;
use memhouse_core::intake::{AuditEntry, IntakeWrite};
use memhouse_core::types::*;
use rusqlite::{params, Connection, TransactionBehavior};
use uuid::Uuid;

/// An event that may be summarised, over `m` (`?1` is the tenant).
const ELIGIBLE: &str = "m.tenant = ?1 AND m.kind = 'episodic' AND m.status = 'committed' AND m.expires_at IS NULL AND m.valid_to IS NULL AND m.stale_since IS NULL \
    AND json_extract(m.metadata, '$.source_ids') IS NULL AND NOT EXISTS (SELECT 1 FROM mh_consolidation k WHERE k.tenant = m.tenant AND k.source_id = m.id)";
const GROUP: &str = "m.subject, m.session_id, m.scope_org, m.scope_team, m.scope_agent, m.scope_user, m.scope_session, m.labels, m.source, m.prov_user";

/// The source ids a summary names; none for any other record.
pub(crate) fn summary_sources(r: &RecordLine) -> Option<Vec<Uuid>> {
    r.metadata.get(MARK).filter(|v| v.is_object())?;
    Some(r.metadata.get("source_ids")?.as_array()?.iter().filter_map(|v| v.as_str()?.parse().ok()).collect())
}

/// The rows of a summary that was just inserted, also by an import: they follow from the
/// record. One whose events already have another summary, or are kept out, is withdrawn.
pub(crate) fn link(c: &Connection, r: &RecordLine) -> anyhow::Result<()> {
    let Some(sources) = summary_sources(r).filter(|_| r.kind == MemoryKind::Episodic) else { return Ok(()) };
    let mut linked = 0;
    for s in &sources {
        linked += exec(
            c,
            "INSERT OR IGNORE INTO mh_consolidation (tenant, source_id, subject, summary_id, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![r.tenant, s.to_string(), r.subject, r.id.to_string(), us(r.created_at)],
        )? as usize;
    }
    if linked < sources.len() {
        exec(c, "UPDATE mh_memory SET status = 'expired' WHERE id = ?1 AND status = 'committed'", [r.id.to_string()])?;
    }
    Ok(())
}

/// A summary deleted by its id: its events are not summarised again by the next run.
pub(crate) fn forgotten(c: &Connection, tenant: &str, id: Uuid) -> anyhow::Result<()> {
    mark(c, tenant, id, KeepOut::Forgotten, None)
}

fn mark(c: &Connection, tenant: &str, id: Uuid, why: KeepOut, by: Option<&str>) -> anyhow::Result<()> {
    exec(
        c,
        "UPDATE mh_consolidation SET summary_id = NULL, reason = ?3, by_whom = ?4, at = ?5 WHERE tenant = ?1 AND summary_id = ?2",
        params![tenant, id.to_string(), why.as_str(), by, now()],
    )?;
    Ok(())
}

/// Whether every source of this summary is still an event it may be made from, with its labels.
pub(crate) fn sources_unchanged(c: &Connection, w: &IntakeWrite) -> anyhow::Result<bool> {
    let [n] = w.records.as_slice() else { anyhow::bail!("a consolidation writes one summary") };
    let there: i64 = first(
        c,
        &format!("SELECT count(*) FROM mh_memory m WHERE {ELIGIBLE} AND m.id IN (SELECT value FROM json_each(?2)) AND m.subject = ?3 AND m.labels = ?4"),
        params![w.tenant, ids_json(&w.requires), n.memory.subject, json(&n.memory.labels)?],
        |r| Ok(r.get(0)?),
    )?
    .unwrap_or(0);
    Ok(!w.requires.is_empty() && there as usize == w.requires.len())
}

fn audit(c: &Connection, tenant: &str, a: &AuditEntry) -> anyhow::Result<()> {
    audit_in(c, &a.actor, &a.action, tenant, a.subject.as_deref(), a.memory_id, &a.detail)
}

fn sources_of(c: &Connection, tenant: &str, id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    rows(c, "SELECT source_id FROM mh_consolidation WHERE tenant = ?1 AND summary_id = ?2 ORDER BY source_id", params![tenant, id.to_string()], |r| {
        uuid_of(&r.get::<_, String>(0)?)
    })
}

impl SqliteStore {
    pub(crate) fn due_groups(&self, tenant: &str, before: DateTime<Utc>, min: usize, limit: usize) -> anyhow::Result<Vec<DueGroup>> {
        rows(
            &self.read(),
            &format!(
                "SELECT {GROUP}, count(*) AS n, min(m.created_at) AS oldest FROM mh_memory m WHERE {ELIGIBLE} AND m.created_at < ?2 \
                 GROUP BY {GROUP} HAVING count(*) >= ?3 ORDER BY oldest, m.subject, m.session_id LIMIT ?4"
            ),
            params![tenant, us(before), min as i64, limit as i64],
            |r| {
                Ok(DueGroup {
                    key: GroupKey {
                        subject: r.get("subject")?,
                        session_id: r.get("session_id")?,
                        scope: Scope {
                            org: r.get("scope_org")?,
                            team: r.get("scope_team")?,
                            agent: r.get("scope_agent")?,
                            user: r.get("scope_user")?,
                            session: r.get("scope_session")?,
                        },
                        labels: strings(&r.get::<_, String>("labels")?)?,
                        source: r.get("source")?,
                        prov_user: r.get("prov_user")?,
                    },
                    records: r.get::<_, i64>("n")? as u64,
                    oldest: at(r.get("oldest")?),
                })
            },
        )
    }

    pub(crate) fn due_sources(&self, tenant: &str, k: &GroupKey, before: DateTime<Utc>, limit: usize) -> anyhow::Result<Vec<Memory>> {
        rows(
            &self.read(),
            &format!(
                "SELECT {COLS} FROM mh_memory m WHERE {ELIGIBLE} AND m.created_at < ?2 AND m.subject = ?3 AND m.session_id IS ?4 AND m.scope_org IS ?5 AND m.scope_team IS ?6 \
                 AND m.scope_agent IS ?7 AND m.scope_user IS ?8 AND m.scope_session IS ?9 AND m.labels = ?10 AND m.source = ?11 AND m.prov_user IS ?12 \
                 ORDER BY m.created_at, m.id LIMIT ?13"
            ),
            params![
                tenant,
                us(before),
                k.subject,
                k.session_id,
                k.scope.org,
                k.scope.team,
                k.scope.agent,
                k.scope.user,
                k.scope.session,
                json(&k.labels)?,
                k.source,
                k.prov_user,
                limit as i64
            ],
            memory_of,
        )
    }

    pub(crate) fn due_backlog(&self, tenant: &str, before: DateTime<Utc>, min: usize) -> anyhow::Result<Backlog> {
        Ok(first(
            &self.read(),
            &format!(
                "SELECT coalesce(sum(n), 0), min(oldest) FROM (SELECT count(*) AS n, min(m.created_at) AS oldest FROM mh_memory m \
                 WHERE {ELIGIBLE} AND m.created_at < ?2 GROUP BY {GROUP} HAVING count(*) >= ?3)"
            ),
            params![tenant, us(before), min as i64],
            |r| Ok(Backlog { records: r.get::<_, i64>(0)? as u64, oldest: r.get::<_, Option<i64>>(1)?.map(at) }),
        )?
        .unwrap_or_default())
    }

    pub(crate) fn summary_counts(&self, tenant: &str) -> anyhow::Result<Counts> {
        Ok(first(&self.read(), "SELECT count(DISTINCT summary_id), count(summary_id), count(*) - count(summary_id) FROM mh_consolidation WHERE tenant = ?1", [tenant], |r| {
            Ok(Counts { summaries: r.get::<_, i64>(0)? as u64, sources: r.get::<_, i64>(1)? as u64, kept_out: r.get::<_, i64>(2)? as u64 })
        })?
        .unwrap_or_default())
    }

    pub(crate) fn keep_out(&self, tenant: &str, subject: &str, ids: &[Uuid], why: KeepOut, entry: &AuditEntry) -> anyhow::Result<()> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Only events that are still stored: one deleted meanwhile leaves no row behind.
        exec(
            &tx,
            "INSERT OR IGNORE INTO mh_consolidation (tenant, source_id, subject, reason, by_whom, at) \
             SELECT m.tenant, m.id, m.subject, ?4, ?5, ?6 FROM mh_memory m WHERE m.tenant = ?1 AND m.subject = ?2 AND m.id IN (SELECT value FROM json_each(?3))",
            params![tenant, subject, ids_json(ids), why.as_str(), entry.actor, now()],
        )?;
        audit(&tx, tenant, entry)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn drop_withdrawn(&self, tenant: &str, limit: usize) -> anyhow::Result<u64> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let gone = rows(
            &tx,
            &format!(
                "SELECT DISTINCT m.id, m.subject, m.status FROM mh_consolidation k JOIN mh_memory m ON m.id = k.summary_id \
                 WHERE k.tenant = ?1 AND m.tenant = ?1 AND m.status IN ('expired', 'rejected') AND NOT {HELD_SQL} LIMIT ?2"
            ),
            params![tenant, limit as i64],
            |r| Ok((uuid_of(&r.get::<_, String>(0)?)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
        )?;
        for (id, subject, status) in &gone {
            let sources = sources_of(&tx, tenant, *id)?;
            if status == "rejected" {
                mark(&tx, tenant, *id, KeepOut::Refused, None)?;
            } else {
                exec(&tx, "DELETE FROM mh_consolidation WHERE tenant = ?1 AND summary_id = ?2", params![tenant, id.to_string()])?;
            }
            if let Some((_, ids, _)) = self.delete_with(&tx, tenant, *id, true, true)? {
                // Exact rows: a replay after a restore removes these records and marks nothing.
                ledger_deleted(&tx, tenant, *id, subject, &ids, true, AGENT)?;
            }
            let detail = serde_json::json!({ "source_ids": sources, "status": status });
            audit_in(&tx, AGENT, "consolidation.withdraw", tenant, Some(subject), Some(*id), &detail)?;
        }
        tx.commit()?;
        Ok(gone.len() as u64)
    }

    pub(crate) fn roll_back(&self, tenant: &str, id: Uuid, by: &str, entry: &AuditEntry) -> anyhow::Result<Rollback> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sources = sources_of(&tx, tenant, id)?;
        let found = first(&tx, &format!("SELECT m.subject, {HELD_SQL} FROM mh_memory m WHERE m.tenant = ?1 AND m.id = ?2"), params![tenant, id.to_string()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
        })?;
        let Some((subject, held)) = found.filter(|_| !sources.is_empty()) else { return Ok(Rollback::NotFound) };
        if held {
            return Ok(Rollback::Held);
        }
        mark(&tx, tenant, id, KeepOut::RolledBack, Some(by))?;
        if let Some((_, gone, kept_held)) = self.delete_with(&tx, tenant, id, true, true)? {
            ledger_deleted(&tx, tenant, id, &subject, &gone, kept_held, by)?;
        }
        let mut detail = entry.detail.clone();
        detail["source_ids"] = serde_json::json!(sources);
        audit(&tx, tenant, &AuditEntry { subject: Some(subject), detail, ..entry.clone() })?;
        tx.commit()?;
        Ok(Rollback::Done { sources: sources.len() as u64 })
    }

    pub(crate) fn allow_again(&self, tenant: &str, subject: Option<&str>, by: &str) -> anyhow::Result<u64> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = exec(&tx, "DELETE FROM mh_consolidation WHERE tenant = ?1 AND summary_id IS NULL AND (?2 IS NULL OR subject = ?2)", params![tenant, subject])?;
        if n > 0 {
            audit_in(&tx, by, "consolidation.allow", tenant, subject, None, &serde_json::json!({ "records": n }))?;
        }
        tx.commit()?;
        Ok(n)
    }
}
