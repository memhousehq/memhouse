// SPDX-License-Identifier: Apache-2.0
//! Consolidation on the Lite store (G25, schema v16; MEM-06): the table that says which event
//! has which summary. The table and its triggers are in `schema::DDL`.

use crate::records::{audit_in, ledger_deleted};
use crate::util::*;
use crate::SqliteStore;
use chrono::{DateTime, Utc};
use memhouse_core::consolidation::{marks_summary, unmark_audit, unmarked, Backlog, Counts, DueGroup, GroupKey, KeepOut, ReadEvent, Rollback, AGENT, LEDGER_ALLOWED, MARK};
use memhouse_core::format::RecordLine;
use memhouse_core::governance::{LedgerEntry, HELD_SQL};
use memhouse_core::intake::{AuditEntry, IntakeWrite};
use memhouse_core::types::*;
use rusqlite::{params, Connection, TransactionBehavior};
use uuid::Uuid;

/// What a source of a summary is for as long as the summary stands, over `m`.
const LIVE: &str = "(m.status = 'committed' AND m.expires_at IS NULL AND m.valid_to IS NULL AND m.stale_since IS NULL)";
/// An event that may be summarised, over `m` (`?1` is the tenant).
const ELIGIBLE: &str = "m.tenant = ?1 AND m.kind = 'episodic' AND m.status = 'committed' AND m.expires_at IS NULL AND m.valid_to IS NULL AND m.stale_since IS NULL \
    AND json_extract(m.metadata, '$.source_ids') IS NULL AND NOT EXISTS (SELECT 1 FROM mh_consolidation k WHERE k.tenant = m.tenant AND k.source_id = m.id)";
const GROUP: &str = "m.subject, m.session_id, m.scope_org, m.scope_team, m.scope_agent, m.scope_user, m.scope_session, m.labels, m.source, m.prov_user";

/// That an event `m` has the access key of its summary `o`: everything that decides who may
/// read it, or which erasure or hold matches it ([`GROUP`], by which the job makes batches).
const SAME_KEY: &str = "(m.subject = o.subject AND m.labels = o.labels AND m.session_id IS o.session_id AND m.scope_org IS o.scope_org AND m.scope_team IS o.scope_team AND m.scope_agent IS o.scope_agent AND m.scope_user IS o.scope_user AND m.scope_session IS o.scope_session AND m.source IS o.source AND m.prov_user IS o.prov_user)";

/// The source ids a summary names; `None` for any other record.
pub(crate) fn summary_sources(r: &RecordLine) -> Option<Vec<Uuid>> {
    marks_summary(r.kind, &r.provenance, &r.metadata)
        .then(|| r.metadata.get("source_ids").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()?.parse().ok()).collect())
}

/// The rows of a summary that was just inserted, also by an import: they follow from the
/// record. One is withdrawn in the same transaction, so it is never recalled, when any of its
/// events has another summary, is kept out, is not there, or is no longer what a summary with
/// its labels may stand for. While a database is being migrated into this one nothing follows
/// from the record: the source's own rows are copied after it, and they differ where a hold
/// kept a summary without its event.
pub(crate) fn link(c: &Connection, r: &RecordLine) -> anyhow::Result<()> {
    let Some(sources) = summary_sources(r) else { return Ok(()) };
    if crate::transfer::copying(c)? {
        return Ok(());
    }
    let mut linked = 0;
    for s in &sources {
        linked += exec(
            c,
            // An event that is not there gets no row: nothing would ever remove it. Nor does a
            // record of another kind, whose changes would not withdraw the summary, or one with
            // another access key: what becomes of this summary is not to say anything about it.
            &format!(
                "INSERT OR IGNORE INTO mh_consolidation (tenant, source_id, subject, summary_id, at) SELECT m.tenant, m.id, ?3, ?4, ?5 \
                 FROM mh_memory m JOIN mh_memory o ON o.id = ?4 WHERE m.tenant = ?1 AND m.id = ?2 AND m.kind = 'episodic' AND {SAME_KEY}"
            ),
            params![r.tenant, s.to_string(), r.subject, r.id.to_string(), us(r.created_at)],
        )? as usize;
    }
    let sound: i64 = first(
        c,
        &format!(
            "SELECT count(*) FROM mh_memory m JOIN mh_memory o ON o.id = ?2 WHERE m.tenant = ?1 AND m.id IN (SELECT value FROM json_each(?3)) \
             AND m.kind = 'episodic' AND {SAME_KEY} AND {LIVE}"
        ),
        params![r.tenant, r.id.to_string(), ids_json(&sources)],
        |r| Ok(r.get(0)?),
    )?
    .unwrap_or(0);
    if sources.is_empty() || linked < sources.len() || (sound as usize) < sources.len() {
        exec(
            c,
            "UPDATE mh_memory SET status = CASE status WHEN 'quarantined' THEN 'rejected' ELSE 'expired' END WHERE id = ?1 AND status IN ('committed', 'quarantined', 'candidate')",
            [r.id.to_string()],
        )?;
    }
    Ok(())
}

