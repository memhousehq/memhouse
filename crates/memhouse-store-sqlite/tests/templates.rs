// SPDX-License-Identifier: Apache-2.0
//! Template packages through the engine on the Lite store (G24; TPL-01, TR-TPL-01): install,
//! upgrade and rollback with their policy, suites, rows and audit events; what is refused and
//! that a refusal writes nothing; a command as one transaction (a plan that the tenant has
//! moved on from is a conflict that changes nothing); whose suites a command may touch.
//! Signing keys are generated here, in memory. The same sequence runs on Postgres in the
//! governance suite (`template_checks.rs`).

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::config::Admission;
use memhouse_core::template_install::{InstallOptions, InstallStatus, TemplateInstall};
use memhouse_core::template_pkg::{Package, PrivateKey};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::collections::BTreeMap;
use std::sync::Arc;

const T: &str = "acme";
const DIM: usize = 16;

async fn engine(dir: &std::path::Path, change: impl FnOnce(&mut Config)) -> Engine {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(DIM));
    store.migrate(DIM, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    // No registry of the developer's own is read.
    cfg.templates.registry_dir = dir.join("registry").display().to_string();
    change(&mut cfg);
    Engine::new(Arc::new(store), embedder, None, cfg)
}

fn suite(name: &str, fact: &str) -> String {
    format!(
        "name: {name}\nconversations:\n  - id: c1\n    sessions:\n      - turns:\n          - {{ say: \"The customer's {fact} is the Falcon plan\", expect: commit, key: {fact} }}\n        ask:\n          - {{ q: \"What is the customer's {fact}?\", key: {fact} }}\n"
    )
}

/// A package `name@version` with a recency weight in its policy and the named suites.
fn package(name: &str, version: &str, policy: Option<&str>, suites: &[&str], key: Option<&PrivateKey>) -> Package {
    let manifest =
        format!("name: {name}\nversion: {version}\ntitle: Help desk\nsubject_hint: \"customer:<id>\"\ndefault_subject: \"customer:unknown\"\nredact: [secret]\ntags: [issue]\n");
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    files.insert("template.yaml".into(), manifest.into_bytes());
    files.insert("guidance.md".into(), format!("Guidance of {name} {version}.\n").into_bytes());
    if let Some(p) = policy {
        files.insert("policy.yaml".into(), p.as_bytes().to_vec());
    }
    for s in suites {
        files.insert(format!("suites/{s}.yaml"), suite(s, s).into_bytes());
    }
    let mut p = Package::from_files(files).unwrap();
    if let Some(key) = key {
        p.signature = Some(key.sign(&p));
    }
    p
}

const STRICT: InstallOptions = InstallOptions { allow_unsigned: false, replace: false };

async fn suites(e: &Engine, tenant: &str) -> Vec<String> {
    e.store.eval_suites(tenant).await.unwrap().into_iter().map(|s| s.name).collect()
}

async fn active_policy(e: &Engine, tenant: &str) -> Option<u32> {
    e.policy_source.active(tenant).await.unwrap().map(|r| r.version)
}

async fn audits(e: &Engine, tenant: &str, action: &str) -> Vec<(String, serde_json::Value)> {
    let mut all: Vec<_> = e.store.audit_log(tenant, 10_000).await.unwrap().into_iter().filter(|a| a.action == action).collect();
    all.sort_by_key(|a| a.id);
    all.into_iter().map(|a| (a.actor, a.detail)).collect()
}

async fn rows(e: &Engine, tenant: &str) -> Vec<TemplateInstall> {
    let mut all = e.store.template_installs(tenant, 100).await.unwrap();
    all.reverse();
    all
}

fn says(r: anyhow::Result<impl std::fmt::Debug>, what: &str) -> String {
    let e = format!("{:#}", r.expect_err("the command was not refused"));
    assert!(e.contains(what), "{e}");
    e
}

#[tokio::test]
async fn install_upgrade_and_rollback_keep_policy_suites_and_rows_in_step() {
    let dir = tempfile::tempdir().unwrap();
    let key = PrivateKey::generate();
    let e = engine(dir.path(), |c| c.templates.trusted_keys = vec![key.public().to_string()]).await;
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let v2 = package("helpdesk", "1.10.0", Some("ranking:\n  recency_weight: 0.1\n"), &["basics", "plans"], Some(&key));

    // Install.
    let r = e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();
    assert_eq!((r.action.as_str(), r.policy.as_str(), r.policy_version), ("install", "activated", Some(1)));
    assert_eq!((r.suites_registered.clone(), r.previous.is_none()), (vec!["helpdesk.basics".to_string()], true));
    let installed = e.template_active(T).await.unwrap().unwrap();
    assert_eq!((installed.label().as_str(), installed.signer.as_str(), installed.status), ("helpdesk@1.0.0", key.public().id().as_str(), InstallStatus::Active));
    assert_eq!((installed.digest.clone(), installed.policy_version, installed.guidance.as_str()), (v1.digest(), Some(1), "Guidance of helpdesk 1.0.0."));
    assert_eq!((active_policy(&e, T).await, suites(&e, T).await), (Some(1), vec!["helpdesk.basics".to_string()]));
    assert_eq!(e.policy_for(T).await.unwrap().policy.ranking.recency_weight, 0.05);
    // The policy went through the tenant's versioning under the operator's name, and its
    // name says which template and version it came from.
    let spec = e.policy_source.spec(T, 1).await.unwrap().unwrap();
    assert_eq!((spec.name.as_str(), spec.proposed_by.as_str(), spec.approved_by.as_deref()), ("template.helpdesk-1.0.0", "ops:ada", Some("ops:ada")));
    assert!(spec.note.as_deref().is_some_and(|n| n.contains("helpdesk@1.0.0") && n.contains(&v1.digest())));
    let event = audits(&e, T, "template.install").await;
    assert_eq!(event.len(), 1);
    assert_eq!(
        (event[0].0.as_str(), event[0].1["template"].as_str(), event[0].1["version"].as_str(), event[0].1["allow_unsigned"].as_bool()),
        ("ops:ada", Some("helpdesk"), Some("1.0.0"), Some(false))
    );
    assert_eq!((event[0].1["digest"].as_str(), event[0].1["policy_version"].as_u64()), (Some(v1.digest().as_str()), Some(1)));

    // The same version again, a lower one as an upgrade, and another template without --replace.
    says(e.template_install(T, &v1, "ops:ada", STRICT).await, "already installed");
    says(e.template_install(T, &v2, "ops:ada", STRICT).await, "memhouse template upgrade");
    says(e.template_upgrade(T, &v1, "ops:ada", STRICT).await, "not higher");
    let older = package("helpdesk", "0.9.0", None, &[], Some(&key));
    says(e.template_upgrade(T, &older, "ops:ada", STRICT).await, "not higher");
    let other = package("frontdesk", "1.0.0", None, &["desk"], Some(&key));
    says(e.template_install(T, &other, "ops:ada", STRICT).await, "--replace");
    says(e.template_upgrade(T, &other, "ops:ada", STRICT).await, "not installed");
    assert_eq!((rows(&e, T).await.len(), e.policy_source.specs(T).await.unwrap().len()), (1, 1), "a refused command wrote nothing");

    // Upgrade: 1.10.0 is higher than 1.0.0 (and than 1.9.0) by number.
    let r = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!((r.action.as_str(), r.policy.as_str(), r.policy_version), ("upgrade", "activated", Some(2)));
    assert_eq!(r.previous.as_ref().map(|p| (p.version.as_str(), p.status)), Some(("1.0.0", InstallStatus::Superseded)));
    let all = rows(&e, T).await;
    assert_eq!(all.iter().map(|i| (i.version.as_str(), i.status)).collect::<Vec<_>>(), [("1.0.0", InstallStatus::Superseded), ("1.10.0", InstallStatus::Active)]);
    assert_eq!(all[1].replaces, Some(all[0].id));
    assert_eq!((active_policy(&e, T).await, suites(&e, T).await), (Some(2), vec!["helpdesk.basics".to_string(), "helpdesk.plans".to_string()]));
    assert_eq!(e.policy_for(T).await.unwrap().policy.ranking.recency_weight, 0.1);
    // The regression gate ran against the suite the tenant had (QUAL-05), under the operator.
    assert_eq!(audits(&e, T, "policy.gate").await.iter().map(|(by, d)| (by.as_str(), d["passed"].as_bool())).collect::<Vec<_>>(), [("ops:bo", Some(true))]);
    assert_eq!(audits(&e, T, "template.upgrade").await.iter().map(|(by, d)| (by.clone(), d["version"].clone())).collect::<Vec<_>>(), [("ops:bo".to_string(), "1.10.0".into())]);

    // Rollback: 1.0.0 is active again with its policy and its suites.
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((r.action.as_str(), r.policy.as_str(), r.policy_version), ("rollback", "rolled_back", Some(1)));
    assert_eq!((r.suites_removed.clone(), r.active.as_ref().map(|a| a.version.as_str())), (vec!["helpdesk.plans".to_string()], Some("1.0.0")));
    let all = rows(&e, T).await;
    assert_eq!(all.iter().map(|i| (i.version.as_str(), i.status)).collect::<Vec<_>>(), [("1.0.0", InstallStatus::Active), ("1.10.0", InstallStatus::RolledBack)]);
    assert_eq!((active_policy(&e, T).await, suites(&e, T).await), (Some(1), vec!["helpdesk.basics".to_string()]));
    assert_eq!(e.template_active(T).await.unwrap().unwrap().guidance, "Guidance of helpdesk 1.0.0.");
    let history =
        |e: Engine| async move { e.policy_source.history(T, 10).await.unwrap().into_iter().map(|a| format!("{} {:?} {}", a.action, a.version, a.by)).collect::<Vec<_>>() };
    assert_eq!(history(e.clone()).await, ["rollback Some(1) ops:cy", "approve Some(2) ops:bo", "approve Some(1) ops:ada"]);

    // Rollback of the first install: no template, the default policy, no suite of the template.
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((r.active.is_none(), r.policy.as_str(), r.policy_version), (true, "rolled_back", None));
    assert!(e.template_active(T).await.unwrap().is_none() && suites(&e, T).await.is_empty() && active_policy(&e, T).await.is_none());
    // The default policy, not the rolled-back version 1.10.0's (which was "the one before").
    assert_eq!(history(e.clone()).await[0], "rollback None ops:cy");
    assert_eq!(e.policy_for(T).await.unwrap().policy.ranking.recency_weight, 0.0);
    assert_eq!(rows(&e, T).await.iter().map(|i| i.status).collect::<Vec<_>>(), [InstallStatus::RolledBack, InstallStatus::RolledBack]);
    assert_eq!(
        audits(&e, T, "template.rollback").await.iter().map(|(by, d)| (by.as_str(), d["version"].as_str().unwrap().to_string(), d["to"].is_null())).collect::<Vec<_>>(),
        [("ops:cy", "1.10.0".to_string(), false), ("ops:cy", "1.0.0".to_string(), true)]
    );
    says(e.template_rollback(T, "helpdesk", "ops:cy").await, "not installed");
    // The audit chain holds over all of it.
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
    // And the template can be installed again from nothing.
    let r = e.template_install(T, &v2, "ops:ada", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.previous.is_none(), r.active.as_ref().and_then(|a| a.replaces)), ("activated", true, None));
}

