// SPDX-License-Identifier: Apache-2.0
//! The template routes (G24, API 1.15): what is listed, install, upgrade and rollback from the
//! server's registry, who may call them, and that an installed template's guidance is what an
//! agent is told over MCP. On a throwaway Lite file; the signing key is generated here.

use axum::body::Body;
use axum::http::Request;
use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::identity::{perm, Principal, PrincipalKind};
use memhouse_core::template_pkg::{Package, PrivateKey, Registry};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const BOOTSTRAP: &str = "mh_templates_bootstrap_key"; // secret-scan: allow (fake fixture)

async fn call(router: &axum::Router, method: &str, path: &str, key: &str, body: Option<Value>) -> (u16, Value) {
    let req = Request::builder().method(method).uri(path).header("authorization", format!("Bearer {key}"));
    let req = match body {
        Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())).unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let text = String::from_utf8(axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn package(version: &str, key: Option<&PrivateKey>) -> Package {
    let files = [
        (
            "template.yaml".to_string(),
            format!(
                "name: helpdesk\nversion: {version}\ntitle: Help desk\nsubject_hint: \"ticket:<id>\"\ndefault_subject: \"ticket:none\"\nredact: [secret]\ntags: [issue, fix]\n"
            )
            .into_bytes(),
        ),
        ("guidance.md".to_string(), format!("Help desk guidance, version {version}.\n").into_bytes()),
        ("policy.yaml".to_string(), b"ranking:\n  recency_weight: 0.07\n".to_vec()),
    ];
    let mut p = Package::from_files(files.into_iter().collect()).unwrap();
    if let Some(key) = key {
        p.signature = Some(key.sign(&p));
    }
    p
}

async fn instructions(router: &axum::Router, key: &str) -> String {
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } } });
    let (status, body) = call(router, "POST", "/mcp", key, Some(init)).await;
    assert_eq!(status, 200, "{body}");
    body["result"]["instructions"].as_str().expect("instructions").to_string()
}

