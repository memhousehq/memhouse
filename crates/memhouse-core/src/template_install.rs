// SPDX-License-Identifier: Apache-2.0
//! Installing, upgrading and rolling back template packages for a tenant (TPL-01, TR-TPL-01),
//! on either profile. `docs/templates.md` describes what each command changes.
//!
//! An install is a row of `mh_template_install` (schema v14) and what it brought with it:
//!
//! - the package's **policy**, a version of the tenant's policy history (G08), compiled under
//!   the tenant's governance (a package can only make it stricter, PR-1) and passed by the
//!   regression gate (QUAL-05), so it shows in the policy history (POL-08);
//! - the package's **suites**, registered under the template's name (QUAL-04);
//! - the package's **guidance**, which the tenant's agents get over MCP.
//!
//! A command is two steps. The **plan** reads the tenant and decides everything: it verifies
//! the package, compiles its policy, runs the regression gate and checks the suites, and it
//! writes nothing of the tenant's state. The **commit** is one store transaction
//! ([`crate::Store::template_commit`]) that checks, under the tenant's lock, that the tenant
//! still is what the plan read (its active install, its last policy activation, each suite
//! the command writes, removes or reports as kept, and, when the regression gate passed the
//! command's policy, the whole set of suites the gate replayed) and then writes the policy
//! version with its approval and activation, the suites, the install rows and every audit
//! event of the command together, or nothing. So a command that stops before its commit has changed nothing, one that
//! stops after it is complete, and of two commands at once the second is refused having
//! written nothing: there is no install that is half made, and nothing to resume.
//!
//! The transaction writes the store's own policy tables. A policy source that is not the
//! store's ([`crate::policy::PolicySource`]) needs its own form of this commit.

use crate::error;
use crate::eval::{StoredSuite, Suite};
use crate::intake::AuditEntry;
use crate::policy::{audit_conflicts, compile, violations_error, ConflictRule, PolicyActivation, PolicyConflict, PolicySpec, PolicyTarget};
use crate::template_pkg::{Manifest, Package, Registry, Trust, Version};
use crate::templates::Template;
use crate::Engine;
use chrono::{DateTime, SubsecRound, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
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
    /// The suites of the install's package, as it registered them (named
    /// `<template>.<suite>`). A registered suite is the install's own while it still is one
    /// of these, byte for byte ([`Suite::hash`]).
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

/// The policy part of a [`TemplateCommit`].
#[derive(Debug, Clone)]
pub enum PolicyWrite {
    /// Store `spec` as the tenant's next version, approve it and activate it as the
    /// tenant-wide policy (the org layer). `version` is the number the plan compiled it
    /// under (a compiled policy names its version): the commit is a conflict if the tenant's
    /// next version is another one by then. `conflicts` is what its proposal found against
    /// the layers under it (POL-06), kept with the spec.
    Propose { version: u32, name: String, spec: serde_json::Value, spec_hash: String, note: Option<String>, compiled: String, conflicts: Option<serde_json::Value> },
    /// Activate an approved version of the tenant-wide policy again, or the default policy
    /// (`None`), as a rollback.
    Activate { version: Option<u32>, compiled: String },
}

/// The tenant's last policy activation, as a command read it: the policy the command's own
/// was compared with by the regression gate, and the one it is written over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyBase {
    /// The id of the activation. Activations are only ever added, each with a higher id, so
    /// while this is the tenant's last one nothing was activated since: a version that was
    /// left and activated again is another activation, and not this one.
    pub activation: i64,
    /// The version it activated (`None`: the default policy).
    pub version: Option<u32>,
}

impl PolicyBase {
    /// Of the tenant's last activation (`None`: it has none, and the default policy runs).
    pub fn of(last: Option<&PolicyActivation>) -> Option<PolicyBase> {
        last.map(|a| PolicyBase { activation: a.id, version: a.version })
    }
}

