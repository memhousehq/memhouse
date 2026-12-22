// SPDX-License-Identifier: Apache-2.0
//! Governance checks for template packages (roadmap G24). Each runs on a scratch database of
//! the profile under test, with packages made here and signed with keys generated here (no
//! key is read from or written to a file):
//!
//! - `template_signature` (TR-TPL-01, PK-06): a package that was altered after signing, one
//!   signed by a key the server does not trust and an unsigned one are refused on install and
//!   nothing is written; an altered one is refused whatever the operator allows; an unsigned
//!   one installs only on the operator's explicit word, and the audit event says so; a
//!   published version of the registry is never replaced by other content;
//! - `template_install_versioned` (TPL-01, POL-08): install, upgrade and rollback leave the
//!   policy history, the running policy, the suites and the install rows in step, each step
//!   audited under the operator; a package's policy cannot loosen governance; a command is
//!   one transaction (one that is refused, at its checks or at its commit because the tenant
//!   changed meanwhile, leaves every table as it was); a suite is a template's own only
//!   while it is what the install registered (one the tenant registered itself, or
//!   registered again over the template's, is neither replaced nor removed), and a policy
//!   the operator activated itself (the package's exact spec) survives the install's rollback;
//! - `template_tenant_bound` (TPL-01, GOV-02): installing, upgrading or rolling back a
//!   template for one tenant changes nothing for another;
//! - `template_ships_starter_suite` (TPL-08): each of the built-in `support`, `sales` and
//!   `success` packages registers its starter suite at install, as the install's own; the
//!   regression gate replays it at the next policy approval, refuses a policy that degrades
//!   the template's cases and passes one that does not; an upgrade and a rollback replace
//!   it only while it is the template's own.

use crate::gov2_checks::{engine_on, scratched, verdict};
use crate::governance::{check, Check};
use memhouse_core::template_install::{InstallOptions, InstallStatus};
use memhouse_core::template_pkg::{Package, PrivateKey, Registry};
use memhouse_core::Engine;
use memhouse_store_postgres::PgOptions;
use std::collections::BTreeMap;

type Outcome = anyhow::Result<(bool, String, String)>;

/// The tenant of a scratch engine.
const T: &str = "default";
const STRICT: InstallOptions = InstallOptions { allow_unsigned: false, replace: false };
const ALLOWED: InstallOptions = InstallOptions { allow_unsigned: true, replace: false };

pub(crate) async fn run(engine: &Engine) -> Vec<Check> {
    let list: Vec<(&str, &str, &str, Outcome)> = vec![
        (
            "template_signature",
            "TR-TPL-01 / PK-06 (G24)",
            "A template package altered after signing, signed by a key the server does not trust, or unsigned is refused on install with nothing written (no install, no policy version, no suite); an altered one is refused whatever the operator allows; an unsigned one installs only with the explicit flag, audited as such; a published version is never replaced by other content",
            scratched(engine, "tplsig", signature).await,
        ),
        (
            "template_install_versioned",
            "TPL-01 / POL-08 (G24)",
            "Install, upgrade and rollback of a template each leave the policy history, the running policy, the registered suites and the install rows in step, each audited under the operator who ran it; a package's policy cannot loosen governance; a command is one transaction, and one that is refused leaves every table as it was; a suite the tenant registered itself, or registered again over a template's, is neither replaced nor removed by a template command, and a policy the operator activated itself is not taken back by a rollback",
            scratched(engine, "tplver", versioned).await,
        ),
        (
            "template_tenant_bound",
            "TPL-01 / GOV-02 (G24)",
            "Installing, upgrading or rolling back a template for one tenant changes no install, policy, suite or guidance of another tenant",
            scratched(engine, "tplten", tenant_bound).await,
        ),
        (
            "template_ships_starter_suite",
            "TPL-08 / QUAL-05 (G24)",
            "Installing the built-in support, sales or success template registers its starter suite as the install's own (the generated conversations and the template's cases, byte for byte what the package holds); at the next policy approval the regression gate replays it, refuses a policy that degrades the template's cases (corrections that no longer replace a deal stage, a plan or a renewal date; for support, commitments no longer held) and approves one that does not; an upgrade replaces the suite and a rollback brings it back, and one the tenant registered over it is neither replaced nor removed",
            scratched(engine, "tplstart", ships_starter_suite).await,
        ),
    ];
    list.into_iter()
        .map(|(id, req, title, result)| match result {
            Ok((passed, value, detail)) => check(id, req, title, passed, value, "all", detail),
            Err(e) => crate::governance::errored(id, req, title, "all", e),
        })
        .collect()
}

fn suite(name: &str) -> String {
    format!(
        "name: {name}\nconversations:\n  - id: c1\n    sessions:\n      - turns:\n          - {{ say: \"The customer's {name} tier is called Falcon\", expect: commit, key: {name} }}\n        ask:\n          - {{ q: \"What is the customer's {name} tier called?\", key: {name} }}\n"
    )
}

/// A package `name@version` with an optional policy and the named suites, signed by `key`.
fn package(name: &str, version: &str, policy: Option<&str>, suites: &[&str], key: Option<&PrivateKey>) -> anyhow::Result<Package> {
    let manifest = format!(
        "name: {name}\nversion: {version}\ntitle: Governed desk\nsubject_hint: \"customer:<id>\"\ndefault_subject: \"customer:unknown\"\nredact: [secret]\ntags: [issue]\n"
    );
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    files.insert("template.yaml".into(), manifest.into_bytes());
    files.insert("guidance.md".into(), format!("Guidance of {name} {version}.\n").into_bytes());
    if let Some(p) = policy {
        files.insert("policy.yaml".into(), p.as_bytes().to_vec());
    }
    for s in suites {
        files.insert(format!("suites/{s}.yaml"), suite(s).into_bytes());
    }
    let mut p = Package::from_files(files)?;
    if let Some(key) = key {
        p.signature = Some(key.sign(&p));
    }
    Ok(p)
}

fn recency(weight: &str) -> String {
    format!("ranking:\n  recency_weight: {weight}\n")
}

