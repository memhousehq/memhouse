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
//! The steps of one command are written in this order: policy, suites, then the row with its
//! audit event in one transaction. The row is what says a template is installed, so a command
//! that stops half-way has installed nothing, and running the same command again completes
//! it: the policy that is already active is recognised by its hash and not proposed twice,
//! and registering a suite again replaces it with itself.

use crate::error;
use crate::eval::Suite;
use crate::intake::AuditEntry;
use crate::policy::{compile, violations_error, PolicyTarget};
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
    Active,
    /// Replaced by a later install (an upgrade, or another template with `replace`).
    Superseded,
    /// Taken back by a rollback.
    RolledBack,
}

impl InstallStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            InstallStatus::Active => "active",
            InstallStatus::Superseded => "superseded",
            InstallStatus::RolledBack => "rolled_back",
        }
    }

    pub fn parse(s: &str) -> Option<InstallStatus> {
        [InstallStatus::Active, InstallStatus::Superseded, InstallStatus::RolledBack].into_iter().find(|x| x.as_str() == s)
    }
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
}

impl TemplateInstall {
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
        }
    }
}

/// One store transaction of a template command: status changes of existing rows, then a new
/// row, with the audit event. A status change names the status it expects to find, so of two
/// commands at once the second changes nothing and is told so.
#[derive(Debug, Clone)]
pub struct TemplateChange {
    pub tenant: String,
    /// `(install, the status it has, the status it gets)`, applied in order.
    pub set: Vec<(Uuid, InstallStatus, InstallStatus)>,
    pub insert: Option<TemplateInstall>,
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
    /// The tenant's installs, newest first (at most 50).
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

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Install,
    Upgrade,
}

impl Engine {
    /// The template installed for a tenant now, if one is.
    pub async fn template_active(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        self.store.template_install_active(tenant).await
    }

