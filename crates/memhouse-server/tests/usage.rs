// SPDX-License-Identifier: Apache-2.0
//! `GET /v1/usage` over HTTP (G25; ECON-01, ECON-06; API 1.17): the usage report of the
//! caller's own tenant, for a caller with `ops:read`; a write refused at the storage quota
//! answers `507 quota_exceeded`; the stage of a model budget. On a throwaway Lite file.

use axum::body::Body;
use axum::http::Request;
use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::economics::Limit;
use memhouse_core::identity::{perm, Principal, PrincipalKind};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const BOOTSTRAP: &str = "mh_usage_bootstrap_key"; // secret-scan: allow (fake fixture)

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
async fn usage_is_reported_to_ops_readers_of_the_tenant_and_a_quota_has_its_own_code() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    cfg.governance.audit_reads = false;
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = Engine::new(store, embedder, None, cfg);
    let tenant = engine.cfg.memory.tenant.clone();
    let router = memhouse_server::router(engine.clone());

    let key = |id: &str, kind: PrincipalKind, perms: Vec<&str>| {
        let (engine, tenant, id) = (engine.clone(), tenant.clone(), id.to_string());
        let perms: Vec<String> = perms.into_iter().map(String::from).collect();
        async move {
            engine.store.principal_put(&Principal::new(&id, &tenant, kind, "test")).await.unwrap();
            let (k, secret) = memhouse_core::identity::new_key(&id, perms, None, "test");
            engine.store.api_key_put(&k).await.unwrap();
            secret
        }
    };
    let agent = key("agent:writer", PrincipalKind::Agent, vec![perm::READ, perm::WRITE, perm::FORGET]).await;
    let ops = key("admin:ops", PrincipalKind::Admin, vec![perm::OPS]).await;

    // Two writes and a recall by the agent, over HTTP.
    for text in ["Dana is a nurse at the city hospital.", "The office is on the third floor."] {
        let (status, body) = call(&router, "POST", "/v1/remember", &agent, Some(json!({ "subject": "user:dana", "content": text, "wait": true }))).await;
        assert_eq!(status, 200, "{body}");
    }
    let (status, recalled) = call(&router, "POST", "/v1/recall", &agent, Some(json!({ "subject": "user:dana", "query": "where does Dana work" }))).await;
    assert_eq!(status, 200, "{recalled}");
    let injected: u64 = recalled["hits"].as_array().unwrap().iter().map(|h| memhouse_core::engine::approx_tokens(h["memory"]["content"].as_str().unwrap()) as u64).sum();
    engine.usage_flush().await.unwrap();

    // The report needs `ops:read`; the agent that made the calls has none.
    let (status, e) = call(&router, "GET", "/v1/usage", &agent, None).await;
    assert_eq!((status, &e["code"]), (403, &json!("forbidden")), "{e}");
    let (status, u) = call(&router, "GET", "/v1/usage?group_by=agent", &ops, None).await;
    assert_eq!(status, 200, "{u}");
    assert_eq!(u["tenant"], json!(tenant));
    let ops_of =
        |u: &Value, op: &str| u["operations"].as_array().unwrap().iter().find(|o| o["op"] == op && o["outcome"] == "ok").map(|o| o["count"].as_u64().unwrap()).unwrap_or(0);
    assert_eq!((ops_of(&u["totals"], "remember"), ops_of(&u["totals"], "recall"), &u["totals"]["tokens_injected"]), (2, 1, &json!(injected)), "{u}");
    let by_agent = u["by_agent"].as_array().unwrap();
    assert_eq!(by_agent.len(), 1, "{u}");
    assert_eq!((&by_agent[0]["principal"], ops_of(&by_agent[0], "remember")), (&json!("agent:writer"), 2));
    assert_eq!((&u["totals"]["estimates"]["estimate"], &u["budget"]["stage"], &u["storage"]["records"]), (&json!(true), &json!("normal"), &json!(2)), "{u}");
    assert!(u["budget"]["spend"].get("limit_usd").is_none() && u["coverage"]["notes"].as_array().is_some_and(|n| !n.is_empty()));
    // A window and a grouping that cannot be read are the caller's mistake.
    let (status, e) = call(&router, "GET", "/v1/usage?group_by=subject", &ops, None).await;
    assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{e}");
    let (status, e) = call(&router, "GET", "/v1/usage?from=yesterday", &ops, None).await;
    assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{e}");
    let (status, e) = call(&router, "GET", "/v1/usage?from=2026-12-02T00:00:00Z&to=2026-12-01T00:00:00Z", &ops, None).await;
    assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{e}");
    // The report is of the caller's tenant only: another tenant's reader sees none of it.
    engine.store.principal_put(&Principal::new("admin:other", "globex", PrincipalKind::Admin, "test")).await.unwrap();
    let (k, other) = memhouse_core::identity::new_key("admin:other", vec![perm::OPS.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();
    let (status, o) = call(&router, "GET", "/v1/usage", &other, None).await;
    assert_eq!((status, &o["tenant"], &o["totals"]["operations"], &o["storage"]["records"]), (200, &json!("globex"), &json!([]), &json!(0)), "{o}");

    // The storage quota: `507 quota_exceeded`, nothing written; reads and deletions answer.
    engine.budget_set(&tenant, None, Some(Limit::Capped(2)), None, "ops:lee", "test quota").await.unwrap();
    let (status, e) = call(&router, "POST", "/v1/remember", &agent, Some(json!({ "subject": "user:dana", "content": "Bruno the dog is seven years old.", "wait": true }))).await;
    assert_eq!((status, &e["code"]), (507, &json!("quota_exceeded")), "{e}");
    let (status, r) = call(&router, "POST", "/v1/recall", &agent, Some(json!({ "subject": "user:dana", "query": "the office" }))).await;
    assert!(status == 200 && !r["hits"].as_array().unwrap().is_empty(), "{r}");
    let id = r["hits"][0]["memory"]["id"].as_str().unwrap().to_string();
    let (status, f) = call(&router, "POST", "/v1/forget", &agent, Some(json!({ "id": id }))).await;
    assert_eq!((status, &f["deleted"]), (200, &json!(1)), "{f}");
    let (_, u) = call(&router, "GET", "/v1/usage", &ops, None).await;
    assert_eq!((&u["budget"]["quota"]["max_records"], &u["budget"]["quota"]["exceeded"], &u["budget"]["quota"]["records"]), (&json!(2), &json!(false), &json!(1)), "{u}");

    // The model budget, as an operator set it: the report has the stage and the limit.
    engine.budget_set(&tenant, Some(Limit::Capped(0)), None, None, "ops:lee", "test cap").await.unwrap();
    let (_, u) = call(&router, "GET", "/v1/usage", &ops, None).await;
    assert_eq!((&u["budget"]["stage"], &u["budget"]["spend"]["limit_usd"], &u["budget"]["spend"]["refused_calls"]), (&json!("capped"), &json!(0.0), &json!(0)), "{u}");
}