#[tokio::test]
async fn a_package_is_installed_only_on_a_trusted_signature_or_the_operators_word() {
    let dir = tempfile::tempdir().unwrap();
    let (key, stranger) = (PrivateKey::generate(), PrivateKey::generate());
    let e = engine(dir.path(), |c| c.templates.trusted_keys = vec![key.public().to_string()]).await;
    let nothing_written = |e: Engine| async move {
        assert!(rows(&e, T).await.is_empty() && e.policy_source.specs(T).await.unwrap().is_empty() && suites(&e, T).await.is_empty());
        assert!(audits(&e, T, "template.install").await.is_empty() && audits(&e, T, "policy.propose").await.is_empty());
    };
    let policy = Some("ranking:\n  recency_weight: 0.05\n");

    // Unsigned, and signed by a key this server does not trust.
    let unsigned = package("helpdesk", "1.0.0", policy, &["basics"], None);
    says(e.template_install(T, &unsigned, "ops:ada", STRICT).await, "not signed");
    let foreign = package("helpdesk", "1.0.0", policy, &["basics"], Some(&stranger));
    let msg = says(e.template_install(T, &foreign, "ops:ada", STRICT).await, "not one of [templates] trusted_keys");
    assert!(msg.contains(&stranger.public().id()));
    // Changed after signing: refused whatever the operator allows.
    let mut altered = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.9\n"), &["basics"], None);
    altered.signature = package("helpdesk", "1.0.0", policy, &["basics"], Some(&key)).signature;
    for opts in [STRICT, InstallOptions { allow_unsigned: true, replace: true }] {
        says(e.template_install(T, &altered, "ops:ada", opts).await, "does not verify");
    }
    nothing_written(e.clone()).await;
    let refusals: Vec<String> = audits(&e, T, "template.refuse").await.into_iter().map(|(by, d)| format!("{by} {}", d["reason"].as_str().unwrap())).collect();
    assert_eq!(refusals, ["ops:ada unsigned", "ops:ada untrusted_key", "ops:ada signature", "ops:ada signature"]);

    // A policy that would loosen governance: refused by the compiler, nothing written.
    std::fs::create_dir_all(dir.path().join("strict")).unwrap();
    let strict = engine(&dir.path().join("strict"), |c| {
        c.access.admission = Admission::Review;
        c.templates.trusted_keys = vec![key.public().to_string()];
    })
    .await;
    let loosening = package("helpdesk", "1.0.0", Some("write_gate:\n  admission: auto\n"), &["basics"], Some(&key));
    says(strict.template_install(T, &loosening, "ops:ada", STRICT).await, "PR-1");
    nothing_written(strict.clone()).await;
    assert_eq!(audits(&strict, T, "template.refuse").await[0].1["reason"], "policy_does_not_compile");

    // A package for a later MemHouse.
    let mut later = BTreeMap::new();
    later.insert(
        "template.yaml".to_string(),
        b"name: later\nversion: 1.0.0\ntitle: Later\nrequires_memhouse: 99.0.0\nsubject_hint: \"user:<id>\"\ndefault_subject: \"user:x\"\nredact: [secret]\n".to_vec(),
    );
    later.insert("guidance.md".to_string(), b"Later.\n".to_vec());
    let mut later = Package::from_files(later).unwrap();
    later.signature = Some(key.sign(&later));
    says(e.template_install(T, &later, "ops:ada", STRICT).await, "requires MemHouse 99.0.0");
    nothing_written(e.clone()).await;

    // With the operator's word the unsigned package installs, and the audit event says so.
    let r = e.template_install(T, &unsigned, "ops:ada", InstallOptions { allow_unsigned: true, replace: false }).await.unwrap();
    assert_eq!(r.active.as_ref().map(|a| a.signer.as_str()), Some("unsigned"));
    let event = &audits(&e, T, "template.install").await[0];
    assert_eq!(
        (event.0.as_str(), event.1["signer"].as_str(), event.1["allow_unsigned"].as_bool(), event.1["untrusted_key"].is_null()),
        ("ops:ada", Some("unsigned"), Some(true), true)
    );
    // The foreign-signed one, as an upgrade under the same word: the key's id is recorded.
    let foreign2 = package("helpdesk", "1.1.0", policy, &["basics"], Some(&stranger));
    says(e.template_upgrade(T, &foreign2, "ops:ada", STRICT).await, "not one of [templates] trusted_keys");
    e.template_upgrade(T, &foreign2, "ops:ada", InstallOptions { allow_unsigned: true, replace: false }).await.unwrap();
    let event = &audits(&e, T, "template.upgrade").await[0];
    assert_eq!(
        (event.1["signer"].as_str(), event.1["allow_unsigned"].as_bool(), event.1["untrusted_key"].as_str()),
        (Some("unsigned"), Some(true), Some(stranger.public().id().as_str()))
    );
    // The same policy text in both versions is still a policy version of its own: a spec is
    // named after the template version it came from, so the history says which ran when.
    assert_eq!((e.policy_source.specs(T).await.unwrap().len(), active_policy(&e, T).await), (2, Some(2)));
    // A command needs a name to be audited under.
    says(e.template_rollback(T, "helpdesk", "  ").await, "needs the name");
}

#[tokio::test]
async fn built_ins_tenants_replacement_and_a_command_run_twice() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), |_| {}).await;

    // A built-in package needs no signature and no flag.
    let support = memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap();
    let r = e.template_install(T, &support, "ops:ada", STRICT).await.unwrap();
    assert_eq!(r.active.as_ref().map(|a| (a.signer.as_str(), a.version.as_str(), a.policy_version)), Some(("builtin", "2.1.0", Some(1))));
    assert_eq!(e.policy_for(T).await.unwrap().policy.ranking.recency_weight, 0.05);
    // It brought its starter suite (TPL-08), registered under the operator's name.
    assert_eq!((r.suites_registered.clone(), suites(&e, T).await), (vec!["support.starter".to_string()], vec!["support.starter".to_string()]));
    // The installed template's guidance is the built-in one's.
    let installed = e.template_active(T).await.unwrap().unwrap().template();
    assert_eq!(&installed, memhouse_core::templates::find("support").unwrap());

    // Another tenant has nothing of it.
    assert!(e.template_active("globex").await.unwrap().is_none() && rows(&e, "globex").await.is_empty());
    assert!(active_policy(&e, "globex").await.is_none() && e.policy_source.specs("globex").await.unwrap().is_empty() && suites(&e, "globex").await.is_empty());
    assert_eq!(e.policy_for("globex").await.unwrap().policy.ranking.recency_weight, 0.0);
    says(e.template_rollback("globex", "support", "ops:ada").await, "not installed");
    // And installs its own, which changes nothing for the first.
    let personal = memhouse_core::template_install::resolve(&e.cfg, "personal", Some("1.0.0")).unwrap();
    let r = e.template_install("globex", &personal, "ops:eve", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version), ("unchanged", None), "the personal template has no policy");
    assert_eq!(e.template_active(T).await.unwrap().map(|i| i.name), Some("support".to_string()));
    assert!(audits(&e, T, "template.install").await.len() == 1 && audits(&e, "globex", "template.install").await.len() == 1);

    // Another template in its place, only with --replace; its rollback brings the first back.
    let sales = memhouse_core::template_install::resolve(&e.cfg, "sales", None).unwrap();
    says(e.template_install(T, &sales, "ops:ada", STRICT).await, "one template at a time");
    let replace = InstallOptions { allow_unsigned: false, replace: true };
    // The starter suite of the template that goes is removed by the command and does not
    // gate it: the sales policy does not hold commitments, which the support starter
    // expects, and that expectation goes with the support template.
    let r = e.template_install(T, &sales, "ops:ada", replace).await.unwrap();
    assert_eq!((r.previous.as_ref().map(|p| p.name.as_str()), r.policy_version), (Some("support"), Some(2)));
    assert_eq!(
        (r.suites_registered.clone(), r.suites_removed.clone(), suites(&e, T).await),
        (vec!["sales.starter".to_string()], vec!["support.starter".to_string()], vec!["sales.starter".to_string()])
    );
    says(e.template_rollback(T, "support", "ops:ada").await, "sales@2.0.0 is");
    // A rollback is the way back and is not gated: the support template with its suite again.
    let r = e.template_rollback(T, "sales", "ops:ada").await.unwrap();
    assert_eq!((r.active.as_ref().map(|a| a.name.as_str()), r.policy.as_str(), r.policy_version), (Some("support"), "rolled_back", Some(1)));
    assert_eq!((r.suites_removed.clone(), suites(&e, T).await), (vec!["sales.starter".to_string()], vec!["support.starter".to_string()]));

    // A policy the operator activated since is not the template's to take back.
    // (The operator's policy keeps what the template set and changes the recency bonus: with
    // the support template's starter suite registered, one that dropped the hold on
    // commitments would be refused by the regression gate, as the replacement above was.)
    let mut own = serde_json::to_value(support.policy_spec(T).unwrap().unwrap()).unwrap();
    own["name"] = "own".into();
    own["ranking"]["recency_weight"] = 0.2.into();
    let own: memhouse_core::policy::PolicySpec = serde_json::from_value(own).unwrap();
    let rec = e.policy_propose(T, &own, "ops:ada", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:ada").await.unwrap();
    let r = e.template_rollback(T, "support", "ops:ada").await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version, r.active.is_none()), ("kept", Some(rec.version), true));

    // The operator activated the package's exact policy itself, before any install: the
    // install proposes no second version, and that policy is not the install's to take
    // back. A rollback of the install leaves it active, as it was before the install.
    let before = e.policy_source.specs(T).await.unwrap().len();
    let spec = sales.policy_spec(T).unwrap().unwrap();
    let rec = e.policy_propose(T, &spec, "ops:ada", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:ada").await.unwrap();
    assert!(e.template_active(T).await.unwrap().is_none());
    let activations = e.policy_source.history(T, 100).await.unwrap().len();
    let r = e.template_install(T, &sales, "ops:ada", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version), ("reused", Some(rec.version)));
    assert_eq!(e.policy_source.specs(T).await.unwrap().len(), before + 1);
    let installed = e.template_active(T).await.unwrap().unwrap();
    assert_eq!((installed.policy_version, installed.policy_prior), (Some(rec.version), Some(rec.version)), "what ran before the install is that same version");
    let r = e.template_rollback(T, "sales", "ops:ada").await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version, r.active.is_none()), ("unchanged", Some(rec.version), true));
    assert_eq!(
        (active_policy(&e, T).await, e.policy_source.history(T, 100).await.unwrap().len()),
        (Some(rec.version), activations),
        "the operator's policy still runs, and nothing was activated"
    );
    e.template_install(T, &sales, "ops:ada", STRICT).await.unwrap();

    // What can be installed: the five built-in packages, each trusted; and the registry's.
    let key = PrivateKey::generate();
    let registry = memhouse_core::template_pkg::Registry::new(e.cfg.templates.registry());
    registry.publish(&package("helpdesk", "2.0.0", None, &["basics"], Some(&key)), &[]).unwrap();
    registry.publish(&package("support", "2.5.0", None, &[], None), &[]).unwrap();
    let list = e.template_list(T).await.unwrap();
    assert_eq!(list.active.as_ref().map(|a| a.name.as_str()), Some("sales"));
    assert_eq!(list.available.iter().filter(|a| a.source == "builtin" && a.trusted && a.signer == "builtin").count(), 5);
    let helpdesk = list.available.iter().find(|a| a.name == "helpdesk").unwrap();
    assert_eq!((helpdesk.source.as_str(), helpdesk.trusted, helpdesk.signer.clone()), ("registry", false, format!("untrusted:{}", key.public().id())));
    // The highest version of a name wins, wherever it is; a version can be asked for.
    assert_eq!(memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap().manifest.version, "2.5.0");
    assert!(memhouse_core::template_install::resolve(&e.cfg, "support", Some("2.1.0")).unwrap().is_builtin());
    says(memhouse_core::template_install::resolve(&e.cfg, "support", Some("3.0.0")), "not found");
    says(memhouse_core::template_install::resolve(&e.cfg, "../support", None), "not a template name");
}