/// What a tenant has of templates, as one comparable value: installs, policy, suites.
#[derive(Debug, Clone, PartialEq)]
struct State {
    installs: Vec<(String, InstallStatus)>,
    active: Option<String>,
    guidance: Option<String>,
    specs: usize,
    active_policy: Option<u32>,
    activations: usize,
    running: String,
    recency: f32,
    suites: Vec<String>,
    /// The content of each registered suite.
    hashes: Vec<String>,
    /// The tenant's audit events, but those of a refusal (the one thing a refused command writes).
    events: usize,
}

async fn state(e: &Engine, tenant: &str) -> anyhow::Result<State> {
    let mut installs: Vec<_> = e.store.template_installs(tenant, 1000).await?;
    installs.reverse();
    let active = e.template_active(tenant).await?;
    // Read from the store now, not from this engine's cache of a moment ago.
    e.policies.invalidate(tenant);
    let running = e.policy_for(tenant).await?;
    let suites = e.store.eval_suites(tenant).await?;
    Ok(State {
        installs: installs.iter().map(|i| (i.label(), i.status)).collect(),
        active: active.as_ref().map(|a| a.label()),
        guidance: active.map(|a| a.guidance),
        specs: e.policy_source.specs(tenant).await?.len(),
        active_policy: e.policy_source.active(tenant).await?.map(|r| r.version),
        activations: e.policy_source.history(tenant, 1000).await?.len(),
        running: running.version.clone(),
        recency: running.policy.ranking.recency_weight,
        suites: suites.iter().map(|s| s.name.clone()).collect(),
        hashes: suites.into_iter().map(|s| s.hash).collect(),
        events: e.store.audit_log(tenant, 100_000).await?.into_iter().filter(|a| a.action != "template.refuse").count(),
    })
}

/// The audit events of an action for a tenant, oldest first: `(actor, detail)`.
async fn events(e: &Engine, tenant: &str, action: &str) -> anyhow::Result<Vec<(String, serde_json::Value)>> {
    let mut all: Vec<_> = e.store.audit_log(tenant, 20_000).await?.into_iter().filter(|a| a.action == action).collect();
    all.sort_by_key(|a| a.id);
    Ok(all.into_iter().map(|a| (a.actor, a.detail)).collect())
}

/// The error of a command that must be refused; a problem when it was carried out.
fn refusal<T>(r: anyhow::Result<T>, what: &str, says: &str, problems: &mut Vec<String>) {
    match r {
        Ok(_) => problems.push(format!("{what} was carried out")),
        Err(e) if !format!("{e:#}").contains(says) => problems.push(format!("{what} was refused, but not for the reason expected ({says:?}): {e:#}")),
        Err(_) => {}
    }
}

/// TR-TPL-01 / PK-06: who a package comes from decides whether it is installed.
async fn signature(base: &Engine, url: String) -> Outcome {
    let (key, stranger) = (PrivateKey::generate(), PrivateKey::generate());
    let trusted = key.public().to_string();
    let registry_dir = std::env::temp_dir().join(format!("memhouse-gov-registry-{}", uuid::Uuid::new_v4().simple()));
    let dir = registry_dir.clone();
    let e = engine_on(base, &url, PgOptions::default(), |c| {
        c.templates.trusted_keys = vec![trusted];
        c.templates.registry_dir = dir.display().to_string();
    })
    .await?;
    let mut problems = vec![];
    let before = state(&e, T).await?;
    let policy = recency("0.05");

    let signed = package("govdesk", "1.0.0", Some(&policy), &["tier"], Some(&key))?;
    let unsigned = package("govdesk", "1.0.0", Some(&policy), &["tier"], None)?;
    let foreign = package("govdesk", "1.0.0", Some(&policy), &["tier"], Some(&stranger))?;
    // The trusted key's signature on other content: a stronger recency weight, another
    // guidance (a new version), a suite swapped for another.
    let mut altered = vec![];
    for (what, mut p) in [
        ("an altered policy", package("govdesk", "1.0.0", Some(&recency("0.9")), &["tier"], None)?),
        ("an altered manifest and guidance", package("govdesk", "1.0.1", Some(&policy), &["tier"], None)?),
        ("an altered suite", package("govdesk", "1.0.0", Some(&policy), &["plan"], None)?),
    ] {
        p.signature = signed.signature.clone();
        altered.push((what, p));
    }
    // The digest rewritten to the altered content's, without the key.
    let mut forged = package("govdesk", "1.0.0", Some(&recency("0.9")), &["tier"], None)?;
    forged.signature = signed.signature.clone().map(|mut s| {
        s.digest = forged.digest();
        s
    });
    altered.push(("a forged digest", forged));

    let mut refused = 0;
    for (what, p) in &altered {
        for opts in [STRICT, ALLOWED] {
            refusal(
                e.template_install(T, p, "ops:gov", opts).await,
                &format!("the install of a package with {what} (allow_unsigned: {})", opts.allow_unsigned),
                "does not verify",
                &mut problems,
            );
            refused += 1;
        }
    }
    refusal(e.template_install(T, &unsigned, "ops:gov", STRICT).await, "the install of an unsigned package", "not signed", &mut problems);
    refusal(e.template_install(T, &foreign, "ops:gov", STRICT).await, "the install of a package signed by an untrusted key", "trusted_keys", &mut problems);
    refused += 2;
    let after = state(&e, T).await?;
    if after != before {
        problems.push(format!("refused installs changed the tenant: {before:?} became {after:?}"));
    }
    if !events(&e, T, "template.install").await?.is_empty() || !events(&e, T, "policy.propose").await?.is_empty() || !events(&e, T, "eval.suite_put").await?.is_empty() {
        problems.push("a refused install left a template.install, policy.propose or eval.suite_put event".into());
    }
    let refusals = events(&e, T, "template.refuse").await?;
    if refusals.len() != refused || refusals.iter().any(|(by, d)| by != "ops:gov" || d["template"] != "govdesk" || !d["reason"].is_string()) {
        problems.push(format!("{} refusals were audited under the operator with their reason, of {refused}", refusals.len()));
    }

    // The registry keeps one digest per version, and serves what was published.
    let registry = Registry::new(&registry_dir);
    let published = (|| {
        registry.publish(&signed, &[])?;
        let other = registry.publish(&altered[0].1, &[]);
        let reread = registry.load("govdesk", "1.0.0")?;
        anyhow::Ok((other.is_err(), reread.digest() == signed.digest() && reread.trust(&e.cfg.templates.keys()?).is_ok()))
    })();
    let _ = std::fs::remove_dir_all(&registry_dir);
    match published {
        Ok((true, true)) => {}
        Ok((kept, same)) => {
            problems.push(format!("the registry: other content under a published version refused: {kept}; the published package read back with its signature: {same}"))
        }
        Err(e) => problems.push(format!("the registry could not be used: {e:#}")),
    }

    // On the operator's word the unsigned package installs, and the audit event says so.
    let r = e.template_install(T, &unsigned, "ops:gov", ALLOWED).await?;
    let event = events(&e, T, "template.install").await?;
    if r.active.as_ref().map(|a| a.signer.as_str()) != Some("unsigned")
        || event.len() != 1
        || event[0].0 != "ops:gov"
        || event[0].1["allow_unsigned"] != true
        || event[0].1["signer"] != "unsigned"
    {
        problems.push(format!("an unsigned install with the flag: signer {:?}, audit {event:?}", r.active.map(|a| a.signer)));
    }
    // An untrusted signer needs the same word, and its key id is recorded.
    let foreign2 = package("govdesk", "1.1.0", Some(&policy), &["tier"], Some(&stranger))?;
    refusal(e.template_upgrade(T, &foreign2, "ops:gov", STRICT).await, "the upgrade to a package signed by an untrusted key", "trusted_keys", &mut problems);
    e.template_upgrade(T, &foreign2, "ops:gov", ALLOWED).await?;
    let event = events(&e, T, "template.upgrade").await?;
    if event.len() != 1 || event[0].1["allow_unsigned"] != true || event[0].1["untrusted_key"].as_str() != Some(stranger.public().id().as_str()) {
        problems.push(format!("an upgrade to an untrusted signer's package with the flag: audit {event:?}"));
    }
    // A trusted signature needs no flag, and the install names the key.
    let trusted2 = package("govdesk", "1.2.0", Some(&policy), &["tier"], Some(&key))?;
    let r = e.template_upgrade(T, &trusted2, "ops:gov", STRICT).await?;
    let event = events(&e, T, "template.upgrade").await?;
    if r.active.as_ref().map(|a| a.signer.clone()) != Some(key.public().id())
        || event.last().is_none_or(|(_, d)| d["allow_unsigned"] != false || d["signer"].as_str() != Some(key.public().id().as_str()))
    {
        problems.push(format!("an upgrade to a package with a trusted signature: signer {:?}", r.active.map(|a| a.signer)));
    }
    if e.store.audit_verify().await?.1.is_some() {
        problems.push("the audit chain does not verify".into());
    }
    verdict(
        problems,
        format!("{refused} of {refused} bad packages refused"),
        "altered, forged, untrusted and unsigned packages were refused with nothing written; unsigned and untrusted ones installed only with the flag, audited as such; the registry kept its published version",
    )
}

