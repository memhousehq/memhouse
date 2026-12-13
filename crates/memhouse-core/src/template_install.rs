// SPDX-License-Identifier: Apache-2.0
//! Installing, upgrading and rolling back template packages for a tenant (TPL-01, TR-TPL-01),
//! on either profile. `docs/templates.md` describes what each command changes.
//!
//! An install is a row of `mh_template_install` (schema v14) and what it brought with it:
//!
//! - the package's **policy**, proposed and approved through the policy versioning of G08, so
//!   it is compiled under the tenant's governance (a package can only make it stricter, PR-1),
//!   passes the regression gate (QUAL-05) and shows in the policy history (POL-08);
//! - the package's **suites**, registered under the template's name (QUAL-04);
//! - the package's **guidance**, which the tenant's agents get over MCP.
//!
//! A command claims the tenant before it changes anything: an install writes its row first,
//! as `installing`, in a transaction that is refused when another command is under way for
//! the tenant or its active install is not the one the command read (a rollback marks the
//! active row the same way). Then the policy, then the suites, then the row is made `active`
//! with the command's audit event, in one transaction. So of two commands at once one is
//! refused before it has changed a policy or a suite, and a command that stops half-way
//! leaves a row that says what was begun, what ran before it and what it meant to register:
//! running the same command again completes it, and a rollback (or an install of another
//! package with `replace`) takes it back.
//!
//! Schema v14 allows three values in the `status` column, so an install under way is stored
//! with `rolled_back` there and its [`InstallProgress`] under [`PROGRESS_KEY`] in the
//! `settings` column: [`TemplateInstall::columns`] and [`TemplateInstall::of_columns`] are
//! the one place that knows.

use crate::error;
use crate::eval::Suite;
use crate::intake::AuditEntry;
use crate::policy::{compile, violations_error, PolicySpec, PolicySpecRecord, PolicyTarget, SpecStatus};
use crate::template_pkg::{Manifest, Package, Registry, Trust, Version};
use crate::templates::Template;
use crate::Engine;
use chrono::{DateTime, SubsecRound, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

/// Where an install stands. A tenant has at most one `active` install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InstallStatus {
    /// Begun and not complete: the command is running, or it stopped half-way. Nothing reads
    /// such an install as the tenant's template. The same command again completes it; a
    /// rollback, or an install of another package with `replace`, takes it back.
    Installing,
    Active,
    /// Replaced by a later install (an upgrade, or another template with `replace`).
    Superseded,
    /// Taken back by a rollback.
    RolledBack,
}

impl InstallStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            InstallStatus::Installing => "installing",
            InstallStatus::Active => "active",
            InstallStatus::Superseded => "superseded",
            InstallStatus::RolledBack => "rolled_back",
        }
    }

    pub fn parse(s: &str) -> Option<InstallStatus> {
        [InstallStatus::Installing, InstallStatus::Active, InstallStatus::Superseded, InstallStatus::RolledBack].into_iter().find(|x| x.as_str() == s)
    }

    /// What the `status` column holds for it. The column of schema v14 takes `active`,
    /// `superseded` and `rolled_back`: an install under way is kept as `rolled_back`, which is
    /// what it is to anything that reads the column alone (not the tenant's template, and
    /// never brought back by a rollback), with its progress in the `settings` column.
    pub fn column(&self) -> &'static str {
        match self {
            InstallStatus::Installing => InstallStatus::RolledBack.as_str(),
            other => other.as_str(),
        }
    }
}

/// The key of the `settings` column under which a row holds its [`InstallProgress`].
pub const PROGRESS_KEY: &str = "in_progress";

/// What a command that is under way on an install row recorded when it began, before it
/// changed a policy or a suite: enough to complete the command or to take it back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallProgress {
    /// `install` or `upgrade` (the row is `installing`), or `rollback` (the row is the
    /// active install, being taken back).
    pub action: String,
    /// The policy version that was active when the command began (none: the default policy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_before: Option<u32>,
    /// The package's policy already was the active one when the install began: the install
    /// activates nothing, and a rollback of it leaves that policy active.
    #[serde(default)]
    pub policy_reused: bool,
    /// Who holds the row: a new value each time a command begins on it, or takes it over to
    /// complete it or to take it back. Every later write of that command names the value it
    /// set, so a command whose row was taken over meanwhile writes nothing more.
    pub attempt: Uuid,
    pub by: String,
    pub at: DateTime<Utc>,
}

/// The signer of a built-in package, and of one installed without a trusted signature.
pub const SIGNER_BUILTIN: &str = "builtin";
pub const SIGNER_UNSIGNED: &str = "unsigned";

/// One row of `mh_template_install`: a version of a template installed for a tenant, with
/// everything a rollback needs to bring it back without the package (its suites, its
/// settings and its guidance; its policy is a version of the tenant's policy history).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TemplateInstall {
    pub id: Uuid,
    pub tenant: String,
    pub name: String,
    pub version: String,
    /// The package's digest ([`Package::digest`]).
    pub digest: String,
    /// The id of the trusted key that signed the package, `builtin`, or `unsigned`.
    pub signer: String,
    /// The policy version the install activated, if the package has a policy.
    pub policy_version: Option<u32>,
    /// The policy version that was active when the install's policy was activated (none: the
    /// default policy): what a rollback of the install activates again.
    pub policy_prior: Option<u32>,
    /// The suites the install registered, as registered (named `<template>.<suite>`).
    pub suites: Vec<Suite>,
    /// The package's manifest.
    pub settings: Manifest,
    pub guidance: String,
    pub status: InstallStatus,
    pub installed_by: String,
    pub installed_at: DateTime<Utc>,
    /// The install this one replaced, which a rollback makes active again.
    pub replaces: Option<Uuid>,
    /// Set while a command is under way on the row: an install or upgrade that is not
    /// complete (`installing`), or a rollback of the active install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<InstallProgress>,
}

impl TemplateInstall {
    /// The `status` and `settings` columns of the row. An error for a row whose status and
    /// progress do not belong together.
    pub fn columns(&self) -> anyhow::Result<(&'static str, serde_json::Value)> {
        let fits = match (&self.status, self.progress.as_ref().map(|p| p.action.as_str())) {
            (InstallStatus::Installing, Some("install" | "upgrade")) | (InstallStatus::Active, Some("rollback")) => true,
            (status, None) => *status != InstallStatus::Installing,
            _ => false,
        };
        if !fits {
            return Err(error::invalid(format!("template install {} is {} with progress {:?}", self.id, self.status.as_str(), self.progress.as_ref().map(|p| &p.action))));
        }
        let mut settings = serde_json::to_value(&self.settings)?;
        if let Some(p) = &self.progress {
            settings[PROGRESS_KEY] = serde_json::to_value(p)?;
        }
        Ok((self.status.column(), settings))
    }

