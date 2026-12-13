// SPDX-License-Identifier: Apache-2.0
//! Template installs on Postgres (G24, schema v14). Every value from a caller is bound.

use crate::PgStore;
use memhouse_core::intake::AuditEntry;
use memhouse_core::template_install::{InstallStatus, TemplateChange, TemplateInstall};
use sqlx::Row;
use uuid::Uuid;

/// Schema v14 (G24). Expand-only: one new table; nothing a version 13 build reads is changed.
/// A row holds what a template install brought (its suites, its settings and its guidance) and
/// which policy version it activated; it holds no memory and no key. The partial unique index
/// is what makes "one active template per tenant" true under two commands at once.
pub(crate) const SCHEMA_V14_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mh_template_install (
  id             uuid PRIMARY KEY,
  tenant         text NOT NULL,
  name           text NOT NULL,
  version        text NOT NULL,
  digest         text NOT NULL,
  signer         text NOT NULL,
  policy_version bigint,
  policy_prior   bigint,
  suites         jsonb NOT NULL DEFAULT '[]',
  settings       jsonb NOT NULL DEFAULT '{}',
  guidance       text NOT NULL DEFAULT '',
  status         text NOT NULL CHECK (status IN ('active', 'superseded', 'rolled_back')),
  installed_by   text NOT NULL,
  installed_at   timestamptz NOT NULL,
  replaces       uuid
);
CREATE UNIQUE INDEX IF NOT EXISTS mh_template_install_active_idx ON mh_template_install (tenant) WHERE status = 'active';
CREATE INDEX IF NOT EXISTS mh_template_install_tenant_idx ON mh_template_install (tenant, installed_at DESC);
"#;

fn install_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<TemplateInstall> {
    let status: String = r.try_get("status")?;
    Ok(TemplateInstall {
        id: r.try_get("id")?,
        tenant: r.try_get("tenant")?,
        name: r.try_get("name")?,
        version: r.try_get("version")?,
        digest: r.try_get("digest")?,
        signer: r.try_get("signer")?,
        policy_version: r.try_get::<Option<i64>, _>("policy_version")?.map(|v| v as u32),
        policy_prior: r.try_get::<Option<i64>, _>("policy_prior")?.map(|v| v as u32),
        suites: serde_json::from_value(r.try_get("suites")?)?,
        settings: serde_json::from_value(r.try_get("settings")?)?,
        guidance: r.try_get("guidance")?,
        status: InstallStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown template install status '{status}' in the database"))?,
        installed_by: r.try_get("installed_by")?,
        installed_at: r.try_get("installed_at")?,
        replaces: r.try_get("replaces")?,
    })
}

const CHANGED: &str = "the tenant's template was changed by another command meanwhile; nothing was written, look at `memhouse template list` and run the command again";

impl PgStore {
    pub(crate) async fn template_apply(&self, change: &TemplateChange, audit: &AuditEntry) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        for (id, from, to) in &change.set {
            let n = sqlx::query("UPDATE mh_template_install SET status = $4 WHERE tenant = $1 AND id = $2 AND status = $3")
                .bind(&change.tenant)
                .bind(id)
                .bind(from.as_str())
                .bind(to.as_str())
                .execute(&mut *tx)
                .await
                .map_err(two_active)?
                .rows_affected();
            if n != 1 {
                // Dropping the transaction takes back what it changed so far.
                return Err(memhouse_core::error::conflict(CHANGED));
            }
        }
        if let Some(i) = &change.insert {
            sqlx::query(
                "INSERT INTO mh_template_install (id, tenant, name, version, digest, signer, policy_version, policy_prior, suites, settings, guidance, status, installed_by, installed_at, replaces) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
            )
            .bind(i.id)
            .bind(&change.tenant)
            .bind(&i.name)
            .bind(&i.version)
            .bind(&i.digest)
            .bind(&i.signer)
            .bind(i.policy_version.map(i64::from))
            .bind(i.policy_prior.map(i64::from))
            .bind(serde_json::to_value(&i.suites)?)
            .bind(serde_json::to_value(&i.settings)?)
            .bind(&i.guidance)
            .bind(i.status.as_str())
            .bind(&i.installed_by)
            .bind(i.installed_at)
            .bind(i.replaces)
            .execute(&mut *tx)
            .await
            .map_err(two_active)?;
        }
        self.audit_in(&mut tx, &change.tenant, audit).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn template_active(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        let r = sqlx::query("SELECT * FROM mh_template_install WHERE tenant = $1 AND status = 'active'").bind(tenant).fetch_optional(&self.pool).await?;
        r.as_ref().map(install_of).transpose()
    }

    pub(crate) async fn template_one(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<TemplateInstall>> {
        let r = sqlx::query("SELECT * FROM mh_template_install WHERE tenant = $1 AND id = $2").bind(tenant).bind(id).fetch_optional(&self.pool).await?;
        r.as_ref().map(install_of).transpose()
    }

    pub(crate) async fn template_list(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<TemplateInstall>> {
        let rows = sqlx::query("SELECT * FROM mh_template_install WHERE tenant = $1 ORDER BY installed_at DESC, id DESC LIMIT $2")
            .bind(tenant)
            .bind(limit.min(i64::MAX as usize) as i64)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(install_of).collect()
    }
}

/// A second active install for a tenant is the unique index's refusal: a conflict, not a failure.
fn two_active(e: sqlx::Error) -> anyhow::Error {
    match e.as_database_error().and_then(|d| d.constraint()) {
        Some("mh_template_install_active_idx") => memhouse_core::error::conflict(CHANGED),
        _ => e.into(),
    }
}
