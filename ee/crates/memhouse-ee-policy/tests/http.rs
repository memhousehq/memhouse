// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! Policy layers over HTTP (POL-06): a team's layer through `/v1/policy-layers`,
//! the conflict report and the effective policy, what is refused, and that a caller under a
//! layer is held to it. On a throwaway Lite file.

use axum::body::Body;
use axum::http::Request;
use memhouse_conformance::fakes::{HashEmbedder, ScriptedChat};
use memhouse_core::identity::{perm, Principal, PrincipalKind};
use memhouse_core::{ChatModel, Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const BOOTSTRAP: &str = "mh_layers_bootstrap_key"; // secret-scan: allow (fake fixture)
const BOT: &str = "agent:support-bot";

/// The server's routes and this crate's, as `memhouse-ee` serves them.
fn router(engine: &Engine) -> axum::Router {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| memhouse_server::extend(memhouse_server::Extension { engine: memhouse_ee_policy::layered, routes: memhouse_ee_policy::http::routes }).unwrap());
    memhouse_server::router(engine.clone())
}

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
async fn a_team_layer_is_proposed_reported_enforced_and_rolled_back_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = memhouse_ee_policy::layered(Engine::new(store, embedder, None, cfg));
    let tenant = engine.cfg.memory.tenant.clone();
    let router = router(&engine);

    // An agent of the support team, and an administrator whose key carries no policy permission.
    let mut bot = Principal::new(BOT, &tenant, PrincipalKind::Agent, "test");
    bot.team = Some("support".into());
    engine.store.principal_put(&bot).await.unwrap();
    let (k, bot_key) = memhouse_core::identity::new_key(BOT, vec![perm::READ.into(), perm::WRITE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();
    engine.store.principal_put(&Principal::new("admin:limited", &tenant, PrincipalKind::Admin, "test")).await.unwrap();
    let (k, memory_only) = memhouse_core::identity::new_key("admin:limited", vec![perm::READ.into(), perm::WRITE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();

    let spec = |scope: Value, max: u64| {
        let mut scope = scope;
        scope["tenant"] = json!(tenant);
        json!({ "spec": { "name": "limits", "scope": scope, "write_gate": { "max_content_chars": max } } })
    };
    let propose_and_approve = |body: Value| {
        let router = router.clone();
        async move {
            let (status, rec) = call(&router, "POST", "/v1/policy-layers", BOOTSTRAP, Some(body)).await;
            assert_eq!(status, 200, "{rec}");
            let (status, compiled) = call(&router, "POST", &format!("/v1/policy-layers/{}/approve", rec["version"]), BOOTSTRAP, None).await;
            assert_eq!(status, 200, "{compiled}");
            (rec, compiled)
        }
    };
    propose_and_approve(spec(json!({}), 4000)).await;

    // A team's layer that would loosen the tenant's policy: reported by validate, refused by propose.
    let (status, v) = call(&router, "POST", "/v1/policy-layers/validate", BOOTSTRAP, Some(spec(json!({ "team": "support" }), 8000))).await;
    assert_eq!((status, &v["valid"], &v["conflicts"][0]["rule"], &v["conflicts"][0]["winner"]), (200, &json!(false), &json!("refused"), &json!("org")), "{v}");
    assert_eq!((&v["violations"][0]["path"], &v["violations"][0]["rule"]), (&json!("write_gate.max_content_chars"), &json!("PR-1")));
    let (status, e) = call(&router, "POST", "/v1/policy-layers", BOOTSTRAP, Some(spec(json!({ "team": "support" }), 8000))).await;
    assert_eq!(status, 400, "{e}");
    let (status, e) = call(&router, "POST", "/v1/policy-layers/validate", BOOTSTRAP, Some(spec(json!({ "team": "support", "agent": BOT }), 100))).await;
    assert_eq!((status, &e["valid"], &e["violations"][0]["rule"]), (200, &json!(false), &json!("scope")), "{e}");

    // One that tightens: the conflict is in the validation, kept with the version, and approved.
    let (status, v) = call(&router, "POST", "/v1/policy-layers/validate", BOOTSTRAP, Some(spec(json!({ "team": "support" }), 60))).await;
    assert_eq!(
        (status, &v["valid"], &v["conflicts"][0]["rule"], &v["compiled"]["policy"]["write_gate"]["max_content_chars"]),
        (200, &json!(true), &json!("strictest"), &json!(60)),
        "{v}"
    );
    assert_eq!(v["compiled"]["policy"]["layers"][0]["layer"], "team:support");
    let (rec, compiled) = propose_and_approve(spec(json!({ "team": "support" }), 60)).await;
    assert_eq!((&rec["version"], &rec["conflicts"][0]["winner"], &rec["spec"]["scope"]["team"]), (&json!(2), &json!("team:support"), &json!("support")), "{rec}");
    assert!(compiled["version"].as_str().unwrap().starts_with("layers-"), "{compiled}");

    // The tenant's status lists the layer; the layer has a status of its own.
    let (_, s) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
    assert_eq!(
        (&s["active"], &s["layers"][0]["layer"], &s["layers"][0]["version"], s["specs"].as_array().map(Vec::len)),
        (&json!(1), &json!("team:support"), &json!(2), Some(1)),
        "{s}"
    );
    let (status, t) = call(&router, "GET", "/v1/policy-layers?team=support", BOOTSTRAP, None).await;
    assert_eq!((status, &t["active"], &t["layer"]), (200, &json!(2), &json!("team:support")), "{t}");
    assert_eq!(t["running"]["policy"]["write_gate"]["max_content_chars"], 60);
    let (status, e) = call(&router, "GET", "/v1/policy-layers?team=support&agent=agent%3Asupport-bot", BOOTSTRAP, None).await;
    assert_eq!(status, 400, "{e}");

    // The agent of the team is held to the layer; a caller outside it is not.
    let long = "The customer asked for the invoice to be sent to the billing address on file each month";
    let write = json!({ "subject": "customer:1", "content": long });
    let (status, e) = call(&router, "POST", "/v1/remember", &bot_key, Some(write.clone())).await;
    assert_eq!(status, 400, "{e}");
    assert!(e.to_string().contains("limit is 60"), "{e}");
    let (status, ok) = call(&router, "POST", "/v1/remember", BOOTSTRAP, Some(write)).await;
    assert_eq!(status, 200, "{ok}");

    // The effective policy and the conflict report, behind policy:read.
    let (status, eff) = call(&router, "GET", "/v1/policy-layers/effective?principal=agent%3Asupport-bot", BOOTSTRAP, None).await;
    assert_eq!((status, &eff["team"], &eff["agent"], &eff["policy"]["version"]), (200, &json!("support"), &json!(BOT), &compiled["version"]), "{eff}");
    let field = eff["fields"].as_array().unwrap().iter().find(|f| f["path"] == "write_gate.max_content_chars").unwrap();
    assert_eq!((&field["value"], &field["layer"]), (&json!(60), &json!("team:support")));
    let (status, by_team) = call(&router, "GET", "/v1/policy-layers/effective?team=support", BOOTSTRAP, None).await;
    assert_eq!((status, &by_team["policy"]["version"]), (200, &compiled["version"]));
    let (status, e) = call(&router, "GET", "/v1/policy-layers/effective?principal=agent%3Asupport-bot&team=support", BOOTSTRAP, None).await;
    assert_eq!(status, 400, "{e}");
    let (status, e) = call(&router, "GET", "/v1/policy-layers/effective?principal=agent%3Anobody", BOOTSTRAP, None).await;
    assert_eq!(status, 404, "{e}");
    let (status, report) = call(&router, "GET", "/v1/policy-layers/conflicts", BOOTSTRAP, None).await;
    assert_eq!((status, report["conflicts"].as_array().map(Vec::len), &report["conflicts"][0]["effective"]), (200, Some(1), &json!(60)), "{report}");
    let (_, other) = call(&router, "GET", "/v1/policy-layers/conflicts?agent=agent%3Asupport-bot", BOOTSTRAP, None).await;
    assert_eq!(other["conflicts"].as_array().map(Vec::len), Some(0));
    for path in ["/v1/policy-layers/conflicts", "/v1/policy-layers/effective?team=support", "/v1/policy-layers?team=support"] {
        assert_eq!(call(&router, "GET", path, &memory_only, None).await.0, 403, "{path}");
    }

    // The tenant tightens below the team's value: approved only with accept_conflicts.
    let (status, rec) = call(&router, "POST", "/v1/policy-layers", BOOTSTRAP, Some(spec(json!({}), 50))).await;
    assert_eq!((status, &rec["conflicts"][0]["rule"], &rec["conflicts"][0]["lower"]), (200, &json!("overridden"), &json!("team:support")), "{rec}");
    let approve = format!("/v1/policy-layers/{}/approve", rec["version"]);
    let (status, e) = call(&router, "POST", &approve, BOOTSTRAP, None).await;
    assert_eq!(status, 409, "{e}");
    let (status, done) = call(&router, "POST", &format!("{approve}?accept_conflicts=true"), BOOTSTRAP, None).await;
    assert_eq!(status, 200, "{done}");
    let (_, s) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
    assert_eq!((&s["active"], &s["layers"][0]["overridden"][0]["path"]), (&json!(3), &json!("write_gate.max_content_chars")), "{s}");
    let (_, eff) = call(&router, "GET", "/v1/policy-layers/effective?team=support", BOOTSTRAP, None).await;
    assert_eq!(eff["policy"]["policy"]["write_gate"]["max_content_chars"], 50);

    // The layer is rolled back on its own.
    let (status, back) = call(&router, "POST", "/v1/policy-layers/rollback", BOOTSTRAP, Some(json!({ "team": "support", "to": "default" }))).await;
    assert_eq!(status, 200, "{back}");
    let (_, t) = call(&router, "GET", "/v1/policy-layers?team=support", BOOTSTRAP, None).await;
    assert_eq!((t.get("active"), &t["running"]["policy"]["write_gate"]["max_content_chars"]), (None, &json!(50)), "{t}");
    let (_, s) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
    assert_eq!((&s["active"], s.get("layers")), (&json!(3), None), "{s}");
}

/// A `team` or `agent` selector that is given and empty is an invalid request on every
/// policy route (400), never the tenant's policy: a rollback to `default` sent with a blank
/// team does not remove the tenant's policy.
#[tokio::test]
async fn an_empty_layer_selector_is_an_invalid_request_on_every_route() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = memhouse_ee_policy::layered(Engine::new(store, embedder, None, cfg));
    let tenant = engine.cfg.memory.tenant.clone();
    let router = router(&engine);
    for (scope, max) in [(json!({ "tenant": tenant }), 4000), (json!({ "tenant": tenant, "team": "support" }), 3000)] {
        let body = json!({ "spec": { "name": "limits", "scope": scope, "write_gate": { "max_content_chars": max } } });
        let (status, rec) = call(&router, "POST", "/v1/policy-layers", BOOTSTRAP, Some(body)).await;
        assert_eq!(status, 200, "{rec}");
        let (status, done) = call(&router, "POST", &format!("/v1/policy-layers/{}/approve", rec["version"]), BOOTSTRAP, None).await;
        assert_eq!(status, 200, "{done}");
    }
    let state = || async {
        let (_, s) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
        (s["active"].clone(), s["layers"][0]["version"].clone(), s["history"].as_array().map(Vec::len))
    };
    let before = state().await;
    assert_eq!((&before.0, &before.1), (&json!(1), &json!(2)));

    let refused = |status: u16, e: &Value, what: &str| {
        assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{what}: {e}");
        assert!(e["error"].as_str().is_some_and(|m| m.contains("is empty")), "{what}: {e}");
    };
    // The rollback of the finding, and its variants: a body field that is blank.
    for body in
        [json!({ "team": " ", "to": "default" }), json!({ "team": "", "to": "default" }), json!({ "agent": "", "to": "default" }), json!({ "team": "support", "agent": " " })]
    {
        let (status, e) = call(&router, "POST", "/v1/policy-layers/rollback", BOOTSTRAP, Some(body.clone())).await;
        refused(status, &e, &format!("rollback {body}"));
    }
    let (status, e) = call(&router, "POST", "/v1/policy-layers/diff", BOOTSTRAP, Some(json!({ "team": "", "to": "default" }))).await;
    refused(status, &e, "diff");
    // A comparison within a layer takes no operand of another layer (finding 4906900956):
    // the tenant's version under a team's selector, and a draft scoped to another team.
    let sales = json!({ "name": "limits", "scope": { "tenant": tenant, "team": "sales" }, "write_gate": { "max_content_chars": 1000 } });
    for (body, of) in [
        (json!({ "team": "support", "to": "1" }), "org"),
        (json!({ "team": "support", "from": "1", "to": "2" }), "org"),
        (json!({ "team": "support", "spec": sales }), "team:sales"),
    ] {
        let (status, e) = call(&router, "POST", "/v1/policy-layers/diff", BOOTSTRAP, Some(body.clone())).await;
        assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{body}: {e}");
        let text = e["error"].as_str().unwrap_or_default();
        assert!(text.contains(&format!("is of the {of} layer")) && text.contains("within the team:support layer"), "{body}: {e}");
    }
    let (status, d) = call(&router, "POST", "/v1/policy-layers/diff", BOOTSTRAP, Some(json!({ "team": "support", "from": "default", "to": "2" }))).await;
    assert_eq!(status, 200, "{d}");
    // Query parameters.
    for path in [
        "/v1/policy-layers?team=",
        "/v1/policy-layers?agent=%20",
        "/v1/policy-layers/conflicts?team=",
        "/v1/policy-layers/conflicts?agent=",
        "/v1/policy-layers/effective?team=",
        "/v1/policy-layers/effective?team=support&agent=%20",
    ] {
        let (status, e) = call(&router, "GET", path, BOOTSTRAP, None).await;
        refused(status, &e, path);
    }
    // A spec's scope: an empty id does not compile, so nothing is proposed for it.
    let (status, e) = call(&router, "POST", "/v1/policy-layers", BOOTSTRAP, Some(json!({ "spec": { "name": "limits", "scope": { "tenant": tenant, "team": "" } } }))).await;
    assert_eq!(status, 400, "{e}");
    assert_eq!(state().await, before, "a refused request changed the tenant's policy or a layer");
    // With neither selector the tenant's policy is meant, as before.
    let (status, back) = call(&router, "POST", "/v1/policy-layers/rollback", BOOTSTRAP, Some(json!({ "to": "default" }))).await;
    assert_eq!(status, 200, "{back}");
}

/// Finding 4907425657: a principal's team is stored as it is given. It is an authorisation
/// scope, compared exactly with the team on records, so a principal whose team carries
/// spaces (written before policy layers) keeps its records when it is saved again; only
/// the key of the team's policy layer is the trimmed value. Two such teams that trim to
/// the same value are under one policy layer and do not see each other's records.
#[tokio::test]
async fn a_team_with_spaces_keeps_its_records_and_runs_under_the_trimmed_layer() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    let embedder = Arc::new(HashEmbedder::new(64));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
    store.migrate(64, &embedder.id).await.unwrap();
    let engine = memhouse_ee_policy::layered(Engine::new(store, embedder, None, cfg));
    let tenant = engine.cfg.memory.tenant.clone();
    let router = router(&engine);
    // Two agents from before layers: their teams differ only in the spaces around them.
    let mut keys = vec![];
    for (id, team) in [("agent:legacy", " support "), ("agent:other", "support ")] {
        let mut p = Principal::new(id, &tenant, PrincipalKind::Agent, "test");
        p.team = Some(team.into());
        engine.store.principal_put(&p).await.unwrap();
        let (k, key) = memhouse_core::identity::new_key(id, vec![perm::READ.into(), perm::WRITE.into()], None, "test");
        engine.store.api_key_put(&k).await.unwrap();
        keys.push(key);
    }
    let (legacy, other) = (&keys[0], &keys[1]);
    // The policy layer of the team `support`.
    let body = json!({ "spec": { "name": "limits", "scope": { "tenant": tenant, "team": "support" }, "write_gate": { "max_content_chars": 60 } } });
    let (status, rec) = call(&router, "POST", "/v1/policy-layers", BOOTSTRAP, Some(body)).await;
    assert_eq!(status, 200, "{rec}");
    let (status, done) = call(&router, "POST", &format!("/v1/policy-layers/{}/approve", rec["version"]), BOOTSTRAP, None).await;
    assert_eq!(status, 200, "{done}");

    // A record scoped to the team as the principal carries it.
    let write = |content: &str, team: &str| json!({ "subject": "customer:1", "content": content, "scope": { "team": team }, "wait": true });
    let (status, mine) = call(&router, "POST", "/v1/remember", legacy, Some(write("The customer prefers email", " support "))).await;
    assert_eq!(status, 200, "{mine}");
    let record = format!("/v1/memories/{}", mine["id"].as_str().unwrap());
    let (status, got) = call(&router, "GET", &record, legacy, None).await;
    assert_eq!((status, &got["scope"]["team"]), (200, &json!(" support ")), "{got}");
    // Both agents run under the layer of `support`.
    let long = "The customer asked for the invoice to be sent to the billing address on file each month";
    for (key, team) in [(legacy, " support "), (other, "support ")] {
        let (status, e) = call(&router, "POST", "/v1/remember", key, Some(write(long, team))).await;
        assert_eq!(status, 400, "{e}");
        assert!(e.to_string().contains("limit is 60"), "{e}");
    }
    let (status, eff) = call(&router, "GET", "/v1/policy-layers/effective?principal=agent%3Alegacy", BOOTSTRAP, None).await;
    assert_eq!((status, &eff["team"], &eff["policy"]["policy"]["write_gate"]["max_content_chars"]), (200, &json!("support"), &json!(60)), "{eff}");
    // And are still two teams to record access: neither reads or names the other's scope.
    assert_eq!(call(&router, "GET", &record, other, None).await.0, 404);
    let (status, e) = call(&router, "POST", "/v1/remember", other, Some(write("The customer prefers a call", " support "))).await;
    assert_eq!(status, 403, "{e}");
    let (status, theirs) = call(&router, "POST", "/v1/remember", other, Some(write("The customer prefers a call", "support "))).await;
    assert_eq!(status, 200, "{theirs}");
    assert_eq!(call(&router, "GET", &format!("/v1/memories/{}", theirs["id"].as_str().unwrap()), legacy, None).await.0, 404);

    // The principal is saved again, with its team as it is: stored as given, not rewritten.
    let (status, saved) = call(&router, "PUT", "/v1/principals/agent%3Alegacy", BOOTSTRAP, Some(json!({ "team": " support ", "name": "Legacy bot" }))).await;
    assert_eq!((status, &saved["team"]), (200, &json!(" support ")), "{saved}");
    assert_eq!(engine.store.principal_get("agent:legacy").await.unwrap().unwrap().team.as_deref(), Some(" support "));
    // It still reads its record, still writes in its scope, and is still under the layer.
    let (status, got) = call(&router, "GET", &record, legacy, None).await;
    assert_eq!((status, &got["id"]), (200, &mine["id"]), "{got}");
    let (status, more) = call(&router, "POST", "/v1/remember", legacy, Some(write("The customer is in Lisbon", " support "))).await;
    assert_eq!(status, 200, "{more}");
    let (status, e) = call(&router, "POST", "/v1/remember", legacy, Some(write(long, " support "))).await;
    assert_eq!(status, 400, "{e}");
    assert!(e.to_string().contains("limit is 60"), "{e}");
    assert_eq!(call(&router, "GET", &record, other, None).await.0, 404);

    // A move out of the team changes the policy the agent runs under on this node at once
    // (finding 4907425692): no wait for the policy cache, which had the agent's team from
    // the requests above. (No scope on the write: the scope a credential may name follows
    // the credential cache, which is not the policy's.)
    let (status, moved) = call(&router, "PUT", "/v1/principals/agent%3Aother", BOOTSTRAP, Some(json!({ "team": "sales" }))).await;
    assert_eq!((status, &moved["team"]), (200, &json!("sales")), "{moved}");
    let (status, ok) = call(&router, "POST", "/v1/remember", other, Some(json!({ "subject": "customer:1", "content": long, "wait": true }))).await;
    assert_eq!(status, 200, "{ok}");
}

/// `POST /v1/policy-layers/dry-run` (POL-05) reports what a candidate would change without changing
/// it, needs `policy:propose` (and `memory:read` for content), and answers `400` for a spec that does
/// not compile; a proposal of the same spec then shows the dry run.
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
    let engine = memhouse_ee_policy::layered(Engine::new(store, embedder, None, cfg));
    let tenant = engine.cfg.memory.tenant.clone();
    let router = router(&engine);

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
    let (status, r) =
        call(&router, "POST", "/v1/policy-layers/dry-run", &policy_only, Some(json!({ "spec": spec, "queries": ["Until when does the framework contract run?"] }))).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!((&r["layer"], &r["outcome"], &r["gate"]["status"]), (&json!("org"), &json!("evaluated"), &json!("not_run")), "{r}");
    assert_eq!((&r["coverage"]["records_examined"], &r["writes"]["would_refuse"], &r["writes"]["changes"][0]["class"]), (&json!(2), &json!(1), &json!("kind")), "{r}");
    // A key that may read no memory is told how many, not which.
    assert_eq!((&r["writes"]["changes"][0]["count"], &r["writes"]["changes"][0]["sample"]), (&json!(1), &json!([])), "{r}");
    assert_eq!((&r["recall"]["probes"], &r["recall"]["sources"]["operator"]), (&json!(1), &json!(1)), "{r}");
    // One audit event, by the caller; no version, no activation.
    let audit = engine.store.audit_log(&tenant, 1000).await.unwrap();
    assert_eq!(audit.len(), audit_before + 1);
    assert_eq!((audit[0].action.as_str(), audit[0].actor.as_str()), ("policy.dry_run", "admin:policy"));
    let (_, status_body) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
    assert_eq!(status_body["specs"], json!([]));
    assert!(status_body.get("active").is_none());

    // Content needs `memory:read`; a dry run needs `policy:propose`.
    let with_content = json!({ "spec": spec, "show_content": true });
    let (status, e) = call(&router, "POST", "/v1/policy-layers/dry-run", &policy_only, Some(with_content.clone())).await;
    assert_eq!((status, &e["code"]), (403, &json!("forbidden")), "{e}");
    let (status, e) = call(&router, "POST", "/v1/policy-layers/dry-run", &memory_only, Some(json!({ "spec": spec }))).await;
    assert_eq!((status, &e["code"]), (403, &json!("forbidden")), "{e}");
    let (status, r) = call(&router, "POST", "/v1/policy-layers/dry-run", BOOTSTRAP, Some(with_content)).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["writes"]["changes"][0]["sample"][0]["id"], doc["id"]);
    assert!(r["writes"]["changes"][0]["sample"][0]["content"].as_str().is_some_and(|c| c.starts_with("The framework contract")), "{r}");

    // A spec that does not compile, a bound out of range and an unknown field are `400`.
    let loose = json!({ "spec": { "name": "loose", "scope": { "tenant": tenant }, "write_gate": { "quarantine_injection": false } } });
    let (status, e) = call(&router, "POST", "/v1/policy-layers/dry-run", BOOTSTRAP, Some(loose)).await;
    assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{e}");
    assert!(e["error"].as_str().is_some_and(|m| m.contains("does not compile")), "{e}");
    for bad in [json!({ "spec": spec, "limit": 0 }), json!({ "spec": spec, "since": "7d" })] {
        let (status, _) = call(&router, "POST", "/v1/policy-layers/dry-run", BOOTSTRAP, Some(bad)).await;
        assert_eq!(status, 400);
    }

    // The proposal of the same spec shows its dry run, as the status does.
    let (status, rec) = call(&router, "POST", "/v1/policy-layers", BOOTSTRAP, Some(json!({ "spec": spec }))).await;
    assert_eq!(status, 200, "{rec}");
    assert_eq!((&rec["dry_run"]["would_refuse"], &rec["dry_run"]["gate"], &rec["dry_run"]["spec_hash"]), (&json!(1), &json!("not_run"), &rec["spec_hash"]), "{rec}");
    let (_, status_body) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
    assert_eq!(status_body["dry_runs"][rec["version"].to_string()]["records_examined"], 2);
}

