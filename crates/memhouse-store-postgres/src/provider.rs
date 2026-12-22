// SPDX-License-Identifier: Apache-2.0
//! Context providers on Postgres (G23, schema v13): the provider rows and the external-id map.
//! Every value from a caller is bound.

use crate::PgStore;
use chrono::{DateTime, Utc};
use memhouse_core::intake::AuditEntry;
use memhouse_core::provider::{ExternalId, ExternalStatus, ProviderRecord, SyncState};
use sqlx::Row;

/// Schema v13 (G23). Expand-only: two new tables; nothing a version 12 build reads is changed.
/// `mh_provider.config` names the environment variable of a credential, never the credential.
/// `mh_external_id` holds identifiers and a hash only; a row outlives its record as a
/// tombstone (status deleted, held or erased), so a replayed page cannot bring an object back.
pub(crate) const SCHEMA_V13_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_provider (
  tenant       text NOT NULL,
  name         text NOT NULL,
  kind         text NOT NULL,
  principal_id text NOT NULL,
  config       jsonb NOT NULL DEFAULT '{}',
  enabled      boolean NOT NULL DEFAULT true,
  state        jsonb NOT NULL DEFAULT '{}',
  next_due_at  timestamptz,
  lease_until  timestamptz,
  lease_last   timestamptz,
  created_at   timestamptz NOT NULL,
  created_by   text NOT NULL,
  updated_at   timestamptz NOT NULL,
  PRIMARY KEY (tenant, name)
);
ALTER TABLE mh_provider ADD COLUMN IF NOT EXISTS lease_last timestamptz;
CREATE TABLE IF NOT EXISTS mh_external_id (
  tenant              text NOT NULL,
  provider            text NOT NULL,
  object              text NOT NULL,
  external_id         text NOT NULL,
  facet               text NOT NULL DEFAULT '',
  subject             text NOT NULL,
  record_id           uuid,
  content_hash        text,
  status              text NOT NULL CHECK (status IN ('active', 'pending', 'deleted', 'held', 'erased')),
  external_updated_at timestamptz,
  synced_at           timestamptz NOT NULL,
  PRIMARY KEY (tenant, provider, object, external_id, facet)
);
CREATE INDEX IF NOT EXISTS mh_external_id_record_idx ON mh_external_id (record_id) WHERE record_id IS NOT NULL;
"#;