/// Everything a template command writes, with what the tenant must still be for it to be
/// written: one store transaction ([`crate::Store::template_commit`]).
///
/// Under the tenant's lock the store checks, in this order, `if_active`, `if_policy`,
/// `if_layers`, `if_suites` and `if_gate_suites`, and then writes, in this order: `policy`, `suites_delete`, `suites_put`,
/// `retire`, `revive`, `insert`, `audit`. A condition that does not hold is a conflict that
/// names it; so is a `retire` or `revive` that finds its row in another state, a policy
/// version number that was taken meanwhile, and a second active install for the tenant,
/// whatever the caller asked for. Whenever the result is an error, nothing was written.
#[derive(Debug, Clone)]
pub struct TemplateCommit {
    pub tenant: String,
    /// Who runs the command: the proposer and approver of `policy`.
    pub by: String,
    /// The tenant's active install (`None`: it has none).
    pub if_active: Option<Uuid>,
    /// The last activation of the tenant-wide policy, the org layer (`None`: it has none,
    /// and the default policy runs): both its id and its version must still be the last
    /// one's. It is what the regression gate compared the command's policy with.
    pub if_policy: Option<PolicyBase>,
    /// When set: the last activation (id and version) of each team and agent layer of the
    /// tenant that has a version active, by layer key, and no other such layer is active.
    /// It is what the command's policy was checked against for conflicts (POL-06); a
    /// command that changes no policy leaves it unset. An activation, as `if_policy`: a
    /// layer that was left and activated again since the check is not the layer it read.
    /// The check compares the tenant-wide policy with each layer directly, whoever is in
    /// which team, so these activations are all it depends on.
    pub if_layers: Option<Vec<(String, PolicyBase)>>,
    /// What the tenant has registered under a suite name: the suite's hash, or `None` for
    /// no suite. One entry for every name of `suites_delete` and `suites_put`, and for
    /// every suite the command reports as kept.
    pub if_suites: Vec<(String, Option<String>)>,
    /// Every suite the tenant has registered, as (name, hash) in any order: the exact set
    /// the regression gate replayed the command's policy on, which may be empty. A suite
    /// that was registered, replaced or removed since is a conflict. `None` is no condition:
    /// the command writes no policy version (there was nothing to gate), or the gate is
    /// turned off by configuration (`[eval] gate = false`).
    pub if_gate_suites: Option<Vec<(String, String)>>,
    pub policy: Option<PolicyWrite>,
    pub suites_delete: Vec<String>,
    pub suites_put: Vec<StoredSuite>,
    /// The active install, and the status it gets: `superseded` or `rolled_back`.
    pub retire: Option<(Uuid, InstallStatus)>,
    /// A superseded install that is active again.
    pub revive: Option<Uuid>,
    pub insert: Option<TemplateInstall>,
    /// The audit events of the command, in order.
    pub audit: Vec<AuditEntry>,
}

impl TemplateCommit {
    /// A commit for a tenant with no install and the default policy, that writes nothing yet.
    pub fn new(tenant: &str, by: &str) -> TemplateCommit {
        TemplateCommit {
            tenant: tenant.to_string(),
            by: by.to_string(),
            if_active: None,
            if_policy: None,
            if_layers: None,
            if_suites: vec![],
            if_gate_suites: None,
            policy: None,
            suites_delete: vec![],
            suites_put: vec![],
            retire: None,
            revive: None,
            insert: None,
            audit: vec![],
        }
    }
}

/// Whether two sets of registered suites, each as (name, hash) in any order, are the same
/// set: for a store's check of [`TemplateCommit::if_gate_suites`].
pub fn same_suites(a: &[(String, String)], b: &[(String, String)]) -> bool {
    let sorted = |s: &[(String, String)]| {
        let mut s = s.to_vec();
        s.sort();
        s
    };
    sorted(a) == sorted(b)
}

/// A policy version as an install row stores it (`column` of the install `id`), which holds
/// any 64-bit integer: one that is no version is an error naming the row. Never truncated:
/// 4294967297 is not version 1. Versions start at 1 on both stores, so 0 is none either
/// (a rollback to it would fail with "policy v0 not found"); the default policy is SQL
/// `NULL`, which a caller does not pass here.
pub fn policy_version_of(id: Uuid, column: &str, stored: i64) -> anyhow::Result<u32> {
    u32::try_from(stored)
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| anyhow::anyhow!("template install {id} names {column} {stored}, which is not a policy version: the row was not written by MemHouse, or was changed since"))
}

/// The conflict of a [`TemplateCommit`] whose condition does not hold: `what` names it.
pub fn changed(what: &str) -> anyhow::Error {
    error::conflict(format!("{what} changed while the template command was prepared; nothing was changed by it: look at `memhouse template list` and run the command again"))
}

/// A registered suite that a template command left as it found it, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SuiteKept {
    pub name: String,
    /// `replaced_by_operator`: the template registered a suite under this name, and another
    /// one was registered over it since (`memhouse eval add`). `registered_by_operator`: a
    /// rollback would bring back a suite under this name, which was registered meanwhile.
    pub reason: String,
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
    /// The tenant's installs, newest first: the newest 50, and the active one if it is older.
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
    /// Suites the command left as they were, because they are not the template's own any
    /// more: an operator registered them since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suites_kept: Vec<SuiteKept>,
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