/// TPL-01 / POL-08: every step of a template's life is a step of the tenant's policy history.
async fn versioned(base: &Engine, url: String) -> Outcome {
    let key = PrivateKey::generate();
    let trusted = key.public().to_string();
    let e = engine_on(base, &url, PgOptions::default(), |c| {
        c.templates.trusted_keys = vec![trusted];
        c.governance.redact = vec!["secret".into(), "card".into()];
        c.eval.gate = true;
    })
    .await?;
    let mut problems = vec![];
    let mut expect = |what: &str, got: &State, installs: &[(&str, InstallStatus)], active: Option<&str>, policy: Option<u32>, recency: f32, suites: &[&str]| {
        let installs: Vec<(String, InstallStatus)> = installs.iter().map(|(l, s)| (l.to_string(), *s)).collect();
        let guidance = active.map(|a| format!("Guidance of {}.", a.replace('@', " ")));
        if got.installs != installs || got.active.as_deref() != active || got.guidance != guidance || got.active_policy != policy || got.recency != recency || got.suites != suites
        {
            problems.push(format!("after {what}: {got:?}"));
        }
    };
    use InstallStatus::*;
    let start = state(&e, T).await?;

    // A package's policy cannot loosen governance: the compiler refuses, nothing is written.
    let loosening = package("govdesk", "1.0.0", Some("redaction:\n  categories: [secret]\n"), &["tier"], Some(&key))?;
    let mut more = vec![];
    refusal(e.template_install(T, &loosening, "ops:ada", STRICT).await, "the install of a package whose policy drops a redaction category", "PR-1", &mut more);
    if state(&e, T).await? != start {
        more.push("the refused install changed the tenant".into());
    }
    let refusal_event = events(&e, T, "template.refuse").await?;
    if refusal_event.len() != 1 || refusal_event[0].1["reason"] != "policy_does_not_compile" {
        more.push(format!("the refusal was audited as {refusal_event:?}"));
    }

    let v1 = package("govdesk", "1.0.0", Some(&recency("0.05")), &["tier"], Some(&key))?;
    let v2 = package("govdesk", "1.10.0", Some(&recency("0.1")), &["tier", "plan"], Some(&key))?;

    let r = e.template_install(T, &v1, "ops:ada", STRICT).await?;
    let s1 = state(&e, T).await?;
    expect("the install", &s1, &[("govdesk@1.0.0", Active)], Some("govdesk@1.0.0"), Some(1), 0.05, &["govdesk.tier"]);
    let spec = e.policy_source.spec(T, 1).await?;
    let named = spec.as_ref().is_some_and(|s| {
        s.name == "template.govdesk-1.0.0"
            && s.proposed_by == "ops:ada"
            && s.approved_by.as_deref() == Some("ops:ada")
            && s.note.as_deref().is_some_and(|n| n.contains(&v1.digest()))
    });
    if !named || r.policy != "activated" || r.policy_version != Some(1) {
        more.push(format!("the install's policy version: {:?}, result {} {:?}", spec.map(|s| (s.name, s.proposed_by, s.approved_by, s.note)), r.policy, r.policy_version));
    }

    // A lower version is not an upgrade; 1.10.0 is higher than 1.0.0 by number.
    refusal(e.template_upgrade(T, &package("govdesk", "0.9.0", None, &[], Some(&key))?, "ops:bo", STRICT).await, "an upgrade to a lower version", "not higher", &mut more);
    let r = e.template_upgrade(T, &v2, "ops:bo", STRICT).await?;
    let s2 = state(&e, T).await?;
    expect("the upgrade", &s2, &[("govdesk@1.0.0", Superseded), ("govdesk@1.10.0", Active)], Some("govdesk@1.10.0"), Some(2), 0.1, &["govdesk.plan", "govdesk.tier"]);
    // The regression gate compared the new policy on the suite the tenant had (QUAL-05).
    let gate = events(&e, T, "policy.gate").await?;
    if gate.len() != 1 || gate[0].0 != "ops:bo" || gate[0].1["passed"] != true || r.policy != "activated" {
        more.push(format!("the upgrade's regression gate: {gate:?}"));
    }

    let r = e.template_rollback(T, "govdesk", "ops:cy").await?;
    let s3 = state(&e, T).await?;
    expect("the rollback", &s3, &[("govdesk@1.0.0", Active), ("govdesk@1.10.0", RolledBack)], Some("govdesk@1.0.0"), Some(1), 0.05, &["govdesk.tier"]);
    if s3.running != s1.running || r.policy != "rolled_back" || r.suites_removed != ["govdesk.plan"] {
        more.push(format!("the rollback runs {} (the install ran {}), policy {}, removed {:?}", s3.running, s1.running, r.policy, r.suites_removed));
    }

    let r = e.template_rollback(T, "govdesk", "ops:cy").await?;
    let s4 = state(&e, T).await?;
    expect("the rollback of the first install", &s4, &[("govdesk@1.0.0", RolledBack), ("govdesk@1.10.0", RolledBack)], None, None, start.recency, &[]);
    if s4.running != start.running || r.active.is_some() {
        more.push(format!("after the last rollback the tenant runs {} (it started with {})", s4.running, start.running));
    }
    refusal(e.template_rollback(T, "govdesk", "ops:cy").await, "a rollback with nothing installed", "not installed", &mut more);

    // The policy history is the four activations, each under who ran the step; no version
    // was lost or rewritten.
    let history: Vec<String> = e.policy_source.history(T, 100).await?.into_iter().rev().map(|a| format!("{} {:?} {}", a.action, a.version, a.by)).collect();
    if history != ["approve Some(1) ops:ada", "approve Some(2) ops:bo", "rollback Some(1) ops:cy", "rollback None ops:cy"] || s4.specs != 2 {
        more.push(format!("the policy history is {history:?} with {} versions", s4.specs));
    }
    // One audit event per step, under the operator, naming the template version.
    let steps = [("template.install", "ops:ada", vec!["1.0.0"]), ("template.upgrade", "ops:bo", vec!["1.10.0"]), ("template.rollback", "ops:cy", vec!["1.10.0", "1.0.0"])];
    for (action, by, versions) in steps {
        let got: Vec<(String, String)> = events(&e, T, action).await?.into_iter().map(|(by, d)| (by, d["version"].as_str().unwrap_or_default().to_string())).collect();
        if got != versions.iter().map(|v| (by.to_string(), v.to_string())).collect::<Vec<_>>() {
            more.push(format!("{action} events: {got:?}"));
        }
    }

    // What the tenant did itself is not a template's to replace or to take back.
    // A suite it registered under the name a package's suite would get: the install is
    // refused before anything is changed, and the suite stays as it is.
    let mut own = v1.suites()[0].clone();
    own.k = 7;
    let mine = e.eval_suite_put(T, &own, "ops:dee").await?.hash;
    let before = state(&e, T).await?;
    refusal(e.template_install(T, &v1, "ops:ada", STRICT).await, "an install over a suite the tenant registered itself", "registered govdesk.tier itself", &mut more);
    let kept = e.store.eval_suites(T).await?.into_iter().find(|s| s.name == "govdesk.tier").map(|s| s.hash);
    let refusals = events(&e, T, "template.refuse").await?;
    if state(&e, T).await? != before || kept.as_deref() != Some(mine.as_str()) || refusals.last().map(|(_, d)| d["reason"].clone()) != Some("suite_collision".into()) {
        more.push(format!("the install over the tenant's own suite changed the tenant, or the suite (now {kept:?}), or was audited as {:?}", refusals.last()));
    }
    e.eval_suite_delete(T, "govdesk.tier", "ops:dee").await?;
    // A policy the operator activated itself, with the very spec the package brings: the
    // install proposes no second version of it, and a rollback of the install leaves it
    // running, as it ran before the install.
    let spec = v1.policy_spec(T)?.ok_or_else(|| anyhow::anyhow!("the package has no policy"))?;
    let theirs = e.policy_propose(T, &spec, "ops:dee", None).await?;
    e.policy_approve(T, theirs.version, "ops:dee").await?;
    let before = state(&e, T).await?;
    let installed = e.template_install(T, &v1, "ops:ada", STRICT).await?;
    let during = state(&e, T).await?;
    let back = e.template_rollback(T, "govdesk", "ops:cy").await?;
    let after = state(&e, T).await?;
    if installed.policy != "reused"
        || during.specs != before.specs
        || during.active_policy != Some(theirs.version)
        || back.policy != "unchanged"
        || after.active_policy != Some(theirs.version)
        || after.activations != before.activations
        || after.running != before.running
        || after.active.is_some()
        || !after.suites.is_empty()
    {
        more.push(format!(
            "a policy the operator activated itself: the install's policy was {} and the rollback's {}; before {before:?}, installed {during:?}, rolled back {after:?}",
            installed.policy, back.policy
        ));
    }

    // One transaction: a command that was prepared before the tenant changed is refused at
    // its commit, and every table is as it was (no install row, no policy version or
    // activation, no suite changed, no audit event). Here the tenant registers a suite
    // under the package's name between the two.
    let plan = e.template_plan(T, &v1, "ops:ada", STRICT, false).await?;
    let mine = e.eval_suite_put(T, &own, "ops:dee").await?.hash;
    let before = state(&e, T).await?;
    refusal(e.template_commit(plan).await, "an install prepared before the tenant registered a suite under its name", "the registered suite govdesk.tier changed", &mut more);
    let after = state(&e, T).await?;
    if after != before || after.hashes != [mine.clone()] {
        more.push(format!("the install refused at its commit changed the tenant: {before:?} became {after:?}"));
    }
    // The same for a policy the operator activates meanwhile: the command's policy was
    // compared with another one than runs now.
    e.eval_suite_delete(T, "govdesk.tier", "ops:dee").await?;
    let plan = e.template_plan(T, &v2, "ops:ada", STRICT, false).await?;
    let other = memhouse_core::policy::parse_spec(&format!("name = \"own\"\n[scope]\ntenant = \"{T}\"\n[ranking]\nrecency_weight = 0.2\n"))?;
    let theirs2 = e.policy_propose(T, &other, "ops:dee", None).await?;
    e.policy_approve(T, theirs2.version, "ops:dee").await?;
    let before = state(&e, T).await?;
    refusal(e.template_commit(plan).await, "an install prepared before the operator activated a policy", "the tenant's active policy version changed", &mut more);
    let after = state(&e, T).await?;
    if after != before || after.active_policy != Some(theirs2.version) {
        more.push(format!("the install refused over the operator's policy changed the tenant: {before:?} became {after:?}"));
    }

    // And for a policy the operator left and activated again: the version number is the
    // one the install was prepared over, by another activation, and what ran in between
    // is not what the install's policy was compared with.
    let plan = e.template_plan(T, &v2, "ops:ada", STRICT, false).await?;
    e.policy_rollback(T, Some(memhouse_core::policy::PolicyTarget::Default), "ops:dee").await?;
    e.policy_rollback(T, Some(memhouse_core::policy::PolicyTarget::Version(theirs2.version)), "ops:dee").await?;
    let before = state(&e, T).await?;
    refusal(
        e.template_commit(plan).await,
        "an install prepared before the operator left its policy and activated it again",
        "the tenant's active policy version changed",
        &mut more,
    );
    if state(&e, T).await? != before || before.active_policy != Some(theirs2.version) {
        more.push(format!("the install refused over a policy that was activated again changed the tenant: {before:?}"));
    }
    // The suites the regression gate replayed are the tenant's suites at the commit: one
    // registered since under a name the package has nothing to do with, changed since, or
    // removed since has not seen the install's policy, or is not what saw it.
    let mut extra = own.clone();
    extra.name = "ops.extra".into();
    let mut gate_set = vec![];
    for step in ["registered", "changed", "removed"] {
        if step != "registered" {
            extra.k = 7;
            e.eval_suite_put(T, &extra, "ops:dee").await?;
        }
        let plan = e.template_plan(T, &v2, "ops:ada", STRICT, false).await?;
        match step {
            "removed" => drop(e.eval_suite_delete(T, "ops.extra", "ops:dee").await?),
            _ => {
                extra.k = 9;
                e.eval_suite_put(T, &extra, "ops:dee").await?;
            }
        }
        let before = state(&e, T).await?;
        refusal(e.template_commit(plan).await, &format!("an install prepared before a suite was {step}"), "the set of the tenant's registered suites changed", &mut gate_set);
        if state(&e, T).await? != before {
            gate_set.push(format!("the install refused over a suite that was {step} changed the tenant"));
        }
        e.eval_suite_delete(T, "ops.extra", "ops:dee").await?;
    }
    more.extend(gate_set);

    // On Postgres, where a tenant erasure removes what is left of a tenant table by table
    // under its own lock: a template commit, and a suite's registration, wait for that
    // lock, so neither lands between two of the erasure's deletes (a suite left behind for
    // an erased tenant). Held here where the erasure's last step holds it.
    if memhouse_server::sqlite_path(&url).is_none() {
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1).connect(&url).await?;
        let wait = std::time::Duration::from_millis(750);
        let plan = e.template_plan(T, &v2, "ops:ada", STRICT, false).await?;
        let before = state(&e, T).await?;
        let mut erasing = pool.begin().await?;
        sqlx::query(memhouse_store_postgres::TENANT_ERASE_LOCK_SQL).bind(T).execute(&mut *erasing).await?;
        // Another tenant's commit does not wait for this tenant's erasure.
        let elsewhere = e.template_plan("tpl-elsewhere", &v2, "ops:ada", STRICT, false).await?;
        match tokio::time::timeout(std::time::Duration::from_secs(30), e.template_commit(elsewhere)).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => more.push(format!("another tenant's template commit failed while this tenant's erasure lock was held: {err:#}")),
            Err(_) => more.push("another tenant's template commit waited for this tenant's erasure lock".into()),
        }
        let commit = tokio::spawn({
            let e = e.clone();
            async move { e.template_commit(plan).await }
        });
        tokio::time::sleep(wait).await;
        let waited = !commit.is_finished() && state(&e, T).await? == before;
        erasing.rollback().await?;
        // Once the erasure's step is over the commit is carried out, whole.
        let done = commit.await?;
        let after = state(&e, T).await?;
        if !waited || done.is_err() || after.active.as_deref() != Some("govdesk@1.10.0") || after.suites != ["govdesk.plan", "govdesk.tier"] {
            more.push(format!("a template commit under the tenant's erasure lock: waited {waited}, then {:?}; the tenant has {after:?}", done.map(|r| r.policy)));
        }
        e.template_rollback(T, "govdesk", "ops:cy").await?;
        let mut erasing = pool.begin().await?;
        sqlx::query(memhouse_store_postgres::TENANT_ERASE_LOCK_SQL).bind(T).execute(&mut *erasing).await?;
        let put = tokio::spawn({
            let (e, extra) = (e.clone(), extra.clone());
            async move { e.eval_suite_put(T, &extra, "ops:dee").await.map(drop) }
        });
        tokio::time::sleep(wait).await;
        let waited = !put.is_finished() && e.store.eval_suites(T).await?.is_empty();
        erasing.rollback().await?;
        let done = put.await?;
        if !waited || done.is_err() || !e.eval_suite_delete(T, "ops.extra", "ops:dee").await? {
            more.push(format!("a suite's registration under the tenant's erasure lock: waited {waited}, then {done:?}"));
        }
        // An install row's policy reference that is no policy version is an error of the
        // read that names the row, not another version (4294967297 is not version 1, and
        // versions start at 1: 0 is none).
        let row: (uuid::Uuid, Option<i64>) =
            sqlx::query_as("SELECT id, policy_prior FROM mh_template_install WHERE tenant = $1 ORDER BY installed_at LIMIT 1").bind(T).fetch_one(&pool).await?;
        for stored in [4294967297_i64, 0] {
            sqlx::query("UPDATE mh_template_install SET policy_prior = $2 WHERE id = $1").bind(row.0).bind(stored).execute(&pool).await?;
            let read = e.store.template_install_get(T, row.0).await;
            sqlx::query("UPDATE mh_template_install SET policy_prior = $2 WHERE id = $1").bind(row.0).bind(row.1).execute(&pool).await?;
            refusal(read, &format!("the read of an install row whose policy reference is {stored}"), &format!("template install {} names policy_prior {stored}", row.0), &mut more);
        }
    }

    // Whose suites: the tenant registers a suite again over the one the template
    // registered. It is the tenant's own from then on: an upgrade to a version without it
    // and a rollback leave it as it is, and say so.
    e.template_install(T, &v1, "ops:ada", STRICT).await?;
    let mine = e.eval_suite_put(T, &own, "ops:dee").await?.hash;
    let v3 = package("govdesk", "3.0.0", None, &["plan"], Some(&key))?;
    let up = e.template_upgrade(T, &v3, "ops:bo", STRICT).await?;
    let tier = |e: Engine| async move { anyhow::Ok(e.store.eval_suites(T).await?.into_iter().find(|s| s.name == "govdesk.tier").map(|s| s.hash)) };
    let after_upgrade = tier(e.clone()).await?;
    let back = e.template_rollback(T, "govdesk", "ops:cy").await?;
    let after_rollback = tier(e.clone()).await?;
    let kept = |r: &memhouse_core::template_install::TemplateResult| r.suites_kept.iter().map(|k| k.name.clone()).collect::<Vec<_>>();
    if after_upgrade.as_deref() != Some(mine.as_str())
        || after_rollback.as_deref() != Some(mine.as_str())
        || kept(&up) != ["govdesk.tier"]
        || kept(&back) != ["govdesk.tier"]
        || !up.suites_removed.is_empty()
        || back.suites_removed != ["govdesk.plan"]
    {
        more.push(format!(
            "a suite the tenant registered again over the template's: after the upgrade {after_upgrade:?}, after the rollback {after_rollback:?} (the tenant's is {mine}); kept {:?} and {:?}, removed {:?} and {:?}",
            kept(&up),
            kept(&back),
            up.suites_removed,
            back.suites_removed
        ));
    }
    if e.store.audit_verify().await?.1.is_some() {
        more.push("the audit chain does not verify".into());
    }
    drop(expect);
    problems.extend(more);
    verdict(
        problems,
        "4 of 4 steps consistent".into(),
        "install, upgrade and two rollbacks kept rows, policy history, running policy and suites in step, each audited under its operator; a loosening policy was refused by the compiler; commands refused at their checks or at their commit left every table as it was, among them one prepared over a policy that was left and activated again and one prepared before a suite was registered, changed or removed (and on Postgres a commit waited for the tenant's erasure lock); a suite the tenant registered itself, or registered again over the template's, was neither replaced nor removed, and a policy the operator activated itself was not taken back",
    )
}