    /// The status, manifest and progress of a row from its `status` and `settings` columns.
    pub fn of_columns(status: &str, mut settings: serde_json::Value) -> anyhow::Result<(InstallStatus, Manifest, Option<InstallProgress>)> {
        let progress: Option<InstallProgress> = settings.as_object_mut().and_then(|m| m.remove(PROGRESS_KEY)).map(serde_json::from_value).transpose()?;
        let status = match (status, progress.as_ref().map(|p| p.action.as_str())) {
            ("rolled_back", Some("install" | "upgrade")) => InstallStatus::Installing,
            ("active", Some("rollback")) => InstallStatus::Active,
            (s, None) => {
                InstallStatus::parse(s).filter(|x| *x != InstallStatus::Installing).ok_or_else(|| anyhow::anyhow!("unknown template install status '{s}' in the database"))?
            }
            (s, Some(action)) => anyhow::bail!("a template install in the database is '{s}' with a {action} under way"),
        };
        Ok((status, serde_json::from_value(settings)?, progress))
    }

    pub fn template(&self) -> Template {
        Template::of(&self.settings, &self.guidance)
    }

    /// `name@version`.
    pub fn label(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }

    pub fn info(&self) -> TemplateInstallInfo {
        TemplateInstallInfo {
            id: self.id,
            name: self.name.clone(),
            version: self.version.clone(),
            title: self.settings.title.clone(),
            digest: self.digest.clone(),
            signer: self.signer.clone(),
            policy_version: self.policy_version,
            suites: self.suites.iter().map(|s| s.name.clone()).collect(),
            status: self.status,
            installed_by: self.installed_by.clone(),
            installed_at: self.installed_at,
            replaces: self.replaces,
            in_progress: self.progress.as_ref().map(|p| p.action.clone()),
        }
    }
}

/// What a [`TemplateChange`] requires of the tenant's install that a command is under way on
/// (a row with [`TemplateInstall::progress`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnderWay {
    /// Not looked at.
    Any,
    /// The tenant has none.
    None,
    /// It is this install and no other, held by this attempt ([`InstallProgress::attempt`]).
    Is(Uuid, Uuid),
}

/// One store transaction of a template command, with its audit event. The store takes the
/// tenant's template lock, checks `if_under_way` and `if_active`, then writes: the status
/// changes of `set` in order, `replace`, `insert`. A condition that does not hold, a status
/// change that finds another status than it names, and a second active install are each a
/// conflict that writes nothing: of two commands at once the second changes nothing and is
/// told so.
#[derive(Debug, Clone)]
pub struct TemplateChange {
    pub tenant: String,
    pub if_under_way: UnderWay,
    /// When set: the tenant's active install must be this one (or, for `Some(None)`, the
    /// tenant must have none).
    pub if_active: Option<Option<Uuid>>,
    /// `(install, the status it has, the status it gets)`, applied in order. For rows no
    /// command is under way on, and never from or to `installing`.
    pub set: Vec<(Uuid, InstallStatus, InstallStatus)>,
    /// A row written whole over the one with its id (every column but `id` and `tenant`).
    /// It is written after `set`, unless it takes its row out of `active`: then before, so
    /// that the tenant never has two active installs within the transaction.
    pub replace: Option<TemplateInstall>,
    pub insert: Option<TemplateInstall>,
}

impl TemplateChange {
    /// A change that requires nothing and writes nothing yet.
    pub fn new(tenant: &str) -> TemplateChange {
        TemplateChange { tenant: tenant.to_string(), if_under_way: UnderWay::Any, if_active: None, set: vec![], replace: None, insert: None }
    }
}

/// An install as the API shows it: without the content of its suites.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateInstallInfo {
    pub id: Uuid,
    pub name: String,
    pub version: String,
    pub title: String,
    /// SHA-256 of the installed package (hex).
    pub digest: String,
    /// The id of the trusted key that signed the package, `builtin`, or `unsigned`.
    pub signer: String,
    /// The policy version the install activated, if its package has a policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_version: Option<u32>,
    /// The names of the evaluation suites it registered.
    pub suites: Vec<String>,
    pub status: InstallStatus,
    pub installed_by: String,
    pub installed_at: DateTime<Utc>,
    /// The install it replaced, which a rollback makes active again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Uuid>,
    /// Set while a command is under way on the install, or stopped half-way: `install` or
    /// `upgrade` (the status is `installing`), or `rollback` (of the active install). The
    /// same command again completes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress: Option<String>,
}

/// A package that can be installed: built into the binary, or in the server's registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateAvailable {
    pub name: String,
    pub version: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `builtin` or `registry`.
    pub source: String,
    /// SHA-256 of the package (hex); empty for a registry entry that could not be read.
    pub digest: String,
    /// `builtin`, the id of the trusted key that signed it, `untrusted:<key id>` (signed by a
    /// key this server does not trust), `unsigned`, or `invalid` (it does not read, or its
    /// signature does not verify: `problem` says which).
    pub signer: String,
    /// Whether it installs without `allow_unsigned`.
    pub trusted: bool,
    /// Whether the package brings a policy.
    pub has_policy: bool,
    /// The evaluation suites it registers.
    pub suites: Vec<String>,
    /// The lowest MemHouse version it installs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_memhouse: Option<String>,
    /// Why it cannot be installed, when it cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// `GET /v1/templates`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateList {
    pub tenant: String,
    /// The template installed for the tenant now, if one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<TemplateInstallInfo>,
    /// The tenant's installs, newest first (at most 50), with one that is `installing`.
    pub installs: Vec<TemplateInstallInfo>,
    /// The built-in templates and the packages of the server's registry.
    pub available: Vec<TemplateAvailable>,
}

/// The body of `POST /v1/templates/{name}/install` and `…/upgrade`. Every field is optional.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateInstallRequest {
    /// The version to install. Default: the highest one available (for an upgrade, it must be
    /// higher than the installed one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Install a package that is unsigned, or signed by a key the server does not trust. The
    /// audit event says so. A package whose signature does not verify is refused regardless.
    #[serde(default)]
    pub allow_unsigned: bool,
    /// Install although another template is installed for the tenant, which is superseded.
    #[serde(default)]
    pub replace: bool,
}

/// What a template command did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateResult {
    /// `install`, `upgrade` or `rollback`.
    pub action: String,
    pub tenant: String,
    /// The install that is active now; none after rolling back a template that replaced nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<TemplateInstallInfo>,
    /// The install that was active before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<TemplateInstallInfo>,
    /// What happened to the tenant's policy: `activated` (a new version was proposed and
    /// approved), `reused` (the active version already is the package's policy),
    /// `rolled_back`, `unchanged` (the package has no policy, or a rollback found the policy
    /// already where it belongs) or `kept` (a rollback found another policy active than the
    /// template's, and left it).
    pub policy: String,
    /// The policy version active for the tenant afterwards; absent for the default policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_version: Option<u32>,
    pub suites_registered: Vec<String>,
    pub suites_removed: Vec<String>,
}

