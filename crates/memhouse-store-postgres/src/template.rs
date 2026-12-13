// SPDX-License-Identifier: Apache-2.0
//! Template installs on Postgres (G24, schema v14). Every value from a caller is bound.

use crate::PgStore;
use memhouse_core::intake::AuditEntry;
use memhouse_core::template_install::{InstallStatus, TemplateChange, TemplateInstall, UnderWay};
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
    // An install under way is `rolled_back` in the status column, with its progress in the
    // settings: core's `of_columns` reads the two together.
    let (status, settings, progress) = TemplateInstall::of_columns(&r.try_get::<String, _>("status")?, r.try_get("settings")?)?;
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
        settings,
        guidance: r.try_get("guidance")?,
        status,
        installed_by: r.try_get("installed_by")?,
        installed_at: r.try_get("installed_at")?,
        replaces: r.try_get("replaces")?,
        progress,
    })
}

const CHANGED: &str = "the tenant's template was changed by another command meanwhile; nothing was written, look at `memhouse template list` and run the command again";

/// The rows a command is under way on: those whose settings hold a progress record.
const UNDER_WAY: &str = "SELECT * FROM mh_template_install WHERE tenant = $1 AND jsonb_exists(settings, 'in_progress') ORDER BY installed_at DESC, id DESC";

/// One template command at a time for a tenant: the partial unique index covers `active`
/// rows only, and the conditions of a change are read before its writes.
const TENANT_LOCK: &str = "SELECT pg_advisory_xact_lock(7270007, hashtext($1))";

async fn replace_row(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, tenant: &str, i: &TemplateInstall) -> anyhow::Result<()> {
    let (status, settings) = i.columns()?;
    let n = sqlx::query(
        "UPDATE mh_template_install SET name = $3, version = $4, digest = $5, signer = $6, policy_version = $7, policy_prior = $8, suites = $9, settings = $10, guidance = $11, \
         status = $12, installed_by = $13, installed_at = $14, replaces = $15 WHERE tenant = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(i.id)
    .bind(&i.name)
    .bind(&i.version)
    .bind(&i.digest)
    .bind(&i.signer)
    .bind(i.policy_version.map(i64::from))
    .bind(i.policy_prior.map(i64::from))
    .bind(serde_json::to_value(&i.suites)?)
    .bind(settings)
    .bind(&i.guidance)
    .bind(status)
    .bind(&i.installed_by)
    .bind(i.installed_at)
    .bind(i.replaces)
    .execute(&mut **tx)
    .await
    .map_err(two_active)?
    .rows_affected();
    if n != 1 {
        return Err(memhouse_core::error::conflict(CHANGED));
    }
    Ok(())
}

impl PgStore {
    pub(crate) async fn template_apply(&self, change: &TemplateChange, audit: &AuditEntry) -> anyhow::Result<()> {
        let conflict = || memhouse_core::error::conflict(CHANGED);
        // Dropping the transaction on an error takes back what it changed so far.
        let mut tx = self.pool.begin().await?;
        sqlx::query(TENANT_LOCK).bind(&change.tenant).execute(&mut *tx).await?;
        if change.if_under_way != UnderWay::Any {
            let rows = sqlx::query(UNDER_WAY).bind(&change.tenant).fetch_all(&mut *tx).await?;
            let held: Vec<(Uuid, Option<Uuid>)> = rows.iter().map(|r| install_of(r).map(|i| (i.id, i.progress.map(|p| p.attempt)))).collect::<anyhow::Result<_>>()?;
            let holds = match change.if_under_way {
                UnderWay::Is(id, attempt) => held == [(id, Some(attempt))],
                _ => held.is_empty(),
            };
            if !holds {
                return Err(conflict());
            }
        }
        if let Some(expected) = change.if_active {
            let active: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM mh_template_install WHERE tenant = $1 AND status = 'active'").bind(&change.tenant).fetch_optional(&mut *tx).await?;
            if active != expected {
                return Err(conflict());
            }
        }
        // A row that leaves `active` is written before the rows that become active.
        let (leaving, arriving): (Vec<_>, Vec<_>) = change.replace.iter().partition(|i| i.status != InstallStatus::Active);
        for i in leaving {
            replace_row(&mut tx, &change.tenant, i).await?;
        }
        for (id, from, to) in &change.set {
            if *from == InstallStatus::Installing || *to == InstallStatus::Installing {
                return Err(memhouse_core::error::invalid("a status change is not from or to `installing`: the row is replaced whole"));
            }
            // Never a row a command is under way on: an install under way is `rolled_back` here.
            let n = sqlx::query("UPDATE mh_template_install SET status = $4 WHERE tenant = $1 AND id = $2 AND status = $3 AND NOT jsonb_exists(settings, 'in_progress')")
                .bind(&change.tenant)
                .bind(id)
                .bind(from.column())
                .bind(to.column())
                .execute(&mut *tx)
                .await
                .map_err(two_active)?
                .rows_affected();
            if n != 1 {
                return Err(conflict());
            }
        }
        for i in arriving {
            replace_row(&mut tx, &change.tenant, i).await?;
        }
        if let Some(i) = &change.insert {
            let (status, settings) = i.columns()?;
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
            .bind(settings)
            .bind(&i.guidance)
            .bind(status)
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

    pub(crate) async fn template_under_way(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        let r = sqlx::query(UNDER_WAY).bind(tenant).fetch_optional(&self.pool).await?;
        r.as_ref().map(install_of).transpose()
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
