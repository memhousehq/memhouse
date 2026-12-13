// SPDX-License-Identifier: Apache-2.0
//! Template installs on the Lite store (G24, schema v14). The statements mirror the Postgres
//! store's.

use crate::records::audit_in;
use crate::util::*;
use crate::SqliteStore;
use memhouse_core::intake::AuditEntry;
use memhouse_core::template_install::{InstallStatus, TemplateChange, TemplateInstall, UnderWay};
use rusqlite::{params, Row, TransactionBehavior};
use uuid::Uuid;

fn install_of(r: &Row) -> anyhow::Result<TemplateInstall> {
    // An install under way is `rolled_back` in the status column, with its progress in the
    // settings: core's `of_columns` reads the two together.
    let (status, settings, progress) = TemplateInstall::of_columns(&r.get::<_, String>("status")?, serde_json::from_str(&r.get::<_, String>("settings")?)?)?;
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
        settings,
        guidance: r.get("guidance")?,
        status,
        installed_by: r.get("installed_by")?,
        installed_at: at(r.get("installed_at")?),
        replaces: opt_uuid(r, "replaces")?,
        progress,
    })
}

const CHANGED: &str = "the tenant's template was changed by another command meanwhile; nothing was written, look at `memhouse template list` and run the command again";

/// The rows a command is under way on: those whose settings hold a progress record.
const UNDER_WAY: &str = "SELECT * FROM mh_template_install WHERE tenant = ?1 AND json_extract(settings, '$.in_progress') IS NOT NULL ORDER BY installed_at DESC, id DESC";

/// A second active install for a tenant is the unique index's refusal: a conflict, as the
/// trait promises and as the Postgres store answers, not a database failure. Any other
/// error is passed on as it is.
fn two_active(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(code, Some(msg))) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE && msg.contains("mh_template_install.tenant") => {
            memhouse_core::error::conflict(CHANGED)
        }
        _ => e,
    }
}

fn replace_row(tx: &rusqlite::Transaction, tenant: &str, i: &TemplateInstall) -> anyhow::Result<()> {
    let (status, settings) = i.columns()?;
    let n = exec(
        tx,
        "UPDATE mh_template_install SET name = ?3, version = ?4, digest = ?5, signer = ?6, policy_version = ?7, policy_prior = ?8, suites = ?9, settings = ?10, guidance = ?11, \
         status = ?12, installed_by = ?13, installed_at = ?14, replaces = ?15 WHERE tenant = ?1 AND id = ?2",
        params![
            tenant,
            i.id.to_string(),
            i.name,
            i.version,
            i.digest,
            i.signer,
            i.policy_version.map(i64::from),
            i.policy_prior.map(i64::from),
            json(&i.suites)?,
            settings.to_string(),
            i.guidance,
            status,
            i.installed_by,
            us(i.installed_at),
            i.replaces.map(|u| u.to_string())
        ],
    )
    .map_err(two_active)?;
    if n != 1 {
        return Err(memhouse_core::error::conflict(CHANGED));
    }
    Ok(())
}

impl SqliteStore {
    pub(crate) fn template_apply(&self, change: &TemplateChange, a: &AuditEntry) -> anyhow::Result<()> {
        let conflict = || memhouse_core::error::conflict(CHANGED);
        let mut c = self.conn();
        // The write lock from the first statement: nothing changes between the checks and the
        // writes, so two commands for a tenant are one after the other. (Dropping the
        // transaction on an error takes back what it changed so far.)
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if change.if_under_way != UnderWay::Any {
            let held: Vec<(Uuid, Option<Uuid>)> = rows(&tx, UNDER_WAY, [&change.tenant], |r| install_of(r).map(|i| (i.id, i.progress.map(|p| p.attempt))))?;
            let holds = match change.if_under_way {
                UnderWay::Is(id, attempt) => held == [(id, Some(attempt))],
                _ => held.is_empty(),
            };
            if !holds {
                return Err(conflict());
            }
        }
        if let Some(expected) = change.if_active {
            let active: Option<String> = first(&tx, "SELECT id FROM mh_template_install WHERE tenant = ?1 AND status = 'active'", [&change.tenant], |r| Ok(r.get(0)?))?;
            if active != expected.map(|u| u.to_string()) {
                return Err(conflict());
            }
        }
        // A row that leaves `active` is written before the rows that become active.
        let (leaving, arriving): (Vec<_>, Vec<_>) = change.replace.iter().partition(|i| i.status != InstallStatus::Active);
        for i in leaving {
            replace_row(&tx, &change.tenant, i)?;
        }
        for (id, from, to) in &change.set {
            if *from == InstallStatus::Installing || *to == InstallStatus::Installing {
                return Err(memhouse_core::error::invalid("a status change is not from or to `installing`: the row is replaced whole"));
            }
            // Never a row a command is under way on: an install under way is `rolled_back` here.
            let n = exec(
                &tx,
                "UPDATE mh_template_install SET status = ?4 WHERE tenant = ?1 AND id = ?2 AND status = ?3 AND json_extract(settings, '$.in_progress') IS NULL",
                params![change.tenant, id.to_string(), from.column(), to.column()],
            )
            .map_err(two_active)?;
            if n != 1 {
                return Err(conflict());
            }
        }
        for i in arriving {
            replace_row(&tx, &change.tenant, i)?;
        }
        if let Some(i) = &change.insert {
            let (status, settings) = i.columns()?;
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
                    settings.to_string(),
                    i.guidance,
                    status,
                    i.installed_by,
                    us(i.installed_at),
                    i.replaces.map(|u| u.to_string())
                ],
            )
            .map_err(two_active)?;
        }
        audit_in(&tx, &a.actor, &a.action, &change.tenant, a.subject.as_deref(), a.memory_id, &a.detail)?;
        Ok(tx.commit()?)
    }

    pub(crate) fn template_under_way(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        first(&self.read(), UNDER_WAY, [tenant], install_of)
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