/// What an operator allows for one install.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstallOptions {
    pub allow_unsigned: bool,
    pub replace: bool,
}

/// The built-in packages and the registry's, with whose word each comes.
pub fn available(cfg: &crate::Config) -> anyhow::Result<Vec<TemplateAvailable>> {
    let keys = cfg.templates.keys()?;
    let describe = |p: &Package, source: &str| {
        let (signer, trusted, problem) = match p.trust(&keys) {
            Ok(Trust::Builtin) => (SIGNER_BUILTIN.to_string(), true, None),
            Ok(Trust::Signed { key_id }) => (key_id, true, None),
            Ok(Trust::Untrusted { key_id }) => (format!("untrusted:{key_id}"), false, None),
            Ok(Trust::Unsigned) => (SIGNER_UNSIGNED.to_string(), false, None),
            Err(e) => ("invalid".to_string(), false, Some(format!("{e:#}"))),
        };
        TemplateAvailable {
            name: p.manifest.name.clone(),
            version: p.manifest.version.clone(),
            title: p.manifest.title.clone(),
            description: p.manifest.description.clone(),
            source: source.into(),
            digest: p.digest(),
            signer,
            trusted,
            has_policy: p.has_policy(),
            suites: p.suites().iter().map(|s| s.name.clone()).collect(),
            requires_memhouse: p.manifest.requires_memhouse.clone(),
            problem,
        }
    };
    let mut out: Vec<TemplateAvailable> = crate::templates::packages().iter().map(|p| describe(p, "builtin")).collect();
    let registry = Registry::new(cfg.templates.registry());
    for (name, version) in registry.list()? {
        out.push(match registry.load(&name, &version) {
            Ok(p) => describe(&p, "registry"),
            // Listed, so an operator sees that the directory is there and why it is not used.
            Err(e) => TemplateAvailable {
                name,
                version,
                title: String::new(),
                description: String::new(),
                source: "registry".into(),
                digest: String::new(),
                signer: "invalid".into(),
                trusted: false,
                has_policy: false,
                suites: vec![],
                requires_memhouse: None,
                problem: Some(format!("{e:#}")),
            },
        });
    }
    Ok(out)
}

/// The package `name` at `version`, or its highest version: built in, or from the registry.
/// Of a built-in and a registry package with one name and version the built-in one is taken
/// (the registry cannot stand in for what the binary ships).
pub fn resolve(cfg: &crate::Config, name: &str, version: Option<&str>) -> anyhow::Result<Package> {
    if !crate::template_pkg::valid_name(name) {
        return Err(error::invalid(format!("{name:?} is not a template name")));
    }
    let wanted = version.map(Version::parse).transpose()?;
    let registry = Registry::new(cfg.templates.registry());
    // (version, built in, the registry's spelling of the version)
    let mut found: Vec<(Version, bool, String)> =
        crate::templates::packages().iter().filter(|p| p.name() == name).map(|p| (p.version(), true, p.manifest.version.clone())).collect();
    for v in registry.versions(name)? {
        found.push((Version::parse(&v)?, false, v));
    }
    found.retain(|(v, _, _)| wanted.as_ref().is_none_or(|w| w == v));
    // The highest version; of two equal ones the built-in.
    found.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    let Some((_, builtin, spelled)) = found.pop() else {
        let which = version.map(|v| format!("{name}@{v}")).unwrap_or_else(|| name.to_string());
        return Err(error::not_found(format!("template {which} not found: it is not built in and not in the registry {}", registry.root.display())));
    };
    if builtin {
        return crate::templates::packages().iter().find(|p| p.name() == name).cloned().ok_or_else(|| error::not_found(format!("template {name} not found")));
    }
    registry.load(name, &spelled)
}

fn actor_of(by: &str) -> anyhow::Result<&str> {
    let by = by.trim();
    if by.is_empty() || by.len() > 120 || by.chars().any(char::is_control) {
        return Err(error::invalid("a template command needs the name of who runs it (1 to 120 characters)"));
    }
    Ok(by)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Install,
    Upgrade,
}

impl Mode {
    fn action(self) -> &'static str {
        match self {
            Mode::Install => "install",
            Mode::Upgrade => "upgrade",
        }
    }
}

/// An install or upgrade that has passed every check: what [`Engine::template_plan`] read
/// and decided, for [`Engine::template_claim`] and then [`Engine::template_complete`] to
/// carry out. The three are one command ([`Engine::template_install`]); they are apart so
/// that a test can put another command between a command's steps, or stop it after one.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct TemplatePlan {
    tenant: String,
    by: String,
    mode: Mode,
    package: Package,
    /// The tenant's active install as the command read it.
    active: Option<TemplateInstall>,
    /// The tenant's install under way as the command read it: this package's (the command
    /// completes it) or another's (the command takes it back first, having `replace`).
    under_way: Option<TemplateInstall>,
    signer: String,
    untrusted_key: Option<String>,
    spec: Option<PolicySpec>,
    /// The install row once the command holds it ([`Engine::template_claim`]).
    row: Option<TemplateInstall>,
}

impl TemplatePlan {
    /// The row the command holds, once it has claimed the tenant.
    pub fn row(&self) -> Option<&TemplateInstall> {
        self.row.as_ref()
    }
}

/// The condition of a write by the command that holds `row`.
fn held_of(row: &TemplateInstall) -> anyhow::Result<UnderWay> {
    row.progress.as_ref().map(|p| UnderWay::Is(row.id, p.attempt)).ok_or_else(|| error::conflict(CHANGED))
}

const CHANGED: &str = "the tenant's template was changed by another command meanwhile; nothing was changed by this one, look at `memhouse template list` and run the command again";

impl Engine {
    /// The template installed for a tenant now, if one is. An install that is under way is
    /// not one.
    pub async fn template_active(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        self.store.template_install_active(tenant).await
    }

    /// What a tenant has installed and what can be installed.
    pub async fn template_list(&self, tenant: &str) -> anyhow::Result<TemplateList> {
        let mut installs = self.store.template_installs(tenant, 50).await?;
        // Read by itself: the active install may be older than the newest 50 rows (the
        // history is by when an install was first made, and a rollback brings an old one back).
        let active = self.store.template_install_active(tenant).await?;
        // An install under way is always shown, for the same reason.
        if let Some(u) = self.store.template_install_under_way(tenant).await? {
            if u.status == InstallStatus::Installing && !installs.iter().any(|i| i.id == u.id) {
                installs.insert(0, u);
            }
        }
        let cfg = self.cfg.clone();
        // The registry is read from disk.
        let available = tokio::task::spawn_blocking(move || available(&cfg)).await??;
        Ok(TemplateList {
            tenant: tenant.to_string(),
            active: active.as_ref().map(TemplateInstall::info),
            installs: installs.iter().map(TemplateInstall::info).collect(),
            available,
        })
    }

