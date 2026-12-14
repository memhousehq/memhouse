// SPDX-License-Identifier: Apache-2.0
//! Plain-language policy authoring over HTTP (G24, POL-02; API 1.18): `POST /v1/policies/draft`
//! returns a candidate spec with the text beside it and the coverage flags, stores and
//! activates nothing, needs `policy:propose`, and answers `400` for a text out of bounds. The
//! model is a scripted fake in this process. On a throwaway Lite file.

use axum::body::Body;
use axum::http::Request;
use memhouse_conformance::fakes::{HashEmbedder, ScriptedChat};
use memhouse_core::identity::{perm, Principal, PrincipalKind};
use memhouse_core::{ChatModel, Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const BOOTSTRAP: &str = "mh_draft_bootstrap_key"; // secret-scan: allow (fake fixture)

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
async fn a_draft_is_returned_over_http_and_nothing_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    cfg.policy.draft_max_text_chars = 200;
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    // The model implements one sentence and silently drops the other.
    let answer = json!({
        "changes": {"retention": {"episodic_days": 90}},
        "rationale": [{"field": "retention.episodic_days", "because": "Keep chat episodes 90 days."}],
        "not_expressible": [],
    });
    let chat = ScriptedChat::new([answer.to_string()]);
    let engine = Engine::new(store, embedder, None, cfg).with_chat(Some(chat.clone() as Arc<dyn ChatModel>));
    let tenant = engine.cfg.memory.tenant.clone();
    let router = memhouse_server::router(engine.clone());

    engine.store.principal_put(&Principal::new("admin:policy", &tenant, PrincipalKind::Admin, "test")).await.unwrap();
    let (k, policy_only) = memhouse_core::identity::new_key("admin:policy", vec![perm::POLICY_PROPOSE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();
    engine.store.principal_put(&Principal::new("admin:reader", &tenant, PrincipalKind::Admin, "test")).await.unwrap();
    let (k, reader) = memhouse_core::identity::new_key("admin:reader", vec![perm::POLICY_READ.into(), perm::READ.into(), perm::WRITE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();

    let text = "Keep chat episodes 90 days. Never store email addresses.";
    let audit_before = engine.store.audit_log(&tenant, 1000).await.unwrap().len();
    let (status, d) = call(&router, "POST", "/v1/policies/draft", &policy_only, Some(json!({ "text": text }))).await;
    assert_eq!(status, 200, "{d}");
    assert_eq!((&d["layer"], &d["outcome"], &d["reader"], &d["model"]), (&json!("org"), &json!("drafted"), &json!("model"), &json!("conformance:scripted")), "{d}");
    assert_eq!((&d["usage"]["calls"], &d["usage"]["prompt_tokens"]), (&json!(1), &json!(100)));
    assert_eq!(d["spec"]["retention"]["episodic_days"], 90);
    assert_eq!((&d["side_by_side"][0]["status"], &d["side_by_side"][0]["fields"][0]["path"]), (&json!("implemented"), &json!("retention.episodic_days")), "{d}");
    // The dropped sentence is flagged, by the server and not by the model.
    assert_eq!((&d["side_by_side"][1]["status"], &d["unaddressed"]), (&json!("unaddressed"), &json!(["Never store email addresses."])), "{d}");
    assert!(d["changes"].as_array().is_some_and(|c| c.iter().any(|c| c["path"] == "retention.episodic_days" && c["to"] == 90)), "{d}");
    assert_eq!(chat.calls(), 1);

    // One audit event, by the caller, without the text; no version, no activation.
    let audit = engine.store.audit_log(&tenant, 1000).await.unwrap();
    assert_eq!(audit.len(), audit_before + 1);
    assert_eq!((audit[0].action.as_str(), audit[0].actor.as_str()), ("policy.draft", "admin:policy"));
    assert!(audit[0].detail["text_hash"] == d["text_hash"] && !audit[0].detail.to_string().contains("email addresses"), "{}", audit[0].detail);
    let (_, status_body) = call(&router, "GET", "/v1/policies", BOOTSTRAP, None).await;
    assert_eq!(status_body["specs"], json!([]));
    assert!(status_body.get("active").is_none());

    // The returned spec is what the existing routes read: it validates, and proposing it is a
    // separate call that the caller makes.
    let (status, v) = call(&router, "POST", "/v1/policies/validate", BOOTSTRAP, Some(json!({ "spec": d["spec"] }))).await;
    assert_eq!((status, &v["valid"], &v["compiled"]["version"]), (200, &json!(true), &d["candidate"]), "{v}");

    // A draft needs `policy:propose`; without a model call for the refused caller.
    let (status, e) = call(&router, "POST", "/v1/policies/draft", &reader, Some(json!({ "text": text }))).await;
    assert_eq!((status, &e["code"]), (403, &json!("forbidden")), "{e}");
    assert_eq!(chat.calls(), 1);

    // `no_llm` reads with the built-in phrasings, for a team's layer too.
    let (status, d) = call(&router, "POST", "/v1/policies/draft", BOOTSTRAP, Some(json!({ "text": "Deny the label legal.", "team": "support", "no_llm": true }))).await;
    assert_eq!(status, 200, "{d}");
    assert_eq!(
        (&d["layer"], &d["reader"], &d["spec"]["scope"]["team"], &d["spec"]["recall"]["denied_labels"]),
        (&json!("team:support"), &json!("rules"), &json!("support"), &json!(["legal"])),
        "{d}"
    );
    assert!(d.get("model").is_none() && d["usage"]["calls"] == 0);
    assert_eq!(chat.calls(), 1);

    // A model's answer that does not compile is a failed draft, not an error of the request.
    let (status, d) = call(&router, "POST", "/v1/policies/draft", BOOTSTRAP, Some(json!({ "text": text }))).await;
    assert_eq!((status, &d["outcome"]), (200, &json!("failed")), "{d}");
    assert!(d.get("spec").is_none() && d["errors"][0].as_str().is_some_and(|m| m.contains("the model could not be asked")), "{d}");

    // An empty text, one over the limit, two layers and an unknown field are `400`.
    for bad in [
        json!({ "text": "" }),
        json!({ "text": "Keep chat episodes 90 days. ".repeat(10) }),
        json!({ "text": text, "team": "a", "agent": "b" }),
        json!({ "text": text, "activate": true }),
        json!({ "spec": {} }),
    ] {
        let (status, e) = call(&router, "POST", "/v1/policies/draft", BOOTSTRAP, Some(bad.clone())).await;
        assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{bad}: {e}");
    }
    let (_, status_body) = call(&router, "GET", "/v1/policies", BOOTSTRAP, None).await;
    assert_eq!(status_body["specs"], json!([]));
}
