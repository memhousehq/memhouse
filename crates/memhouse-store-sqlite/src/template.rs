// SPDX-License-Identifier: Apache-2.0
//! Template installs on the Lite store (G24, schema v14). The statements mirror the Postgres
//! store's.

use crate::records::audit_in;
use crate::store::{policy_activate_in, policy_active_versions_in, policy_approve_in, policy_base_in, policy_propose_in, suite_delete_in, suite_hash_in, suite_put_in};
use crate::util::*;
use crate::SqliteStore;
use memhouse_core::template_install::{changed, InstallStatus, PolicyWrite, TemplateCommit, TemplateInstall};
use rusqlite::{params, Row, TransactionBehavior};
use uuid::Uuid;

/// A policy version an install row names. The column holds any integer (a migration writes
/// what its source had): one that is no version is an error that names the row, never
/// another version (a rollback would activate it).
fn version_of(r: &Row, id: Uuid, column: &str) -> anyhow::Result<Option<u32>> {
    r.get::<_, Option<i64>>(column)?.map(|v| memhouse_core::template_install::policy_version_of(id, column, v)).transpose()
}

fn install_of(r: &Row) -> anyhow::Result<TemplateInstall> {
    let status: String = r.get("status")?;
    let id = uuid_of(&r.get::<_, String>("id")?)?;
    Ok(TemplateInstall {
        id,
        tenant: r.get("tenant")?,
        name: r.get("name")?,
        version: r.get("version")?,
        digest: r.get("digest")?,
        signer: r.get("signer")?,
        policy_version: version_of(r, id, "policy_version")?,
        policy_prior: version_of(r, id, "policy_prior")?,
        suites: serde_json::from_str(&r.get::<_, String>("suites")?)?,
        settings: serde_json::from_str(&r.get::<_, String>("settings")?)?,
        guidance: r.get("guidance")?,
        status: InstallStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown template install status '{status}' in the database"))?,
        installed_by: r.get("installed_by")?,
        installed_at: at(r.get("installed_at")?),
        replaces: opt_uuid(r, "replaces")?,
    })
}

/// A second active install for a tenant is the unique index's refusal: a conflict, as the
/// trait promises and as the Postgres store answers, not a database failure. Any other
/// error is passed on as it is.
fn two_active(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(code, Some(msg))) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE && msg.contains("mh_template_install.tenant") => {
            changed("the tenant's active template install")
        }
        _ => e,
    }
}