    /// Audit a refused template command: nothing was written but this event.
    async fn template_refused(&self, tenant: &str, by: &str, package: &Package, reason: &str, detail: serde_json::Value) {
        let mut d = json!({ "template": package.name(), "version": package.manifest.version, "digest": package.digest(), "reason": reason });
        if let (Some(d), Some(extra)) = (d.as_object_mut(), detail.as_object()) {
            d.extend(extra.clone());
        }
        if let Err(e) = self.store.audit(by, "template.refuse", tenant, None, None, d).await {
            tracing::error!("audit of a refused template command failed: {e:#}");
        }
    }

    /// Install a package for a tenant that has no template, or (with `replace`) another one.
    pub async fn template_install(&self, tenant: &str, package: &Package, by: &str, opts: InstallOptions) -> anyhow::Result<TemplateResult> {
        let plan = self.template_plan(tenant, package, by, opts, false).await?;
        let plan = self.template_claim(plan).await?;
        self.template_complete(plan).await
    }

    /// Install a strictly higher version of the template the tenant has; the version it had
    /// is superseded, and a rollback brings it back.
    pub async fn template_upgrade(&self, tenant: &str, package: &Package, by: &str, opts: InstallOptions) -> anyhow::Result<TemplateResult> {
        let plan = self.template_plan(tenant, package, by, opts, true).await?;
        let plan = self.template_claim(plan).await?;
        self.template_complete(plan).await
    }

    /// The reads and checks of an install (or, with `upgrade`, an upgrade). Nothing is
    /// written but the audit event of a refusal.
    #[doc(hidden)]
    pub async fn template_plan(&self, tenant: &str, package: &Package, by: &str, opts: InstallOptions, upgrade: bool) -> anyhow::Result<TemplatePlan> {
        let mode = if upgrade { Mode::Upgrade } else { Mode::Install };
        let by = actor_of(by)?;
        // Also refuses the reserved tenant names of evaluation replays.
        self.policy_for(tenant).await?;
        let label = package.id();
        let active = self.store.template_install_active(tenant).await?;
        let under_way = self.store.template_install_under_way(tenant).await?;
        if let Some(u) = under_way.as_ref().filter(|u| u.status != InstallStatus::Installing) {
            return Err(error::conflict(format!(
                "a rollback of template {} is under way for tenant {tenant}, or stopped half-way: run `memhouse template rollback {}` again to complete it, then this command",
                u.label(),
                u.name
            )));
        }
        // This package's own install, begun by a command that is still running or that stopped.
        let own = |u: &TemplateInstall| u.name == package.name() && u.version == package.manifest.version && u.digest == package.digest();
        match (mode, &active) {
            (Mode::Install, Some(a)) if a.name == package.name() && a.version == package.manifest.version => {
                return Err(error::conflict(format!("template {label} is already installed for tenant {tenant}")));
            }
            (Mode::Install, Some(a)) if a.name == package.name() => {
                return Err(error::conflict(format!(
                    "template {} is installed for tenant {tenant}: move to {label} with `memhouse template upgrade {}` (a higher version) or back with `memhouse template rollback {}`",
                    a.label(),
                    a.name,
                    a.name
                )));
            }
            (Mode::Install, Some(a)) if !opts.replace => {
                return Err(error::conflict(format!(
                    "tenant {tenant} has template {} installed, and a tenant has one template at a time: pass --replace (`replace: true` over the API) to install {label} in its place",
                    a.label()
                )));
            }
            (Mode::Upgrade, None) => return Err(error::not_found(format!("template {} is not installed for tenant {tenant}: install it first", package.name()))),
            (Mode::Upgrade, Some(a)) if a.name != package.name() => {
                return Err(error::not_found(format!("template {} is not installed for tenant {tenant} ({} is): install it with --replace", package.name(), a.label())));
            }
            (Mode::Upgrade, Some(a)) => {
                let installed = Version::parse(&a.version)?;
                if package.version() <= installed {
                    return Err(error::invalid(format!(
                        "{label} is not higher than the installed {}: an upgrade goes to a higher version, and `memhouse template rollback {}` goes back",
                        a.label(),
                        a.name
                    )));
                }
            }
            _ => {}
        }
        // Another package's install is under way, or stopped half-way. It does not hold the
        // tenant for good: an install with `replace` takes it back first, as a rollback does.
        if let Some(u) = under_way.as_ref().filter(|u| !own(u) && !(mode == Mode::Install && opts.replace)) {
            let at = u.progress.as_ref().map(|p| format!(", begun by {} at {}", p.by, p.at.format("%Y-%m-%d %H:%M:%S UTC"))).unwrap_or_default();
            return Err(error::conflict(format!(
                "an install of template {} is under way for tenant {tenant}, or stopped half-way{at}: run that command again to complete it, take it back with `memhouse template rollback {}`, or install {label} in its place with --replace (`replace: true` over the API)",
                u.label(),
                u.name
            )));
        }

        // 1. Whose word the package comes with (TR-TPL-01). Nothing is written before this.
        let trust = match package.trust(&self.cfg.templates.keys()?) {
            Ok(t) => t,
            Err(e) => {
                self.template_refused(tenant, by, package, "signature", json!({})).await;
                return Err(e);
            }
        };
        let (signer, untrusted_key) = match trust {
            Trust::Builtin => (SIGNER_BUILTIN.to_string(), None),
            Trust::Signed { key_id } => (key_id, None),
            Trust::Unsigned if opts.allow_unsigned => (SIGNER_UNSIGNED.to_string(), None),
            Trust::Untrusted { key_id } if opts.allow_unsigned => (SIGNER_UNSIGNED.to_string(), Some(key_id)),
            Trust::Unsigned => {
                self.template_refused(tenant, by, package, "unsigned", json!({})).await;
                return Err(error::forbidden(format!(
                    "template package {label} is not signed: sign it with a key of [templates] trusted_keys, or pass --allow-unsigned (`allow_unsigned: true` over the API) to install it as it is"
                )));
            }
            Trust::Untrusted { key_id } => {
                self.template_refused(tenant, by, package, "untrusted_key", json!({ "key_id": key_id })).await;
                return Err(error::forbidden(format!(
                    "template package {label} is signed by key {key_id}, which is not one of [templates] trusted_keys: add the key, or pass --allow-unsigned (`allow_unsigned: true` over the API) to install it as it is"
                )));
            }
        };
        if let Some(needs) = &package.manifest.requires_memhouse {
            if Version::product() < Version::parse(needs)? {
                self.template_refused(tenant, by, package, "requires_memhouse", json!({ "requires_memhouse": needs })).await;
                return Err(error::invalid(format!("template package {label} requires MemHouse {needs} or later; this is {}", env!("CARGO_PKG_VERSION"))));
            }
        }

        // 2. The policy compiles under the tenant's governance, or nothing is installed (PR-1).
        let spec = package.policy_spec(tenant)?;
        if let Some(spec) = &spec {
            if let Err(v) = compile(spec, &self.cfg, tenant, None) {
                let violations: Vec<_> = v.iter().map(|x| json!({ "path": x.path, "rule": x.rule })).collect();
                self.template_refused(tenant, by, package, "policy_does_not_compile", json!({ "violations": violations })).await;
                return Err(violations_error(&v).context(format!("the policy of template package {label} is refused")));
            }
        }

        // 3. The suites: a suite the tenant has under one of the package's names is replaced
        // only if a template brought it, namely the install this one replaces or the install
        // under way that this command completes or takes back. Any other was registered by
        // the tenant itself (`memhouse eval add`), and is the tenant's to keep.
        let owners = [active.as_ref(), under_way.as_ref()];
        let theirs = |name: &str| owners.iter().flatten().any(|i| i.suites.iter().any(|s| s.name == name));
        let taken = self.template_suites_taken(tenant, package.suites(), &theirs).await?;
        if !taken.is_empty() {
            self.template_refused(tenant, by, package, "suite_collision", json!({ "suites": taken })).await;
            return Err(error::conflict(format!(
                "tenant {tenant} has registered {} itself, outside a template, and template package {label} would replace {}: remove or rename the tenant's own (`memhouse eval remove <name>`), then install",
                taken.join(", "),
                if taken.len() == 1 { "it" } else { "them" }
            )));
        }
        Ok(TemplatePlan { tenant: tenant.to_string(), by: by.to_string(), mode, package: package.clone(), active, under_way, signer, untrusted_key, spec, row: None })
    }