/// Everything a template command can change for a tenant, as one comparable value: the
/// install rows, the active policy version, the policy versions and activations, the
/// registered suites with their content, and the audit events (but those of a refusal,
/// which is the one thing a refused command writes).
#[derive(Debug, Clone, PartialEq)]
struct Whole {
    rows: Vec<(String, InstallStatus)>,
    policy: Option<u32>,
    specs: usize,
    activations: usize,
    suites: Vec<(String, String)>,
    events: usize,
}

async fn state(e: &Engine, tenant: &str) -> Whole {
    Whole {
        rows: rows(e, tenant).await.iter().map(|i| (i.label(), i.status)).collect(),
        policy: active_policy(e, tenant).await,
        specs: e.policy_source.specs(tenant).await.unwrap().len(),
        activations: e.policy_source.history(tenant, 1000).await.unwrap().len(),
        suites: e.store.eval_suites(tenant).await.unwrap().into_iter().map(|s| (s.name, s.hash)).collect(),
        events: e.store.audit_log(tenant, 100_000).await.unwrap().into_iter().filter(|a| a.action != "template.refuse").count(),
    }
}

const REPLACE: InstallOptions = InstallOptions { allow_unsigned: false, replace: true };

async fn keyed(dir: &std::path::Path) -> (Engine, PrivateKey) {
    let key = PrivateKey::generate();
    let trusted = key.public().to_string();
    (engine(dir, |c| c.templates.trusted_keys = vec![trusted]).await, key)
}

fn names(w: &Whole) -> Vec<&str> {
    w.suites.iter().map(|(n, _)| n.as_str()).collect()
}

/// Findings: of two commands prepared at once, the first is carried out and the second is
/// refused, having written nothing: no policy version, no suite, no row, no audit event.
/// (The plan, then the commit: the interleaving is fixed, not raced.)
#[tokio::test]
async fn of_two_commands_at_once_the_second_is_refused_and_has_written_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let helpdesk = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let helpdesk2 = package("helpdesk", "2.0.0", Some("ranking:\n  recency_weight: 0.1\n"), &["basics", "plans"], Some(&key));
    let frontdesk = package("frontdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.3\n"), &["desk"], Some(&key));

    // Two installs prepared for a tenant with no template. A prepared command has written
    // nothing: there is no install that is under way.
    let empty = state(&e, T).await;
    let a = e.template_plan(T, &helpdesk, "ops:ada", STRICT, false).await.unwrap();
    let b = e.template_plan(T, &frontdesk, "ops:bo", STRICT, false).await.unwrap();
    assert_eq!(state(&e, T).await, empty, "a plan wrote something");
    assert!(e.template_list(T).await.unwrap().installs.is_empty());
    e.template_commit(a).await.unwrap();
    let whole = state(&e, T).await;
    assert_eq!((whole.rows.clone(), whole.policy, names(&whole)), (vec![("helpdesk@1.0.0".to_string(), InstallStatus::Active)], Some(1), vec!["helpdesk.basics"]));
    says(e.template_commit(b).await, "the tenant's active template install changed");
    assert_eq!(state(&e, T).await, whole, "the refused install left a policy, a suite, a row or an audit event");
    // Run again, it is refused for what the tenant has now.
    says(e.template_install(T, &frontdesk, "ops:bo", STRICT).await, "--replace");

    // Two upgrades of the same install, prepared from the same state.
    let v3 = package("helpdesk", "3.0.0", Some("ranking:\n  recency_weight: 0.2\n"), &["basics"], Some(&key));
    let a = e.template_plan(T, &helpdesk2, "ops:ada", STRICT, true).await.unwrap();
    let b = e.template_plan(T, &v3, "ops:bo", STRICT, true).await.unwrap();
    e.template_commit(a).await.unwrap();
    let whole = state(&e, T).await;
    assert_eq!((whole.policy, whole.specs, names(&whole)), (Some(2), 2, vec!["helpdesk.basics", "helpdesk.plans"]));
    says(e.template_commit(b).await, "changed while the template command was prepared");
    assert_eq!(state(&e, T).await, whole);

    // A rollback and an upgrade prepared together, either way round.
    let back = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    let up = e.template_plan(T, &v3, "ops:bo", STRICT, true).await.unwrap();
    e.template_commit(up).await.unwrap();
    let whole = state(&e, T).await;
    says(e.template_commit(back).await, "the tenant's active template install changed");
    assert_eq!(state(&e, T).await, whole, "the refused rollback activated a policy, changed a suite or a row, or left an audit event");
    let up = e.template_plan(T, &package("helpdesk", "4.0.0", None, &[], Some(&key)), "ops:bo", STRICT, true).await.unwrap();
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((r.active.as_ref().map(|a| a.version.as_str()), r.policy.as_str()), (Some("2.0.0"), "rolled_back"));
    let whole = state(&e, T).await;
    says(e.template_commit(up).await, "the tenant's active template install changed");
    assert_eq!(state(&e, T).await, whole);
    // Every row is in one of the three states, and the audit chain holds.
    assert!(rows(&e, T).await.iter().all(|i| matches!(i.status, InstallStatus::Active | InstallStatus::Superseded | InstallStatus::RolledBack)));
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// Findings: what an operator does between a command's plan and its commit is seen by the
/// commit, in its transaction: a suite registered or replaced with `eval add`, and a policy
/// activated, each refuse the command, and what the operator did stays as it is.
#[tokio::test]
async fn an_operators_change_between_plan_and_commit_refuses_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics", "plans"], Some(&key));
    let v2 = package("helpdesk", "2.0.0", Some("ranking:\n  recency_weight: 0.1\n"), &["basics"], Some(&key));
    let mut own = v1.suites()[0].clone();
    own.k = 7;
    let hash_of = |e: Engine, name: &'static str| async move { e.store.eval_suites(T).await.unwrap().into_iter().find(|s| s.name == name).map(|s| s.hash) };

    // The name was free when the install was prepared, and the operator registered a suite
    // under it before the commit: the install does not write over it.
    let plan = e.template_plan(T, &v1, "ops:ada", STRICT, false).await.unwrap();
    let mine = e.eval_suite_put(T, &own, "ops:dee").await.unwrap().hash;
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the registered suite helpdesk.basics changed");
    assert_eq!(state(&e, T).await, before);
    assert_eq!(hash_of(e.clone(), "helpdesk.basics").await, Some(mine.clone()), "the operator's suite was replaced");
    e.eval_suite_delete(T, "helpdesk.basics", "ops:dee").await.unwrap();
    e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();

    // The template's own suite, replaced by the operator after an upgrade was prepared: the
    // upgrade would have replaced what it read, which is no longer there.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    e.eval_suite_put(T, &own, "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the registered suite helpdesk.basics changed");
    assert_eq!(state(&e, T).await, before);
    assert_eq!(hash_of(e.clone(), "helpdesk.basics").await, Some(mine.clone()));
    // The same for a suite the upgrade would remove, and for a rollback.
    e.eval_suite_put(T, &v1.suites()[0], "ops:ada").await.unwrap();
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let mut plans = v1.suites()[1].clone();
    plans.k = 9;
    let mine = e.eval_suite_put(T, &plans, "ops:dee").await.unwrap().hash;
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the registered suite helpdesk.plans changed");
    assert_eq!(state(&e, T).await, before);
    e.eval_suite_put(T, &v1.suites()[1], "ops:ada").await.unwrap();
    let plan = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    let mine_again = e.eval_suite_put(T, &plans, "ops:dee").await.unwrap().hash;
    assert_eq!(mine, mine_again);
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the registered suite helpdesk.plans changed");
    assert_eq!(state(&e, T).await, before);
    assert_eq!(hash_of(e.clone(), "helpdesk.plans").await, Some(mine));
    e.eval_suite_put(T, &v1.suites()[1], "ops:ada").await.unwrap();

    // The operator activates a policy of its own after the upgrade was prepared: the
    // upgrade's policy was compared with another one than runs now, and is not activated
    // over the operator's.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let spec = memhouse_core::policy::parse_spec(&format!("name = \"own\"\n[scope]\ntenant = \"{T}\"\n[ranking]\nrecency_weight = 0.2\n")).unwrap();
    let rec = e.policy_propose(T, &spec, "ops:dee", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the tenant's active policy version changed");
    assert_eq!(state(&e, T).await, before);
    assert_eq!((active_policy(&e, T).await, e.policy_for(T).await.unwrap().policy.ranking.recency_weight), (Some(rec.version), 0.2));
    // A version the operator only proposed took the number the plan compiled its policy
    // under: refused as well, and the proposal stays a proposal.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let rec = e.policy_propose(T, &spec, "ops:dee", None).await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the tenant's policy versions changed");
    assert_eq!(state(&e, T).await, before);
    assert_eq!(e.policy_source.spec(T, rec.version).await.unwrap().map(|s| s.status.as_str().to_string()), Some("proposed".to_string()));
    // A rollback prepared before the operator's activation does not take the operator's back.
    let plan = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    let rec = e.policy_propose(T, &spec, "ops:dee", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the tenant's active policy version changed");
    assert_eq!(state(&e, T).await, before);
    // Prepared again, each command is carried out on what the tenant has now.
    let r = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.suites_removed.clone()), ("activated", vec!["helpdesk.plans".to_string()]));
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// An install the regression gate refuses has written nothing: the gate runs before the
/// commit, and there is no claim to take back.
#[tokio::test]
async fn an_install_the_regression_gate_refuses_leaves_the_tenant_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let key = PrivateKey::generate();
    let e = engine(dir.path(), |c| {
        c.templates.trusted_keys = vec![key.public().to_string()];
        c.eval.gate = true;
    })
    .await;
    // A suite in which each customer's address is corrected, and asked for afterwards.
    let corrections: String = ["Lisbon Dublin", "Porto Lyon", "Berlin Ghent", "Vienna Split"]
        .iter()
        .enumerate()
        .map(|(i, cities)| {
            let (old, new) = cities.split_once(' ').unwrap();
            format!(
                "  - id: c{i}\n    sessions:\n      - turns:\n          - {{ say: \"Member0{i} keeps a registered home address in the city of {old} with the family.\", expect: commit, key: city }}\n        ask:\n          - {{ q: \"In which city is the registered home address of Member0{i}?\", key: city }}\n      - turns:\n          - {{ say: \"Correction: Member0{i} keeps a registered home address in the city of {new} with the family now.\", expect: commit, key: city }}\n        ask:\n          - {{ q: \"In which city is the registered home address of Member0{i}?\", key: city }}\n"
            )
        })
        .collect();
    let with = |version: &str, policy: &str| {
        let manifest = format!("name: helpdesk\nversion: {version}\ntitle: Help desk\nsubject_hint: \"customer:<id>\"\ndefault_subject: \"customer:unknown\"\nredact: [secret]\n");
        let files = [
            ("template.yaml".to_string(), manifest.into_bytes()),
            ("guidance.md".to_string(), b"Guidance.\n".to_vec()),
            ("policy.yaml".to_string(), policy.as_bytes().to_vec()),
            ("suites/basics.yaml".to_string(), format!("name: basics\nconversations:\n{corrections}").into_bytes()),
        ];
        let mut p = Package::from_files(files.into_iter().collect()).unwrap();
        p.signature = Some(key.sign(&p));
        p
    };
    let v1 = with("1.0.0", "ranking:\n  recency_weight: 0.05\n");
    // Its policy keeps every statement beside its correction: the suite's answers go stale.
    let v2 = with("2.0.0", "write_gate:\n  corrections: false\n");
    e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();
    let before = state(&e, T).await;
    says(e.template_upgrade(T, &v2, "ops:bo", STRICT).await, "is not approved");
    assert_eq!(state(&e, T).await, before, "the refused upgrade left a row, a policy version, an activation, a suite or an audit event");
    let refusal = audits(&e, T, "template.refuse").await;
    assert_eq!(
        (refusal.len(), refusal[0].0.as_str(), refusal[0].1["reason"].as_str(), refusal[0].1["gate"]["passed"].as_bool()),
        (1, "ops:bo", Some("regression_gate"), Some(false))
    );
    // A policy the gate passes is activated with the gate's event, in the same commit.
    let v3 = with("3.0.0", "ranking:\n  recency_weight: 0.06\n");
    e.template_upgrade(T, &v3, "ops:bo", STRICT).await.unwrap();
    let gate = audits(&e, T, "policy.gate").await;
    assert_eq!((gate.len(), gate[0].0.as_str(), gate[0].1["passed"].as_bool(), gate[0].1["version"].as_u64()), (1, "ops:bo", Some(true), Some(2)));
    // Compared with the base the upgrade was prepared over: version 1 as it ran then.
    let base = e.policy_resolve(T, memhouse_core::policy::PolicyTarget::Version(1)).await.unwrap();
    assert_eq!(gate[0].1["against"].as_str(), Some(base.version.as_str()));
    e.template_rollback(T, "helpdesk", "ops:ada").await.unwrap();
}