/// A template command that has passed every check: what it will write and what the tenant
/// must still be then ([`TemplateCommit`]), and what it reports once that is written.
/// [`Engine::template_plan`] or [`Engine::template_rollback_plan`] makes it and
/// [`Engine::template_commit`] carries it out; the two are one command, apart so that a
/// test can put another command, or an operator's own change, between them.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct TemplatePlan {
    pub commit: TemplateCommit,
    result: TemplateResult,
}

fn event(by: &str, action: &str, detail: serde_json::Value) -> AuditEntry {
    AuditEntry { actor: by.to_string(), action: action.to_string(), subject: None, memory_id: None, detail }
}

/// What a command does to the tenant's registered suites.
#[derive(Debug, Default, PartialEq)]
struct SuitePlan {
    /// What each name the command writes, removes or keeps holds now
    /// ([`TemplateCommit::if_suites`]).
    conditions: Vec<(String, Option<String>)>,
    delete: Vec<String>,
    put: Vec<Suite>,
    kept: Vec<SuiteKept>,
    /// Names the command would have to write over a suite that is not the template's own.
    taken: Vec<String>,
}

/// Move the tenant's registered suites from those of the install that leaves (`from`) to
/// `to`, given what is registered now (`stored`: name to hash).
///
/// A registered suite is the template's own only while it still is, byte for byte, the
/// suite of that name in `from`: one registered over it since, and one under a name `from`
/// does not have, are the operator's (`memhouse eval add`), and are never replaced or
/// removed. Where the command would remove such a suite it is kept and reported. Where it
/// would write over one, an install or upgrade is refused (`taken`); a rollback, which is
/// the way out and is not held up, keeps it and reports it (`keep_taken`).
fn plan_suites(stored: &HashMap<String, String>, from: &[Suite], to: &[Suite], keep_taken: bool) -> SuitePlan {
    let mut plan = SuitePlan::default();
    let own = |name: &str| from.iter().find(|s| s.name == name).map(Suite::hash);
    for s in to {
        match stored.get(&s.name) {
            None => {
                plan.conditions.push((s.name.clone(), None));
                plan.put.push(s.clone());
            }
            Some(h) if own(&s.name).as_ref() == Some(h) => {
                plan.conditions.push((s.name.clone(), Some(h.clone())));
                plan.put.push(s.clone());
            }
            Some(h) if keep_taken => {
                let reason = if own(&s.name).is_some() { "replaced_by_operator" } else { "registered_by_operator" };
                // Kept as what it is now: the result says so only while it still is.
                plan.conditions.push((s.name.clone(), Some(h.clone())));
                plan.kept.push(SuiteKept { name: s.name.clone(), reason: reason.into() });
            }
            Some(_) => plan.taken.push(s.name.clone()),
        }
    }
    for s in from.iter().filter(|s| !to.iter().any(|t| t.name == s.name)) {
        match stored.get(&s.name) {
            // Removed by the operator since: nothing to do, and nothing to hold on to.
            None => {}
            Some(h) if *h == s.hash() => {
                plan.conditions.push((s.name.clone(), Some(h.clone())));
                plan.delete.push(s.name.clone());
            }
            Some(h) => {
                plan.conditions.push((s.name.clone(), Some(h.clone())));
                plan.kept.push(SuiteKept { name: s.name.clone(), reason: "replaced_by_operator".into() });
            }
        }
    }
    plan
}

/// Registered suites as name to hash.
fn suites_by_name(registered: &[StoredSuite]) -> HashMap<String, String> {
    registered.iter().map(|s| (s.name.clone(), s.hash.clone())).collect()
}

impl Engine {
    /// The template installed for a tenant now, if one is.
    pub async fn template_active(&self, tenant: &str) -> anyhow::Result<Option<TemplateInstall>> {
        self.store.template_install_active(tenant).await
    }

    /// What a tenant has installed and what can be installed.
    pub async fn template_list(&self, tenant: &str) -> anyhow::Result<TemplateList> {
        // One read: the newest rows and the active one (which may be older than those: the
        // history is by when an install was first made, and a rollback brings an old one
        // back) come from the same statement, so the two cannot disagree.
        let installs = self.store.template_installs(tenant, 50).await?;
        let active = installs.iter().find(|i| i.status == InstallStatus::Active).map(TemplateInstall::info);
        let cfg = self.cfg.clone();
        // The registry is read from disk.
        let available = tokio::task::spawn_blocking(move || available(&cfg)).await??;
        Ok(TemplateList { tenant: tenant.to_string(), active, installs: installs.iter().map(TemplateInstall::info).collect(), available })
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
        self.template_commit(plan).await
    }

