// SPDX-License-Identifier: Apache-2.0
//! The metadata keys the engine writes on a record are the engine's: a caller that sets one over
//! HTTP does not change what exact deduplication answers. On a throwaway Lite file.

use axum::body::Body;
use axum::http::Request;
use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::identity::{perm, Principal, PrincipalKind};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const BOOTSTRAP: &str = "mh_dedup_bootstrap_key"; // secret-scan: allow (fake fixture)
const BOT: &str = "agent:support-bot";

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

/// Finding 4907425662: `rejected_for` is the worker's mark of a record it rejected for its
/// size, and exact deduplication does not answer with such a record. A caller cannot set
/// the mark itself: it is dropped at admission, so a record a reviewer rejected still
/// answers a repeat of its content as its duplicate.
#[tokio::test]
async fn a_callers_rejected_for_is_dropped_and_does_not_undo_deduplication() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    // An agent's write waits for a reviewer.
    cfg.access.admission = serde_json::from_value(json!("review")).unwrap();
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = Engine::new(store, embedder, None, cfg);
    let tenant = engine.cfg.memory.tenant.clone();
    let router = memhouse_server::router(engine.clone());
    engine.store.principal_put(&Principal::new(BOT, &tenant, PrincipalKind::Agent, "test")).await.unwrap();
    let (k, bot_key) = memhouse_core::identity::new_key(BOT, vec![perm::READ.into(), perm::WRITE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();

    let write = json!({
        "subject": "customer:1",
        "content": "The customer asked for refunds to be approved by a second agent",
        "wait": true,
        "metadata": { "rejected_for": "write_gate.max_content_chars", "ticket": "T-1", "promoted_from": ["0190a1b2-0000-7000-8000-000000000001"] },
    });
    let (status, first) = call(&router, "POST", "/v1/remember", &bot_key, Some(write.clone())).await;
    assert_eq!((status, &first["status"]), (200, &json!("candidate")), "{first}");
    let id: uuid::Uuid = first["id"].as_str().unwrap().parse().unwrap();
    let stored = engine.store.get(&tenant, id).await.unwrap().unwrap();
    assert_eq!(stored.metadata.get("ticket"), Some(&json!("T-1")), "a caller's own keys are stored as given");
    assert!(stored.metadata.get("rejected_for").is_none() && stored.metadata.get("promoted_from").is_none(), "{}", stored.metadata);
    // A reviewer rejects it. The same write again is answered with the rejected record,
    // not written anew as if the worker had rejected the first for its size.
    let (status, done) = call(&router, "POST", "/v1/review", BOOTSTRAP, Some(json!({ "id": id, "action": "reject", "reason": "not a rule" }))).await;
    assert_eq!((status, &done["status"]), (200, &json!("rejected")), "{done}");
    let (status, again) = call(&router, "POST", "/v1/remember", &bot_key, Some(write)).await;
    assert_eq!((status, &again["id"], &again["status"], &again["deduplicated"]), (200, &first["id"], &json!("rejected"), &json!(true)), "{again}");
}