#[tokio::test]
async fn templates_are_listed_installed_upgraded_and_rolled_back_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let key = PrivateKey::generate();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    cfg.templates.registry_dir = dir.path().join("registry").display().to_string();
    cfg.templates.trusted_keys = vec![key.public().to_string()];
    let registry = Registry::new(cfg.templates.registry());
    registry.publish(&package("1.0.0", Some(&key)), &[]).unwrap();
    registry.publish(&package("1.1.0", Some(&key)), &[]).unwrap();
    registry.publish(&package("2.0.0", None), &[]).unwrap();
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = Engine::new(store, embedder, None, cfg);
    let router = memhouse_server::router(engine.clone());

    // Nothing installed: the configuration's template (none: personal) is what an agent is told.
    let (status, list) = call(&router, "GET", "/v1/templates", BOOTSTRAP, None).await;
    assert_eq!((status, list.get("active"), list["installs"].as_array().map(Vec::len)), (200, None, Some(0)), "{list}");
    let available: Vec<String> = list["available"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| format!("{}@{} {} {}", t["name"].as_str().unwrap(), t["version"].as_str().unwrap(), t["source"].as_str().unwrap(), t["trusted"]))
        .collect();
    assert_eq!(
        available,
        [
            "personal@1.0.0 builtin true",
            "coding@1.0.0 builtin true",
            "support@1.0.0 builtin true",
            "sales@1.0.0 builtin true",
            "success@1.0.0 builtin true",
            "helpdesk@1.0.0 registry true",
            "helpdesk@1.1.0 registry true",
            "helpdesk@2.0.0 registry false"
        ]
    );
    assert!(instructions(&router, BOOTSTRAP).await.contains("Template: Personal assistant ."));

    // Who may: reading needs policy:read; an install both proposes and approves a policy. (An
    // administrator's keys, so that the key's permissions are what decides.)
    let mut p = Principal::new("admin:limited", &engine.cfg.memory.tenant, PrincipalKind::Admin, "test");
    p.subjects = vec!["*".into()];
    engine.store.principal_put(&p).await.unwrap();
    let keyed = |perms: Vec<&str>| memhouse_core::identity::new_key("admin:limited", perms.into_iter().map(String::from).collect(), None, "test");
    let (k, memory_only) = keyed(vec![perm::READ, perm::WRITE]);
    engine.store.api_key_put(&k).await.unwrap();
    let (k, proposer) = keyed(vec![perm::POLICY_READ, perm::POLICY_PROPOSE]);
    engine.store.api_key_put(&k).await.unwrap();
    assert_eq!(call(&router, "GET", "/v1/templates", &memory_only, None).await.0, 403);
    assert_eq!(call(&router, "GET", "/v1/templates", &proposer, None).await.0, 200);
    for path in ["/v1/templates/helpdesk/install", "/v1/templates/helpdesk/upgrade", "/v1/templates/helpdesk/rollback"] {
        for key in [&memory_only, &proposer] {
            let (status, body) = call(&router, "POST", path, key, None).await;
            assert_eq!((status, body["code"].as_str()), (403, Some("forbidden")), "{path}");
        }
    }
    let anonymous = router.clone().oneshot(Request::builder().method("POST").uri("/v1/templates/helpdesk/install").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(anonymous.status().as_u16(), 401);
    assert!(engine.template_active(&engine.cfg.memory.tenant).await.unwrap().is_none());

    // Install a version by name; the highest one is unsigned and is not taken without the flag.
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/install", BOOTSTRAP, None).await;
    assert_eq!((status, body["code"].as_str()), (403, Some("forbidden")), "{body}");
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/install", BOOTSTRAP, Some(json!({ "version": "1.0.0" }))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (body["action"].as_str(), body["policy"].as_str(), body["policy_version"].as_u64(), body["active"]["signer"].as_str()),
        (Some("install"), Some("activated"), Some(1), Some(key.public().id().as_str()))
    );
    assert_eq!(body["active"]["installed_by"], "admin:bootstrap");
    let told = instructions(&router, BOOTSTRAP).await;
    assert!(told.contains("Template: Help desk . Subjects look like `ticket:<id>`") && told.contains("Help desk guidance, version 1.0.0. Suggested tags: issue, fix."), "{told}");
    // The policy routes show it as a version of the tenant's policy.
    let (_, policies) = call(&router, "GET", "/v1/policies", BOOTSTRAP, None).await;
    assert_eq!(
        (policies["active"].as_u64(), policies["specs"][0]["name"].as_str(), policies["running"]["policy"]["ranking"]["recency_weight"].as_f64().map(|w| (w * 100.0).round())),
        (Some(1), Some("template.helpdesk-1.0.0"), Some(7.0))
    );

    // Errors keep their codes.
    assert_eq!(call(&router, "POST", "/v1/templates/helpdesk/install", BOOTSTRAP, Some(json!({ "version": "1.0.0" }))).await.0, 409);
    assert_eq!(call(&router, "POST", "/v1/templates/sales/install", BOOTSTRAP, None).await.0, 409);
    assert_eq!(call(&router, "POST", "/v1/templates/nothing/install", BOOTSTRAP, None).await.0, 404);
    assert_eq!(call(&router, "POST", "/v1/templates/..%2Fx/install", BOOTSTRAP, None).await.0, 400);
    assert_eq!(call(&router, "POST", "/v1/templates/helpdesk/install", BOOTSTRAP, Some(json!({ "versio": "1.0.0" }))).await.0, 400);
    assert_eq!(call(&router, "POST", "/v1/templates/helpdesk/upgrade", BOOTSTRAP, Some(json!({ "version": "1.0.0" }))).await.0, 400);
    assert_eq!(call(&router, "POST", "/v1/templates/helpdesk/upgrade", BOOTSTRAP, Some(json!({ "replace": true }))).await.0, 400);
    assert_eq!(call(&router, "POST", "/v1/templates/sales/rollback", BOOTSTRAP, None).await.0, 404);
    // A body over the size limit is refused as every error is, in JSON with a code, not in
    // the plain text of the framework.
    for path in ["/v1/templates/helpdesk/install", "/v1/templates/helpdesk/upgrade"] {
        let big = Request::builder().method("POST").uri(path).header("authorization", format!("Bearer {BOOTSTRAP}")).body(Body::from(vec![b' '; (2 << 20) + 1])).unwrap();
        let resp = router.clone().oneshot(big).await.unwrap();
        let status = resp.status().as_u16();
        let text = String::from_utf8(axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        let body: Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("{path}: the refusal is not JSON: {text}"));
        assert_eq!((status, body["code"].as_str()), (400, Some("invalid_request")), "{path}: {body}");
        assert!(body["error"].as_str().is_some_and(|e| !e.is_empty()), "{body}");
    }

    // Upgrade to a named version, then to the highest (unsigned: only on the caller's word).
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/upgrade", BOOTSTRAP, Some(json!({ "version": "1.1.0" }))).await;
    assert_eq!((status, body["active"]["version"].as_str(), body["previous"]["status"].as_str()), (200, Some("1.1.0"), Some("superseded")), "{body}");
    assert_eq!(call(&router, "POST", "/v1/templates/helpdesk/upgrade", BOOTSTRAP, None).await.0, 403);
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/upgrade", BOOTSTRAP, Some(json!({ "allow_unsigned": true }))).await;
    assert_eq!((status, body["active"]["version"].as_str(), body["active"]["signer"].as_str()), (200, Some("2.0.0"), Some("unsigned")), "{body}");
    assert!(instructions(&router, BOOTSTRAP).await.contains("version 2.0.0."));

    // Rollback, twice: 1.1.0 again, then 1.0.0.
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/rollback", BOOTSTRAP, None).await;
    assert_eq!(
        (status, body["active"]["version"].as_str(), body["policy"].as_str(), body["policy_version"].as_u64()),
        (200, Some("1.1.0"), Some("rolled_back"), Some(2)),
        "{body}"
    );
    let (_, body) = call(&router, "POST", "/v1/templates/helpdesk/rollback", BOOTSTRAP, None).await;
    assert_eq!((body["active"]["version"].as_str(), body["policy_version"].as_u64()), (Some("1.0.0"), Some(1)), "{body}");
    assert!(instructions(&router, BOOTSTRAP).await.contains("version 1.0.0."));
    let (_, list) = call(&router, "GET", "/v1/templates", BOOTSTRAP, None).await;
    let states: Vec<String> = list["installs"].as_array().unwrap().iter().map(|i| format!("{} {}", i["version"].as_str().unwrap(), i["status"].as_str().unwrap())).collect();
    assert_eq!(states, ["2.0.0 rolled_back", "1.1.0 rolled_back", "1.0.0 active"]);
    assert_eq!(list["active"]["version"], "1.0.0");
    // No answer holds the content of a suite or a key.
    assert!(list["installs"][0].get("guidance").is_none() && list["installs"][0]["suites"].as_array().is_some_and(Vec::is_empty));

    // Every step is in the audit log under the caller.
    let log = engine.store.audit_log(&engine.cfg.memory.tenant, 1000).await.unwrap();
    let count = |action: &str| log.iter().filter(|a| a.action == action && a.actor == "admin:bootstrap").count();
    assert_eq!((count("template.install"), count("template.upgrade"), count("template.rollback")), (1, 2, 2));
    assert!(count("template.refuse") >= 2);

    // An upgrade that is under way (its command stopped after it began): it is listed as
    // `installing`, it is not the tenant's template nor what an agent is told, and the
    // routes complete it or take it back.
    let tenant = engine.cfg.memory.tenant.clone();
    let opts = memhouse_core::template_install::InstallOptions::default();
    let begin = || async { engine.template_claim(engine.template_plan(&tenant, &package("1.1.0", Some(&key)), "ops:cli", opts, true).await.unwrap()).await.unwrap() };
    begin().await;
    let (_, list) = call(&router, "GET", "/v1/templates", BOOTSTRAP, None).await;
    assert_eq!(
        (list["installs"][0]["version"].as_str(), list["installs"][0]["status"].as_str(), list["installs"][0]["in_progress"].as_str(), list["active"]["version"].as_str()),
        (Some("1.1.0"), Some("installing"), Some("upgrade"), Some("1.0.0")),
        "{list}"
    );
    assert!(list["active"].get("in_progress").is_none() && instructions(&router, BOOTSTRAP).await.contains("version 1.0.0."));
    // Another command waits for it, as a conflict that says how to go on.
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/upgrade", BOOTSTRAP, Some(json!({ "allow_unsigned": true }))).await;
    assert_eq!((status, body["code"].as_str()), (409, Some("conflict")), "{body}");
    assert!(body["error"].as_str().is_some_and(|e| e.contains("under way")), "{body}");
    // A rollback takes it back; the active install stays.
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/rollback", BOOTSTRAP, None).await;
    assert_eq!(
        (status, body["active"]["version"].as_str(), body["previous"]["version"].as_str(), body["previous"]["status"].as_str()),
        (200, Some("1.0.0"), Some("1.1.0"), Some("rolled_back")),
        "{body}"
    );
    // Begun again, the same upgrade over HTTP completes it.
    let row = begin().await.row().map(|r| r.id.to_string());
    let (status, body) = call(&router, "POST", "/v1/templates/helpdesk/upgrade", BOOTSTRAP, Some(json!({ "version": "1.1.0" }))).await;
    assert_eq!(
        (status, body["active"]["version"].as_str(), body["active"]["status"].as_str(), body["active"]["id"].as_str().map(String::from)),
        (200, Some("1.1.0"), Some("active"), row),
        "{body}"
    );
    assert!(body["active"].get("in_progress").is_none() && instructions(&router, BOOTSTRAP).await.contains("version 1.1.0."));
}