    /// The names of `wanted` that the tenant has registered and that `theirs` does not say a
    /// template brought.
    async fn template_suites_taken(&self, tenant: &str, wanted: &[Suite], theirs: &(dyn Fn(&str) -> bool + Sync)) -> anyhow::Result<Vec<String>> {
        if wanted.is_empty() {
            return Ok(vec![]);
        }
        let registered: std::collections::HashSet<String> = self.store.eval_suites(tenant).await?.into_iter().map(|s| s.name).collect();
        Ok(wanted.iter().filter(|s| registered.contains(&s.name) && !theirs(&s.name)).map(|s| s.name.clone()).collect())
    }

    /// The claim of a plan: the tenant is held for this command by its install row, written
    /// as `installing` before a policy or a suite is changed. A conflict, with nothing
    /// changed, if the tenant is not as the plan read it.
    #[doc(hidden)]
    pub async fn template_claim(&self, mut plan: TemplatePlan) -> anyhow::Result<TemplatePlan> {
        let TemplatePlan { tenant, by, mode, package, active, under_way, signer, spec, .. } = &plan;
        let (tenant, by, mode) = (tenant.as_str(), by.as_str(), *mode);
        let own = |u: &TemplateInstall| u.name == package.name() && u.version == package.manifest.version && u.digest == package.digest();

        // 4. The claim. Another package's install under way is taken back first (the plan
        // allowed it only with `replace`); this package's own is completed.
        let row = match under_way.clone() {
            Some(u) if own(&u) => {
                if u.replaces != active.as_ref().map(|a| a.id) {
                    return Err(error::conflict(CHANGED));
                }
                // Taken over: if the command that began it is still running, it stops at its
                // next step, and only this one completes the install.
                self.template_take(tenant, &u, by, "complete").await?
            }
            other => {
                if let Some(u) = other {
                    self.template_abandon(tenant, &u, active.as_ref(), by, "replaced").await?;
                }
                let running = self.policy_source.active(tenant).await?;
                let hash = spec.as_ref().map(|s| anyhow::Ok(crate::engine::content_hash(&serde_json::to_value(s)?.to_string()))).transpose()?;
                let now = Utc::now().trunc_subsecs(6);
                let row = TemplateInstall {
                    id: Uuid::new_v4(),
                    tenant: tenant.to_string(),
                    name: package.name().to_string(),
                    version: package.manifest.version.clone(),
                    digest: package.digest(),
                    signer: signer.clone(),
                    policy_version: None,
                    policy_prior: None,
                    suites: package.suites().to_vec(),
                    settings: package.manifest.clone(),
                    guidance: package.guidance().to_string(),
                    status: InstallStatus::Installing,
                    installed_by: by.to_string(),
                    installed_at: now,
                    replaces: active.as_ref().map(|a| a.id),
                    progress: Some(InstallProgress {
                        action: mode.action().into(),
                        policy_before: running.as_ref().map(|r| r.version),
                        // The package's policy is what runs already (an operator activated
                        // the same spec): the install activates nothing, and is not what a
                        // rollback of it may take back.
                        policy_reused: hash.is_some() && running.as_ref().map(|r| &r.spec_hash) == hash.as_ref(),
                        attempt: Uuid::new_v4(),
                        by: by.to_string(),
                        at: now,
                    }),
                };
                let audit = AuditEntry {
                    actor: by.to_string(),
                    action: "template.begin".into(),
                    subject: None,
                    memory_id: None,
                    detail: json!({
                        "action": mode.action(),
                        "template": row.name,
                        "version": row.version,
                        "digest": row.digest,
                        "install": row.id,
                        "policy_before": row.progress.as_ref().and_then(|p| p.policy_before),
                        "suites": row.suites.iter().map(|s| &s.name).collect::<Vec<_>>(),
                        "replaces": row.replaces,
                    }),
                };
                // Refused, with nothing changed, if a command is under way for the tenant or
                // its active install is no longer the one this command read and checked.
                let mut claim = TemplateChange::new(tenant);
                claim.if_under_way = UnderWay::None;
                claim.if_active = Some(active.as_ref().map(|a| a.id));
                claim.insert = Some(row.clone());
                self.store.template_install_apply(&claim, &audit).await?;
                row
            }
        };
        plan.row = Some(row);
        Ok(plan)
    }

