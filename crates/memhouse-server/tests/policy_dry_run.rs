// SPDX-License-Identifier: Apache-2.0
//! Policy dry run over HTTP (G24, POL-05; API 1.17): `POST /v1/policies/dry-run` reports what
//! a candidate would change without changing it, needs `policy:propose` (and `memory:read`
//! for content), answers `400` for a spec that does not compile, and a proposal of the same
//! spec then shows the dry run. On a throwaway Lite file.

use axum::body::Body;
use axum::http::Request;
use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::identity::{perm, Principal, PrincipalKind};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const BOOTSTRAP: &str = "mh_dry_run_bootstrap_key"; // secret-scan: allow (fake fixture)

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

#[tokio::test]
async fn a_dry_run_reports_over_http_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = Engine::new(store, embedder, None, cfg);
    let tenant = engine.cfg.memory.tenant.clone();
    let router = memhouse_server::router(engine.clone());

    // Two administrators' keys: one that may propose policies and read nothing, one that may
    // only read and write memory.
    engine.store.principal_put(&Principal::new("admin:policy", &tenant, PrincipalKind::Admin, "test")).await.unwrap();
    let (k, policy_only) = memhouse_core::identity::new_key("admin:policy", vec![perm::POLICY_PROPOSE.into(), perm::POLICY_READ.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();
    engine.store.principal_put(&Principal::new("admin:memory", &tenant, PrincipalKind::Admin, "test")).await.unwrap();
    let (k, memory_only) = memhouse_core::identity::new_key("admin:memory", vec![perm::READ.into(), perm::WRITE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();

    let write = |content: &str, kind: &str| json!({ "subject": "customer:1", "content": content, "kind": kind, "wait": true });
    let (status, doc) = call(&router, "POST", "/v1/memories", BOOTSTRAP, Some(write("The framework contract runs to the end of the decade.", "document"))).await;
    assert_eq!((status, &doc["status"]), (200, &json!("committed")), "{doc}");
    let (status, _) = call(&router, "POST", "/v1/memories", BOOTSTRAP, Some(write("Ana keeps her registered office in Lisbon.", "semantic"))).await;
    assert_eq!(status, 200);

    let spec = json!({ "name": "no-documents", "scope": { "tenant": tenant }, "memory_types": { "allowed": ["semantic", "preference", "episodic", "working"] } });
    let audit_before = engine.store.audit_log(&tenant, 1000).await.unwrap().len();
    let (status, r) = call(&router, "POST", "/v1/policies/dry-run", &policy_only, Some(json!({ "spec": spec, "queries": ["Until when does the framework contract run?"] }))).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!((&r["layer"], &r["outcome"], &r["gate"]["status"]), (&json!("org"), &json!("evaluated"), &json!("not_run")), "{r}");
    assert_eq!((&r["coverage"]["records_examined"], &r["writes"]["would_refuse"], &r["writes"]["changes"][0]["class"]), (&json!(2), &json!(1), &json!("kind")), "{r}");
    assert_eq!(r["writes"]["changes"][0]["sample"][0]["id"], doc["id"]);
    assert!(r["writes"]["changes"][0]["sample"][0].get("content").is_none());
    assert_eq!((&r["recall"]["probes"], &r["recall"]["sources"]["operator"]), (&json!(1), &json!(1)), "{r}");
    // One audit event, by the caller; no version, no activation.
    let audit = engine.store.audit_log(&tenant, 1000).await.unwrap();
    assert_eq!(audit.len(), audit_before + 1);
    assert_eq!((audit[0].action.as_str(), audit[0].actor.as_str()), ("policy.dry_run", "admin:policy"));
    let (_, status_body) = call(&router, "GET", "/v1/policies", BOOTSTRAP, None).await;
    assert_eq!(status_body["specs"], json!([]));
    assert!(status_body.get("active").is_none());

    // Content needs `memory:read`; a dry run needs `policy:propose`.
    let with_content = json!({ "spec": spec, "show_content": true });
    let (status, e) = call(&router, "POST", "/v1/policies/dry-run", &policy_only, Some(with_content.clone())).await;
    assert_eq!((status, &e["code"]), (403, &json!("forbidden")), "{e}");
    let (status, e) = call(&router, "POST", "/v1/policies/dry-run", &memory_only, Some(json!({ "spec": spec }))).await;
    assert_eq!((status, &e["code"]), (403, &json!("forbidden")), "{e}");
    let (status, r) = call(&router, "POST", "/v1/policies/dry-run", BOOTSTRAP, Some(with_content)).await;
    assert_eq!(status, 200, "{r}");
    assert!(r["writes"]["changes"][0]["sample"][0]["content"].as_str().is_some_and(|c| c.starts_with("The framework contract")), "{r}");

    // A spec that does not compile, a bound out of range and an unknown field are `400`.
    let loose = json!({ "spec": { "name": "loose", "scope": { "tenant": tenant }, "write_gate": { "quarantine_injection": false } } });
    let (status, e) = call(&router, "POST", "/v1/policies/dry-run", BOOTSTRAP, Some(loose)).await;
    assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{e}");
    assert!(e["error"].as_str().is_some_and(|m| m.contains("does not compile")), "{e}");
    for bad in [json!({ "spec": spec, "limit": 0 }), json!({ "spec": spec, "since": "7d" })] {
        let (status, _) = call(&router, "POST", "/v1/policies/dry-run", BOOTSTRAP, Some(bad)).await;
        assert_eq!(status, 400);
    }

    // The proposal of the same spec shows its dry run, as the status does.
    let (status, rec) = call(&router, "POST", "/v1/policies", BOOTSTRAP, Some(json!({ "spec": spec }))).await;
    assert_eq!(status, 200, "{rec}");
    assert_eq!((&rec["dry_run"]["would_refuse"], &rec["dry_run"]["gate"], &rec["dry_run"]["spec_hash"]), (&json!(1), &json!("not_run"), &rec["spec_hash"]), "{rec}");
    let (_, status_body) = call(&router, "GET", "/v1/policies", BOOTSTRAP, None).await;
    assert_eq!(status_body["specs"][0]["dry_run"]["records_examined"], 2);
}