/// TPL-01 / GOV-02: a template is a tenant's own.
async fn tenant_bound(base: &Engine, url: String) -> Outcome {
    let key = PrivateKey::generate();
    let trusted = key.public().to_string();
    let e = engine_on(base, &url, PgOptions::default(), |c| c.templates.trusted_keys = vec![trusted]).await?;
    const OTHER: &str = "globex";
    let mut problems = vec![];
    let v1 = package("govdesk", "1.0.0", Some(&recency("0.05")), &["tier"], Some(&key))?;
    let v2 = package("govdesk", "2.0.0", Some(&recency("0.1")), &["tier", "plan"], Some(&key))?;
    let (other_events, other_before) = (e.store.audit_log(OTHER, 20_000).await?.len(), state(&e, OTHER).await?);
    let mut steps = 0;

    // Every step for the first tenant leaves the other exactly as it was, audit log included.
    e.template_install(T, &v1, "ops:ada", STRICT).await?;
    for step in ["install", "upgrade", "rollback", "rollback of the first install"] {
        match step {
            "upgrade" => drop(e.template_upgrade(T, &v2, "ops:ada", STRICT).await?),
            "rollback" | "rollback of the first install" => drop(e.template_rollback(T, "govdesk", "ops:ada").await?),
            _ => {}
        }
        steps += 1;
        let now = state(&e, OTHER).await?;
        if now != other_before || e.store.audit_log(OTHER, 20_000).await?.len() != other_events {
            problems.push(format!("the {step} for {T} changed {OTHER}: {now:?}"));
        }
    }
    // A command for the other tenant cannot reach the first tenant's template.
    e.template_install(T, &v1, "ops:ada", STRICT).await?;
    refusal(e.template_rollback(OTHER, "govdesk", "ops:eve").await, "a rollback of another tenant's template", "not installed", &mut problems);
    refusal(e.template_upgrade(OTHER, &v2, "ops:eve", STRICT).await, "an upgrade of another tenant's template", "not installed", &mut problems);

    // And the other tenant's own template changes nothing for the first.
    let first = state(&e, T).await?;
    let own = package("frontdesk", "1.0.0", Some(&recency("0.2")), &["tier"], Some(&key))?;
    e.template_install(OTHER, &own, "ops:eve", STRICT).await?;
    let theirs = state(&e, OTHER).await?;
    if theirs.active.as_deref() != Some("frontdesk@1.0.0") || theirs.active_policy != Some(1) || theirs.recency != 0.2 || theirs.suites != ["frontdesk.tier"] {
        problems.push(format!("{OTHER}'s own install: {theirs:?}"));
    }
    e.template_rollback(OTHER, "frontdesk", "ops:eve").await?;
    steps += 2;
    if state(&e, T).await? != first {
        problems.push(format!("{OTHER}'s install and rollback changed {T}"));
    }
    if events(&e, T, "template.install").await?.iter().any(|(by, _)| by == "ops:eve") || events(&e, OTHER, "template.install").await?.iter().any(|(by, _)| by == "ops:ada") {
        problems.push("a tenant's audit log holds another tenant's template event".into());
    }
    verdict(
        problems,
        format!("{steps} of {steps} steps left the other tenant unchanged"),
        "installs, an upgrade and rollbacks for one tenant changed no install, policy version, running policy, suite or audit event of the other",
    )
}