    /// What a tenant has installed and what can be installed.
    pub async fn template_list(&self, tenant: &str) -> anyhow::Result<TemplateList> {
        let installs = self.store.template_installs(tenant, 50).await?;
        let cfg = self.cfg.clone();
        // The registry is read from disk.
        let available = tokio::task::spawn_blocking(move || available(&cfg)).await??;
        Ok(TemplateList {
            tenant: tenant.to_string(),
            active: installs.iter().find(|i| i.status == InstallStatus::Active).map(TemplateInstall::info),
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
        self.template_apply(tenant, package, by, opts, Mode::Install).await
    }

    /// Install a strictly higher version of the template the tenant has; the version it had
    /// is superseded, and a rollback brings it back.
    pub async fn template_upgrade(&self, tenant: &str, package: &Package, by: &str, opts: InstallOptions) -> anyhow::Result<TemplateResult> {
        self.template_apply(tenant, package, by, opts, Mode::Upgrade).await
    }

    async fn template_apply(&self, tenant: &str, package: &Package, by: &str, opts: InstallOptions, mode: Mode) -> anyhow::Result<TemplateResult> {
        let by = actor_of(by)?;
        // Also refuses the reserved tenant names of evaluation replays.
        self.policy_for(tenant).await?;
        let label = package.id();
        let active = self.store.template_install_active(tenant).await?;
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

        // 3. The policy, through the tenant's policy versioning: proposed and approved under
        // the operator's name, gated by the suites the tenant has now (QUAL-05).
        let (mut policy, mut policy_version, mut policy_prior) = ("unchanged", None, None);
        if let Some(spec) = &spec {
            let hash = crate::engine::content_hash(&serde_json::to_value(spec)?.to_string());
            let running = self.policy_source.active(tenant).await?;
            match &running {
                // The same command ran before and stopped after this step: not proposed twice.
                // What ran before that step is the activation before the newest one.
                Some(a) if a.spec_hash == hash => {
                    policy = "reused";
                    policy_version = Some(a.version);
                    policy_prior = self.policy_source.history(tenant, 2).await?.get(1).and_then(|h| h.version);
                }
                _ => {
                    policy_prior = running.as_ref().map(|a| a.version);
                    let note = format!("template {label}, digest {}, signer {signer}", package.digest());
                    let rec = self.policy_propose(tenant, spec, by, Some(&note)).await?;
                    self.policy_approve(tenant, rec.version, by).await?;
                    policy = "activated";
                    policy_version = Some(rec.version);
                }
            }
        }

        // 4. The suites: the replaced install's that the package does not have are removed.
        let (registered, removed) = self.template_suites(tenant, active.as_ref().map(|a| a.suites.as_slice()).unwrap_or(&[]), package.suites(), by).await?;

        // 5. The row and its audit event, in one transaction.
        let install = TemplateInstall {
            id: Uuid::new_v4(),
            tenant: tenant.to_string(),
            name: package.name().to_string(),
            version: package.manifest.version.clone(),
            digest: package.digest(),
            signer: signer.clone(),
            policy_version,
            policy_prior,
            suites: package.suites().to_vec(),
            settings: package.manifest.clone(),
            guidance: package.guidance().to_string(),
            status: InstallStatus::Active,
            installed_by: by.to_string(),
            installed_at: Utc::now().trunc_subsecs(6),
            replaces: active.as_ref().map(|a| a.id),
        };
        let action = if mode == Mode::Upgrade { "upgrade" } else { "install" };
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
        let change = TemplateChange {
            tenant: tenant.to_string(),
            set: active.iter().map(|a| (a.id, InstallStatus::Active, InstallStatus::Superseded)).collect(),
            insert: Some(install.clone()),
        };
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

    /// Take back the tenant's active install of `name`: the install it replaced is active
    /// again, with its policy, its suites and its guidance. An install that replaced nothing
    /// leaves the tenant without a template, and the policy that ran before it runs again.
    ///
    /// The policy is touched only while the template's own policy is the active one: a policy
    /// an operator activated since is left as it is (`policy: "kept"` in the result).
    pub async fn template_rollback(&self, tenant: &str, name: &str, by: &str) -> anyhow::Result<TemplateResult> {
        let by = actor_of(by)?;
        let current = match self.store.template_install_active(tenant).await? {
            Some(a) if a.name == name => a,
            Some(a) => return Err(error::not_found(format!("template {name} is not installed for tenant {tenant} ({} is)", a.label()))),
            None => return Err(error::not_found(format!("template {name} is not installed for tenant {tenant}"))),
        };
        // Only an install this one superseded comes back.
        let previous = match current.replaces {
            Some(id) => self.store.template_install_get(tenant, id).await?.filter(|p| p.status == InstallStatus::Superseded),
            None => None,
        };

        // 1. The policy: back to the one that ran when this install's was activated (the
        // previous install's, unless an operator had activated another since).
        let running = self.policy_source.active(tenant).await?.map(|a| a.version);
        let policy = match current.policy_version {
            None => "unchanged",
            Some(own) if running != Some(own) => "kept",
            Some(own) if current.policy_prior == Some(own) => "unchanged",
            Some(_) => {
                // It must still compile under today's governance, or the rollback stops here
                // with nothing changed.
                let target = current.policy_prior.map_or(PolicyTarget::Default, PolicyTarget::Version);
                self.policy_rollback(tenant, Some(target), by).await?;
                "rolled_back"
            }
        };

        // 2. The suites.
        let (registered, removed) = self.template_suites(tenant, &current.suites, previous.as_ref().map(|p| p.suites.as_slice()).unwrap_or(&[]), by).await?;

        // 3. The rows and the audit event, in one transaction.
        let mut set = vec![(current.id, InstallStatus::Active, InstallStatus::RolledBack)];
        set.extend(previous.iter().map(|p| (p.id, InstallStatus::Superseded, InstallStatus::Active)));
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
        self.store.template_install_apply(&TemplateChange { tenant: tenant.to_string(), set, insert: None }, &audit).await?;
        let info = |mut i: TemplateInstall, status| {
            i.status = status;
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