/// Findings: a suite is a template's own only while it is what the install registered. One
/// the tenant registered itself is never written over (the install or upgrade is refused
/// before anything is changed) and never removed (an upgrade to a version without it, and a
/// rollback, leave it and say so).
#[tokio::test]
async fn a_suite_the_tenant_registered_itself_is_neither_replaced_nor_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics", "plans"], Some(&key));
    let v2 = package("helpdesk", "2.0.0", None, &["basics"], Some(&key));
    let v3 = package("helpdesk", "3.0.0", None, &["basics", "plans"], Some(&key));
    let stored = |e: Engine, name: &'static str| async move { e.store.eval_suites(T).await.unwrap().into_iter().find(|s| s.name == name).map(|s| (s.hash, s.created_by)) };
    let kept = |r: &memhouse_core::template_install::TemplateResult| r.suites_kept.iter().map(|k| format!("{} {}", k.name, k.reason)).collect::<Vec<_>>();

    // The operator's own suite, under the very name the package's suite is registered with.
    let mut own = v1.suites()[0].clone();
    assert_eq!(own.name, "helpdesk.basics");
    own.k = 7;
    let mine = e.eval_suite_put(T, &own, "ops:dee").await.unwrap().hash;
    assert_ne!(mine, v1.suites()[0].hash());
    let before = state(&e, T).await;
    let msg = says(e.template_install(T, &v1, "ops:ada", STRICT).await, "registered helpdesk.basics itself");
    assert!(msg.contains("memhouse eval remove"), "{msg}");
    assert_eq!(state(&e, T).await, before, "the refused install changed a policy, a suite or a row");
    let refusal = audits(&e, T, "template.refuse").await;
    assert_eq!((refusal.len(), refusal[0].1["reason"].as_str(), refusal[0].1["suites"][0].as_str()), (1, Some("suite_collision"), Some("helpdesk.basics")));
    assert!(audits(&e, T, "policy.propose").await.is_empty());
    e.eval_suite_delete(T, "helpdesk.basics", "ops:dee").await.unwrap();
    e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();

    // The follow-up: the operator replaces a suite the template registered (same name,
    // with `eval add`). It is the tenant's own from then on. An upgrade to a version
    // without it leaves it there, and says so in its result and its audit event.
    let mut plans = v1.suites()[1].clone();
    plans.k = 9;
    let mine = e.eval_suite_put(T, &plans, "ops:dee").await.unwrap().hash;
    let r = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!(
        (r.suites_registered.clone(), r.suites_removed.is_empty(), kept(&r)),
        (vec!["helpdesk.basics".to_string()], true, vec!["helpdesk.plans replaced_by_operator".to_string()])
    );
    assert_eq!(stored(e.clone(), "helpdesk.plans").await, Some((mine.clone(), "ops:dee".to_string())), "the operator's suite was removed by the upgrade");
    assert_eq!(audits(&e, T, "template.upgrade").await[0].1["suites_kept"][0]["name"], "helpdesk.plans");
    assert!(audits(&e, T, "eval.suite_delete").await.iter().all(|(_, d)| d["suite"] != "helpdesk.plans"));
    // An upgrade to a version that has a suite of that name would write over it: refused.
    let before = state(&e, T).await;
    says(e.template_upgrade(T, &v3, "ops:bo", STRICT).await, "registered helpdesk.plans itself");
    assert_eq!(state(&e, T).await, before);
    // A rollback to 1.0.0, which had a suite of that name, is not held up: the operator's
    // stays, the rest goes back, and the result says which was kept.
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!(
        (r.active.as_ref().map(|a| a.version.as_str()), r.suites_registered.clone(), kept(&r)),
        (Some("1.0.0"), vec!["helpdesk.basics".to_string()], vec!["helpdesk.plans registered_by_operator".to_string()])
    );
    assert_eq!(stored(e.clone(), "helpdesk.plans").await, Some((mine.clone(), "ops:dee".to_string())), "the operator's suite was replaced by the rollback");
    // The operator replaces the other one too. A rollback of the first install removes
    // nothing of the tenant's own: both stay, with no template installed.
    let mut basics = v1.suites()[0].clone();
    basics.k = 9;
    let mine_basics = e.eval_suite_put(T, &basics, "ops:dee").await.unwrap().hash;
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((r.active.is_none(), r.suites_removed.is_empty(), kept(&r).len()), (true, true, 2));
    assert_eq!(stored(e.clone(), "helpdesk.basics").await.map(|s| s.0), Some(mine_basics));
    assert_eq!(stored(e.clone(), "helpdesk.plans").await.map(|s| s.0), Some(mine));

    // A suite registered meanwhile under a name only the install that comes back has.
    e.eval_suite_delete(T, "helpdesk.basics", "ops:dee").await.unwrap();
    e.eval_suite_delete(T, "helpdesk.plans", "ops:dee").await.unwrap();
    e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();
    let r = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!(r.suites_removed, ["helpdesk.plans"]);
    let mine = e.eval_suite_put(T, &plans, "ops:dee").await.unwrap().hash;
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((r.active.as_ref().map(|a| a.version.as_str()), kept(&r)), (Some("1.0.0"), vec!["helpdesk.plans registered_by_operator".to_string()]));
    assert_eq!(stored(e.clone(), "helpdesk.plans").await.map(|s| s.0), Some(mine));
    // The template's own suites, untouched by the operator, are replaced and removed as before.
    assert_eq!(stored(e.clone(), "helpdesk.basics").await, Some((v1.suites()[0].hash(), "ops:cy".to_string())));
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// Finding: the regression gate compares a command's policy with the plan's base, and the
/// commit holds the tenant to that very activation. A version that was left and activated
/// again since is another activation: the policy that ran in between is not what the gate
/// compared with, and the command is refused with nothing written.
#[tokio::test]
async fn a_version_left_and_activated_again_is_not_the_activation_a_command_read() {
    use memhouse_core::policy::PolicyTarget;
    use memhouse_core::template_install::PolicyBase;
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let v2 = package("helpdesk", "2.0.0", Some("ranking:\n  recency_weight: 0.1\n"), &["basics"], Some(&key));
    e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();
    let last = |e: Engine| async move { PolicyBase::of(e.policy_source.history(T, 1).await.unwrap().first()) };

    // The upgrade is prepared over version 1. The operator goes to the default policy and
    // back to version 1: no version is added, and the active version number is the same.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let read = last(e.clone()).await;
    assert_eq!((plan.commit.if_policy, read.and_then(|b| b.version)), (read, Some(1)));
    e.policy_rollback(T, Some(PolicyTarget::Default), "ops:dee").await.unwrap();
    e.policy_rollback(T, Some(PolicyTarget::Version(1)), "ops:dee").await.unwrap();
    let now = last(e.clone()).await;
    assert_eq!(now.and_then(|b| b.version), Some(1));
    assert_ne!(now, read, "the same version by a later activation");
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the tenant's active policy version changed");
    assert_eq!(state(&e, T).await, before, "the refused upgrade left a policy version, an activation, a suite, a row or an audit event");

    // The same for a rollback prepared before the operator's two activations.
    let plan = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    e.policy_rollback(T, Some(PolicyTarget::Default), "ops:dee").await.unwrap();
    e.policy_rollback(T, Some(PolicyTarget::Version(1)), "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the tenant's active policy version changed");
    assert_eq!(state(&e, T).await, before);

    // The gate compares with the policy it is given, whatever is active: here the default
    // policy, while version 1 runs.
    let suites = e.store.eval_suites(T).await.unwrap();
    assert_eq!(suites.len(), 1);
    let default = Arc::new(e.policy_resolve(T, PolicyTarget::Default).await.unwrap());
    let running = e.policy_for(T).await.unwrap();
    assert_ne!(default.version, running.version);
    let candidate = Arc::new(e.policy_validate(T, &v2.policy_spec(T).unwrap().unwrap()).unwrap());
    e.store.policy_put(&default.line()).await.unwrap();
    e.store.policy_put(&candidate.line()).await.unwrap();
    let report = e.eval_gate_between(T, default.clone(), candidate, &suites).await.unwrap().expect("the gate is on and there is a suite");
    assert_eq!(report.before_policy, default.version);

    // Prepared again, the upgrade is carried out, and its gate event names the base it was
    // prepared over: version 1 as it runs.
    let r = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version), ("activated", Some(2)));
    let gate = audits(&e, T, "policy.gate").await;
    assert_eq!(gate.last().unwrap().1["against"].as_str(), Some(running.version.as_str()));
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// Finding: the regression gate replays every suite of the tenant, and the commit holds the
/// tenant to exactly that set, the empty one included: a suite registered, changed or
/// removed since (under a name the package has nothing to do with) refuses the command,
/// with nothing written. With the gate turned off there is no such condition.
#[tokio::test]
async fn a_suite_registered_changed_or_removed_after_the_gate_read_them_refuses_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    assert!(e.cfg.eval.gate);
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let v2 = package("helpdesk", "2.0.0", Some("ranking:\n  recency_weight: 0.06\n"), &["basics"], Some(&key));
    let v3 = package("helpdesk", "3.0.0", None, &["basics"], Some(&key));
    // The operator's own suite, under a name no package here has.
    let own = |k: usize| {
        let mut s = v1.suites()[0].clone();
        s.name = "ops.own".into();
        s.k = k;
        s
    };
    const SET: &str = "the set of the tenant's registered suites changed";

    // An addition, to the empty set: the gate had nothing to replay when the install was
    // prepared, and the suite registered since has not seen the policy.
    let plan = e.template_plan(T, &v1, "ops:ada", STRICT, false).await.unwrap();
    assert_eq!(plan.commit.if_gate_suites, Some(vec![]));
    e.eval_suite_put(T, &own(5), "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, SET);
    assert_eq!(state(&e, T).await, before, "the refused install left a policy version, a suite, a row or an audit event");
    // An unchanged empty set lets the command through, with no replay.
    e.eval_suite_delete(T, "ops.own", "ops:dee").await.unwrap();
    let plan = e.template_plan(T, &v1, "ops:ada", STRICT, false).await.unwrap();
    e.template_commit(plan).await.unwrap();
    assert!(audits(&e, T, "policy.gate").await.is_empty());

    // A change: the operator's suite was replayed as it was, and is another one now.
    let first = e.eval_suite_put(T, &own(5), "ops:dee").await.unwrap().hash;
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let mut gated = plan.commit.if_gate_suites.clone().expect("the gate ran");
    gated.sort();
    assert_eq!(gated, [("helpdesk.basics".to_string(), v1.suites()[0].hash()), ("ops.own".to_string(), first)]);
    // (No condition on the name by itself: the package neither writes nor removes it.)
    assert!(plan.commit.if_suites.iter().all(|(name, _)| name != "ops.own"));
    e.eval_suite_put(T, &own(7), "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, SET);
    assert_eq!(state(&e, T).await, before);
    // A deletion.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    e.eval_suite_delete(T, "ops.own", "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, SET);
    assert_eq!(state(&e, T).await, before);
    // An addition to a set that is not empty.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    e.eval_suite_put(T, &own(5), "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, SET);
    assert_eq!(state(&e, T).await, before);
    // Prepared on what the tenant has now, the upgrade is carried out; the operator's
    // suite is as it was, and the suite the command itself replaced is no conflict.
    let r = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.suites_registered.clone()), ("activated", vec!["helpdesk.basics".to_string()]));
    assert_eq!(audits(&e, T, "policy.gate").await.len(), 1);

    // A command that writes no policy version has nothing the gate passed: no such condition.
    let plan = e.template_plan(T, &v3, "ops:bo", STRICT, true).await.unwrap();
    assert_eq!(plan.commit.if_gate_suites, None);
    e.eval_suite_put(T, &own(9), "ops:dee").await.unwrap();
    e.template_commit(plan).await.unwrap();
    let plan = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!(plan.commit.if_gate_suites, None);

    // The gate turned off by configuration: no replay, and no condition on the set.
    let dir = tempfile::tempdir().unwrap();
    let trusted = key.public().to_string();
    let e = engine(dir.path(), |c| {
        c.templates.trusted_keys = vec![trusted];
        c.eval.gate = false;
    })
    .await;
    let plan = e.template_plan(T, &v1, "ops:ada", STRICT, false).await.unwrap();
    assert_eq!(plan.commit.if_gate_suites, None);
    e.eval_suite_put(T, &own(5), "ops:dee").await.unwrap();
    e.template_commit(plan).await.unwrap();
    assert_eq!(suites(&e, T).await, ["helpdesk.basics", "ops.own"]);
}