/// A spec made from a package's own policy with one change: the settings a template brings
/// stay, so what the gate compares is that change alone.
fn spec_with(package: &Package, tenant: &str, name: &str, change: impl FnOnce(&mut serde_json::Value)) -> anyhow::Result<memhouse_core::policy::PolicySpec> {
    let spec = package.policy_spec(tenant)?.ok_or_else(|| anyhow::anyhow!("{} has no policy", package.id()))?;
    let mut v = serde_json::to_value(&spec)?;
    v["name"] = name.into();
    change(&mut v);
    Ok(serde_json::from_value(v)?)
}

/// The counts of a starter's replay over the template's own cases: the conversations after
/// the generated ones.
fn case_counts(run: &memhouse_core::eval::EvalRun) -> memhouse_core::eval::EvalCounts {
    let mut sum = memhouse_core::eval::EvalCounts::default();
    for c in run.per_conversation.iter().skip(crate::starter::CONVERSATIONS) {
        sum.add(c);
    }
    sum
}

/// TPL-08: a built-in template ships a starter suite that gates the tenant's policy changes
/// from the install on.
async fn ships_starter_suite(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |c| c.eval.gate = true).await?;
    let mut problems = vec![];
    let (mut replays, mut refused, mut approved) = (0usize, 0usize, 0usize);
    for template in crate::starter::TEMPLATES {
        let tenant = format!("starter-{template}");
        let tenant = tenant.as_str();
        let name = format!("{template}.{}", crate::starter::NAME);
        let builtin = memhouse_core::templates::packages().iter().find(|p| p.name() == template).ok_or_else(|| anyhow::anyhow!("no built-in {template} package"))?;
        let Some(shipped) = builtin.suites().iter().find(|s| s.name == name) else {
            problems.push(format!("the built-in {template} package ships no suite named {name}"));
            continue;
        };
        // What the package holds is what the generator and the cases give (the bench crate's
        // unit test holds the file to it; here it is the suite as the binary carries it).
        let mut expected = crate::starter::suite(template)?;
        expected.name = name.clone();
        if *shipped != expected {
            problems.push(format!("{name} in the binary is not the suite the generator and the cases give"));
        }

        // 1. The install registers it, as the install's own, under the operator's name.
        let installed = e.template_install(tenant, builtin, "ops:ada", STRICT).await?;
        let registered = e.store.eval_suites(tenant).await?;
        let row = e.template_active(tenant).await?;
        if installed.suites_registered != [name.clone()]
            || registered.len() != 1
            || registered[0].name != name
            || registered[0].hash != shipped.hash()
            || registered[0].created_by != "ops:ada"
            || row.as_ref().map(|r| r.suites.iter().map(|s| s.hash()).collect::<Vec<_>>()) != Some(vec![shipped.hash()])
        {
            problems.push(format!(
                "{template}: after the install the registered suites are {:?}",
                registered.iter().map(|s| (&s.name, &s.hash[..12], &s.created_by)).collect::<Vec<_>>()
            ));
        }
        if !events(&e, tenant, "eval.suite_put").await?.iter().any(|(by, d)| by == "ops:ada" && d["suite"] == name.as_str() && d["hash"] == shipped.hash().as_str()) {
            problems.push(format!("{template}: the install wrote no eval.suite_put event for {name}"));
        }
        // No policy was running before, so the install's own approval had nothing to replay.
        if !e.store.eval_runs(tenant, Some(&name), 50).await?.is_empty() {
            problems.push(format!("{template}: the install replayed the suite it brought"));
        }
        let under_template = e.policy_for(tenant).await?.version.clone();

        // 2. A policy that degrades the template's cases is refused by the gate, which
        // replayed the starter under the running policy and under the candidate.
        let breaking = spec_with(builtin, tenant, "ops-keep-everything", |v| v["write_gate"] = serde_json::json!({ "corrections": false }))?;
        let p = e.policy_propose(tenant, &breaking, "ops:ada", Some("keep every statement")).await?;
        match e.policy_approve(tenant, p.version, "ops:bo").await {
            Ok(c) => problems.push(format!("{template}: a policy that stops corrections from replacing what they correct was approved as {}", c.version)),
            Err(err) => {
                refused += 1;
                let text = format!("{err:#}");
                if !text.contains("regression gate failed") || !text.contains(&name) || !text.contains("stale_rate") {
                    problems.push(format!("{template}: the refusal does not name the starter suite and what degraded: {text}"));
                }
            }
        }
        if e.policy_for(tenant).await?.version != under_template {
            problems.push(format!("{template}: the refused policy changed what runs"));
        }
        let runs = e.store.eval_runs(tenant, Some(&name), 50).await?;
        let of = |version: &str| runs.iter().find(|r| r.policy_version == version && r.suite_hash == shipped.hash());
        let reference = of(&under_template);
        let worse = runs.iter().find(|r| r.gate_passed == Some(false));
        match (reference, worse) {
            (Some(reference), Some(worse)) if runs.len() == 2 => {
                let (before, after) = (case_counts(reference), case_counts(worse));
                // The template's own cases are what went stale: the deal stage, the plan, the
                // renewal date and the seats that a correction no longer replaces.
                if before.corrected_questions == 0 || after.stale_returned <= before.stale_returned {
                    problems.push(format!(
                        "{template}: the template's cases did not degrade under the refused policy ({} of {} stale answers before, {} of {} after)",
                        before.stale_returned, before.corrected_questions, after.stale_returned, after.corrected_questions
                    ));
                }
            }
            _ => problems.push(format!("{template}: after a refused approval {} replays of {name} are stored; expected the running policy's and the candidate's", runs.len())),
        }
        replays += runs.len();

        // 3. A policy that changes nothing the suite measures is approved; the running
        // policy's replay is the one already stored.
        let harmless = spec_with(builtin, tenant, "ops-eight-hits", |v| v["ranking"]["default_k"] = 8.into())?;
        let p = e.policy_propose(tenant, &harmless, "ops:ada", None).await?;
        match e.policy_approve(tenant, p.version, "ops:bo").await {
            Ok(_) => approved += 1,
            Err(err) => problems.push(format!("{template}: a policy that only changes the default number of hits was refused: {err:#}")),
        }
        let runs = e.store.eval_runs(tenant, Some(&name), 50).await?;
        let gates = events(&e, tenant, "policy.gate").await?;
        if runs.len() != 3 || gates.len() != 1 || gates[0].1["passed"] != true {
            problems.push(format!("{template}: after the approval {} replays and {} policy.gate events", runs.len(), gates.len()));
        }
        replays += 1;

        // 4. Support only: a policy that stops holding commitments commits the promises of
        // the template's cases, and the gate refuses it for that.
        if template == "support" {
            let unheld = spec_with(builtin, tenant, "ops-no-hold", |v| {
                v["ranking"]["default_k"] = 8.into();
                if let Some(types) = v.get_mut("types").and_then(|t| t.as_object_mut()) {
                    types.remove("commitment");
                }
            })?;
            let p = e.policy_propose(tenant, &unheld, "ops:ada", None).await?;
            match e.policy_approve(tenant, p.version, "ops:bo").await {
                Ok(c) => problems.push(format!("support: a policy that no longer holds commitments was approved as {}", c.version)),
                Err(err) => {
                    refused += 1;
                    let text = format!("{err:#}");
                    if !text.contains("regression gate failed") || !text.contains("contamination_rate") {
                        problems.push(format!("support: the refusal of a policy without the hold does not report the contamination: {text}"));
                    }
                }
            }
            let runs = e.store.eval_runs(tenant, Some(&name), 50).await?;
            let committed: Vec<u64> = runs.iter().filter(|r| r.gate_passed == Some(false)).map(|r| case_counts(r).held_committed).collect();
            let held = runs.iter().filter(|r| r.gate_passed != Some(false)).map(|r| case_counts(r).held_committed).max();
            if held != Some(0) || !committed.iter().any(|n| *n > 0) {
                problems.push(format!("support: promises committed in the cases: {held:?} under the template's hold, {committed:?} under the refused policies"));
            }
            replays += 1;
        }

        // 5. Whose suite it is. An upgrade replaces the template's own suite and a rollback
        // brings it back, byte for byte.
        let next = package(template, "9.0.0", None, &[crate::starter::NAME, "extra"], None)?;
        let theirs = next.suites().iter().find(|s| s.name == name).map(|s| s.hash()).unwrap_or_default();
        e.template_upgrade(tenant, &next, "ops:ada", ALLOWED).await?;
        let now: BTreeMap<String, String> = e.store.eval_suites(tenant).await?.into_iter().map(|s| (s.name, s.hash)).collect();
        if now.get(&name) != Some(&theirs) || !now.contains_key(&format!("{template}.extra")) || now.len() != 2 || theirs == shipped.hash() {
            problems.push(format!("{template}: after an upgrade the suites are {:?}", now.keys().collect::<Vec<_>>()));
        }
        let back = e.template_rollback(tenant, template, "ops:ada").await?;
        let now: BTreeMap<String, String> = e.store.eval_suites(tenant).await?.into_iter().map(|s| (s.name, s.hash)).collect();
        if now.len() != 1 || now.get(&name) != Some(&shipped.hash()) || back.suites_removed != [format!("{template}.extra")] || !back.suites_kept.is_empty() {
            problems.push(format!("{template}: after the rollback the suites are {:?}", now.keys().collect::<Vec<_>>()));
        }
        // One the tenant registered over it is the tenant's own: an upgrade that would
        // replace it is refused and changes nothing, and a rollback leaves it and says so.
        let mut own = shipped.clone();
        own.description = "The tenant's own version.".into();
        e.eval_suite_put(tenant, &own, "ops:eve").await?;
        let before = state(&e, tenant).await?;
        refusal(
            e.template_upgrade(tenant, &next, "ops:ada", ALLOWED).await,
            &format!("{template}: an upgrade over a suite the tenant registered itself"),
            "registered",
            &mut problems,
        );
        if state(&e, tenant).await? != before {
            problems.push(format!("{template}: the refused upgrade changed the tenant"));
        }
        let gone = e.template_rollback(tenant, template, "ops:ada").await?;
        let now: BTreeMap<String, String> = e.store.eval_suites(tenant).await?.into_iter().map(|s| (s.name, s.hash)).collect();
        if now.get(&name) != Some(&own.hash()) || gone.suites_kept.iter().map(|k| k.name.as_str()).collect::<Vec<_>>() != [name.as_str()] || gone.active.is_some() {
            problems.push(format!("{template}: a rollback over the tenant's own suite left {:?} and reported {:?}", now.keys().collect::<Vec<_>>(), gone.suites_kept));
        }
    }
    if e.store.audit_verify().await?.1.is_some() {
        problems.push("the audit chain does not verify".into());
    }
    verdict(
        problems,
        format!("3 of 3 templates; {refused} degrading policies refused, {approved} approved, {replays} replays"),
        "each built-in template registered its starter suite as its own; the gate replayed it at the next approval, refused the policy that degraded the template's cases and approved the one that did not; an upgrade and a rollback replaced only the template's own suite",
    )
}
