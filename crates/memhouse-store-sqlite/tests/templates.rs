// SPDX-License-Identifier: Apache-2.0
//! Template packages through the engine on the Lite store (G24; TPL-01, TR-TPL-01): install,
//! upgrade and rollback with their policy, suites, rows and audit events; what is refused and
//! that a refusal writes nothing. Signing keys are generated here, in memory. The same
//! sequence runs on Postgres in the governance suite (`template_checks.rs`).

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
    assert_eq!(r.active.as_ref().map(|a| (a.signer.as_str(), a.version.as_str(), a.policy_version)), Some(("builtin", "1.0.0", Some(1))));
    assert_eq!(e.policy_for(T).await.unwrap().policy.ranking.recency_weight, 0.05);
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
    let r = e.template_install(T, &sales, "ops:ada", InstallOptions { allow_unsigned: false, replace: true }).await.unwrap();
    assert_eq!((r.previous.as_ref().map(|p| p.name.as_str()), r.policy_version), (Some("support"), Some(2)));
    says(e.template_rollback(T, "support", "ops:ada").await, "sales@1.0.0 is");
    let r = e.template_rollback(T, "sales", "ops:ada").await.unwrap();
    assert_eq!((r.active.as_ref().map(|a| a.name.as_str()), r.policy.as_str(), r.policy_version), (Some("support"), "rolled_back", Some(1)));

    // A policy the operator activated since is not the template's to take back.
    let own = memhouse_core::policy::parse_spec(&format!("name = \"own\"\n[scope]\ntenant = \"{T}\"\n[ranking]\nrecency_weight = 0.2\n")).unwrap();
    let rec = e.policy_propose(T, &own, "ops:ada", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:ada").await.unwrap();
    let r = e.template_rollback(T, "support", "ops:ada").await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version, r.active.is_none()), ("kept", Some(rec.version), true));

    // A command that stopped after its policy step: the policy is active, no row says so.
    // Running it again completes it without a second policy version.
    let before = e.policy_source.specs(T).await.unwrap().len();
    let spec = sales.policy_spec(T).unwrap().unwrap();
    let rec = e.policy_propose(T, &spec, "ops:ada", None).await.unwrap();
    e.policy_approve(T, rec.version, "ops:ada").await.unwrap();
    assert!(e.template_active(T).await.unwrap().is_none());
    let r = e.template_install(T, &sales, "ops:ada", STRICT).await.unwrap();
    assert_eq!((r.policy.as_str(), r.policy_version), ("reused", Some(rec.version)));
    assert_eq!(e.policy_source.specs(T).await.unwrap().len(), before + 1);

    // What can be installed: the five built-in packages, each trusted; and the registry's.
    let key = PrivateKey::generate();
    let registry = memhouse_core::template_pkg::Registry::new(e.cfg.templates.registry());
    registry.publish(&package("helpdesk", "2.0.0", None, &["basics"], Some(&key))).unwrap();
    registry.publish(&package("support", "1.5.0", None, &[], None)).unwrap();
    let list = e.template_list(T).await.unwrap();
    assert_eq!(list.active.as_ref().map(|a| a.name.as_str()), Some("sales"));
    assert_eq!(list.available.iter().filter(|a| a.source == "builtin" && a.trusted && a.signer == "builtin").count(), 5);
    let helpdesk = list.available.iter().find(|a| a.name == "helpdesk").unwrap();
    assert_eq!((helpdesk.source.as_str(), helpdesk.trusted, helpdesk.signer.clone()), ("registry", false, format!("untrusted:{}", key.public().id())));
    // The highest version of a name wins, wherever it is; a version can be asked for.
    assert_eq!(memhouse_core::template_install::resolve(&e.cfg, "support", None).unwrap().manifest.version, "1.5.0");
    assert!(memhouse_core::template_install::resolve(&e.cfg, "support", Some("1.0.0")).unwrap().is_builtin());
    says(memhouse_core::template_install::resolve(&e.cfg, "support", Some("3.0.0")), "not found");
    says(memhouse_core::template_install::resolve(&e.cfg, "../support", None), "not a template name");
}