/// Finding: a suite a command reports as kept is kept as what the plan read. One that was
/// changed or removed between the plan and the commit refuses the command (the result and
/// the audit event would say "kept" of a suite that is not there, or is another one); an
/// unchanged one is kept and reported, and never holds up a rollback.
#[tokio::test]
async fn a_kept_suite_that_changed_or_went_since_the_plan_refuses_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics", "plans"], Some(&key));
    // No policy: nothing is gated, so the kept suite's own condition is what refuses.
    let v2 = package("helpdesk", "2.0.0", None, &["basics"], Some(&key));
    let kept = |r: &memhouse_core::template_install::TemplateResult| r.suites_kept.iter().map(|k| format!("{} {}", k.name, k.reason)).collect::<Vec<_>>();
    let plans = |k: usize| {
        let mut s = v1.suites()[1].clone();
        s.k = k;
        s
    };
    e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();
    let mine = e.eval_suite_put(T, &plans(9), "ops:dee").await.unwrap().hash;

    // An upgrade that would keep the operator's `helpdesk.plans`, which the operator removes.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    assert!(plan.commit.if_gate_suites.is_none() && plan.commit.if_suites.contains(&("helpdesk.plans".to_string(), Some(mine.clone()))));
    e.eval_suite_delete(T, "helpdesk.plans", "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the registered suite helpdesk.plans changed");
    assert_eq!(state(&e, T).await, before, "the refused upgrade wrote a row, a suite or an audit event that says it kept a suite");
    assert!(audits(&e, T, "template.upgrade").await.is_empty());
    // And which the operator replaces again.
    e.eval_suite_put(T, &plans(9), "ops:dee").await.unwrap();
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let theirs = e.eval_suite_put(T, &plans(11), "ops:dee").await.unwrap().hash;
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the registered suite helpdesk.plans changed");
    assert_eq!(state(&e, T).await, before);
    // Unchanged since the plan, it is kept and reported.
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let r = e.template_commit(plan).await.unwrap();
    assert_eq!(kept(&r), ["helpdesk.plans replaced_by_operator"]);
    assert_eq!(audits(&e, T, "template.upgrade").await[0].1["suites_kept"][0]["name"], "helpdesk.plans");

    // A rollback that would keep it (1.0.0 has a suite of that name) is held to it as well,
    let plan = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    assert!(plan.commit.if_suites.contains(&("helpdesk.plans".to_string(), Some(theirs.clone()))));
    e.eval_suite_delete(T, "helpdesk.plans", "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    says(e.template_commit(plan).await, "the registered suite helpdesk.plans changed");
    assert_eq!(state(&e, T).await, before);
    // and is not held up by a suite that stays as it is: prepared again, with the
    // operator's suite there, it is carried out and says what it kept.
    e.eval_suite_put(T, &plans(11), "ops:dee").await.unwrap();
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((r.active.as_ref().map(|a| a.version.as_str()), kept(&r)), (Some("1.0.0"), vec!["helpdesk.plans registered_by_operator".to_string()]));
    assert_eq!(e.store.eval_suites(T).await.unwrap().into_iter().find(|s| s.name == "helpdesk.plans").map(|s| s.hash), Some(theirs));
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// Finding: the policy versions of an install row are read with a checked conversion. A
/// stored number that is no version (4294967297 would wrap to version 1, which a rollback
/// would activate; 0 and below, where versions start at 1) is an error that names the row,
/// on every read of it; nothing and a version are read as they are.
#[tokio::test]
async fn a_policy_reference_that_is_no_version_is_an_error_and_never_another_version() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let v2 = package("helpdesk", "2.0.0", Some("ranking:\n  recency_weight: 0.1\n"), &["basics"], Some(&key));
    e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();
    e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    let active = e.template_active(T).await.unwrap().unwrap();
    assert_eq!((active.policy_version, active.policy_prior), (Some(2), Some(1)));
    let first = rows(&e, T).await.remove(0);
    assert_eq!((first.policy_version, first.policy_prior), (Some(1), None), "nothing is read as nothing");
    let raw = rusqlite::Connection::open(dir.path().join("memhouse.db")).unwrap();
    let set =
        |column: &str, value: i64| raw.execute(&format!("UPDATE mh_template_install SET {column} = ?1 WHERE id = ?2"), rusqlite::params![value, active.id.to_string()]).unwrap();
    let before = state(&e, T).await;
    for (column, value) in [("policy_prior", 4294967297_i64), ("policy_version", 4294967298), ("policy_prior", -1), ("policy_prior", 0), ("policy_version", 0)] {
        assert_eq!(set(column, value), 1);
        let naming = format!("template install {} names {column} {value}, which is not a policy version", active.id);
        says(e.template_active(T).await, &naming);
        says(e.store.template_install_get(T, active.id).await, &naming);
        says(e.store.template_installs(T, 10).await, &naming);
        // A rollback reads the row, and activates nothing.
        says(e.template_rollback(T, "helpdesk", "ops:cy").await, &naming);
        assert_eq!(set(column, if column == "policy_prior" { 1 } else { 2 }), 1);
        assert_eq!(state(&e, T).await, before);
    }
    // The largest version there is is one.
    assert_eq!(set("policy_prior", i64::from(u32::MAX)), 1);
    assert_eq!(e.template_active(T).await.unwrap().unwrap().policy_prior, Some(u32::MAX));
}