/// A summary deleted by its id: its events are not summarised again by the next run. A
/// deletion that is only re-applied after a restore writes no ledger rows: it brings its own.
pub(crate) fn forgotten(c: &Connection, tenant: &str, id: Uuid, replay: bool) -> anyhow::Result<()> {
    mark(c, tenant, id, KeepOut::Forgotten, None, !replay)
}

/// One row per event in the deletion ledger: a restore keeps out, or allows, the same events.
fn ledger_rows(c: &Connection, tenant: &str, events: &[(Uuid, String)], scope: &str, actor: &str) -> anyhow::Result<()> {
    let at = now();
    for (id, subject) in events {
        exec(
            c,
            "INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![at, tenant, subject, id.to_string(), scope, actor],
        )?;
    }
    Ok(())
}

/// Re-apply such a row: the event is kept out for `reason`, or allowed. One that the backup
/// does not hold needs no mark.
pub(crate) fn reapply(c: &Connection, e: &LedgerEntry, id: Uuid, reason: Option<&str>) -> anyhow::Result<()> {
    match reason {
        Some(reason) => exec(
            c,
            "INSERT INTO mh_consolidation (tenant, source_id, subject, reason, by_whom, at) SELECT m.tenant, m.id, m.subject, ?3, ?4, ?5 FROM mh_memory m \
             WHERE m.tenant = ?1 AND m.id = ?2 \
             ON CONFLICT (tenant, source_id) DO UPDATE SET summary_id = NULL, reason = excluded.reason, by_whom = excluded.by_whom, at = excluded.at",
            params![e.tenant, id.to_string(), reason, e.actor, us(e.at)],
        )?,
        None => exec(c, "DELETE FROM mh_consolidation WHERE tenant = ?1 AND source_id = ?2 AND summary_id IS NULL", params![e.tenant, id.to_string()])?,
    };
    Ok(())
}

fn mark(c: &Connection, tenant: &str, id: Uuid, why: KeepOut, by: Option<&str>, ledger: bool) -> anyhow::Result<()> {
    if ledger {
        let marked = events_of(c, "SELECT source_id, subject FROM mh_consolidation WHERE tenant = ?1 AND summary_id = ?2", params![tenant, id.to_string()])?;
        ledger_rows(c, tenant, &marked, &why.ledger_scope(), by.unwrap_or(AGENT))?;
    }
    exec(
        c,
        "UPDATE mh_consolidation SET summary_id = NULL, reason = ?3, by_whom = ?4, at = ?5 WHERE tenant = ?1 AND summary_id = ?2",
        params![tenant, id.to_string(), why.as_str(), by, now()],
    )?;
    Ok(())
}

fn events_of(c: &Connection, sql: &str, p: impl rusqlite::Params) -> anyhow::Result<Vec<(Uuid, String)>> {
    rows(c, sql, p, |r| Ok((uuid_of(&r.get::<_, String>(0)?)?, r.get(1)?)))
}

/// That an event `m` is still the version the model read: one of the list of [`read_json`], bound as `?n`.
fn as_read(n: usize) -> String {
    format!(
        "EXISTS (SELECT 1 FROM json_each(?{n}) e WHERE json_extract(e.value, '$[0]') = m.id AND json_extract(e.value, '$[1]') = m.content \
         AND json_extract(e.value, '$[2]') IS m.occurred_at AND json_extract(e.value, '$[3]') = m.created_at)"
    )
}

fn read_json(events: &[ReadEvent]) -> anyhow::Result<String> {
    json(&events.iter().map(|e| (e.id.to_string(), &e.content, e.occurred_at.map(us), us(e.created_at))).collect::<Vec<_>>())
}

/// Whether every source of this summary is still an event it may be made from, with its labels.
pub(crate) fn sources_unchanged(c: &Connection, w: &IntakeWrite) -> anyhow::Result<bool> {
    let [n] = w.records.as_slice() else { anyhow::bail!("a consolidation writes one summary") };
    let there: i64 = first(
        c,
        &format!("SELECT count(*) FROM mh_memory m WHERE {ELIGIBLE} AND {} AND m.subject = ?3 AND m.labels = ?4", as_read(2)),
        params![w.tenant, read_json(&w.consolidates)?, n.memory.subject, json(&n.memory.labels)?],
        |r| Ok(r.get(0)?),
    )?
    .unwrap_or(0);
    Ok(there as usize == w.consolidates.len() && w.requires.len() == w.consolidates.len())
}