    /// Install a strictly higher version of the template the tenant has; the version it had
    /// is superseded, and a rollback brings it back.
    pub async fn template_upgrade(&self, tenant: &str, package: &Package, by: &str, opts: InstallOptions) -> anyhow::Result<TemplateResult> {
        let plan = self.template_plan(tenant, package, by, opts, true).await?;
        self.template_commit(plan).await
    }

    /// Take back the tenant's active install of `name`: the install it replaced is active
    /// again, with its policy, its suites and its guidance. An install that replaced nothing
    /// leaves the tenant without a template, and the policy that ran before it runs again.
    ///
    /// The policy is touched only while the template's own policy is the active one: a policy
    /// an operator activated since is left as it is (`policy: "kept"` in the result). A suite
    /// is touched only while it is the template's own: one an operator registered since is
    /// left as it is (`suites_kept` in the result).
    pub async fn template_rollback(&self, tenant: &str, name: &str, by: &str) -> anyhow::Result<TemplateResult> {
        let plan = self.template_rollback_plan(tenant, name, by).await?;
        self.template_commit(plan).await
    }

    /// Carry out a plan: one store transaction, which is refused as a conflict, with nothing
    /// written, if the tenant is no longer what the plan read.
    #[doc(hidden)]
    pub async fn template_commit(&self, plan: TemplatePlan) -> anyhow::Result<TemplateResult> {
        self.store.template_commit(&plan.commit).await?;
        // Only now: the commit may have activated a policy.
        self.policies.invalidate(&plan.commit.tenant);
        Ok(plan.result)
    }

    /// The tenant's last policy activation with the spec it activated, read together: the
    /// base of a command's policy. A conflict if an activation came between the two reads.
    async fn template_policy_base(&self, tenant: &str) -> anyhow::Result<(Option<PolicyBase>, Option<crate::policy::PolicySpecRecord>)> {
        let last = self.policy_source.history(tenant, 1).await?;
        let base = PolicyBase::of(last.first());
        let spec = self.policy_source.active(tenant).await?;
        let again = PolicyBase::of(self.policy_source.history(tenant, 1).await?.first());
        if again != base || spec.as_ref().map(|r| r.version) != base.and_then(|b| b.version) {
            return Err(changed("the tenant's active policy version"));
        }
        Ok((base, spec))
    }

    /// The suites part of a commit, with the audit events the evaluation harness writes for
    /// the same changes.
    fn template_suites_into(commit: &mut TemplateCommit, plan: &SuitePlan, at: DateTime<Utc>) {
        commit.if_suites = plan.conditions.clone();
        commit.suites_delete = plan.delete.clone();
        for name in &plan.delete {
            commit.audit.push(crate::eval::suite_delete_event(&commit.by, name));
        }
        for s in &plan.put {
            let stored = StoredSuite { tenant: commit.tenant.clone(), name: s.name.clone(), hash: s.hash(), suite: s.clone(), created_by: commit.by.clone(), created_at: at };
            commit.audit.push(stored.put_event(&commit.by));
            commit.suites_put.push(stored);
        }
    }