/// Another template in place of the installed one (`replace`), with the suites and the
/// policy of both; and the same command run twice.
#[tokio::test]
async fn a_replacement_takes_the_other_templates_suites_and_a_command_run_twice_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let helpdesk = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let frontdesk = package("frontdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.3\n"), &["desk"], Some(&key));
    e.template_install(T, &helpdesk, "ops:ada", STRICT).await.unwrap();
    // The same install again: already installed, and nothing is changed by saying so.
    let whole = state(&e, T).await;
    for _ in 0..2 {
        says(e.template_install(T, &helpdesk, "ops:ada", STRICT).await, "already installed");
    }
    assert_eq!(state(&e, T).await, whole);

    says(e.template_install(T, &frontdesk, "ops:bo", STRICT).await, "--replace");
    let r = e.template_install(T, &frontdesk, "ops:bo", REPLACE).await.unwrap();
    assert_eq!(
        (r.previous.as_ref().map(|p| (p.name.as_str(), p.status)), r.policy.as_str(), r.policy_version),
        (Some(("helpdesk", InstallStatus::Superseded)), "activated", Some(2))
    );
    assert_eq!((r.suites_registered.clone(), r.suites_removed.clone()), (vec!["frontdesk.desk".to_string()], vec!["helpdesk.basics".to_string()]));
    let whole = state(&e, T).await;
    assert_eq!(
        (whole.rows.clone(), names(&whole)),
        (vec![("helpdesk@1.0.0".to_string(), InstallStatus::Superseded), ("frontdesk@1.0.0".to_string(), InstallStatus::Active)], vec!["frontdesk.desk"])
    );
    // One command, one of each audit event, all written by its one transaction.
    assert_eq!((audits(&e, T, "template.install").await.len(), audits(&e, T, "policy.approve").await.len(), audits(&e, T, "eval.suite_delete").await.len()), (2, 2, 1));
    says(e.template_install(T, &frontdesk, "ops:bo", REPLACE).await, "already installed");
    assert_eq!(state(&e, T).await, whole);

    // Its rollback brings the first back; the same rollback again finds nothing to take back.
    let r = e.template_rollback(T, "frontdesk", "ops:cy").await.unwrap();
    assert_eq!((r.active.as_ref().map(|a| a.name.as_str()), r.policy.as_str(), r.policy_version), (Some("helpdesk"), "rolled_back", Some(1)));
    let whole = state(&e, T).await;
    assert_eq!(names(&whole), ["helpdesk.basics"]);
    says(e.template_rollback(T, "frontdesk", "ops:cy").await, "not installed");
    assert_eq!(state(&e, T).await, whole);
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// Finding: the list reads the history and the active install in one statement, and the
/// active one is in it however old its row is.
#[tokio::test]
async fn the_active_install_is_listed_however_old_its_row_is() {
    use memhouse_core::template_install::TemplateCommit;
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), |_| {}).await;
    let support = memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap();
    e.template_install(T, &support, "ops:ada", STRICT).await.unwrap();
    let active = e.template_active(T).await.unwrap().unwrap();
    // Fifty-five later installs that were each rolled back, as fifty-five upgrade and
    // rollback cycles leave them.
    for n in 1..=55 {
        let later = TemplateInstall {
            id: uuid::Uuid::new_v4(),
            version: format!("1.{n}.0"),
            status: InstallStatus::RolledBack,
            installed_at: active.installed_at + chrono::Duration::seconds(n),
            replaces: Some(active.id),
            ..active.clone()
        };
        let if_policy = memhouse_core::template_install::PolicyBase::of(e.policy_source.history(T, 1).await.unwrap().first());
        let commit = TemplateCommit { if_active: Some(active.id), if_policy, insert: Some(later), ..TemplateCommit::new(T, "ops:ada") };
        e.store.template_commit(&commit).await.unwrap();
    }
    let list = e.template_list(T).await.unwrap();
    // The newest 50, and the active one after them.
    assert_eq!(list.installs.len(), 51);
    assert!(
        list.installs[..50].iter().all(|i| i.id != active.id && i.status == InstallStatus::RolledBack),
        "the active install is among the newest 50 rows, so the test shows nothing"
    );
    assert_eq!(list.installs[50].id, active.id);
    assert_eq!(list.active.as_ref().map(|a| (a.id, a.status)), Some((active.id, InstallStatus::Active)));
    assert_eq!(list.installs.iter().filter(|i| i.status == InstallStatus::Active).count(), 1);
}

/// A template's policy is the tenant's org layer (POL-06): one that would override a
/// setting of a team layer is refused while the command is prepared, with nothing written;
/// and a team layer activated between a command's plan and its commit refuses the commit,
/// since the policy was checked against the layers as they were.
#[tokio::test]
async fn a_templates_policy_is_the_org_layer_and_is_checked_against_the_layers_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let (e, key) = keyed(dir.path()).await;
    let team =
        |chars: u32| memhouse_core::policy::parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\nteam = \"support\"\n[write_gate]\nmax_content_chars = {chars}")).unwrap();
    let rec = e.policy_propose(T, &team(3000), "ops:dee", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:dee").await.unwrap();

    // The package's policy is stricter than the team layer on the field the team sets: the
    // team's setting would have no effect. An install cannot accept that for the team.
    let strict = package("helpdesk", "1.0.0", Some("write_gate:\n  max_content_chars: 2000\n"), &["basics"], Some(&key));
    let before = state(&e, T).await;
    let msg = says(e.template_install(T, &strict, "ops:ada", STRICT).await, "overrides 1 setting of lower layers");
    assert!(msg.contains("write_gate.max_content_chars"), "{msg}");
    assert_eq!(state(&e, T).await, before, "the refused install left a policy version, a suite, a row or an audit event");
    let refusal = audits(&e, T, "template.refuse").await;
    assert_eq!(
        (refusal.len(), refusal[0].1["reason"].as_str(), refusal[0].1["conflicts"][0]["path"].as_str()),
        (1, Some("overrides_lower_layers"), Some("write_gate.max_content_chars"))
    );

    // One that sets another field is installed as the org layer; the team layer stays active.
    let plain = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let r = e.template_install(T, &plain, "ops:ada", STRICT).await.unwrap();
    let org = r.policy_version.unwrap();
    assert_eq!((active_policy(&e, T).await, e.policy_source.history_in(T, "team:support", 10).await.unwrap().len()), (Some(org), 1));
    assert_eq!(audits(&e, T, "policy.approve").await.last().unwrap().1["layer"], "org");

    // An upgrade is prepared against the team layer as it is; the team then activates
    // another version before the commit: refused, with nothing written, and the team's stays.
    let v2 = package("helpdesk", "2.0.0", Some("ranking:\n  recency_weight: 0.1\n"), &["basics"], Some(&key));
    let plan = e.template_plan(T, &v2, "ops:bo", STRICT, true).await.unwrap();
    let rec = e.policy_propose(T, &team(2500), "ops:dee", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:dee").await.unwrap();
    let before = state(&e, T).await;
    let refused = format!("{:#}", e.template_commit(plan).await.unwrap_err());
    assert!(refused.contains("changed while the template command was prepared"), "{refused}");
    assert_eq!(state(&e, T).await, before);
    assert_eq!(e.policy_source.history_in(T, "team:support", 10).await.unwrap().first().and_then(|a| a.version), Some(rec.version));
    // Prepared again, against the layers as they are now, it is carried out; and so is its rollback.
    e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    let r = e.template_rollback(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version), ("rolled_back", Some(org)));
    assert_eq!(audits(&e, T, "policy.rollback").await.last().unwrap().1["layer"], "org");
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// Where the configuration asks for a dry run before an approval (POL-05), an install
/// approves its package's policy and so needs one of that same spec: without it the install
/// is refused while it is prepared, with nothing written.
#[tokio::test]
async fn an_install_needs_the_dry_run_an_approval_needs() {
    use memhouse_core::policy::PolicyDryRunRequest;
    let dir = tempfile::tempdir().unwrap();
    let key = PrivateKey::generate();
    let e = engine(dir.path(), |c| {
        c.templates.trusted_keys = vec![key.public().to_string()];
        c.policy.require_dry_run = true;
    })
    .await;
    let v1 = package("helpdesk", "1.0.0", Some("ranking:\n  recency_weight: 0.05\n"), &["basics"], Some(&key));
    let before = state(&e, T).await;
    let msg = says(e.template_install(T, &v1, "ops:ada", STRICT).await, "it has no dry run");
    assert!(msg.contains("template.helpdesk-1.0.0") && msg.contains("require_dry_run"), "{msg}");
    assert_eq!(state(&e, T).await, before, "the refused install left a policy version, a suite, a row or an audit event");
    let refusal = audits(&e, T, "template.refuse").await;
    assert_eq!((refusal.len(), refusal[0].1["reason"].as_str()), (1, Some("no_dry_run")));
    // A dry run of the package's policy, as the install will propose it.
    let spec = v1.policy_spec(T).unwrap().unwrap();
    e.policy_dry_run(T, &PolicyDryRunRequest { gate: Some(false), ..PolicyDryRunRequest::new(spec) }, "ops:ada").await.unwrap();
    let r = e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version), ("activated", Some(1)));
    // A package without a policy approves nothing, and needs none.
    let plain = package("helpdesk", "1.1.0", None, &["basics"], Some(&key));
    e.template_upgrade(T, &plain, "ops:ada", STRICT).await.unwrap();
}

/// The support template as version 1.0.0 had it (G24 part 1): the files of the package that
/// was built in before version 2 took its place. Only tests have it now; a tenant that
/// installed it has everything a rollback needs in its install row.
fn support_1() -> Package {
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    files.insert(
        "template.yaml".into(),
        b"format: 1\nname: support\nversion: 1.0.0\ntitle: Customer support\ndescription: \"Customer support: the customer's environment, plan, preferences, commitments, issues and resolutions.\"\nsubject_hint: \"customer:<account-or-contact-id>\"\ndefault_subject: \"customer:unknown\"\nredact: [secret, card, ssn, iban]\nrecency_weight: 0.05\ntags: [issue, resolution, plan, sentiment, environment, escalation]\n".to_vec(),
    );
    files.insert(
        "guidance.md".into(),
        b"The subject is the customer. Recall before replying. Remember every promise made to the customer as `commitment` (with the due date in the text).\n".to_vec(),
    );
    files.insert("policy.yaml".into(), b"description: \"Ranking of the support template: a small bonus for recent memories.\"\nranking:\n  recency_weight: 0.05\n".to_vec());
    Package::from_files(files).unwrap()
}

