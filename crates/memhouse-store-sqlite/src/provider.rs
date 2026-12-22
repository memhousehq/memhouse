// SPDX-License-Identifier: Apache-2.0
//! Context providers on the Lite store (G23, schema v13): the provider rows and the
//! external-id map. The statements mirror the Postgres store's.

use crate::records::audit_in;
use crate::util::*;
use crate::SqliteStore;
use chrono::{DateTime, Utc};
use memhouse_core::intake::AuditEntry;
use memhouse_core::provider::{ExternalId, ExternalStatus, ProviderRecord, SyncState};
use rusqlite::{params, Row, TransactionBehavior};

fn provider_of(r: &Row) -> anyhow::Result<ProviderRecord> {
    Ok(ProviderRecord {
        tenant: r.get("tenant")?,
        name: r.get("name")?,
        kind: r.get("kind")?,
        principal_id: r.get("principal_id")?,
        config: serde_json::from_str(&r.get::<_, String>("config")?)?,
        enabled: r.get("enabled")?,
        state: serde_json::from_str(&r.get::<_, String>("state")?)?,
        next_due_at: opt_at(r, "next_due_at")?,
        lease_until: opt_at(r, "lease_until")?,
        created_at: at(r.get("created_at")?),
        created_by: r.get("created_by")?,
        updated_at: at(r.get("updated_at")?),
    })
}

fn external_of(r: &Row) -> anyhow::Result<ExternalId> {
    let status: String = r.get("status")?;
    Ok(ExternalId {
        tenant: r.get("tenant")?,
        provider: r.get("provider")?,
        object: r.get("object")?,
        external_id: r.get("external_id")?,
        facet: r.get("facet")?,
        subject: r.get("subject")?,
        record_id: opt_uuid(r, "record_id")?,
        content_hash: r.get("content_hash")?,
        status: ExternalStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown external-id status '{status}' in the database"))?,
        external_updated_at: opt_at(r, "external_updated_at")?,
        synced_at: at(r.get("synced_at")?),
    })
}