#[tokio::test]
async fn a_draft_is_returned_over_http_and_nothing_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
    cfg.server.api_keys = vec![BOOTSTRAP.into()];
    cfg.embedding.dim = 64;
    cfg.extensions.insert("policy_layers".into(), json!({ "draft_max_text_chars": 200 }));
    cfg.budgets.unpriced_call_usd = 0.001;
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
    let engine = memhouse_ee_policy::layered(Engine::new(store, embedder, None, cfg)).with_chat(Some(chat.clone() as Arc<dyn ChatModel>));
    let tenant = engine.cfg.memory.tenant.clone();
    let router = router(&engine);

    engine.store.principal_put(&Principal::new("admin:policy", &tenant, PrincipalKind::Admin, "test")).await.unwrap();
    let (k, policy_only) = memhouse_core::identity::new_key("admin:policy", vec![perm::POLICY_PROPOSE.into(), perm::POLICY_READ.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();
    let (k, blind) = memhouse_core::identity::new_key("admin:policy", vec![perm::POLICY_PROPOSE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();
    engine.store.principal_put(&Principal::new("admin:reader", &tenant, PrincipalKind::Admin, "test")).await.unwrap();
    let (k, reader) = memhouse_core::identity::new_key("admin:reader", vec![perm::POLICY_READ.into(), perm::READ.into(), perm::WRITE.into()], None, "test");
    engine.store.api_key_put(&k).await.unwrap();

    let text = "Keep chat episodes 90 days. Never store email addresses.";
    let audit_before = engine.store.audit_log(&tenant, 1000).await.unwrap().len();
    let (status, d) = call(&router, "POST", "/v1/policy-layers/draft", &policy_only, Some(json!({ "text": text }))).await;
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
    let (_, status_body) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
    assert_eq!(status_body["specs"], json!([]));
    assert!(status_body.get("active").is_none());

    // The returned spec is what the existing routes read: it validates, and proposing it is a
    // separate call that the caller makes.
    let (status, v) = call(&router, "POST", "/v1/policy-layers/validate", BOOTSTRAP, Some(json!({ "spec": d["spec"] }))).await;
    assert_eq!((status, &v["valid"], &v["compiled"]["version"]), (200, &json!(true), &d["candidate"]), "{v}");

    // A draft shows the layer's spec, so it needs `policy:read` beside `policy:propose`.
    let (status, e) = call(&router, "POST", "/v1/policy-layers/draft", &blind, Some(json!({ "text": text }))).await;
    assert_eq!(status, 403, "{e}");
    // A draft needs `policy:propose`; without a model call for the refused caller.
    let (status, e) = call(&router, "POST", "/v1/policy-layers/draft", &reader, Some(json!({ "text": text }))).await;
    assert_eq!((status, &e["code"]), (403, &json!("forbidden")), "{e}");
    assert_eq!(chat.calls(), 1);

    // `no_llm` reads with the built-in phrasings, for a team's layer too.
    let (status, d) = call(&router, "POST", "/v1/policy-layers/draft", BOOTSTRAP, Some(json!({ "text": "Deny the label legal.", "team": "support", "no_llm": true }))).await;
    assert_eq!(status, 200, "{d}");
    assert_eq!(
        (&d["layer"], &d["reader"], &d["spec"]["scope"]["team"], &d["spec"]["recall"]["denied_labels"]),
        (&json!("team:support"), &json!("rules"), &json!("support"), &json!(["legal"])),
        "{d}"
    );
    assert!(d.get("model").is_none() && d["usage"]["calls"] == 0);
    assert_eq!(chat.calls(), 1);

    // A model's answer that does not compile is a failed draft, not an error of the request.
    let (status, d) = call(&router, "POST", "/v1/policy-layers/draft", BOOTSTRAP, Some(json!({ "text": text }))).await;
    assert_eq!((status, &d["outcome"]), (200, &json!("failed")), "{d}");
    assert!(d.get("spec").is_none() && d["errors"][0].as_str().is_some_and(|m| m.contains("the model could not be asked")), "{d}");

    // A budget that is used up refuses the request with its own code, before a model is asked.
    engine.budget_set(&tenant, Some(memhouse_core::economics::Limit::Capped(0)), None, None, "admin:ada", "test").await.unwrap();
    let asked = chat.calls();
    let (status, e) = call(&router, "POST", "/v1/policy-layers/draft", BOOTSTRAP, Some(json!({ "text": text }))).await;
    assert_eq!((status, &e["code"], chat.calls()), (429, &json!("budget_exceeded"), asked), "{e}");
    // What was spent is for a caller with `ops:read`.
    assert!(e["error"].as_str().is_some_and(|m| m.contains('$')), "{e}");
    let (status, e) = call(&router, "POST", "/v1/policy-layers/draft", &policy_only, Some(json!({ "text": text }))).await;
    assert_eq!((status, &e["code"], chat.calls()), (429, &json!("budget_exceeded"), asked), "{e}");
    assert!(!e.to_string().contains('$') && e["error"].as_str().is_some_and(|m| m.contains("budget")), "{e}");

    // An empty text, one over the limit, two layers and an unknown field are `400`.
    for bad in [
        json!({ "text": "" }),
        json!({ "text": "Keep chat episodes 90 days. ".repeat(10) }),
        json!({ "text": text, "team": "a", "agent": "b" }),
        json!({ "text": text, "activate": true }),
        json!({ "spec": {} }),
    ] {
        let (status, e) = call(&router, "POST", "/v1/policy-layers/draft", BOOTSTRAP, Some(bad.clone())).await;
        assert_eq!((status, &e["code"]), (400, &json!("invalid_request")), "{bad}: {e}");
    }
    let (_, status_body) = call(&router, "GET", "/v1/policy-layers", BOOTSTRAP, None).await;
    assert_eq!(status_body["specs"], json!([]));
}
