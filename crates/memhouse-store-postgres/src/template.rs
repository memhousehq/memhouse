// SPDX-License-Identifier: Apache-2.0
//! Template installs on Postgres (G24, schema v14). Every value from a caller is bound.

use crate::PgStore;
use crate::{policy_activate_on, policy_active_versions_on, policy_approve_on, policy_propose_on, suite_delete_on, suite_hash_on, suite_put_on};
use memhouse_core::template_install::{changed, InstallStatus, PolicyWrite, TemplateCommit, TemplateInstall};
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

/// The tenant's lock for what a template command reads and writes together: its installs,
/// its policy versions and activations, and its registered suites. Taken by
/// `template_commit` and by the policy and suite writes of the store (`policy_propose`,
/// `policy_approve`, `policy_activate`, `eval_suite_put`, `eval_suite_delete`), and held
/// until the transaction ends: under it the conditions of a commit are read and its rows
/// written with no other such write in between.
pub(crate) async fn tenant_lock(tx: &mut sqlx::PgConnection, tenant: &str) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(7270007, hashtext($1))").bind(tenant).execute(&mut *tx).await?;
    Ok(())
}

impl PgStore {
    pub(crate) async fn template_commit_tx(&self, c: &TemplateCommit) -> anyhow::Result<()> {
        let tenant = c.tenant.as_str();
        // Dropping the transaction on an error takes back what it changed so far.
        let mut tx = self.pool.begin().await?;
        tenant_lock(&mut tx, tenant).await?;

        // The conditions: the tenant still is what the command read.
        let active: Option<Uuid> = sqlx::query_scalar("SELECT id FROM mh_template_install WHERE tenant = $1 AND status = 'active'").bind(tenant).fetch_optional(&mut *tx).await?;
        if active != c.if_active {
            return Err(changed("the tenant's active template install"));
        }
        // The last activation of each layer: the tenant-wide policy's, then the layers under it.
        let (org, mut under): (Vec<_>, Vec<_>) = policy_active_versions_on(&mut tx, tenant).await?.into_iter().partition(|(layer, _)| layer.is_empty());
        if org.first().map(|(_, version)| *version) != c.if_policy {
            return Err(changed("the tenant's active policy version"));
        }
        if let Some(expected) = &c.if_layers {
            let mut expected = expected.clone();
            expected.sort();
            under.sort();
            if under != expected {
                return Err(changed("the tenant's team and agent policy layers"));
            }
        }
        for (name, expected) in &c.if_suites {
            if suite_hash_on(&mut tx, tenant, name).await? != *expected {
                return Err(changed(&format!("the registered suite {name}")));
            }
        }

        // The policy, the suites, the rows, the audit events.
        match &c.policy {
            Some(PolicyWrite::Propose { version, name, spec, spec_hash, note, compiled, conflicts }) => {
                let stored = policy_propose_on(&mut tx, tenant, name, spec, spec_hash, &c.by, note.as_deref(), conflicts.as_ref()).await?;
                // The policy was compiled, and passed by the regression gate, as this version.
                if stored.version != *version || !policy_approve_on(&mut tx, tenant, "", *version, &c.by, compiled).await? {
                    return Err(changed("the tenant's policy versions"));
                }
            }
            Some(PolicyWrite::Activate { version, compiled }) => policy_activate_on(&mut tx, tenant, "", *version, compiled, "rollback", &c.by).await?,
            None => {}
        }
        for name in &c.suites_delete {
            suite_delete_on(&mut tx, tenant, name).await?;
        }
        for s in &c.suites_put {
            if s.tenant != tenant {
                return Err(memhouse_core::error::invalid("a template command registers suites for its own tenant"));
            }
            suite_put_on(&mut tx, s).await?;
        }
        if let Some((id, to)) = c.retire {
            if to == InstallStatus::Active {
                return Err(memhouse_core::error::invalid("an install that leaves `active` becomes `superseded` or `rolled_back`"));
            }
            set_status(&mut tx, tenant, id, InstallStatus::Active, to).await?;
        }
        if let Some(id) = c.revive {
            set_status(&mut tx, tenant, id, InstallStatus::Superseded, InstallStatus::Active).await?;
        }
        if let Some(i) = &c.insert {
            sqlx::query(
                "INSERT INTO mh_template_install (id, tenant, name, version, digest, signer, policy_version, policy_prior, suites, settings, guidance, status, installed_by, installed_at, replaces) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
            )
            .bind(i.id)
            .bind(tenant)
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
        for a in &c.audit {
            self.audit_in(&mut tx, tenant, a).await?;
        }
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

    /// One statement: the newest rows and the active one are of one moment.
    pub(crate) async fn template_list(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<TemplateInstall>> {
        let rows = sqlx::query(
            "SELECT * FROM mh_template_install WHERE tenant = $1 AND (status = 'active' OR id IN \
             (SELECT id FROM mh_template_install WHERE tenant = $1 ORDER BY installed_at DESC, id DESC LIMIT $2)) ORDER BY installed_at DESC, id DESC",
        )
        .bind(tenant)
        .bind(limit.min(i64::MAX as usize) as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(install_of).collect()
    }
}

/// A status change of one install row that has the status the change names.
async fn set_status(tx: &mut sqlx::PgConnection, tenant: &str, id: Uuid, from: InstallStatus, to: InstallStatus) -> anyhow::Result<()> {
    let n = sqlx::query("UPDATE mh_template_install SET status = $4 WHERE tenant = $1 AND id = $2 AND status = $3")
        .bind(tenant)
        .bind(id)
        .bind(from.as_str())
        .bind(to.as_str())
        .execute(&mut *tx)
        .await
        .map_err(two_active)?
        .rows_affected();
    if n != 1 {
        return Err(changed("a template install of the tenant"));
    }
    Ok(())
}

/// A second active install for a tenant is the unique index's refusal: a conflict, not a failure.
fn two_active(e: sqlx::Error) -> anyhow::Error {
    match e.as_database_error().and_then(|d| d.constraint()) {
        Some("mh_template_install_active_idx") => changed("the tenant's active template install"),
        _ => e.into(),
    }
}