impl SqliteStore {
    pub(crate) fn template_commit_tx(&self, c: &TemplateCommit) -> anyhow::Result<()> {
        let tenant = c.tenant.as_str();
        let mut conn = self.conn();
        // The write lock from the first statement: nothing changes between the checks and the
        // writes, so this is one after the other with every other write to the database, an
        // operator's `eval add` or `policy approve` included. Dropping the transaction on an
        // error takes back what it changed so far.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // The conditions: the tenant still is what the command read.
        let active: Option<String> = first(&tx, "SELECT id FROM mh_template_install WHERE tenant = ?1 AND status = 'active'", [tenant], |r| Ok(r.get(0)?))?;
        if active != c.if_active.map(|u| u.to_string()) {
            return Err(changed("the tenant's active template install"));
        }
        // The tenant-wide policy: the last activation itself, not only its version (a
        // version that was left and activated again since is not what the command's policy
        // was compared with). Then the layers under it, by the version each has active.
        let mut under: Vec<_> = policy_active_versions_in(&tx, tenant)?.into_iter().filter(|(layer, _)| !layer.is_empty()).collect();
        if policy_base_in(&tx, tenant)? != c.if_policy {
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
            if suite_hash_in(&tx, tenant, name)? != *expected {
                return Err(changed(&format!("the registered suite {name}")));
            }
        }
        // The whole set the regression gate replayed, before this commit changes any of it.
        if let Some(gated) = &c.if_gate_suites {
            let now: Vec<(String, String)> = rows(&tx, "SELECT name, hash FROM mh_eval_suite WHERE tenant = ?1", [tenant], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if !memhouse_core::template_install::same_suites(gated, &now) {
                return Err(changed("the set of the tenant's registered suites"));
            }
        }

        // The policy, the suites, the rows, the audit events.
        match &c.policy {
            Some(PolicyWrite::Propose { version, name, spec, spec_hash, note, compiled, conflicts }) => {
                let stored = policy_propose_in(&tx, tenant, name, spec, spec_hash, &c.by, note.as_deref(), conflicts.as_ref())?;
                // The policy was compiled, and passed by the regression gate, as this version.
                if stored.version != *version || !policy_approve_in(&tx, tenant, "", *version, &c.by, compiled)? {
                    return Err(changed("the tenant's policy versions"));
                }
            }
            Some(PolicyWrite::Activate { version, compiled }) => policy_activate_in(&tx, tenant, "", *version, compiled, "rollback", &c.by).map_err(|e| self.explain(&tx, e))?,
            None => {}
        }
        for name in &c.suites_delete {
            suite_delete_in(&tx, tenant, name)?;
        }
        for s in &c.suites_put {
            if s.tenant != tenant {
                return Err(memhouse_core::error::invalid("a template command registers suites for its own tenant"));
            }
            suite_put_in(&tx, s)?;
        }
        let set = |id: Uuid, from: InstallStatus, to: InstallStatus| -> anyhow::Result<()> {
            let n =
                exec(&tx, "UPDATE mh_template_install SET status = ?4 WHERE tenant = ?1 AND id = ?2 AND status = ?3", params![tenant, id.to_string(), from.as_str(), to.as_str()])
                    .map_err(two_active)?;
            if n != 1 {
                return Err(changed("a template install of the tenant"));
            }
            Ok(())
        };
        if let Some((id, to)) = c.retire {
            if to == InstallStatus::Active {
                return Err(memhouse_core::error::invalid("an install that leaves `active` becomes `superseded` or `rolled_back`"));
            }
            set(id, InstallStatus::Active, to)?;
        }
        if let Some(id) = c.revive {
            set(id, InstallStatus::Superseded, InstallStatus::Active)?;
        }
        if let Some(i) = &c.insert {
            exec(
                &tx,
                "INSERT INTO mh_template_install (id, tenant, name, version, digest, signer, policy_version, policy_prior, suites, settings, guidance, status, installed_by, installed_at, replaces) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    i.id.to_string(),
                    tenant,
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
            )
            .map_err(two_active)?;
        }
        for a in &c.audit {
            audit_in(&tx, &a.actor, &a.action, tenant, a.subject.as_deref(), a.memory_id, &a.detail)?;
        }
        Ok(tx.commit()?)
    }

    pub(crate) fn template_active(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        first(&self.read(), "SELECT * FROM mh_template_install WHERE tenant = ?1 AND status = 'active'", [tenant], install_of)
    }

    pub(crate) fn template_one(&self, tenant: &str, id: Uuid) -> anyhow::Result<Option<TemplateInstall>> {
        first(&self.read(), "SELECT * FROM mh_template_install WHERE tenant = ?1 AND id = ?2", [tenant, id.to_string().as_str()], install_of)
    }

    /// One statement: the newest rows and the active one are of one moment.
    pub(crate) fn template_list(&self, tenant: &str, limit: usize) -> anyhow::Result<Vec<TemplateInstall>> {
        rows(
            &self.read(),
            "SELECT * FROM mh_template_install WHERE tenant = ?1 AND (status = 'active' OR id IN \
             (SELECT id FROM mh_template_install WHERE tenant = ?1 ORDER BY installed_at DESC, id DESC LIMIT ?2)) ORDER BY installed_at DESC, id DESC",
            params![tenant, limit.min(i64::MAX as usize) as i64],
            install_of,
        )
    }
}