/// TPL-02: a tenant on support 1.0.0 gets version 2 with `memhouse template upgrade support`
/// (the built-in package is what the name resolves to), and a rollback brings version 1 back
/// with the policy that ran under it, without the 1.0.0 package being anywhere.
#[tokio::test]
async fn support_1_upgrades_to_the_built_in_2_and_rolls_back() {
    use memhouse_core::commitment::{self, CommitmentState};
    use memhouse_core::types::{MemoryKind, MemoryStatus, RememberRequest};
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), |c| c.memory.tenant = T.into()).await;
    let promise = |text: &str| RememberRequest {
        tenant: Some(T.into()),
        subject: Some("customer:1".into()),
        content: text.into(),
        kind: Some(MemoryKind::Commitment),
        wait: true,
        ..Default::default()
    };
    let installed = e.template_install(T, &support_1(), "ops:ada", InstallOptions { allow_unsigned: true, replace: false }).await.unwrap();
    assert_eq!(installed.active.as_ref().map(|a| (a.version.as_str(), a.signer.as_str())), Some(("1.0.0", "unsigned")));
    let under_1 = e.policy_for(T).await.unwrap();
    assert!(under_1.of(MemoryKind::Commitment).commitments.is_none() && under_1.policy.recall.org_subjects.is_empty());
    // Under version 1 a commitment is committed as it is written.
    let old = e.remember(promise("We will refund the January invoice.")).await.unwrap();
    assert_eq!(old.status, MemoryStatus::Committed);

    // `memhouse template upgrade support`: the name resolves to the built-in package, which is
    // 2.1.0 (version 2 with its starter suite).
    let v2 = memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap();
    assert!(v2.is_builtin() && v2.manifest.version == "2.1.0");
    says(memhouse_core::template_install::resolve(&e.cfg, "support", Some("1.0.0")), "1.0.0");
    let up = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!((up.action.as_str(), up.policy.as_str(), up.policy_version), ("upgrade", "activated", Some(2)));
    assert_eq!(up.previous.as_ref().map(|p| (p.version.as_str(), p.status)), Some(("1.0.0", InstallStatus::Superseded)));
    assert_eq!(up.active.as_ref().map(|a| (a.version.as_str(), a.signer.as_str())), Some(("2.1.0", "builtin")));
    // Version 1 had no suite, so nothing gated the upgrade; the starter suite comes with it.
    assert_eq!((up.suites_registered.clone(), suites(&e, T).await), (vec!["support.starter".to_string()], vec!["support.starter".to_string()]));
    assert!(audits(&e, T, "policy.gate").await.is_empty());
    let under_2 = e.policy_for(T).await.unwrap();
    assert_eq!(under_2.of(MemoryKind::Commitment).commitments.as_ref().map(|c| (c.default_due_days, c.manual_fulfilment)), Some((14, false)));
    assert_eq!((under_2.policy.retention.episodic_days, under_2.policy.recall.org_subjects.clone()), (365, vec!["zendesk:help_center:articles".to_string()]));
    assert!(under_2.policy.redaction.categories.iter().any(|c| c == "email") && under_2.policy.redaction.categories.iter().any(|c| c == "phone"));
    assert!(e.template_active(T).await.unwrap().unwrap().guidance.contains("stays open until the ticketing system reports that ticket solved"));
    // From now on a commitment is held, and PII is redacted; what was committed before stays
    // what it was: it is not called fulfilled, and it is not reopened.
    let held = e.remember(promise("We will refund the February invoice; write to jo@example.com when it is done.")).await.unwrap();
    let m = e.store.get(T, held.id).await.unwrap().unwrap();
    assert_eq!((held.status, commitment::state(&m)), (MemoryStatus::Candidate, Some(CommitmentState::Open)));
    assert!(!m.content.contains("jo@example.com") && held.redactions.iter().any(|r| r == "email"), "{} {:?}", m.content, held.redactions);
    let before = e.store.get(T, old.id).await.unwrap().unwrap();
    assert_eq!((before.status, commitment::state(&before)), (MemoryStatus::Committed, None));

    // Rollback: version 1 again, from the install row; its policy holds nothing.
    let back = e.template_rollback(T, "support", "ops:cy").await.unwrap();
    assert_eq!((back.action.as_str(), back.policy.as_str(), back.policy_version), ("rollback", "rolled_back", Some(1)));
    assert_eq!(back.active.as_ref().map(|a| a.version.as_str()), Some("1.0.0"));
    assert_eq!(rows(&e, T).await.iter().map(|i| (i.version.as_str(), i.status)).collect::<Vec<_>>(), [("1.0.0", InstallStatus::Active), ("2.1.0", InstallStatus::RolledBack)]);
    assert!(back.suites_removed == ["support.starter"] && suites(&e, T).await.is_empty(), "version 1 had no suite: {:?}", back.suites_removed);
    let again = e.policy_for(T).await.unwrap();
    assert_eq!(again.version, under_1.version);
    assert!(e.template_active(T).await.unwrap().unwrap().guidance.starts_with("The subject is the customer. Recall before replying. Remember every promise"));
    let committed = e.remember(promise("We will refund the April invoice.")).await.unwrap();
    assert_eq!(committed.status, MemoryStatus::Committed);
    // What was held under version 2 is still held: it carries its own mark and due date, is
    // not committed by the rollback, and still ends when it is due.
    assert_eq!(commitment::state(&e.store.get(T, held.id).await.unwrap().unwrap()), Some(CommitmentState::Open));
    assert_eq!(e.commitments_expire_due(T, chrono::Utc::now() + chrono::Duration::days(15), 10).await.unwrap(), 1);
    assert_eq!(commitment::state(&e.store.get(T, held.id).await.unwrap().unwrap()), Some(CommitmentState::Expired));
    // And up again.
    let up = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
    assert_eq!(up.active.as_ref().map(|a| a.version.as_str()), Some("2.1.0"));
    assert_eq!(e.store.audit_verify().await.unwrap().1, None);
}

/// The sales and success templates as version 1.0.0 had them (G24 part 1): the files of the
/// packages that were built in before version 2 took their place. Only tests have them now.
fn crm_1(name: &str) -> Package {
    let (title, hint, tags, guidance) = match name {
        "sales" => (
            "Sales",
            "account:<crm-account-id> or contact:<id>",
            "[stakeholder, pain, budget, timeline, competitor, objection, next-step]",
            "The subject is the account. Remember stakeholders and their roles, pains, budget, timeline, competitors and objections as `semantic` with tags; agreed next steps as `commitment`.\n",
        ),
        _ => (
            "Customer success",
            "account:<id>",
            "[goal, adoption, risk, renewal, expansion, health, stakeholder]",
            "The subject is the account. Remember the customer's goals and success criteria, adoption milestones, health risks, renewal and expansion signals and stakeholder changes. Record follow-ups as `commitment`.\n",
        ),
    };
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    files.insert(
        "template.yaml".into(),
        format!("format: 1\nname: {name}\nversion: 1.0.0\ntitle: {title}\nsubject_hint: \"{hint}\"\ndefault_subject: \"account:unknown\"\nredact: [secret, card, ssn, iban]\nrecency_weight: 0.05\ntags: {tags}\n").into_bytes(),
    );
    files.insert("guidance.md".into(), guidance.as_bytes().to_vec());
    files.insert(
        "policy.yaml".into(),
        format!("description: \"Ranking of the {name} template: a small bonus for recent memories.\"\nranking:\n  recency_weight: 0.05\n").into_bytes(),
    );
    Package::from_files(files).unwrap()
}

/// G24 part 6 (TPL-08): a tenant on sales or success 1.0.0 gets version 2 with `memhouse
/// template upgrade <name>`, with its starter suite, contact details redacted and two years
/// of conversations; a commitment is stored as it is written under both versions (nothing
/// holds it); a rollback brings version 1 back from its install row, without the suite.
#[tokio::test]
async fn sales_1_and_success_1_upgrade_to_the_built_in_2_and_roll_back() {
    use memhouse_core::commitment;
    use memhouse_core::types::{MemoryKind, MemoryStatus, RememberRequest};
    for name in ["sales", "success"] {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path(), |c| c.memory.tenant = T.into()).await;
        let starter = format!("{name}.starter");
        let write = |kind: MemoryKind, text: &str| RememberRequest {
            tenant: Some(T.into()),
            subject: Some("account:1".into()),
            content: text.into(),
            kind: Some(kind),
            wait: true,
            ..Default::default()
        };
        let installed = e.template_install(T, &crm_1(name), "ops:ada", InstallOptions { allow_unsigned: true, replace: false }).await.unwrap();
        assert_eq!(installed.active.as_ref().map(|a| (a.version.as_str(), a.signer.as_str())), Some(("1.0.0", "unsigned")), "{name}");
        let under_1 = e.policy_for(T).await.unwrap();
        assert!(suites(&e, T).await.is_empty() && !under_1.policy.redaction.categories.iter().any(|c| c == "email"), "{name}");
        let kept = e.remember(write(MemoryKind::Semantic, "Their buyer can be reached at buyer.one@example.com for questions.")).await.unwrap();
        assert!(e.store.get(T, kept.id).await.unwrap().unwrap().content.contains("buyer.one@example.com"), "{name}: version 1 redacts no e-mail address");

        // `memhouse template upgrade <name>`: the name resolves to the built-in package, 2.0.0.
        let v2 = memhouse_core::template_install::resolve(&e.cfg, name, None).unwrap();
        assert!(v2.is_builtin() && v2.manifest.version == "2.0.0", "{name}");
        says(memhouse_core::template_install::resolve(&e.cfg, name, Some("1.0.0")), "1.0.0");
        let up = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
        assert_eq!((up.action.as_str(), up.policy.as_str(), up.policy_version), ("upgrade", "activated", Some(2)), "{name}");
        assert_eq!(up.previous.as_ref().map(|p| (p.version.as_str(), p.status)), Some(("1.0.0", InstallStatus::Superseded)), "{name}");
        assert_eq!(up.active.as_ref().map(|a| (a.version.as_str(), a.signer.as_str())), Some(("2.0.0", "builtin")), "{name}");
        assert_eq!((up.suites_registered.clone(), suites(&e, T).await), (vec![starter.clone()], vec![starter.clone()]), "{name}");
        let under_2 = e.policy_for(T).await.unwrap();
        assert_eq!((under_2.policy.retention.episodic_days, under_2.policy.ranking.recency_weight), (730, 0.05), "{name}");
        assert!(under_2.of(MemoryKind::Commitment).commitments.is_none() && under_2.policy.recall.org_subjects.is_empty(), "{name}: nothing is held");
        assert!(e.template_active(T).await.unwrap().unwrap().guidance.contains("nothing confirms it for you"), "{name}");
        // From now on contact details are redacted; a commitment is committed as it is
        // written, with no due date of the server's and no mark.
        let redacted = e.remember(write(MemoryKind::Semantic, "Their buyer can be reached at buyer.two@example.com for questions.")).await.unwrap();
        let m = e.store.get(T, redacted.id).await.unwrap().unwrap();
        assert!(!m.content.contains("buyer.two@example.com") && redacted.redactions.iter().any(|r| r == "email"), "{name}: {} {:?}", m.content, redacted.redactions);
        let step = e.remember(write(MemoryKind::Commitment, "We agreed to send the revised quote by 22 October 2026.")).await.unwrap();
        let m = e.store.get(T, step.id).await.unwrap().unwrap();
        assert_eq!((step.status, commitment::state(&m)), (MemoryStatus::Committed, None), "{name}");
        // What version 1 stored is as it was.
        assert!(e.store.get(T, kept.id).await.unwrap().unwrap().content.contains("buyer.one@example.com"), "{name}");

        // Rollback: version 1 again, from the install row; its suite goes with version 2.
        let back = e.template_rollback(T, name, "ops:cy").await.unwrap();
        assert_eq!((back.action.as_str(), back.policy.as_str(), back.policy_version), ("rollback", "rolled_back", Some(1)), "{name}");
        assert_eq!(back.active.as_ref().map(|a| a.version.as_str()), Some("1.0.0"), "{name}");
        assert!(back.suites_removed == [starter.clone()] && suites(&e, T).await.is_empty(), "{name}: {:?}", back.suites_removed);
        assert_eq!(
            rows(&e, T).await.iter().map(|i| (i.version.as_str(), i.status)).collect::<Vec<_>>(),
            [("1.0.0", InstallStatus::Active), ("2.0.0", InstallStatus::RolledBack)],
            "{name}"
        );
        assert_eq!(e.policy_for(T).await.unwrap().version, under_1.version, "{name}");
        // And up again: the suite is back, byte for byte the package's.
        let up = e.template_upgrade(T, &v2, "ops:bo", STRICT).await.unwrap();
        assert_eq!(up.active.as_ref().map(|a| a.version.as_str()), Some("2.0.0"), "{name}");
        let registered = e.store.eval_suites(T).await.unwrap();
        assert_eq!(registered.iter().map(|s| (s.name.as_str(), s.hash.clone())).collect::<Vec<_>>(), [(starter.as_str(), v2.suites()[0].hash())], "{name}");
        assert_eq!(e.store.audit_verify().await.unwrap().1, None, "{name}");
    }
}