/// Part of the upgrade to version 16: a record an older build stored that looks like a summary
/// is an ordinary one, and stays so (`unmarked`).
pub(crate) fn unmark_older_records(c: &Connection) -> anyhow::Result<()> {
    let found = rows(
        c,
        &format!("SELECT {COLS} FROM mh_memory m WHERE m.prov_agent = ?1 AND m.kind = 'episodic' AND json_type(m.metadata, '$.{MARK}') IS NOT NULL ORDER BY m.id"),
        [AGENT],
        memory_of,
    )?;
    for m in found {
        let Some(metadata) = unmarked(m.kind, &m.provenance, &m.metadata) else { continue };
        exec(c, "UPDATE mh_memory SET metadata = ?3 WHERE tenant = ?1 AND id = ?2", params![m.tenant, m.id.to_string(), metadata.to_string()])?;
        audit(c, &m.tenant, &unmark_audit(&m.subject, m.id))?;
    }
    Ok(())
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

    pub(crate) fn keep_out(&self, tenant: &str, key: &GroupKey, events: &[ReadEvent], why: KeepOut, entry: &AuditEntry) -> anyhow::Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Only while every one is still due, as it was read: one that was deleted, replaced or
        // relabelled meanwhile is another batch's.
        let kept = exec(
            &tx,
            &format!(
                "INSERT OR IGNORE INTO mh_consolidation (tenant, source_id, subject, reason, by_whom, at) SELECT m.tenant, m.id, m.subject, ?4, ?5, ?6 FROM mh_memory m \
                 WHERE {ELIGIBLE} AND m.subject = ?2 AND {} AND m.labels = ?7",
                as_read(3)
            ),
            params![tenant, key.subject, read_json(events)?, why.as_str(), entry.actor, now(), json(&key.labels)?],
        )?;
        if kept as usize != events.len() {
            return Ok(false);
        }
        // A backup from before this holds no mark: the ledger brings it back (TR-WF-03).
        let events: Vec<(Uuid, String)> = events.iter().map(|e| (e.id, key.subject.clone())).collect();
        ledger_rows(&tx, tenant, &events, &why.ledger_scope(), &entry.actor)?;
        audit(&tx, tenant, entry)?;
        tx.commit()?;
        Ok(true)
    }

    /// Found by the summary's own mark (`marks_summary`, in the words of its partial index): one that a hold kept has no links left once its events
    /// are gone.
    pub(crate) fn drop_withdrawn(&self, tenant: &str, limit: usize) -> anyhow::Result<u64> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let gone = rows(
            &tx,
            &format!(
                "SELECT m.id, m.subject, m.status FROM mh_memory m WHERE m.tenant = ?1 AND m.kind = 'episodic' AND m.status IN ('expired', 'rejected') \
                 AND m.prov_agent = 'consolidate' AND json_type(m.metadata, '$.consolidation.sources') IN ('integer', 'real') AND json_type(m.metadata, '$.source_ids') = 'array' \
                 AND NOT {HELD_SQL} LIMIT ?2"
            ),
            params![tenant, limit as i64],
            |r| Ok((uuid_of(&r.get::<_, String>(0)?)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
        )?;
        for (id, subject, status) in &gone {
            let sources = sources_of(&tx, tenant, *id)?;
            if status == "rejected" {
                mark(&tx, tenant, *id, KeepOut::Refused, None, true)?;
            } else {
                exec(&tx, "DELETE FROM mh_consolidation WHERE tenant = ?1 AND summary_id = ?2", params![tenant, id.to_string()])?;
            }
            if let Some((_, ids, _)) = self.delete_with(&tx, tenant, *id, true, true)? {
                // Exact rows: a replay after a restore removes these records and marks nothing.
                // The events of a rejected one have ledger rows of their own.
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
        mark(&tx, tenant, id, KeepOut::RolledBack, Some(by), true)?;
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
        let kept = "FROM mh_consolidation WHERE tenant = ?1 AND summary_id IS NULL AND (?2 IS NULL OR subject = ?2)";
        let allowed = events_of(&tx, &format!("SELECT source_id, subject {kept}"), params![tenant, subject])?;
        let n = exec(&tx, &format!("DELETE {kept}"), params![tenant, subject])?;
        if n > 0 {
            ledger_rows(&tx, tenant, &allowed, LEDGER_ALLOWED, by)?;
            audit_in(&tx, by, "consolidation.allow", tenant, subject, None, &serde_json::json!({ "records": n }))?;
        }
        tx.commit()?;
        Ok(n)
    }
}