    /// The reads and checks of an install (or, with `upgrade`, an upgrade), and what it will
    /// write. Nothing of the tenant's templates, policies or suites is written here: only
    /// the audit event of a refusal, and what the regression gate keeps of its replays (as
    /// `memhouse policy approve` does).
    #[doc(hidden)]
    pub async fn template_plan(&self, tenant: &str, package: &Package, by: &str, opts: InstallOptions, upgrade: bool) -> anyhow::Result<TemplatePlan> {
        let mode = if upgrade { Mode::Upgrade } else { Mode::Install };
        let by = actor_of(by)?;
        // Refuses the reserved tenant names of evaluation replays, and leaves this node with
        // the policy the store has now.
        self.policy_for_fresh(tenant).await?;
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

        // 1. Whose word the package comes with (TR-TPL-01).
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
        let does_not_compile = |v: &[crate::policy::Violation]| {
            let violations: Vec<_> = v.iter().map(|x| json!({ "path": x.path, "rule": x.rule })).collect();
            (json!({ "violations": violations }), violations_error(v).context(format!("the policy of template package {label} is refused")))
        };
        if let Some(spec) = &spec {
            if let Err(v) = compile(spec, &self.cfg, tenant, None) {
                let (detail, e) = does_not_compile(&v);
                self.template_refused(tenant, by, package, "policy_does_not_compile", detail).await;
                return Err(e);
            }
        }

        let now = Utc::now().trunc_subsecs(6);
        let mut commit = TemplateCommit::new(tenant, by);
        commit.if_active = active.as_ref().map(|a| a.id);

        // 3. The suites: those of the install this one replaces go, the package's come. A
        // suite the tenant registered itself under one of the package's names is the
        // tenant's to keep: the command is refused before anything is changed.
        // Read once: what the plan decides on is what the regression gate replays below.
        let registered = self.store.eval_suites(tenant).await?;
        let replaced: &[Suite] = active.as_ref().map(|a| a.suites.as_slice()).unwrap_or(&[]);
        let suites = plan_suites(&suites_by_name(&registered), replaced, package.suites(), false);
        if !suites.taken.is_empty() {
            self.template_refused(tenant, by, package, "suite_collision", json!({ "suites": suites.taken })).await;
            return Err(error::conflict(format!(
                "tenant {tenant} has registered {} itself, outside a template, and template package {label} would replace {}: remove or rename the tenant's own (`memhouse eval remove <name>`), then install",
                suites.taken.join(", "),
                if suites.taken.len() == 1 { "it" } else { "them" }
            )));
        }

        // 4. The policy: the tenant's next version, compiled under that number and passed
        // by the regression gate against the plan's base, the policy of the tenant's last
        // activation (QUAL-05). The commit proposes, approves and activates it, if that
        // activation still is the tenant's last one, the suites the gate replayed still are
        // the tenant's suites, and the number is still free.
        let install = Uuid::new_v4();
        let (policy_base, base) = self.template_policy_base(tenant).await?;
        let before = base.as_ref().map(|r| r.version);
        commit.if_policy = policy_base;
        let (policy, policy_version, policy_prior) = match &spec {
            None => ("unchanged", None, None),
            Some(spec) => {
                let value = serde_json::to_value(spec)?;
                let hash = crate::engine::content_hash(&value.to_string());
                if base.as_ref().map(|r| &r.spec_hash) == Some(&hash) {
                    // The package's policy is what runs already (an operator activated the
                    // same spec): the install activates nothing, and that policy is its own
                    // prior, so a rollback of the install finds nothing of its own to take back.
                    ("reused", before, before)
                } else {
                    let version = self.policy_source.specs(tenant).await?.iter().map(|s| s.version).max().unwrap_or(0) + 1;
                    // It is the tenant-wide policy, the org layer: compiled over the team and
                    // agent layers as they are active now, which the commit requires to be
                    // the same then (POL-06). The versions the commit is held to are those of
                    // the read the conflicts were found in, not of a second one: a layer that
                    // went away and came back between two reads would pass both.
                    let check = self.policy_candidate(tenant, spec, version).await?;
                    let under = check.under();
                    let (compiled, violations, conflicts) = (check.compiled, check.violations, check.conflicts);
                    let compiled = match compiled {
                        Some(c) if violations.is_empty() => c,
                        _ => {
                            let (detail, e) = does_not_compile(&violations);
                            self.template_refused(tenant, by, package, "policy_does_not_compile", detail).await;
                            return Err(e);
                        }
                    };
                    // A policy that makes settings of lower layers void is approved only by
                    // someone who was shown them and said so, which an install cannot be.
                    let overridden: Vec<PolicyConflict> = conflicts.iter().filter(|c| c.rule == ConflictRule::Overridden).cloned().collect();
                    if !overridden.is_empty() {
                        self.template_refused(tenant, by, package, "overrides_lower_layers", json!({ "conflicts": audit_conflicts(&overridden) })).await;
                        let lines: Vec<String> = overridden.iter().map(|c| format!("  - {c}")).collect();
                        return Err(error::conflict(format!(
                            "the policy of template package {label} is not approved: it overrides {} setting{} of lower layers:\n{}\nChange those layers, then install: a template's policy is the tenant's org layer, and an install cannot accept what it overrides",
                            overridden.len(),
                            if overridden.len() == 1 { "" } else { "s" },
                            lines.join("\n")
                        )));
                    }
                    // POL-05: where the configuration asks for it, a policy is approved only
                    // after a dry run of the same spec that is recent enough. An install
                    // approves its policy, so it needs one as any approval does.
                    if self.cfg.policy.require_dry_run {
                        let max = self.cfg.policy.dry_run_max_age_secs;
                        let found = self.policy_dry_run_of(tenant, &hash).await?;
                        if !found.as_ref().is_some_and(|d| d.age_secs() <= max) {
                            self.template_refused(tenant, by, package, "no_dry_run", json!({ "spec_hash": hash })).await;
                            let why = match found {
                                Some(d) => format!("its dry run is {} s old, and [policy] dry_run_max_age_secs is {max}", d.age_secs()),
                                None => "it has no dry run".into(),
                            };
                            return Err(error::conflict(format!(
                                "the policy of template package {label} is not approved: {why}. Run `memhouse policy dry-run` on the package's policy as it is installed (its `policy.yaml` as a spec named `{}` for tenant {tenant}; `POST /v1/policies/dry-run`), read its report and install again ([policy] require_dry_run)",
                                spec.name
                            )));
                        }
                    }
                    commit.if_layers = Some(under);
                    let found = (!conflicts.is_empty()).then(|| audit_conflicts(&conflicts));
                    // Recorded before a replay can stamp a record with its version; a
                    // compiled body is kept by its content and is no state of the tenant.
                    self.store.policy_put(&compiled.line()).await?;
                    let mut proposed = json!({ "version": version, "name": spec.name, "spec_hash": hash, "layer": "org" });
                    let mut approved = json!({ "version": version, "compiled": compiled.version, "proposed_by": by, "layer": "org" });
                    if let Some(found) = &found {
                        proposed["conflicts"] = found.clone();
                        approved["conflicts"] = found.clone();
                    }
                    commit.audit.push(event(by, "policy.propose", proposed));
                    // The gate's reference is the base itself, compiled here, and not whatever
                    // this node believes is running when the gate starts; its suites are the
                    // ones read above. The commit holds the tenant to both.
                    let reference = Arc::new(self.policy_running(tenant, base.as_ref()));
                    self.store.policy_put(&reference.line()).await?;
                    if self.cfg.eval.gate {
                        commit.if_gate_suites = Some(registered.iter().map(|s| (s.name.clone(), s.hash.clone())).collect());
                    }
                    // The suites this command removes are not replayed: they are the
                    // expectations of the template that goes, and a replacement would always
                    // be refused over them (QUAL-05 guards what stays). The commit still holds
                    // the tenant to the whole set read above.
                    let replayed: Vec<StoredSuite> = registered.iter().filter(|s| !suites.delete.contains(&s.name)).cloned().collect();
                    if let Some(report) = self.eval_gate_between(tenant, reference.clone(), Arc::new(compiled.clone()), &replayed).await? {
                        let gate = json!({ "version": version, "layer": "org", "compiled": compiled.version, "against": report.before_policy, "passed": report.passed, "findings": report.findings });
                        if !report.passed {
                            self.template_refused(tenant, by, package, "regression_gate", json!({ "gate": gate })).await;
                            return Err(error::conflict(format!("the policy of template package {label} is not approved: {}", report.text(false))));
                        }
                        commit.audit.push(event(by, "policy.gate", gate));
                    }
                    commit.audit.push(event(by, "policy.approve", approved));
                    commit.policy = Some(PolicyWrite::Propose {
                        version,
                        name: spec.name.clone(),
                        spec: value,
                        spec_hash: hash,
                        note: Some(format!("template {label}, digest {}, signer {signer}, install {install}", package.digest())),
                        compiled: compiled.version.clone(),
                        conflicts: (!conflicts.is_empty()).then(|| serde_json::to_value(&conflicts)).transpose()?,
                    });
                    ("activated", Some(version), before)
                }
            }
        };
        Self::template_suites_into(&mut commit, &suites, now);

        // 5. The rows, and the command's own audit event.
        let row = TemplateInstall {
            id: install,
            tenant: tenant.to_string(),
            name: package.name().to_string(),
            version: package.manifest.version.clone(),
            digest: package.digest(),
            signer,
            policy_version,
            policy_prior,
            suites: package.suites().to_vec(),
            settings: package.manifest.clone(),
            guidance: package.guidance().to_string(),
            status: InstallStatus::Active,
            installed_by: by.to_string(),
            installed_at: now,
            replaces: active.as_ref().map(|a| a.id),
        };
        let action = mode.action();
        let registered: Vec<String> = suites.put.iter().map(|s| s.name.clone()).collect();
        commit.audit.push(event(
            by,
            &format!("template.{action}"),
            json!({
                "template": row.name,
                "version": row.version,
                "digest": row.digest,
                "signer": row.signer,
                "allow_unsigned": row.signer == SIGNER_UNSIGNED,
                "untrusted_key": untrusted_key,
                "install": row.id,
                "policy": policy,
                "policy_version": policy_version,
                "suites": registered,
                "suites_removed": suites.delete,
                "suites_kept": suites.kept,
                "replaces": active.as_ref().map(|a| json!({ "install": a.id, "template": a.name, "version": a.version })),
            }),
        ));
        commit.retire = active.as_ref().map(|a| (a.id, InstallStatus::Superseded));
        let result = TemplateResult {
            action: action.into(),
            tenant: tenant.to_string(),
            active: Some(row.info()),
            previous: active.map(|mut a| {
                a.status = InstallStatus::Superseded;
                a.info()
            }),
            policy: policy.into(),
            policy_version: if policy == "activated" { policy_version } else { before },
            suites_registered: registered,
            suites_removed: suites.delete,
            suites_kept: suites.kept,
        };
        commit.insert = Some(row);
        Ok(TemplatePlan { commit, result })
    }