impl SqliteStore {
    pub(crate) fn provider_save(&self, p: &ProviderRecord, a: &AuditEntry) -> anyhow::Result<()> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        exec(
            &tx,
            "INSERT INTO mh_provider (tenant, name, kind, principal_id, config, enabled, state, next_due_at, lease_until, created_at, created_by, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
             ON CONFLICT (tenant, name) DO UPDATE SET kind = excluded.kind, principal_id = excluded.principal_id, config = excluded.config, enabled = excluded.enabled, \
               state = excluded.state, next_due_at = excluded.next_due_at, lease_until = excluded.lease_until, updated_at = excluded.updated_at",
            params![
                p.tenant,
                p.name,
                p.kind,
                p.principal_id,
                json(&p.config)?,
                p.enabled,
                json(&p.state)?,
                p.next_due_at.map(us),
                p.lease_until.map(us),
                us(p.created_at),
                p.created_by,
                us(p.updated_at)
            ],
        )?;
        audit_in(&tx, &a.actor, &a.action, &p.tenant, a.subject.as_deref(), a.memory_id, &a.detail)?;
        Ok(tx.commit()?)
    }

    /// Insert, or on an existing row write the configuration and the principal only: the
    /// state, the schedule, the lease and `enabled` stay as they are stored.
    /// An existing row of another kind or subject prefix is not written at all (a conflict).
    pub(crate) fn provider_change(&self, p: &ProviderRecord, same_account: bool, a: &AuditEntry) -> anyhow::Result<ProviderRecord> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored = first(
            &tx,
            "INSERT INTO mh_provider (tenant, name, kind, principal_id, config, enabled, state, next_due_at, lease_until, created_at, created_by, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
             ON CONFLICT (tenant, name) DO UPDATE SET principal_id = excluded.principal_id, config = excluded.config, updated_at = excluded.updated_at \
               WHERE mh_provider.kind = excluded.kind AND json_extract(mh_provider.config, '$.subject_prefix') = json_extract(excluded.config, '$.subject_prefix') \
               AND (NOT ?13 OR json_extract(mh_provider.config, '$.base_url') IS json_extract(excluded.config, '$.base_url')) RETURNING *",
            params![
                p.tenant,
                p.name,
                p.kind,
                p.principal_id,
                json(&p.config)?,
                p.enabled,
                json(&p.state)?,
                p.next_due_at.map(us),
                p.lease_until.map(us),
                us(p.created_at),
                p.created_by,
                us(p.updated_at),
                same_account
            ],
            provider_of,
        )?
        // No row back: the provider exists with another kind, subject prefix or account. Decided by the
        // statement that would have written, so two adds at once cannot both get their way.
        .ok_or_else(|| {
            memhouse_core::error::conflict(format!(
                "provider {} exists with another kind, subject prefix or account (base_url): these can't be changed in place (remove the provider first)",
                p.name
            ))
        })?;
        audit_in(&tx, &a.actor, &a.action, &p.tenant, a.subject.as_deref(), a.memory_id, &a.detail)?;
        tx.commit()?;
        Ok(stored)
    }

    pub(crate) fn provider_enable(&self, tenant: &str, name: &str, enabled: bool, now: DateTime<Utc>, a: &AuditEntry) -> anyhow::Result<Option<ProviderRecord>> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored = first(
            &tx,
            "UPDATE mh_provider SET enabled = ?3, next_due_at = CASE WHEN ?3 AND next_due_at IS NULL THEN ?4 ELSE next_due_at END, updated_at = ?4 \
             WHERE tenant = ?1 AND name = ?2 RETURNING *",
            params![tenant, name, enabled, us(now)],
            provider_of,
        )?;
        if stored.is_none() {
            return Ok(None);
        }
        audit_in(&tx, &a.actor, &a.action, tenant, a.subject.as_deref(), a.memory_id, &a.detail)?;
        tx.commit()?;
        Ok(stored)
    }

    pub(crate) fn provider_one(&self, tenant: &str, name: &str) -> anyhow::Result<Option<ProviderRecord>> {
        first(&self.read(), "SELECT * FROM mh_provider WHERE tenant = ?1 AND name = ?2", [tenant, name], provider_of)
    }

    pub(crate) fn provider_list(&self, tenant: Option<&str>) -> anyhow::Result<Vec<ProviderRecord>> {
        rows(&self.read(), "SELECT * FROM mh_provider WHERE (?1 IS NULL OR tenant = ?1) ORDER BY tenant, name", [tenant], provider_of)
    }

    pub(crate) fn provider_remove(&self, tenant: &str, name: &str, a: &AuditEntry) -> anyhow::Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if exec(&tx, "DELETE FROM mh_provider WHERE tenant = ?1 AND name = ?2", [tenant, name])? == 0 {
            return Ok(false);
        }
        exec(&tx, "DELETE FROM mh_external_id WHERE tenant = ?1 AND provider = ?2", [tenant, name])?;
        audit_in(&tx, &a.actor, &a.action, tenant, a.subject.as_deref(), a.memory_id, &a.detail)?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn provider_claim(&self, now: DateTime<Utc>, lease_secs: u64) -> anyhow::Result<Option<ProviderRecord>> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let due = first(
            &tx,
            "SELECT * FROM mh_provider WHERE enabled AND next_due_at IS NOT NULL AND next_due_at <= ?1 AND (lease_until IS NULL OR lease_until < ?1) ORDER BY next_due_at, tenant, name LIMIT 1",
            [us(now)],
            provider_of,
        )?;
        let Some(mut p) = due else { return Ok(None) };
        // As stored (microseconds): the holder presents this value again with its progress. It
        // is later than every lease this provider has had (`lease_last`), so the value of a
        // lease that was released is never given out again.
        let until = first(
            &tx,
            "UPDATE mh_provider SET lease_until = MAX(?3, COALESCE(lease_last, 0) + 1), lease_last = MAX(?3, COALESCE(lease_last, 0) + 1) WHERE tenant = ?1 AND name = ?2 RETURNING lease_until",
            params![p.tenant, p.name, us(now + chrono::Duration::seconds(lease_secs as i64))],
            |r| Ok(at(r.get(0)?)),
        )?;
        tx.commit()?;
        p.lease_until = until;
        Ok(Some(p))
    }

    pub(crate) fn provider_take(&self, tenant: &str, name: &str, now: DateTime<Utc>, lease_secs: u64) -> anyhow::Result<Option<DateTime<Utc>>> {
        first(
            &self.conn(),
            "UPDATE mh_provider SET lease_until = MAX(?4, COALESCE(lease_last, 0) + 1), lease_last = MAX(?4, COALESCE(lease_last, 0) + 1) \
             WHERE tenant = ?1 AND name = ?2 AND (lease_until IS NULL OR lease_until < ?3) RETURNING lease_until",
            params![tenant, name, us(now), us(now + chrono::Duration::seconds(lease_secs as i64))],
            |r| Ok(at(r.get(0)?)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn provider_state(
        &self,
        tenant: &str,
        name: &str,
        state: &SyncState,
        next_due_at: Option<DateTime<Utc>>,
        held: DateTime<Utc>,
        release: bool,
        lease_secs: u64,
    ) -> anyhow::Result<Option<DateTime<Utc>>> {
        let now = Utc::now();
        // Never the value held: a renewal within the same microsecond still changes the lease.
        let lease = (!release).then(|| at(us(now + chrono::Duration::seconds(lease_secs as i64)).max(us(held) + 1)));
        // Only the holder writes: the row must still carry the lease the caller was given.
        let n = exec(
            &self.conn(),
            "UPDATE mh_provider SET state = ?3, next_due_at = ?4, lease_until = ?5, lease_last = COALESCE(?5, lease_last), updated_at = ?6 WHERE tenant = ?1 AND name = ?2 AND lease_until = ?7",
            params![tenant, name, json(state)?, next_due_at.map(us), lease.map(us), us(now), us(held)],
        )?;
        if n == 0 {
            return Err(memhouse_core::error::conflict(format!("the lease on provider {name} is no longer held: nothing was written")));
        }
        Ok(lease)
    }

    /// With `held`, the rows are a sync's: written only while their provider's row carries
    /// that lease, looked at under the write lock this transaction holds.
    pub(crate) fn external_save(&self, items: &[ExternalId], held: Option<DateTime<Utc>>) -> anyhow::Result<()> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let (Some(held), Some(e)) = (held, items.first()) {
            if items.iter().any(|i| i.tenant != e.tenant || i.provider != e.provider) {
                return Err(memhouse_core::error::invalid("rows written under a lease are all of the provider that holds it"));
            }
            let ours = first(&tx, "SELECT 1 FROM mh_provider WHERE tenant = ?1 AND name = ?2 AND lease_until = ?3", params![e.tenant, e.provider, us(held)], |_| Ok(()))?;
            if ours.is_none() {
                return Err(memhouse_core::error::conflict(format!("the lease on provider {} is no longer held: nothing was written to its id map", e.provider)));
            }
        }
        for e in items {
            exec(
                &tx,
                "INSERT INTO mh_external_id (tenant, provider, object, external_id, facet, subject, record_id, content_hash, status, external_updated_at, synced_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
                 ON CONFLICT (tenant, provider, object, external_id, facet) DO UPDATE SET subject = excluded.subject, record_id = excluded.record_id, \
                   content_hash = excluded.content_hash, status = excluded.status, external_updated_at = excluded.external_updated_at, synced_at = excluded.synced_at",
                params![
                    e.tenant,
                    e.provider,
                    e.object,
                    e.external_id,
                    e.facet,
                    e.subject,
                    e.record_id.map(|u| u.to_string()),
                    e.content_hash,
                    e.status.as_str(),
                    e.external_updated_at.map(us),
                    us(e.synced_at)
                ],
            )?;
        }
        Ok(tx.commit()?)
    }

    pub(crate) fn external_of_object(&self, tenant: &str, provider: &str, object: &str, external_id: &str) -> anyhow::Result<Vec<ExternalId>> {
        rows(
            &self.read(),
            "SELECT * FROM mh_external_id WHERE tenant = ?1 AND provider = ?2 AND object = ?3 AND external_id = ?4 ORDER BY facet",
            [tenant, provider, object, external_id],
            external_of,
        )
    }

    pub(crate) fn external_page(&self, tenant: &str, provider: &str, after: Option<(&str, &str, &str)>, limit: usize) -> anyhow::Result<Vec<ExternalId>> {
        let limit = limit.clamp(1, 1000) as i64;
        // Two statements, not one with "no cursor or after it": with that OR the primary key
        // is only used down to the provider, and every page read the provider's rows from
        // the first up to its cursor. A reader who may see few of the rows asks for many
        // pages in a row, which made that the square of the map.
        match after {
            None => rows(
                &self.read(),
                "SELECT * FROM mh_external_id WHERE tenant = ?1 AND provider = ?2 ORDER BY object, external_id, facet LIMIT ?3",
                params![tenant, provider, limit],
                external_of,
            ),
            Some((o, e, f)) => rows(
                &self.read(),
                "SELECT * FROM mh_external_id WHERE tenant = ?1 AND provider = ?2 AND (object, external_id, facet) > (?3, ?4, ?5) ORDER BY object, external_id, facet LIMIT ?6",
                params![tenant, provider, o, e, f, limit],
                external_of,
            ),
        }
    }

    pub(crate) fn external_counts(&self, tenant: &str, provider: &str) -> anyhow::Result<Vec<(ExternalStatus, u64)>> {
        rows(&self.read(), "SELECT status, count(*) FROM mh_external_id WHERE tenant = ?1 AND provider = ?2 GROUP BY status ORDER BY status", [tenant, provider], |r| {
            let status: String = r.get(0)?;
            let status = ExternalStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown external-id status '{status}' in the database"))?;
            Ok((status, r.get::<_, i64>(1)?.max(0) as u64))
        })
    }

    pub(crate) fn external_live_objects(&self, tenant: &str, provider: &str, object: &str, after: Option<&str>, limit: usize) -> anyhow::Result<Vec<String>> {
        rows(
            &self.read(),
            "SELECT DISTINCT external_id FROM mh_external_id WHERE tenant = ?1 AND provider = ?2 AND object = ?3 AND status IN ('active', 'pending') \
             AND (?4 IS NULL OR external_id > ?4) ORDER BY external_id LIMIT ?5",
            params![tenant, provider, object, after, limit.clamp(1, 5000) as i64],
            |r| Ok(r.get(0)?),
        )
    }
}