    /// The rest of a claimed plan: the policy, the suites, then the row is made active.
    #[doc(hidden)]
    pub async fn template_complete(&self, plan: TemplatePlan) -> anyhow::Result<TemplateResult> {
        let TemplatePlan { tenant, by, mode, package, active, signer, untrusted_key, spec, row, .. } = plan;
        let (tenant, by) = (tenant.as_str(), by.as_str());
        let label = package.id();
        let row = row.ok_or_else(|| error::invalid("the plan was not claimed"))?;

        // 5 and 6. The policy, then the suites. A step that fails (the regression gate
        // refuses the policy, say) takes the claim back, so a refused install leaves the
        // tenant as it was. If that cannot be done either, the row stays `installing`, and
        // the same command again or a rollback deals with it.
        let held = held_of(&row)?;
        let steps = async {
            self.template_held(tenant, &row).await?;
            let policy = match &spec {
                Some(spec) => self.template_policy(tenant, spec, &row, &format!("template {label}, digest {}, signer {signer}", row.digest), by).await?,
                None => ("unchanged", None, None),
            };
            // The replaced install's suites that the package does not have are removed.
            self.template_held(tenant, &row).await?;
            let suites = self.template_suites(tenant, active.as_ref().map(|a| a.suites.as_slice()).unwrap_or(&[]), package.suites(), by).await?;
            anyhow::Ok((policy, suites))
        };
        let ((policy, policy_version, policy_prior), (registered, removed)) = match steps.await {
            Ok(done) => done,
            Err(e) => {
                return Err(match self.template_abandon(tenant, &row, active.as_ref(), by, "failed").await {
                    Ok(_) => e,
                    Err(undo) => {
                        tracing::error!("the install of {label} for tenant {tenant} failed and could not be taken back: {undo:#}");
                        e.context(format!(
                            "the install of {label} was begun and could not be taken back: run the same command again to complete it, or `memhouse template rollback {}` to take it back",
                            row.name
                        ))
                    }
                });
            }
        };

        // 7. The row becomes the active one, with the audit event, in one transaction: only
        // if it still is this tenant's install under way.
        let install = TemplateInstall {
            signer: signer.clone(),
            policy_version,
            policy_prior,
            status: InstallStatus::Active,
            installed_by: by.to_string(),
            installed_at: Utc::now().trunc_subsecs(6),
            progress: None,
            ..row.clone()
        };
        let action = mode.action();
        let audit = AuditEntry {
            actor: by.to_string(),
            action: format!("template.{action}"),
            subject: None,
            memory_id: None,
            detail: json!({
                "template": install.name,
                "version": install.version,
                "digest": install.digest,
                "signer": install.signer,
                "allow_unsigned": install.signer == SIGNER_UNSIGNED,
                "untrusted_key": untrusted_key,
                "install": install.id,
                "policy": policy,
                "policy_version": policy_version,
                "suites": registered,
                "suites_removed": removed,
                "replaces": active.as_ref().map(|a| json!({ "install": a.id, "template": a.name, "version": a.version })),
            }),
        };
        let mut change = TemplateChange::new(tenant);
        change.if_under_way = held;
        change.set = active.iter().map(|a| (a.id, InstallStatus::Active, InstallStatus::Superseded)).collect();
        change.replace = Some(install.clone());
        self.store.template_install_apply(&change, &audit).await?;
        Ok(TemplateResult {
            action: action.into(),
            tenant: tenant.to_string(),
            active: Some(install.info()),
            previous: active.map(|mut a| {
                a.status = InstallStatus::Superseded;
                a.info()
            }),
            policy: policy.into(),
            policy_version: self.policy_source.active(tenant).await?.map(|a| a.version),
            suites_registered: registered,
            suites_removed: removed,
        })
    }

    /// The policy version an install proposed, if it did: the one whose note names the
    /// install. That is the install's durable record of what it activated itself, as
    /// against a policy with the same content that an operator activated.
    async fn template_policy_of(&self, tenant: &str, install: Uuid) -> anyhow::Result<Option<PolicySpecRecord>> {
        let mark = format!("install {install}");
        Ok(self.policy_source.specs(tenant).await?.into_iter().filter(|s| s.note.as_deref().is_some_and(|n| n.ends_with(&mark))).max_by_key(|s| s.version))
    }

    /// The policy step of an install, through the tenant's policy versioning: proposed and
    /// approved under the operator's name, gated by the suites the tenant has now (QUAL-05).
    /// Returns what happened, the install's policy version and the version a rollback of the
    /// install goes back to.
    async fn template_policy(&self, tenant: &str, spec: &PolicySpec, row: &TemplateInstall, note: &str, by: &str) -> anyhow::Result<(&'static str, Option<u32>, Option<u32>)> {
        let progress = row.progress.as_ref().ok_or_else(|| error::conflict(CHANGED))?;
        let before = progress.policy_before;
        if progress.policy_reused {
            // Its own prior: a rollback of the install finds nothing of its own to take back.
            return Ok(("reused", before, before));
        }
        let version = match self.template_policy_of(tenant, row.id).await? {
            // The command ran before and stopped after this step: not proposed twice.
            Some(rec) if rec.status == SpecStatus::Approved => rec.version,
            Some(rec) => {
                self.policy_approve(tenant, rec.version, by).await?;
                rec.version
            }
            None => {
                let rec = self.policy_propose(tenant, spec, by, Some(&format!("{note}, install {}", row.id))).await?;
                self.policy_approve(tenant, rec.version, by).await?;
                rec.version
            }
        };
        Ok(("activated", Some(version), before))
    }

    /// Make the tenant's registered template suites those of `now`: remove the ones of `before`
    /// that `now` does not have, register `now`'s. Each change is audited by the evaluation
    /// harness under `by`. Returns the names registered and removed.
    async fn template_suites(&self, tenant: &str, before: &[Suite], now: &[Suite], by: &str) -> anyhow::Result<(Vec<String>, Vec<String>)> {
        let mut removed = vec![];
        for s in before.iter().filter(|s| !now.iter().any(|n| n.name == s.name)) {
            if self.eval_suite_delete(tenant, &s.name, by).await? {
                removed.push(s.name.clone());
            }
        }
        let mut registered = vec![];
        for s in now {
            self.eval_suite_put(tenant, s, by).await?;
            registered.push(s.name.clone());
        }
        Ok((registered, removed))
    }

    /// Take over a row a command is under way on, as it was read: it is held by this command
    /// from then on ([`InstallProgress::attempt`]). A conflict if it is no longer as read.
    async fn template_take(&self, tenant: &str, row: &TemplateInstall, by: &str, to: &str) -> anyhow::Result<TemplateInstall> {
        let before = row.progress.as_ref().ok_or_else(|| error::conflict(CHANGED))?;
        let mine =
            TemplateInstall { progress: Some(InstallProgress { attempt: Uuid::new_v4(), by: by.to_string(), at: Utc::now().trunc_subsecs(6), ..before.clone() }), ..row.clone() };
        let audit = AuditEntry {
            actor: by.to_string(),
            action: "template.begin".into(),
            subject: None,
            memory_id: None,
            detail: json!({ "action": before.action, "template": row.name, "version": row.version, "digest": row.digest, "install": row.id, "resumed": true, "to": to, "begun_by": before.by }),
        };
        let mut change = TemplateChange::new(tenant);
        change.if_under_way = UnderWay::Is(row.id, before.attempt);
        change.replace = Some(mine.clone());
        self.store.template_install_apply(&change, &audit).await?;
        Ok(mine)
    }

    /// A conflict unless `row` still is the tenant's row under way, held by this command.
    /// Asked before each step that changes a policy or a suite: the last write of a command
    /// is refused by the store if its row was taken over, and this keeps a command from
    /// doing the steps before it in vain.
    async fn template_held(&self, tenant: &str, row: &TemplateInstall) -> anyhow::Result<()> {
        let attempt = |r: &TemplateInstall| r.progress.as_ref().map(|p| p.attempt);
        match self.store.template_install_get(tenant, row.id).await? {
            Some(now) if attempt(&now).is_some() && attempt(&now) == attempt(row) => Ok(()),
            _ => Err(error::conflict(CHANGED)),
        }
    }