    /// The reads and checks of a rollback, and what it will write. Nothing is written here.
    #[doc(hidden)]
    pub async fn template_rollback_plan(&self, tenant: &str, name: &str, by: &str) -> anyhow::Result<TemplatePlan> {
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
        let mut commit = TemplateCommit::new(tenant, by);
        commit.if_active = Some(current.id);

        // 1. The policy: back to the one that ran when this install's was activated (the
        // previous install's, unless an operator had activated another since), and only
        // while this install's own policy is the active one.
        let (policy_base, _) = self.template_policy_base(tenant).await?;
        let running = policy_base.and_then(|b| b.version);
        commit.if_policy = policy_base;
        let target = current.policy_prior.map_or(PolicyTarget::Default, PolicyTarget::Version);
        let (policy, after) = match current.policy_version {
            None => ("unchanged", running),
            Some(own) if running != Some(own) => ("kept", running),
            // The install reused a policy that ran already: it is not the install's to take back.
            Some(own) if current.policy_prior == Some(own) => ("unchanged", running),
            Some(_) => {
                // It must still compile under today's governance, and only an approved
                // version executes (POL-03): the store refuses any other as well. A rollback
                // is not held up by what it overrides in the layers under it: the stricter
                // value wins, and the audit event says which of their settings that makes void.
                let no_longer =
                    |e: anyhow::Error| error::invalid(format!("the policy a rollback of {} goes back to no longer compiles under the current governance: {e:#}", current.label()));
                // The layers the commit is held to are those the audit's `overridden` was
                // found against: one read. The default policy overrides nothing (every layer
                // compiles under governance), so its condition is the layers as read once.
                let (compiled, overridden, under) = match target {
                    PolicyTarget::Default => (self.policy_resolve(tenant, target).await.map_err(no_longer)?, vec![], self.policy_layers_under(tenant).await?),
                    PolicyTarget::Version(n) => {
                        let rec = self.policy_source.spec(tenant, n).await?.ok_or_else(|| error::not_found(format!("policy v{n} not found")))?;
                        let spec: PolicySpec = serde_json::from_value(rec.spec.clone()).map_err(|e| no_longer(e.into()))?;
                        let check = self.policy_candidate(tenant, &spec, n).await?;
                        let under = check.under();
                        match check.compiled {
                            Some(c) if check.violations.is_empty() => (c, check.conflicts.into_iter().filter(|c| c.rule == ConflictRule::Overridden).collect::<Vec<_>>(), under),
                            _ => return Err(no_longer(violations_error(&check.violations))),
                        }
                    }
                };
                self.store.policy_put(&compiled.line()).await?;
                let mut detail = json!({ "from": running, "to": target.version(), "compiled": compiled.version, "layer": "org" });
                if !overridden.is_empty() {
                    detail["overridden"] = audit_conflicts(&overridden);
                }
                commit.audit.push(event(by, "policy.rollback", detail));
                commit.if_layers = Some(under);
                commit.policy = Some(PolicyWrite::Activate { version: target.version(), compiled: compiled.version });
                ("rolled_back", target.version())
            }
        };

        // 2. The suites: this install's go, those of the install that comes back are
        // registered again. One an operator registered since stays, and is reported.
        let back: &[Suite] = previous.as_ref().map(|p| p.suites.as_slice()).unwrap_or(&[]);
        let suites = plan_suites(&suites_by_name(&self.store.eval_suites(tenant).await?), &current.suites, back, true);
        Self::template_suites_into(&mut commit, &suites, Utc::now().trunc_subsecs(6));

        // 3. The rows, and the command's own audit event.
        let registered: Vec<String> = suites.put.iter().map(|s| s.name.clone()).collect();
        commit.audit.push(event(
            by,
            "template.rollback",
            json!({
                "template": current.name,
                "version": current.version,
                "digest": current.digest,
                "install": current.id,
                "to": previous.as_ref().map(|p| json!({ "install": p.id, "template": p.name, "version": p.version, "digest": p.digest })),
                "policy": policy,
                "suites": registered,
                "suites_removed": suites.delete,
                "suites_kept": suites.kept,
            }),
        ));
        commit.retire = Some((current.id, InstallStatus::RolledBack));
        commit.revive = previous.as_ref().map(|p| p.id);
        let info = |mut i: TemplateInstall, status| {
            i.status = status;
            i.info()
        };
        let result = TemplateResult {
            action: "rollback".into(),
            tenant: tenant.to_string(),
            active: previous.map(|p| info(p, InstallStatus::Active)),
            previous: Some(info(current, InstallStatus::RolledBack)),
            policy: policy.into(),
            policy_version: after,
            suites_registered: registered,
            suites_removed: suites.delete,
            suites_kept: suites.kept,
        };
        Ok(TemplatePlan { commit, result })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suite(name: &str, k: usize) -> Suite {
        serde_json::from_value(json!({ "name": name, "k": k, "conversations": [] })).unwrap()
    }

    fn stored(suites: &[&Suite]) -> HashMap<String, String> {
        suites.iter().map(|s| (s.name.clone(), s.hash())).collect()
    }

    /// The ownership rule: a registered suite is the template's own only while it is, byte
    /// for byte, the leaving install's suite of that name.
    #[test]
    fn a_suite_is_the_templates_own_only_while_it_is_what_the_install_registered() {
        let (a, b, c) = (suite("t.a", 5), suite("t.b", 5), suite("t.c", 5));
        let (a2, a_theirs, c_theirs) = (suite("t.a", 6), suite("t.a", 7), suite("t.c", 7));
        let kept = |name: &str, reason: &str| SuiteKept { name: name.into(), reason: reason.into() };

        // A first install: every name is free.
        let p = plan_suites(&stored(&[]), &[], &[a.clone(), b.clone()], false);
        assert_eq!(
            (p.put.len(), p.conditions.clone(), p.delete.is_empty() && p.kept.is_empty() && p.taken.is_empty()),
            (2, vec![("t.a".into(), None), ("t.b".into(), None)], true)
        );
        // A name the tenant registered itself: the install would write over it.
        assert_eq!(plan_suites(&stored(&[&a_theirs]), &[], std::slice::from_ref(&a), false).taken, ["t.a"]);
        // An upgrade from {a, b} to {a2, c}: a is replaced, b removed, c registered, each
        // under the condition of what is registered now.
        let p = plan_suites(&stored(&[&a, &b]), &[a.clone(), b.clone()], &[a2.clone(), c.clone()], false);
        assert_eq!((p.put.clone(), p.delete.clone()), (vec![a2.clone(), c.clone()], vec!["t.b".to_string()]));
        assert_eq!(p.conditions, [("t.a".to_string(), Some(a.hash())), ("t.c".to_string(), None), ("t.b".to_string(), Some(b.hash()))]);
        // The operator replaced a since: an upgrade that writes a is refused, one that drops
        // a keeps the operator's and says so.
        assert_eq!(plan_suites(&stored(&[&a_theirs, &b]), &[a.clone(), b.clone()], std::slice::from_ref(&a2), false).taken, ["t.a"]);
        let p = plan_suites(&stored(&[&a_theirs, &b]), &[a.clone(), b.clone()], std::slice::from_ref(&b), false);
        assert_eq!((p.delete.is_empty(), p.kept.clone(), p.taken.is_empty()), (true, vec![kept("t.a", "replaced_by_operator")], true));
        // A kept suite is kept as what it is now: a condition of the commit, like a written one.
        assert_eq!(p.conditions, [("t.b".to_string(), Some(b.hash())), ("t.a".to_string(), Some(a_theirs.hash()))]);
        // The operator removed b since: nothing to remove, and no condition on it.
        let p = plan_suites(&stored(&[&a]), &[a.clone(), b.clone()], std::slice::from_ref(&a), false);
        assert!(p.delete.is_empty() && p.kept.is_empty() && p.conditions == [("t.a".to_string(), Some(a.hash()))]);
        // A rollback from {a2, c} to {a, b} is not refused: the operator's a (replaced) and
        // b (registered meanwhile) stay and are reported; c, still the install's, goes.
        let b_theirs = suite("t.b", 7);
        let p = plan_suites(&stored(&[&a_theirs, &b_theirs, &c]), &[a2.clone(), c.clone()], &[a.clone(), b.clone()], true);
        assert_eq!((p.put.is_empty(), p.delete.clone(), p.taken.is_empty()), (true, vec!["t.c".to_string()], true));
        assert_eq!(p.kept, [kept("t.a", "replaced_by_operator"), kept("t.b", "registered_by_operator")]);
        assert_eq!(p.conditions, [("t.a".to_string(), Some(a_theirs.hash())), ("t.b".to_string(), Some(b_theirs.hash())), ("t.c".to_string(), Some(c.hash()))]);
        // And c replaced by the operator is not removed by it either.
        let p = plan_suites(&stored(&[&a2, &c_theirs]), &[a2.clone(), c.clone()], std::slice::from_ref(&a), true);
        assert_eq!((p.put.clone(), p.delete.is_empty(), p.kept.clone()), (vec![a.clone()], true, vec![kept("t.c", "replaced_by_operator")]));
    }
}