/// G24 part 6: support 2.0.0 (version 2 as it was first built in, without a suite) moves to
/// the built-in 2.1.0 with `memhouse template upgrade support`: the same settings under a
/// new policy version, and the starter suite.
#[tokio::test]
async fn support_2_0_gets_its_starter_suite_with_2_1() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), |c| c.memory.tenant = T.into()).await;
    let v21 = memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap();
    // 2.0.0 was 2.1.0 without `suites/`: the same manifest but its version, guidance and policy.
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for path in ["template.yaml", "guidance.md", "policy.yaml"] {
        let text = String::from_utf8(v21.file(path).unwrap().to_vec()).unwrap();
        files.insert(path.into(), text.replace("version: 2.1.0", "version: 2.0.0").into_bytes());
    }
    let v20 = Package::from_files(files).unwrap();
    assert!(v20.manifest.version == "2.0.0" && v20.suites().is_empty() && v20.digest() != v21.digest());
    e.template_install(T, &v20, "ops:ada", InstallOptions { allow_unsigned: true, replace: false }).await.unwrap();
    let running = e.policy_for(T).await.unwrap();
    let up = e.template_upgrade(T, &v21, "ops:bo", STRICT).await.unwrap();
    // A spec carries its package's version in its name (`template.support-2.1.0`), so the
    // upgrade is a policy version of its own in the history; what it sets is what ran.
    assert_eq!((up.policy.as_str(), up.policy_version, up.active.as_ref().map(|a| a.version.as_str())), ("activated", Some(2), Some("2.1.0")));
    assert_eq!((up.suites_registered.clone(), suites(&e, T).await), (vec!["support.starter".to_string()], vec!["support.starter".to_string()]));
    let now = e.policy_for(T).await.unwrap();
    let settings = |p: &memhouse_core::policy::CompiledPolicy| {
        let mut body = serde_json::to_value(&p.policy).unwrap();
        // Which spec it was compiled from: its name, hash and number, the one difference.
        body.as_object_mut().unwrap().remove("spec");
        body
    };
    assert_eq!(settings(&now), settings(&running), "the settings that run are those that ran");
    assert_ne!(now.version, running.version);
    // 2.0.0 had no suite, so nothing gated the upgrade.
    assert!(audits(&e, T, "policy.gate").await.is_empty());
    let back = e.template_rollback(T, "support", "ops:cy").await.unwrap();
    assert!(back.active.as_ref().is_some_and(|a| a.version == "2.0.0") && back.suites_removed == ["support.starter"] && suites(&e, T).await.is_empty());
    assert_eq!(e.policy_for(T).await.unwrap().version, running.version);
}

/// The store's policy source, counting the reads of the tenant's active layers and, when
/// told to, answering one of them as if the team layers were away: a team layer that left
/// and came back between two reads of one command.
struct LayerReads {
    inner: memhouse_core::policy::StorePolicies,
    reads: std::sync::atomic::AtomicUsize,
    /// The read (counted from 1) that sees no team or agent layer; 0 for none.
    away_on: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl memhouse_core::policy::PolicySource for LayerReads {
    async fn propose(&self, p: &memhouse_core::policy::PolicyProposal) -> anyhow::Result<memhouse_core::policy::PolicySpecRecord> {
        self.inner.propose(p).await
    }
    async fn spec(&self, tenant: &str, version: u32) -> anyhow::Result<Option<memhouse_core::policy::PolicySpecRecord>> {
        self.inner.spec(tenant, version).await
    }
    async fn specs(&self, tenant: &str) -> anyhow::Result<Vec<memhouse_core::policy::PolicySpecRecord>> {
        self.inner.specs(tenant).await
    }
    async fn commit(&self, c: &memhouse_core::policy::PolicyCommit) -> anyhow::Result<bool> {
        self.inner.commit(c).await
    }
    async fn active(&self, tenant: &str) -> anyhow::Result<Option<memhouse_core::policy::PolicySpecRecord>> {
        self.inner.active(tenant).await
    }
    async fn active_layers(&self, tenant: &str) -> anyhow::Result<Vec<memhouse_core::policy::PolicySpecRecord>> {
        use std::sync::atomic::Ordering::SeqCst;
        let n = self.reads.fetch_add(1, SeqCst) + 1;
        let mut all = self.inner.active_layers(tenant).await?;
        if n == self.away_on.load(SeqCst) {
            all.retain(|r| memhouse_core::policy::layer_key_of(&r.spec).is_empty());
        }
        Ok(all)
    }
    async fn history_in(&self, tenant: &str, layer: &str, limit: usize) -> anyhow::Result<Vec<memhouse_core::policy::PolicyActivation>> {
        self.inner.history_in(tenant, layer, limit).await
    }
}

/// Findings 4906373803 and 4906373809: a template command takes the layer versions its
/// commit is held to from the read its conflicts were found in. With two reads, a team
/// layer that was away for one of them would pass the commit unchecked (an install) or
/// leave the rollback's audit without what it overrides.
#[tokio::test]
async fn a_template_commands_layer_condition_is_of_the_read_its_conflicts_are_from() {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir().unwrap();
    let (mut e, key) = keyed(dir.path()).await;
    let reads = Arc::new(LayerReads { inner: memhouse_core::policy::StorePolicies(e.store.clone()), reads: Default::default(), away_on: Default::default() });
    e.policy_source = reads.clone();
    let arm = |away_on: usize| {
        reads.reads.store(0, SeqCst);
        reads.away_on.store(away_on, SeqCst);
    };
    let team =
        |chars: u32| memhouse_core::policy::parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\nteam = \"support\"\n[write_gate]\nmax_content_chars = {chars}")).unwrap();
    // A first install whose policy sets what the team will set, while the team has no layer.
    let v1 = package("helpdesk", "1.0.0", Some("write_gate:\n  max_content_chars: 4000\n"), &["basics"], Some(&key));
    let org1 = e.template_install(T, &v1, "ops:ada", STRICT).await.unwrap().policy_version.unwrap();
    let rec = e.policy_propose(T, &team(3000), "ops:dee", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:dee").await.unwrap();

    // An upgrade whose policy would override the team's setting. The team layer is away for
    // a second read of the layers, if the command makes one: it makes none, so the conflict
    // is found against the layer that is there, and the upgrade is refused.
    let strict = package("helpdesk", "2.0.0", Some("write_gate:\n  max_content_chars: 2000\n"), &["basics"], Some(&key));
    let before = state(&e, T).await;
    arm(2);
    says(e.template_plan(T, &strict, "ops:ada", STRICT, true).await.map(|_| ()), "overrides 1 setting of lower layers");
    assert_eq!(reads.reads.load(SeqCst), 1, "the layers were read more than once: the condition and the conflicts are of different reads");
    assert_eq!(state(&e, T).await.rows, before.rows);
    // The other way round: the one read misses the team layer, so no conflict is found, and
    // the commit is held to that same read (no team layer) and refused.
    arm(1);
    let plan = e.template_plan(T, &strict, "ops:ada", STRICT, true).await.unwrap();
    assert_eq!((reads.reads.load(SeqCst), plan.commit.if_layers.clone()), (1, Some(vec![])));
    says(e.template_commit(plan).await, "the tenant's team and agent policy layers changed");

    // An upgrade the team's layer does not conflict with (5000 over the team's 3000). The
    // condition is the team layer's activation, not only its version.
    let team_at = |e: Engine| async move { memhouse_core::template_install::PolicyBase::of(e.policy_source.history_in(T, "team:support", 1).await.unwrap().first()).unwrap() };
    let plain = package("helpdesk", "2.0.0", Some("write_gate:\n  max_content_chars: 5000\n"), &["basics"], Some(&key));
    arm(0);
    let plan = e.template_plan(T, &plain, "ops:ada", STRICT, true).await.unwrap();
    let at = team_at(e.clone()).await;
    assert_eq!((at.version, plan.commit.if_layers.clone()), (Some(rec.version), Some(vec![("team:support".to_string(), at)])));
    e.template_commit(plan).await.unwrap();
    // The team then sets 4500, under the tenant's 5000. A rollback of the upgrade goes back
    // to the first policy (4000), which overrides that setting (finding 4906900988: a
    // rollback that overrides nothing would pass these checks without writing `overridden`).
    let rec = e.policy_propose(T, &team(4500), "ops:dee", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:dee").await.unwrap();
    // The rollback reads the layers once, for its conflicts and its condition; when that
    // read missed the team layer, the commit is refused instead of written with an audit
    // event that names nothing overridden.
    arm(1);
    let plan = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    assert_eq!((reads.reads.load(SeqCst), plan.commit.if_layers.clone()), (1, Some(vec![])));
    says(e.template_commit(plan).await, "the tenant's team and agent policy layers changed");
    let rollbacks =
        |e: Engine| async move { e.store.audit_log(T, 10_000).await.unwrap().into_iter().filter(|a| a.action == "policy.rollback").map(|a| a.detail).collect::<Vec<_>>() };
    assert!(rollbacks(e.clone()).await.is_empty(), "the refused commit wrote no audit event");
    arm(0);
    let plan = e.template_rollback_plan(T, "helpdesk", "ops:cy").await.unwrap();
    let at = team_at(e.clone()).await;
    assert_eq!((reads.reads.load(SeqCst), at.version, plan.commit.if_layers.clone()), (1, Some(rec.version), Some(vec![("team:support".to_string(), at)])));
    let r = e.template_commit(plan).await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version), ("rolled_back", Some(org1)));
    // The override does not hold the rollback up, and its audit event records it: which
    // field, of which layer, and that the tenant's policy wins. The value that wins is the
    // spec's the event goes back to (`to`): 4000, which is what the team's callers now run.
    let events = rollbacks(e.clone()).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!((events[0]["to"].clone(), events[0]["layer"].clone()), (serde_json::json!(org1), serde_json::json!("org")));
    assert_eq!(
        events[0]["overridden"],
        serde_json::json!([{ "path": "write_gate.max_content_chars", "upper": "org", "lower": "team:support", "rule": "overridden", "winner": "org" }]),
        "{events:?}"
    );
    let team_only = e.policy_effective(T, Some("support"), None).await.unwrap();
    assert_eq!(team_only.policy.policy.write_gate.max_content_chars, 4000);
}