    /// Take back an install that is under way (`row`, as it was read): the policy it
    /// activated goes back to the one that ran before it, its suites go and those of the
    /// active install (`active`) are registered again, and the row is marked `rolled_back`
    /// with the audit event `template.abandon`. Nothing is done, and `None` returned, if the
    /// row is no longer under way as it was read (it was completed, taken back or taken over
    /// meanwhile). Every step can be run again after a failure.
    async fn template_abandon(
        &self,
        tenant: &str,
        row: &TemplateInstall,
        active: Option<&TemplateInstall>,
        by: &str,
        reason: &str,
    ) -> anyhow::Result<Option<(&'static str, Vec<String>, Vec<String>)>> {
        let now = self
            .store
            .template_install_get(tenant, row.id)
            .await?
            .filter(|r| r.status == InstallStatus::Installing && r.progress.as_ref().map(|p| p.attempt) == row.progress.as_ref().map(|p| p.attempt));
        let Some(now) = now else { return Ok(None) };
        // Held from here on: a command that is still running on the row stops at its next step.
        let row = self.template_take(tenant, &now, by, "take_back").await?;
        let Some(progress) = row.progress.clone() else { return Ok(None) };
        // Only a policy this install activated itself, and only while it is the active one.
        let own = if progress.policy_reused { None } else { self.template_policy_of(tenant, row.id).await?.filter(|r| r.status == SpecStatus::Approved) };
        let policy = match &own {
            None => "unchanged",
            Some(rec) if self.policy_source.active(tenant).await?.map(|a| a.version) == Some(rec.version) => {
                let target = progress.policy_before.map_or(PolicyTarget::Default, PolicyTarget::Version);
                self.policy_rollback(tenant, Some(target), by).await.map_err(|e| {
                    e.context(format!(
                        "taking back the install of {} that is under way: activate a policy that compiles (`memhouse policy approve`), then run the command again",
                        row.label()
                    ))
                })?;
                "rolled_back"
            }
            Some(_) => "kept",
        };
        let (registered, removed) = self.template_suites(tenant, &row.suites, active.map(|a| a.suites.as_slice()).unwrap_or(&[]), by).await?;
        let taken_back = TemplateInstall {
            status: InstallStatus::RolledBack,
            progress: None,
            policy_version: own.as_ref().map(|r| r.version),
            policy_prior: progress.policy_before,
            ..row.clone()
        };
        let audit = AuditEntry {
            actor: by.to_string(),
            action: "template.abandon".into(),
            subject: None,
            memory_id: None,
            detail: json!({
                "action": progress.action,
                "template": row.name,
                "version": row.version,
                "digest": row.digest,
                "install": row.id,
                "reason": reason,
                "begun_by": progress.by,
                "policy": policy,
                "suites": registered,
                "suites_removed": removed,
            }),
        };
        let mut change = TemplateChange::new(tenant);
        change.if_under_way = held_of(&row)?;
        change.replace = Some(taken_back);
        self.store.template_install_apply(&change, &audit).await?;
        Ok(Some((policy, registered, removed)))
    }