fn provider_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<ProviderRecord> {
    Ok(ProviderRecord {
        tenant: r.try_get("tenant")?,
        name: r.try_get("name")?,
        kind: r.try_get("kind")?,
        principal_id: r.try_get("principal_id")?,
        config: serde_json::from_value(r.try_get("config")?)?,
        enabled: r.try_get("enabled")?,
        state: serde_json::from_value(r.try_get("state")?)?,
        next_due_at: r.try_get("next_due_at")?,
        lease_until: r.try_get("lease_until")?,
        created_at: r.try_get("created_at")?,
        created_by: r.try_get("created_by")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn external_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<ExternalId> {
    let status: String = r.try_get("status")?;
    Ok(ExternalId {
        tenant: r.try_get("tenant")?,
        provider: r.try_get("provider")?,
        object: r.try_get("object")?,
        external_id: r.try_get("external_id")?,
        facet: r.try_get("facet")?,
        subject: r.try_get("subject")?,
        record_id: r.try_get("record_id")?,
        content_hash: r.try_get("content_hash")?,
        status: ExternalStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown external-id status '{status}' in the database"))?,
        external_updated_at: r.try_get("external_updated_at")?,
        synced_at: r.try_get("synced_at")?,
    })
}

impl PgStore {
    pub(crate) async fn provider_save(&self, p: &ProviderRecord, audit: &AuditEntry) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO mh_provider (tenant, name, kind, principal_id, config, enabled, state, next_due_at, lease_until, created_at, created_by, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             ON CONFLICT (tenant, name) DO UPDATE SET kind = excluded.kind, principal_id = excluded.principal_id, config = excluded.config, enabled = excluded.enabled, \
               state = excluded.state, next_due_at = excluded.next_due_at, lease_until = excluded.lease_until, updated_at = excluded.updated_at",
        )
        .bind(&p.tenant)
        .bind(&p.name)
        .bind(&p.kind)
        .bind(&p.principal_id)
        .bind(serde_json::to_value(&p.config)?)
        .bind(p.enabled)
        .bind(serde_json::to_value(&p.state)?)
        .bind(p.next_due_at)
        .bind(p.lease_until)
        .bind(p.created_at)
        .bind(&p.created_by)
        .bind(p.updated_at)
        .execute(&mut *tx)
        .await?;
        self.audit_in(&mut tx, &p.tenant, audit).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Insert, or on an existing row write the configuration and the principal only: the
    /// state, the schedule, the lease and `enabled` stay as they are stored.
    /// An existing row of another kind or subject prefix, or with `same_account` of another
    /// `base_url`, is not written at all (a conflict).
    pub(crate) async fn provider_change(&self, p: &ProviderRecord, same_account: bool, audit: &AuditEntry) -> anyhow::Result<ProviderRecord> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "INSERT INTO mh_provider (tenant, name, kind, principal_id, config, enabled, state, next_due_at, lease_until, created_at, created_by, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             ON CONFLICT (tenant, name) DO UPDATE SET principal_id = excluded.principal_id, config = excluded.config, updated_at = excluded.updated_at \
               WHERE mh_provider.kind = excluded.kind AND mh_provider.config->>'subject_prefix' = excluded.config->>'subject_prefix' \
               AND (NOT $13 OR mh_provider.config->>'base_url' IS NOT DISTINCT FROM excluded.config->>'base_url') RETURNING *",
        )
        .bind(&p.tenant)
        .bind(&p.name)
        .bind(&p.kind)
        .bind(&p.principal_id)
        .bind(serde_json::to_value(&p.config)?)
        .bind(p.enabled)
        .bind(serde_json::to_value(&p.state)?)
        .bind(p.next_due_at)
        .bind(p.lease_until)
        .bind(p.created_at)
        .bind(&p.created_by)
        .bind(p.updated_at)
        .bind(same_account)
        .fetch_optional(&mut *tx)
        .await?;
        // No row back: the provider exists with another kind, subject prefix or account. Decided by the
        // statement that would have written, so two adds at once cannot both get their way.
        let Some(row) = row else {
            return Err(memhouse_core::error::conflict(format!(
                "provider {} exists with another kind, subject prefix or account (base_url): these can't be changed in place (remove the provider first)",
                p.name
            )));
        };
        let stored = provider_of(&row)?;
        self.audit_in(&mut tx, &p.tenant, audit).await?;
        tx.commit().await?;
        Ok(stored)
    }

    pub(crate) async fn provider_enable(&self, tenant: &str, name: &str, enabled: bool, now: DateTime<Utc>, audit: &AuditEntry) -> anyhow::Result<Option<ProviderRecord>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "UPDATE mh_provider SET enabled = $3, next_due_at = CASE WHEN $3 AND next_due_at IS NULL THEN $4 ELSE next_due_at END, updated_at = $4 \
             WHERE tenant = $1 AND name = $2 RETURNING *",
        )
        .bind(tenant)
        .bind(name)
        .bind(enabled)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let stored = provider_of(&row)?;
        self.audit_in(&mut tx, tenant, audit).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(crate) async fn provider_one(&self, tenant: &str, name: &str) -> anyhow::Result<Option<ProviderRecord>> {
        sqlx::query("SELECT * FROM mh_provider WHERE tenant = $1 AND name = $2").bind(tenant).bind(name).fetch_optional(&self.pool).await?.as_ref().map(provider_of).transpose()
    }

    pub(crate) async fn provider_list(&self, tenant: Option<&str>) -> anyhow::Result<Vec<ProviderRecord>> {
        let rows = sqlx::query("SELECT * FROM mh_provider WHERE ($1::text IS NULL OR tenant = $1) ORDER BY tenant, name").bind(tenant).fetch_all(&self.pool).await?;
        rows.iter().map(provider_of).collect()
    }

    pub(crate) async fn provider_remove(&self, tenant: &str, name: &str, audit: &AuditEntry) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let n = sqlx::query("DELETE FROM mh_provider WHERE tenant = $1 AND name = $2").bind(tenant).bind(name).execute(&mut *tx).await?.rows_affected();
        if n == 0 {
            return Ok(false);
        }
        sqlx::query("DELETE FROM mh_external_id WHERE tenant = $1 AND provider = $2").bind(tenant).bind(name).execute(&mut *tx).await?;
        self.audit_in(&mut tx, tenant, audit).await?;
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn provider_claim(&self, now: DateTime<Utc>, lease_secs: u64) -> anyhow::Result<Option<ProviderRecord>> {
        // One statement: of two schedulers, the second skips the row the first has locked.
        let row = sqlx::query(
            "UPDATE mh_provider p SET lease_until = GREATEST($1 + make_interval(secs => $2), p.lease_last + interval '1 microsecond'), \
               lease_last = GREATEST($1 + make_interval(secs => $2), p.lease_last + interval '1 microsecond') \
             FROM (SELECT tenant, name FROM mh_provider WHERE enabled AND next_due_at IS NOT NULL AND next_due_at <= $1 AND (lease_until IS NULL OR lease_until < $1) \
                   ORDER BY next_due_at, tenant, name LIMIT 1 FOR UPDATE SKIP LOCKED) d \
             WHERE p.tenant = d.tenant AND p.name = d.name RETURNING p.*",
        )
        .bind(now)
        .bind(lease_secs as f64)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(provider_of).transpose()
    }

    pub(crate) async fn provider_take(&self, tenant: &str, name: &str, now: DateTime<Utc>, lease_secs: u64) -> anyhow::Result<Option<DateTime<Utc>>> {
        // The lease as stored: the holder presents this value again with its progress. It is
        // later than every lease this provider has had (`lease_last`), so the value of a lease
        // that was released is never given out again.
        let row = sqlx::query(
            "UPDATE mh_provider SET lease_until = GREATEST($3 + make_interval(secs => $4), lease_last + interval '1 microsecond'), \
               lease_last = GREATEST($3 + make_interval(secs => $4), lease_last + interval '1 microsecond') \
             WHERE tenant = $1 AND name = $2 AND (lease_until IS NULL OR lease_until < $3) RETURNING lease_until",
        )
        .bind(tenant)
        .bind(name)
        .bind(now)
        .bind(lease_secs as f64)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.try_get("lease_until")).transpose()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn provider_state(
        &self,
        tenant: &str,
        name: &str,
        state: &SyncState,
        next_due_at: Option<DateTime<Utc>>,
        held: DateTime<Utc>,
        release: bool,
        lease_secs: u64,
    ) -> anyhow::Result<Option<DateTime<Utc>>> {
        // Never the value held: a renewal within the same microsecond still changes the lease.
        let lease = (!release).then(|| (Utc::now() + chrono::Duration::seconds(lease_secs as i64)).max(held + chrono::Duration::microseconds(1)));
        // Only the holder writes: the row must still carry the lease the caller was given.
        let row = sqlx::query(
            "UPDATE mh_provider SET state = $3, next_due_at = $4, lease_until = $5, lease_last = COALESCE($5, lease_last), updated_at = now() \
             WHERE tenant = $1 AND name = $2 AND lease_until = $6 RETURNING lease_until",
        )
        .bind(tenant)
        .bind(name)
        .bind(serde_json::to_value(state)?)
        .bind(next_due_at)
        .bind(lease)
        .bind(held)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Err(memhouse_core::error::conflict(format!("the lease on provider {name} is no longer held: nothing was written")));
        };
        Ok(row.try_get("lease_until")?)
    }

    /// With `held`, the rows are a sync's: written only while their provider's row carries
    /// that lease. The row is locked for the transaction, so the lease cannot be taken or
    /// the provider removed between the look and the write.
    pub(crate) async fn external_save(&self, items: &[ExternalId], held: Option<DateTime<Utc>>) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if let (Some(held), Some(e)) = (held, items.first()) {
            if items.iter().any(|i| i.tenant != e.tenant || i.provider != e.provider) {
                return Err(memhouse_core::error::invalid("rows written under a lease are all of the provider that holds it"));
            }
            let ours = sqlx::query("SELECT 1 FROM mh_provider WHERE tenant = $1 AND name = $2 AND lease_until = $3 FOR SHARE")
                .bind(&e.tenant)
                .bind(&e.provider)
                .bind(held)
                .fetch_optional(&mut *tx)
                .await?;
            if ours.is_none() {
                return Err(memhouse_core::error::conflict(format!("the lease on provider {} is no longer held: nothing was written to its id map", e.provider)));
            }
        }
        for e in items {
            sqlx::query(
                "INSERT INTO mh_external_id (tenant, provider, object, external_id, facet, subject, record_id, content_hash, status, external_updated_at, synced_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
                 ON CONFLICT (tenant, provider, object, external_id, facet) DO UPDATE SET subject = excluded.subject, record_id = excluded.record_id, \
                   content_hash = excluded.content_hash, status = excluded.status, external_updated_at = excluded.external_updated_at, synced_at = excluded.synced_at",
            )
            .bind(&e.tenant)
            .bind(&e.provider)
            .bind(&e.object)
            .bind(&e.external_id)
            .bind(&e.facet)
            .bind(&e.subject)
            .bind(e.record_id)
            .bind(&e.content_hash)
            .bind(e.status.as_str())
            .bind(e.external_updated_at)
            .bind(e.synced_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn external_of_object(&self, tenant: &str, provider: &str, object: &str, external_id: &str) -> anyhow::Result<Vec<ExternalId>> {
        let rows = sqlx::query("SELECT * FROM mh_external_id WHERE tenant = $1 AND provider = $2 AND object = $3 AND external_id = $4 ORDER BY facet")
            .bind(tenant)
            .bind(provider)
            .bind(object)
            .bind(external_id)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(external_of).collect()
    }

    pub(crate) async fn external_page(&self, tenant: &str, provider: &str, after: Option<(&str, &str, &str)>, limit: usize) -> anyhow::Result<Vec<ExternalId>> {
        let (o, e, f) = after.unwrap_or(("", "", ""));
        // Compared as bytes, as the Lite store compares text: both page in the same order.
        let rows = sqlx::query(
            "SELECT * FROM mh_external_id WHERE tenant = $1 AND provider = $2 \
             AND ($3 = false OR (object COLLATE \"C\", external_id COLLATE \"C\", facet COLLATE \"C\") > ($4, $5, $6)) \
             ORDER BY object COLLATE \"C\", external_id COLLATE \"C\", facet COLLATE \"C\" LIMIT $7",
        )
        .bind(tenant)
        .bind(provider)
        .bind(after.is_some())
        .bind(o)
        .bind(e)
        .bind(f)
        .bind(limit.clamp(1, 1000) as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(external_of).collect()
    }

    pub(crate) async fn external_counts(&self, tenant: &str, provider: &str) -> anyhow::Result<Vec<(ExternalStatus, u64)>> {
        let rows = sqlx::query("SELECT status, count(*) AS n FROM mh_external_id WHERE tenant = $1 AND provider = $2 GROUP BY status ORDER BY status")
            .bind(tenant)
            .bind(provider)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|r| {
                let status: String = r.try_get("status")?;
                let status = ExternalStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown external-id status '{status}' in the database"))?;
                Ok((status, r.try_get::<i64, _>("n")?.max(0) as u64))
            })
            .collect()
    }

    pub(crate) async fn external_live_objects(&self, tenant: &str, provider: &str, object: &str, after: Option<&str>, limit: usize) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT external_id COLLATE \"C\" AS id FROM mh_external_id WHERE tenant = $1 AND provider = $2 AND object = $3 AND status IN ('active', 'pending') \
             AND ($4::text IS NULL OR external_id COLLATE \"C\" > $4) ORDER BY id LIMIT $5",
        )
        .bind(tenant)
        .bind(provider)
        .bind(object)
        .bind(after)
        .bind(limit.clamp(1, 5000) as i64)
        .fetch_all(&self.pool)
        .await?)
    }
}
