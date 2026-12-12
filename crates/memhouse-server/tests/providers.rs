// SPDX-License-Identifier: Apache-2.0
//! The provider routes the console's Providers page reads (G23): the list with cursor and
//! last-sync state, the id map page by page, who may read them, and that neither holds a
//! credential. On a throwaway Lite file, against a mock account on a loopback port.

use axum::body::Body;
use axum::http::Request;
use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::identity::{perm, Principal, PrincipalKind};
use memhouse_core::provider::ProviderConfig;
use memhouse_core::{Config, Engine, Store};
use memhouse_providers::sync::{AddProvider, RunOptions, Syncer};
use memhouse_providers::testing::MockAccount;
use memhouse_store_sqlite::SqliteStore;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tower::ServiceExt;

const BOOTSTRAP: &str = "mh_providers_bootstrap_key"; // secret-scan: allow (fake fixture)
const TOKEN: &str = "route-test-credential-51c0"; // secret-scan: allow (fake fixture)

async fn get(router: &axum::Router, path: &str, key: &str) -> (u16, Value, String) {
    let req = Request::builder().method("GET").uri(path).header("authorization", format!("Bearer {key}")).body(Body::empty()).unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let text = String::from_utf8(axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
}

#[tokio::test]
async fn the_console_reads_providers_their_state_and_their_id_map() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = Engine::new(store, embedder, None, cfg);
    let router = memhouse_server::router(engine.clone());

    let (status, empty, _) = get(&router, "/v1/providers", BOOTSTRAP).await;
    assert_eq!((status, empty), (200, json!([])));

    let account = MockAccount::start(TOKEN).await;
    for i in 0..4 {
        account.create("contact", json!({ "firstname": format!("P{i}"), "lastname": "Quill", "lifecyclestage": "lead" }));
    }
    let syncer = Syncer::new(engine.clone()).unwrap().with_env(HashMap::from([("HUBSPOT_TOKEN".to_string(), TOKEN.to_string())]));
    let config = ProviderConfig { base_url: Some(account.url.clone()), secret_env: "HUBSPOT_TOKEN".into(), subject_prefix: "hubspot:".into(), ..Default::default() };
    syncer.add(AddProvider { tenant: None, name: "hubspot".into(), kind: "hubspot".into(), config }, "admin:test").await.unwrap();
    syncer.sync(None, "hubspot", RunOptions::of(&engine.cfg.providers)).await.unwrap();

    let (status, list, text) = get(&router, "/v1/providers", BOOTSTRAP).await;
    assert_eq!(status, 200, "{text}");
    let p = &list[0];
    assert_eq!((p["name"].as_str(), p["kind"].as_str(), p["principal_id"].as_str()), (Some("hubspot"), Some("hubspot"), Some("agent:provider-hubspot")));
    assert_eq!((p["state"]["status"].as_str(), p["state"]["last"]["created"].as_u64(), p["ids"]["active"].as_u64()), (Some("ok"), Some(8), Some(8)));
    assert!(p["state"]["cursor"].is_string() && p["next_due_at"].is_string() && p["state"]["last_ok_at"].is_string());
    assert_eq!(p["config"]["secret_env"], "HUBSPOT_TOKEN");
    assert!(!text.contains(TOKEN), "the credential is in no answer");

    // The id map, two pages of five and three.
    let (status, first, text) = get(&router, "/v1/providers/hubspot/ids?limit=5", BOOTSTRAP).await;
    assert_eq!((status, first["items"].as_array().map(Vec::len)), (200, Some(5)), "{text}");
    let row = &first["items"][0];
    assert_eq!((row["object"].as_str(), row["status"].as_str()), (Some("contact"), Some("active")));
    assert!(row["record_id"].is_string() && row["subject"].as_str().is_some_and(|s| s.starts_with("hubspot:contact:")) && row.get("content").is_none());
    let cursor = first["next_cursor"].as_str().expect("a second page");
    let (_, second, _) = get(&router, &format!("/v1/providers/hubspot/ids?limit=5&cursor={cursor}"), BOOTSTRAP).await;
    assert_eq!((second["items"].as_array().map(Vec::len), second.get("next_cursor")), (Some(3), None));
    assert_eq!(get(&router, "/v1/providers/none/ids", BOOTSTRAP).await.0, 404);
    assert_eq!(get(&router, "/v1/providers/hubspot/ids?cursor=zz", BOOTSTRAP).await.0, 400);

    // A key without ops:read is refused, and the refusal is audited.
    let mut reader = Principal::new("user:reader", &engine.cfg.memory.tenant, PrincipalKind::User, "test");
    reader.subjects = vec!["*".into()];
    engine.store.principal_put(&reader).await.unwrap();
    let (key, secret) = memhouse_core::identity::new_key("user:reader", vec![perm::READ.into()], None, "test");
    engine.store.api_key_put(&key).await.unwrap();
    for path in ["/v1/providers", "/v1/providers/hubspot/ids"] {
        let (status, body, _) = get(&router, path, &secret).await;
        assert_eq!((status, body["code"].as_str()), (403, Some("forbidden")), "{path}");
    }
    // `ops:read` does not lift a subject restriction: an administrator of some subjects reads
    // the rows of those subjects and no others, page by page, and no cursor names a row that
    // was passed over (a cursor is a row's key in hex).
    let (_, all, _) = get(&router, "/v1/providers/hubspot/ids?limit=500", BOOTSTRAP).await;
    let all = all["items"].as_array().unwrap().clone();
    // Not the first contact of the map and not the last: hidden rows lie before, between
    // pages and after.
    let mine = all[2]["subject"].as_str().unwrap().to_string();
    let expected: Vec<&Value> = all.iter().filter(|r| r["subject"] == mine.as_str()).collect();
    assert!(expected.len() == 2 && all.len() == 8, "{all:?}");
    let restricted = |id: &str, subjects: Vec<String>| {
        let mut p = Principal::new(id, &engine.cfg.memory.tenant, PrincipalKind::Admin, "test");
        p.subjects = subjects;
        let (key, secret) = memhouse_core::identity::new_key(id, vec![perm::OPS.into()], None, "test");
        (p, key, secret)
    };
    let (p, key, some) = restricted("admin:one-contact", vec!["customer:*".into(), mine.clone()]);
    engine.store.principal_put(&p).await.unwrap();
    engine.store.api_key_put(&key).await.unwrap();
    let (mut seen, mut cursor) = (vec![], None::<String>);
    for page in 0.. {
        assert!(page < 3, "the cursor does not move on: {seen:?}");
        let path = format!("/v1/providers/hubspot/ids?limit=1{}", cursor.map(|c| format!("&cursor={c}")).unwrap_or_default());
        let (status, body, text) = get(&router, &path, &some).await;
        assert_eq!(status, 200, "{text}");
        seen.extend(body["items"].as_array().unwrap().iter().cloned());
        cursor = body["next_cursor"].as_str().map(str::to_string);
        let Some(c) = &cursor else { break };
        let (_, external_id, _): (String, String, String) = serde_json::from_slice(&hex::decode(c).unwrap()).unwrap();
        assert_eq!(Some(external_id.as_str()), expected[0]["external_id"].as_str(), "a cursor names only a row that was shown");
    }
    assert_eq!(seen.iter().collect::<Vec<_>>(), expected, "the rows of the one subject, each once");
    // In one page too, and with a prefix.
    let (_, body, _) = get(&router, "/v1/providers/hubspot/ids", &some).await;
    assert_eq!((body["items"].as_array().unwrap().iter().collect::<Vec<_>>(), body.get("next_cursor")), (expected.clone(), None));
    // An administrator of other subjects only: no row, no cursor, and not a refusal (the
    // provider itself is not hidden from `ops:read`).
    let (p, key, none) = restricted("admin:customers", vec!["customer:*".into()]);
    engine.store.principal_put(&p).await.unwrap();
    engine.store.api_key_put(&key).await.unwrap();
    let (status, body, text) = get(&router, "/v1/providers/hubspot/ids?limit=2", &none).await;
    assert_eq!((status, &body), (200, &json!({ "items": [] })), "{text}");
    // The list still shows the provider and the sizes of its map, but neither the cursor nor
    // the text of an error: both can hold an id of an object this principal may not see.
    let mut failed = engine.store.provider_get(&engine.cfg.memory.tenant, "hubspot").await.unwrap().unwrap();
    let lease = engine.store.provider_lease(&failed.tenant, "hubspot", chrono::Utc::now(), 60).await.unwrap().unwrap();
    failed.state.status = "error".into();
    failed.state.error = Some("writing contact 1001 (lifecyclestage) in its new subject: the store did not answer".into());
    engine.store.provider_progress(&failed.tenant, "hubspot", &failed.state, failed.next_due_at, lease, true, 60).await.unwrap();
    for (key, whole) in [(none.as_str(), false), (some.as_str(), false), (BOOTSTRAP, true)] {
        let (status, list, text) = get(&router, "/v1/providers", key).await;
        let state = &list[0]["state"];
        assert_eq!((status, state["status"].as_str(), list[0]["ids"]["active"].as_u64()), (200, Some("error"), Some(8)), "{text}");
        assert_eq!((state["cursor"].is_string(), text.contains("contact 1001")), (whole, whole), "{text}");
        assert!(state["error"].is_string(), "that there is an error is said either way: {text}");
    }

    // The provider's own prefix shows every row, as `*` does.
    let (p, key, prefix) = restricted("admin:crm", vec!["hubspot:*".into()]);
    engine.store.principal_put(&p).await.unwrap();
    engine.store.api_key_put(&key).await.unwrap();
    let (_, list, text) = get(&router, "/v1/providers", &prefix).await;
    assert!(list[0]["state"]["cursor"].is_string() && text.contains("contact 1001"), "{text}");
    let (_, first, _) = get(&router, "/v1/providers/hubspot/ids?limit=5", &prefix).await;
    let cursor = first["next_cursor"].as_str().expect("a second page");
    let (_, second, _) = get(&router, &format!("/v1/providers/hubspot/ids?limit=5&cursor={cursor}"), &prefix).await;
    assert_eq!((first["items"].as_array().map(Vec::len), second["items"].as_array().map(Vec::len), second.get("next_cursor")), (Some(5), Some(3), None));

    // No credential at all.
    let anonymous = router.clone().oneshot(Request::builder().uri("/v1/providers").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(anonymous.status().as_u16(), 401);

    // The page and its script are served with the Providers tab.
    let page = router.clone().oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
    let html = String::from_utf8(axum::body::to_bytes(page.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("data-tab=\"providers\"") && html.contains("id=\"provider-ids\""));
}