    /// Take back the tenant's active install of `name`: the install it replaced is active
    /// again, with its policy, its suites and its guidance. An install that replaced nothing
    /// leaves the tenant without a template, and the policy that ran before it runs again.
    /// If an install of `name` is under way (or stopped half-way), that is what is taken
    /// back, and the tenant's active install stays.
    ///
    /// The policy is touched only while the template's own policy is the active one: a policy
    /// an operator activated since is left as it is (`policy: "kept"` in the result).
    pub async fn template_rollback(&self, tenant: &str, name: &str, by: &str) -> anyhow::Result<TemplateResult> {
        let by = actor_of(by)?;
        let active = self.store.template_install_active(tenant).await?;
        let under_way = self.store.template_install_under_way(tenant).await?;
        if let Some(u) = under_way.filter(|u| u.status == InstallStatus::Installing) {
            if u.name != name {
                return Err(error::conflict(format!(
                    "an install of template {} is under way for tenant {tenant}, or stopped half-way: run that command again to complete it, or take it back with `memhouse template rollback {}`, then roll back {name}",
                    u.label(),
                    u.name
                )));
            }
            let (policy, registered, removed) = self.template_abandon(tenant, &u, active.as_ref(), by, "rollback").await?.ok_or_else(|| error::conflict(CHANGED))?;
            return Ok(TemplateResult {
                action: "rollback".into(),
                tenant: tenant.to_string(),
                active: active.as_ref().map(TemplateInstall::info),
                previous: Some(TemplateInstall { status: InstallStatus::RolledBack, progress: None, ..u }.info()),
                policy: policy.into(),
                policy_version: self.policy_source.active(tenant).await?.map(|a| a.version),
                suites_registered: registered,
                suites_removed: removed,
            });
        }
        let current = match active {
            Some(a) if a.name == name => a,
            Some(a) => return Err(error::not_found(format!("template {name} is not installed for tenant {tenant} ({} is)", a.label()))),
            None => return Err(error::not_found(format!("template {name} is not installed for tenant {tenant}"))),
        };
        // A rollback of this install that stopped half-way is completed.
        let resumed = current.progress.is_some();
        let mut current = current;
        // Only an install this one superseded comes back.
        let previous = match current.replaces {
            Some(id) => self.store.template_install_get(tenant, id).await?.filter(|p| p.status == InstallStatus::Superseded),
            None => None,
        };
        let back: &[Suite] = previous.as_ref().map(|p| p.suites.as_slice()).unwrap_or(&[]);

        // What the policy step will do: back to the policy that ran when this install's was
        // activated (the previous install's, unless an operator had activated another since).
        let running = self.policy_source.active(tenant).await?.map(|a| a.version);
        let target = current.policy_prior.map_or(PolicyTarget::Default, PolicyTarget::Version);
        let policy = match current.policy_version {
            None => "unchanged",
            // Rolled back before the command stopped.
            Some(own) if running != Some(own) && resumed && running == current.policy_prior && current.policy_prior != Some(own) => "rolled_back",
            Some(own) if running != Some(own) => "kept",
            Some(own) if current.policy_prior == Some(own) => "unchanged",
            Some(_) => "roll_back",
        };
        if !resumed {
            // Before anything is changed. The policy must still compile under today's
            // governance; and a suite that comes back does not replace one the tenant
            // registered itself under its name since.
            if policy == "roll_back" {
                self.policy_resolve(tenant, target)
                    .await
                    .map_err(|e| error::invalid(format!("the policy a rollback of {} goes back to no longer compiles under the current governance: {e:#}", current.label())))?;
            }
            let taken = self.template_suites_taken(tenant, back, &|n| current.suites.iter().any(|s| s.name == n)).await?;
            if !taken.is_empty() {
                return Err(error::conflict(format!(
                    "tenant {tenant} has registered {} itself since, and the rollback of {} would replace {}: remove or rename the tenant's own (`memhouse eval remove <name>`), then roll back",
                    taken.join(", "),
                    current.label(),
                    if taken.len() == 1 { "it" } else { "them" }
                )));
            }
            // The claim: the active install is marked as being rolled back, which is refused
            // if another command is under way or the active install is no longer this one.
            let marked = TemplateInstall {
                progress: Some(InstallProgress {
                    action: "rollback".into(),
                    policy_before: running,
                    policy_reused: false,
                    attempt: Uuid::new_v4(),
                    by: by.to_string(),
                    at: Utc::now().trunc_subsecs(6),
                }),
                ..current.clone()
            };
            let audit = AuditEntry {
                actor: by.to_string(),
                action: "template.begin".into(),
                subject: None,
                memory_id: None,
                detail: json!({ "action": "rollback", "template": current.name, "version": current.version, "digest": current.digest, "install": current.id, "policy_before": running }),
            };
            let mut claim = TemplateChange::new(tenant);
            claim.if_under_way = UnderWay::None;
            claim.if_active = Some(Some(current.id));
            claim.replace = Some(marked.clone());
            self.store.template_install_apply(&claim, &audit).await?;
            current = marked;
        } else {
            current = self.template_take(tenant, &current, by, "complete").await?;
        }
        let held = held_of(&current)?;

        // 1. The policy.
        let policy = if policy == "roll_back" {
            if let Err(e) = self.policy_rollback(tenant, Some(target), by).await {
                // Nothing was changed: the claim is given back, so the tenant is as it was.
                let audit = AuditEntry {
                    actor: by.to_string(),
                    action: "template.abandon".into(),
                    subject: None,
                    memory_id: None,
                    detail: json!({ "action": "rollback", "template": current.name, "version": current.version, "digest": current.digest, "install": current.id, "reason": "failed" }),
                };
                let mut unclaim = TemplateChange::new(tenant);
                unclaim.if_under_way = held;
                unclaim.replace = Some(TemplateInstall { progress: None, ..current.clone() });
                if let Err(undo) = self.store.template_install_apply(&unclaim, &audit).await {
                    tracing::error!("the rollback of {} for tenant {tenant} failed and its claim could not be given back: {undo:#}", current.label());
                }
                return Err(e);
            }
            "rolled_back"
        } else {
            policy
        };

        // 2. The suites. (A failure from here on leaves the rollback under way: the same
        // command again completes it.)
        self.template_held(tenant, &current).await?;
        let (registered, removed) = self.template_suites(tenant, &current.suites, back, by).await?;

        // 3. The rows and the audit event, in one transaction.
        let audit = AuditEntry {
            actor: by.to_string(),
            action: "template.rollback".into(),
            subject: None,
            memory_id: None,
            detail: json!({
                "template": current.name,
                "version": current.version,
                "digest": current.digest,
                "install": current.id,
                "to": previous.as_ref().map(|p| json!({ "install": p.id, "template": p.name, "version": p.version, "digest": p.digest })),
                "policy": policy,
                "suites": registered,
                "suites_removed": removed,
            }),
        };
        let mut change = TemplateChange::new(tenant);
        change.if_under_way = held;
        change.replace = Some(TemplateInstall { status: InstallStatus::RolledBack, progress: None, ..current.clone() });
        change.set = previous.iter().map(|p| (p.id, InstallStatus::Superseded, InstallStatus::Active)).collect();
        self.store.template_install_apply(&change, &audit).await?;
        let info = |mut i: TemplateInstall, status| {
            i.status = status;
            i.progress = None;
            i.info()
        };
        Ok(TemplateResult {
            action: "rollback".into(),
            tenant: tenant.to_string(),
            active: previous.map(|p| info(p, InstallStatus::Active)),
            previous: Some(info(current, InstallStatus::RolledBack)),
            policy: policy.into(),
            policy_version: self.policy_source.active(tenant).await?.map(|a| a.version),
            suites_registered: registered,
            suites_removed: removed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: InstallStatus, action: Option<&str>) -> TemplateInstall {
        let package = &crate::templates::packages()[0];
        TemplateInstall {
            id: Uuid::new_v4(),
            tenant: "acme".into(),
            name: package.name().into(),
            version: package.manifest.version.clone(),
            digest: package.digest(),
            signer: SIGNER_BUILTIN.into(),
            policy_version: None,
            policy_prior: None,
            suites: vec![],
            settings: package.manifest.clone(),
            guidance: package.guidance().into(),
            status,
            installed_by: "ops".into(),
            installed_at: Utc::now().trunc_subsecs(6),
            replaces: None,
            progress: action.map(|a| InstallProgress {
                action: a.into(),
                policy_before: Some(3),
                policy_reused: false,
                attempt: Uuid::new_v4(),
                by: "ops".into(),
                at: Utc::now().trunc_subsecs(6),
            }),
        }
    }

    /// Schema v14's `status` column takes three values: an install under way is kept within
    /// them, and reads back as what it is.
    #[test]
    fn an_install_under_way_is_stored_in_the_columns_schema_14_has() {
        use InstallStatus::*;
        for (status, action, column) in [
            (Installing, Some("install"), "rolled_back"),
            (Installing, Some("upgrade"), "rolled_back"),
            (Active, Some("rollback"), "active"),
            (Active, None, "active"),
            (Superseded, None, "superseded"),
            (RolledBack, None, "rolled_back"),
        ] {
            let r = row(status, action);
            let (stored, settings) = r.columns().unwrap();
            assert_eq!(stored, column);
            assert!(["active", "superseded", "rolled_back"].contains(&stored), "{stored} is not a value the column takes");
            assert_eq!(settings.get(PROGRESS_KEY).is_some(), action.is_some());
            let (back, manifest, progress) = TemplateInstall::of_columns(stored, settings).unwrap();
            assert_eq!((back, &manifest, &progress), (status, &r.settings, &r.progress));
        }
        // A status and a progress that do not belong together are written by no one, and
        // not read as something else.
        for (status, action) in [(Installing, None), (Installing, Some("rollback")), (Active, Some("install")), (Superseded, Some("upgrade")), (RolledBack, Some("rollback"))] {
            assert!(row(status, action).columns().is_err(), "{status:?} with {action:?} was written");
        }
        let (_, with_rollback) = row(Active, Some("rollback")).columns().unwrap();
        assert!(TemplateInstall::of_columns("superseded", with_rollback).is_err());
        assert!(TemplateInstall::of_columns("installing", serde_json::to_value(&row(Active, None).settings).unwrap()).is_err());
        // The API names the status as it is.
        assert_eq!(serde_json::to_value(row(Installing, Some("install")).info()).unwrap()["status"], "installing");
    }
}
