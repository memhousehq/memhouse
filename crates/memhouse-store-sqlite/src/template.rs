// SPDX-License-Identifier: Apache-2.0
//! Template installs on the Lite store (G24, schema v14). The statements mirror the Postgres
//! store's.

use crate::records::audit_in;
use crate::util::*;
use crate::SqliteStore;
use memhouse_core::intake::AuditEntry;
use memhouse_core::template_install::{InstallStatus, TemplateChange, TemplateInstall};
use rusqlite::{params, Row, TransactionBehavior};
use uuid::Uuid;

fn install_of(r: &Row) -> anyhow::Result<TemplateInstall> {
    let status: String = r.get("status")?;
    Ok(TemplateInstall {
        id: uuid_of(&r.get::<_, String>("id")?)?,
        tenant: r.get("tenant")?,
        name: r.get("name")?,
        version: r.get("version")?,
        digest: r.get("digest")?,
        signer: r.get("signer")?,
        policy_version: r.get::<_, Option<i64>>("policy_version")?.map(|v| v as u32),
        policy_prior: r.get::<_, Option<i64>>("policy_prior")?.map(|v| v as u32),
        suites: serde_json::from_str(&r.get::<_, String>("suites")?)?,
        settings: serde_json::from_str(&r.get::<_, String>("settings")?)?,
        guidance: r.get("guidance")?,
        status: InstallStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown template install status '{status}' in the database"))?,
        installed_by: r.get("installed_by")?,
        installed_at: at(r.get("installed_at")?),
        replaces: opt_uuid(r, "replaces")?,
    })
}

const CHANGED: &str = "the tenant's template was changed by another command meanwhile; nothing was written, look at `memhouse template list` and run the command again";

impl SqliteStore {
    pub(crate) fn template_apply(&self, change: &TemplateChange, a: &AuditEntry) -> anyhow::Result<()> {
        let mut c = self.conn();
        // The write lock from the first statement: nothing changes between the checks and the writes.
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (id, from, to) in &change.set {
            let n = exec(
                &tx,
                "UPDATE mh_template_install SET status = ?4 WHERE tenant = ?1 AND id = ?2 AND status = ?3",
                params![change.tenant, id.to_string(), from.as_str(), to.as_str()],
            )?;
            if n != 1 {
                // Dropping the transaction takes back what it changed so far.
                return Err(memhouse_core::error::conflict(CHANGED));
            }
        }
        if let Some(i) = &change.insert {
            // One active template per tenant: a second one is a conflict (the unique index
            // would refuse it too, as a failure).
            let active: i64 = first(&tx, "SELECT count(*) FROM mh_template_install WHERE tenant = ?1 AND status = 'active'", [&change.tenant], |r| Ok(r.get(0)?))?.unwrap_or(0);
            if active > 0 && i.status == InstallStatus::Active {
                return Err(memhouse_core::error::conflict(CHANGED));
            }
            exec(
                &tx,
                "INSERT INTO mh_template_install (id, tenant, name, version, digest, signer, policy_version, policy_prior, suites, settings, guidance, status, installed_by, installed_at, replaces) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    i.id.to_string(),
                    change.tenant,
                    i.name,
                    i.version,
                    i.digest,
                    i.signer,
                    i.policy_version.map(i64::from),
                    i.policy_prior.map(i64::from),
                    json(&i.suites)?,
                    json(&i.settings)?,
                    i.guidance,
                    i.status.as_str(),
                    i.installed_by,
                    us(i.installed_at),
                    i.replaces.map(|u| u.to_string())
                ],
            )?;
        }
        audit_in(&tx, &a.actor, &a.action, &change.tenant, a.subject.as_deref(), a.memory_id, &a.detail)?;
        Ok(tx.commit()?)
    }

    pub(crate) fn template_active(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        first(&self.read(), "SELECT * FROM mh_template_install WHERE tenant = ?1 AND status = 'active'", [tenant], install_of)
    }

    pub(crate) fn template_one(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<TemplateInstall>> {
        first(&self.read(), "SELECT * FROM mh_template_install WHERE tenant = ?1 AND id = ?2", [tenant, id.to_string().as_str()], install_of)
    }

    pub(crate) fn template_list(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<TemplateInstall>> {
        rows(
            &self.read(),
            "SELECT * FROM mh_template_install WHERE tenant = ?1 ORDER BY installed_at DESC, id DESC LIMIT ?2",
            params![tenant, limit.min(i64::MAX as usize) as i64],
            install_of,
        )
    }
}
