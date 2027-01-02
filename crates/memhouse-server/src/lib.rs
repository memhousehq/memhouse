// SPDX-License-Identifier: Apache-2.0
//! HTTP gateway: REST API, streamable-HTTP MCP endpoint and the admin console's pages.

pub mod console;
pub mod embedded;
pub mod governance;
pub mod hook;
pub mod mcp;
pub mod migrate;
pub mod openapi;
pub mod siem;
pub mod telemetry;
pub mod turns;

use axum::extract::{FromRequest, FromRequestParts, MatchedPath, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use memhouse_core::admin::{AdvisorReport, EvalRunInfo, EvalSuiteInfo, EvalTrend, KeyCreated, KeyInfo, KeyRequest, KeyRevoked, KeyRotateRequest, PrincipalInfo, PrincipalRequest};
use memhouse_core::caller::Caller;
use memhouse_core::error::{self, ErrorBody, ErrorCode};
use memhouse_core::identity::Identity;
use memhouse_core::links::{LinkList, LinkRemoved, LinkRequest};
use memhouse_core::policy::{CompiledPolicy, PolicyDiff, PolicyDiffRequest, PolicySpecRecord, PolicySpecRequest, PolicyStatus, PolicyValidation, RollbackRequest};
use memhouse_core::relations::{Relationship, RelationshipFilter, RelationshipPage, RelationshipRequest, RelationshipsEnded};
use memhouse_core::types::*;
use memhouse_core::{Config, Engine, Store};
use memhouse_store_postgres::PgStore;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

/// The file of a `sqlite:` database URL (the Lite profile): `sqlite:/path/to/memhouse.db`, also
/// written `sqlite:///path/to/memhouse.db`. `None` for any other URL.
pub fn sqlite_path(url: &str) -> Option<std::path::PathBuf> {
    let rest = url.strip_prefix("sqlite://").or_else(|| url.strip_prefix("sqlite:"))?;
    (!rest.is_empty()).then(|| std::path::PathBuf::from(rest))
}

/// The store the configuration names: one SQLite file for a `sqlite:` URL (Lite), else Postgres
/// (Standard). The engine is the same on both (TR-CORE-01).
pub async fn open_store(cfg: &Config, connections: u32) -> anyhow::Result<Arc<dyn memhouse_core::Store>> {
    let prefix = cfg.embedding.passage_prefix.as_deref().unwrap_or("");
    Ok(match sqlite_path(&cfg.database.url) {
        Some(path) => Arc::new(memhouse_store_sqlite::SqliteStore::open(&path, prefix)?),
        None => {
            let options = memhouse_store_postgres::PgOptions { row_level_security: cfg.database.row_level_security, episodic_partitions: cfg.database.episodic_partitions };
            Arc::new(PgStore::connect_with(&cfg.database.url, connections, prefix, options).await?)
        }
    })
}

/// Open the store, load models, run migrations: everything a transport needs.
pub async fn build_engine(cfg: Config, show_progress: bool) -> anyhow::Result<Engine> {
    // Boxed: a caller that builds engines in several places holds one such future for each.
    Box::pin(engine_with_next(cfg, show_progress)).await
}

async fn engine_with_next(cfg: Config, show_progress: bool) -> anyhow::Result<Engine> {
    cfg.check_floor()?;
    // Before anything is loaded or migrated: a language pack that does not validate stops the
    // start with its file and line.
    memhouse_core::lang::Languages::load(&cfg.language)?;
    let next = match cfg.next_embedding() {
        None => None,
        Some(next) => {
            let embedder = embedder_of(&next, show_progress)?;
            // A database that was already moved to `[embedding.next]` is served with it alone.
            if open_store(&next, 1).await?.current_embedder().await.ok().flatten().as_deref() == Some(embedder.id()) {
                tracing::warn!("the database is embedded with [embedding.next] ({}): it is used alone; make it [embedding] in the configuration", embedder.id());
                return engine_on(next, embedder, show_progress).await;
            }
            Some((next, embedder))
        }
    };
    let embedder = embedder_of(&cfg, show_progress)?;
    let engine = engine_on(cfg, embedder, show_progress).await?;
    let Some((next, embedder)) = next else { return Ok(engine) };
    // INT-08: with the next model loaded too, this process takes over with it by itself once
    // `memhouse reembed` has moved the database.
    let store = open_store(&next, next.database.max_connections).await?;
    engine.with_next(store, embedder, next)
}

/// The configured embedding model, with the dimension the configuration says.
fn embedder_of(cfg: &Config, show_progress: bool) -> anyhow::Result<Arc<dyn memhouse_core::Embedder>> {
    let embedder = memhouse_models::build_embedder(cfg, show_progress)?;
    if embedder.dim() != cfg.embedding.dim {
        anyhow::bail!("embedding model {} produces {} dimensions but embedding.dim is {}", embedder.id(), embedder.dim(), cfg.embedding.dim);
    }
    Ok(embedder)
}

async fn engine_on(cfg: Config, embedder: Arc<dyn memhouse_core::Embedder>, show_progress: bool) -> anyhow::Result<Engine> {
    let reranker = memhouse_models::build_reranker(&cfg, show_progress)?;
    let store = open_store(&cfg, cfg.database.max_connections).await?;
    store.migrate(embedder.dim(), embedder.id()).await?;
    let chat = memhouse_models::enrich_chat(&cfg, None)?;
    let classifier = memhouse_models::build_classifier(&cfg)?;
    let large = memhouse_models::enrich_large_chat(&cfg, None)?;
    let consolidation = memhouse_models::consolidation_chat(&cfg)?;
    let mut engine = extended(Engine::new(store, embedder, reranker, cfg).with_chat(chat).with_large_chat(large).with_consolidation_chat(consolidation));
    if let Some(c) = classifier {
        engine = engine.with_classifier(c);
    }
    // Records name the policy that admitted them; the policy itself is kept with them (and the
    // active policy is compiled now, so a spec that no longer compiles is reported at start).
    engine.policy_for(&engine.cfg.memory.tenant).await?;
    engine.check_languages().await?;
    if let Some(w) = memhouse_core::lang::embedder_warning(&engine.languages.codes(), &engine.cfg.embedding.model) {
        tracing::warn!("{w}");
    }
    Ok(engine)
}

/// An engine on the configured embedder without the start-up identity check, for
/// `memhouse reembed`, which exists to move a database from its old embedder to this one.
pub async fn build_reembed_engine(cfg: Config, show_progress: bool) -> anyhow::Result<Engine> {
    memhouse_core::lang::Languages::load(&cfg.language)?;
    let embedder = embedder_of(&cfg, show_progress)?;
    let store = open_store(&cfg, cfg.database.max_connections).await?;
    Ok(extended(Engine::new(store, embedder, None, cfg)))
}

/// The tenants' evaluation suites with the current model and with `next`, the engine of
/// [`build_reembed_engine`], on `suites` ([`memhouse_core::reembed::suites`]): what `memhouse reembed` asks before it changes anything. Both
/// replays run on an empty store in memory, with the configured reranker and without a language
/// model, so they cost no model call but the embeddings.
pub async fn reembed_trial(cfg: &Config, next: &Engine, suites: Vec<memhouse_core::reembed::TenantSuites>, show_progress: bool) -> anyhow::Result<memhouse_core::reembed::Trial> {
    let reranker = memhouse_models::build_reranker(cfg, show_progress)?;
    let on = |cfg: &Config, embedder: Arc<dyn memhouse_core::Embedder>| {
        let (mut cfg, reranker) = (cfg.clone(), reranker.clone());
        cfg.embedding.next = None;
        cfg.enrich.enabled = false;
        async move {
            let store = Arc::new(memhouse_store_sqlite::SqliteStore::in_memory(cfg.embedding.passage_prefix.as_deref().unwrap_or(""))?);
            store.migrate(embedder.dim(), embedder.id()).await?;
            anyhow::Ok(Engine::new(store, embedder, reranker, cfg))
        }
    };
    let current = on(cfg, embedder_of(cfg, show_progress)?).await?;
    let after = on(&next.cfg, next.embedder.clone()).await?;
    Box::pin(memhouse_core::reembed::trial(next, suites, &current, &after)).await
}

/// An error response: `{"error": <message>, "code": <stable code>}` with the code's status.
pub struct ApiError(pub anyhow::Error);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = error::body_of(&self.0);
        if body.code == ErrorCode::Internal {
            tracing::error!("{}", body.error);
        }
        let status = StatusCode::from_u16(body.code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if body.code == ErrorCode::Unavailable {
            // PERF-07: a write refused because intake is down is safe to retry.
            return (status, [(axum::http::header::RETRY_AFTER, "1")], Json(body)).into_response();
        }
        (status, Json(body)).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError(e.into())
    }
}

pub type ApiResult<T> = Result<Json<T>, ApiError>;

/// A JSON body whose decoding errors are API errors (`invalid_request`), not plain text.
pub struct Body<T>(pub T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(req, state).await.map(|Json(v)| Body(v)).map_err(|e| ApiError(error::invalid(e.body_text())))
    }
}

/// Path parameters, with the same error shape.
pub struct PathParam<T>(pub T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned + Send> FromRequestParts<S> for PathParam<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, state).await.map(|Path(v)| PathParam(v)).map_err(|e| ApiError(error::invalid(e.body_text())))
    }
}

/// Query parameters, with the same error shape.
pub struct QueryParams<T>(pub T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> FromRequestParts<S> for QueryParams<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state).await.map(|Query(v)| QueryParams(v)).map_err(|e| ApiError(error::invalid(e.body_text())))
    }
}

/// What the handlers share.
#[derive(Clone)]
pub struct AppState {
    engine: Engine,
}

/// What another build of MemHouse adds to this one: every engine the process builds goes through
/// `engine`, and `routes` are served next to the API's own, behind the same authentication.
/// Handlers reach the engine through [`Who`], so each operation is authorized.
#[derive(Clone, Copy)]
pub struct Extension {
    pub engine: fn(Engine) -> Engine,
    pub routes: fn() -> Router<AppState>,
}

static EXTENSION: std::sync::OnceLock<Extension> = std::sync::OnceLock::new();

/// Add `extension` to this process: once, before the first engine is built.
pub fn extend(extension: Extension) -> anyhow::Result<()> {
    EXTENSION.set(extension).map_err(|_| anyhow::anyhow!("this process has an extension already"))
}

fn extended(engine: Engine) -> Engine {
    match EXTENSION.get() {
        Some(x) => (x.engine)(engine),
        None => engine,
    }
}

/// The verified caller of a request. Handlers reach the engine only through it, so every
/// operation is authorized (security baseline rule 1).
pub struct Who(pub Caller);

/// What the caller needs the access for (ACC-01), and the change of relationships that a decision
/// must know (TR-AZ-03).
const PURPOSE_HEADER: &str = "x-memhouse-purpose";
const RELATIONSHIPS_HEADER: &str = "x-memhouse-relationships";

/// A header's text, without spaces around it; an empty one counts as absent. One that can't be read
/// is refused: a stated limit is never dropped in silence.
fn stated<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ApiError> {
    let Some(v) = headers.get(name) else { return Ok(None) };
    let v = v.to_str().map_err(|_| ApiError(error::invalid(format!("{name} must be visible ASCII"))))?.trim();
    Ok(Some(v).filter(|v| !v.is_empty()))
}

impl FromRequestParts<AppState> for Who {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let id = parts.extensions.get::<Identity>().cloned().ok_or_else(|| ApiError(error::unauthorized("not authenticated")))?;
        let mut caller = st.engine.caller(id);
        caller.purpose = stated(&parts.headers, PURPOSE_HEADER)?.map(String::from);
        if caller.purpose.as_ref().is_some_and(|p| p.chars().count() > 200) {
            return Err(ApiError(error::invalid(format!("{PURPOSE_HEADER} is at most 200 characters"))));
        }
        if let Some(n) = stated(&parts.headers, RELATIONSHIPS_HEADER)? {
            caller.relationships_at = n.parse().map_err(|_| ApiError(error::invalid(format!("{RELATIONSHIPS_HEADER} is the `changed` number of a relationship"))))?;
        }
        Ok(Who(caller))
    }
}

/// The `Idempotency-Key` header as the request's `request_key` (CORE-06). Both may be sent only
/// when they agree.
fn request_key(headers: &HeaderMap, body: &mut Option<String>) -> Result<(), ApiError> {
    let Some(h) = headers.get("idempotency-key") else { return Ok(()) };
    let h = h.to_str().map_err(|_| ApiError(error::invalid("Idempotency-Key must be visible ASCII")))?.to_string();
    match body {
        Some(b) if *b != h => Err(ApiError(error::invalid("the Idempotency-Key header and request_key differ"))),
        _ => {
            *body = Some(h);
            Ok(())
        }
    }
}

fn unauthorized(msg: &str) -> Response {
    (StatusCode::UNAUTHORIZED, Json(ErrorBody { error: msg.into(), code: ErrorCode::Unauthorized })).into_response()
}

/// The credential of a request: `Authorization: Bearer <key or token>` or `x-api-key`.
pub fn credential(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string())
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
}

/// Authenticate every request (GOV-01): a key or token verified against the store, or the
/// console's session cookie (T3), and the user it states (`x-memhouse-user`). A failure is
/// audited (`auth.failed`) and nothing else runs. A credential in the header wins: the cookie
/// is read only when there is none.
async fn auth(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let asserted = req.headers().get("x-memhouse-user").and_then(|v| v.to_str().ok()).map(String::from);
    let route = req.extensions().get::<MatchedPath>().map(|p| p.as_str().to_string()).unwrap_or_default();
    let failure = match (credential(req.headers()), console::session_cookie(&st.engine.cfg, req.headers())) {
        (None, None) => memhouse_core::identity::AuthFailure { reason: "no credential", key_id: None, principal: None },
        (Some(c), _) => match st.engine.auth.authenticate(&c, asserted.as_deref()).await {
            Ok(id) => {
                req.extensions_mut().insert(id);
                return next.run(req).await;
            }
            Err(f) => f,
        },
        (None, Some(secret)) => match st.engine.auth.session_identity(&secret, asserted.as_deref()).await {
            Ok((id, session)) => {
                // The cookie is sent by the browser, not by the page: a request made with it
                // must come from the console itself and, to change anything, prove it (CSRF).
                if let Some(why) = console::guard(&st.engine.cfg, req.headers(), req.method(), &secret) {
                    memhouse_core::metrics::inc("memhouse_refused_total", &[("kind", "session"), ("reason", "csrf")], 1.0);
                    let detail = json!({ "rule": "csrf", "reasons": [why], "key": id.key_id, "route": route, "method": req.method().as_str() });
                    if let Err(e) = st.engine.store.audit(id.id(), "access.denied", &id.principal.tenant, None, None, detail).await {
                        tracing::error!("audit of a refused session request: {e:#}");
                    }
                    return (StatusCode::FORBIDDEN, Json(ErrorBody { error: why.into(), code: ErrorCode::Forbidden })).into_response();
                }
                // Only a request that got this far counts as use: a refused one above does
                // not push the idle limit out. And a use that cannot be recorded is not
                // accepted, or the session could end before its idle limit after this request.
                match st.engine.auth.session_used(&session).await {
                    Ok(()) => {
                        req.extensions_mut().insert(id);
                        req.extensions_mut().insert(console::SessionCtx { secret, expires_at: session.expires_at });
                        return next.run(req).await;
                    }
                    Err(f) => f,
                }
            }
            Err(f) => f,
        },
    };
    // The store did not answer a lookup: nothing was decided about the credential, so this is
    // no authentication failure (nothing to audit, and no reason for a console to log out).
    // Answered like every request that fails for a dependency: retryable.
    if failure.reason == memhouse_core::identity::STORE_UNAVAILABLE {
        memhouse_core::metrics::inc("memhouse_refused_total", &[("kind", "unavailable"), ("reason", "auth_store")], 1.0);
        return ApiError(error::unavailable("the credential could not be checked: the store did not answer. Nothing was done; retry")).into_response();
    }
    memhouse_core::metrics::inc("memhouse_refused_total", &[("kind", "auth"), ("reason", failure.reason)], 1.0);
    let detail = json!({ "reason": failure.reason, "key": failure.key_id, "route": route });
    let actor = failure.principal.clone().unwrap_or_else(|| "anonymous".into());
    if let Err(e) = st.engine.store.audit(&actor, "auth.failed", &st.engine.cfg.memory.tenant, None, None, detail).await {
        tracing::error!("audit of a failed authentication: {e:#}");
    }
    unauthorized(&format!("{} (send Authorization: Bearer <key or token>)", failure.reason))
}

/// Mark the pre-v1 routes: `Deprecation` (RFC 9745), `Sunset` (RFC 8594) and a `Link` to the
/// route that replaces it.
async fn deprecation(req: Request, next: Next) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.extensions().get::<MatchedPath>().map(|p| p.as_str().to_string());
    let mut resp = next.run(req).await;
    if let Some(d) = path.and_then(|p| openapi::DEPRECATED.iter().find(|d| d.path == p && d.method == method)) {
        let day = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("date constant").and_hms_opt(0, 0, 0).expect("midnight").and_utc();
        let h = resp.headers_mut();
        let mut put = |name: &'static str, value: String| {
            if let Ok(v) = HeaderValue::from_str(&value) {
                h.insert(name, v);
            }
        };
        put("deprecation", format!("@{}", day(openapi::DEPRECATED_ON).timestamp()));
        put("sunset", day(openapi::SUNSET).format("%a, %d %b %Y %H:%M:%S GMT").to_string());
        put("link", format!("<{}>; rel=\"successor-version\"", d.successor));
    }
    resp
}

pub fn router(engine: Engine) -> Router {
    let st = AppState { engine };
    let api = Router::new()
        // API v1
        .route("/v1/remember", post(remember))
        .route("/v1/recall", post(recall))
        .route("/v1/revise", post(revise))
        .route("/v1/forget", post(forget))
        .route("/v1/ingest", post(ingest))
        .route("/v1/memories/{id}", get(get_memory).patch(update).delete(forget_legacy))
        .route("/v1/subjects/{subject}/memories", get(list_page))
        .route("/v1/labels", post(relabel))
        .route("/v1/review", post(review))
        .route("/v1/promote", post(promote))
        .route("/v1/code/touched", post(file_touched))
        .route("/v1/code/changed", post(files_changed))
        .route("/v1/code/revalidate", post(revalidate))
        .route("/v1/subjects/{subject}/preferences", get(preferences))
        .route("/v1/grants", get(grants).post(grant_create))
        .route("/v1/grants/{id}", axum::routing::delete(grant_revoke))
        .route("/v1/relationships", get(relationships).post(relationship_create))
        .route("/v1/relationships/end", post(relationship_end))
        .route("/v1/links", post(link_create))
        .route("/v1/links/remove", post(link_remove))
        .route("/v1/subjects/{subject}/links", get(links))
        .route("/v1/tokens", post(issue_token))
        .route("/v1/whoami", get(whoami))
        // The admin console (G20): sessions, the review queue, principals and keys,
        // evaluation, the profile advisor.
        .route("/v1/session", post(console::session_open).get(console::session_get).delete(console::session_close))
        .route("/v1/review/queue", get(review_queue))
        .route("/v1/principals", get(principals))
        .route("/v1/principals/{id}", put(principal_put))
        .route("/v1/principals/{id}/disable", post(principal_disable))
        .route("/v1/principals/{id}/enable", post(principal_enable))
        .route("/v1/keys", get(keys).post(key_create))
        .route("/v1/keys/{id}/revoke", post(key_revoke))
        .route("/v1/keys/{id}/rotate", post(key_rotate))
        .route("/v1/eval/suites", get(eval_suites))
        .route("/v1/eval/runs", get(eval_runs))
        .route("/v1/eval/trend", get(eval_trend))
        .route("/v1/advisor", get(advisor))
        // Context providers (G23): read-only here; they are added, removed and synced by hand
        // with `memhouse provider`.
        .route("/v1/providers", get(providers))
        .route("/v1/providers/{name}/ids", get(provider_ids))
        .route("/v1/recalls/{id}/explanation", get(explanation))
        .route("/metrics", get(metrics))
        // Preview (may change in a minor release)
        .route("/v1/subjects", get(subjects))
        .route("/v1/stats", get(stats))
        .route("/v1/usage", get(usage))
        .route("/v1/enrich/status", get(enrich_status))
        .route("/v1/audit", get(audit))
        .route("/v1/policies", get(policies).post(policy_propose))
        .route("/v1/policies/validate", post(policy_validate))
        .route("/v1/policies/diff", post(policy_diff))
        .route("/v1/policies/rollback", post(policy_rollback))
        .route("/v1/policies/{version}/approve", post(policy_approve))
        // Template packages (G24): what is installed and available; install, upgrade, rollback.
        .route("/v1/templates", get(templates))
        .route("/v1/templates/{name}/install", post(template_install))
        .route("/v1/templates/{name}/upgrade", post(template_upgrade))
        .route("/v1/templates/{name}/rollback", post(template_rollback))
        // Pre-v1 aliases (see `openapi::DEPRECATED`)
        .route("/v1/memories", post(remember_legacy).get(list))
        .route("/v1/subjects/{subject}", axum::routing::delete(erase_subject))
        .route("/mcp", post(mcp_http))
        .merge(EXTENSION.get().map(|x| (x.routes)()).unwrap_or_default())
        .layer(middleware::from_fn(deprecation))
        .layer(middleware::from_fn_with_state(st.clone(), auth));
    Router::new()
        .route("/health", get(health))
        .route("/v1/openapi.json", get(|| async { Json(openapi::spec()) }))
        .route("/", get(console::page))
        .route("/console.css", get(console::stylesheet))
        .route("/console.js", get(console::script))
        .merge(api)
        .fallback(|| async { ApiError(error::not_found("no such route")) })
        .layer(middleware::from_fn_with_state(st.clone(), console::cors))
        .layer(middleware::from_fn(console::security_headers))
        .with_state(st)
        .layer(middleware::from_fn(http_metrics))
        .layer(tower_http::trace::TraceLayer::new_for_http().make_span_with(|req: &Request| {
            // The route template, never the concrete path: subjects and ids stay out of span names.
            let route = req.extensions().get::<MatchedPath>().map(|p| p.as_str().to_string()).unwrap_or_else(|| "unmatched".into());
            tracing::info_span!("http.request", http.request.method = %req.method(), http.route = %route, otel.name = %format!("{} {route}", req.method()))
        }))
}

/// Serve the API on a listener the caller bound (tests and embedding applications).
pub async fn serve_listener(listener: tokio::net::TcpListener, engine: Engine) -> anyhow::Result<()> {
    axum::serve(listener, router(engine)).await?;
    Ok(())
}

/// A subscription is one person's, and its terms don't cover serving others with it
/// ([`memhouse_core::harness`]): with one, the server answers this machine only.
fn check_subscription_is_local(cfg: &Config) -> anyhow::Result<()> {
    let e = &cfg.enrich;
    if !e.enabled || !e.uses_subscription() {
        return Ok(());
    }
    let host = cfg.server.bind.rsplit_once(':').map_or(cfg.server.bind.as_str(), |(h, _)| h).trim_matches(['[', ']']);
    let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    anyhow::ensure!(
        loopback && cfg.server.public_url.is_none(),
        "[enrich.llm] provider = {:?} runs on a personal subscription, which is for your own use on this machine, but the server is set up to be reached from others (server.bind = {:?}{}). Bind it to 127.0.0.1, or use an API key for enrichment (`memhouse enrich off` turns enrichment off)",
        e.llm.provider,
        cfg.server.bind,
        if cfg.server.public_url.is_some() { ", server.public_url is set" } else { "" }
    );
    Ok(())
}

/// With a subscription: refuse a request that came through a proxy, which the check of `bind`
/// can't see. A proxy passes the public `Host` on or adds a forwarding header; one set up to
/// hide both is the operator's own doing (docs/subscriptions.md).
async fn local_requests_only(req: Request, next: Next) -> Response {
    const FORWARDED: [&str; 5] = ["forwarded", "x-forwarded-for", "x-forwarded-host", "x-real-ip", "via"];
    let h = req.headers();
    let host = h.get(axum::http::header::HOST).and_then(|v| v.to_str().ok()).or(req.uri().authority().map(|a| a.as_str()));
    if host.is_some_and(console::loopback) && !FORWARDED.iter().any(|f| h.contains_key(*f)) {
        return next.run(req).await;
    }
    ApiError(error::forbidden("enrichment runs on a personal subscription here, so this server answers its own machine only; to serve others, use an API key for enrichment"))
        .into_response()
}

/// Serve the API on `[server] bind` with the background workers ([`embedded::Background`]:
/// enrichment, the write pipeline, retention) until Ctrl-C or, on Unix, SIGTERM.
pub async fn serve(engine: Engine) -> anyhow::Result<()> {
    // A database restored from a backup has its deletion ledger re-applied before it serves
    // (TR-WF-03): checked before the port is taken and before anything is announced. Only
    // `memhouse serve` keeps the guard's state: the embedded library and the command line
    // write nothing under MEMHOUSE_HOME for it.
    governance::check_before_serving(&engine).await?;
    check_subscription_is_local(&engine.cfg)?;
    memhouse_models::consolidation_key(&engine.cfg)?;
    let bind = engine.cfg.server.bind.clone();
    let listener = tokio::net::TcpListener::bind(&bind).await.map_err(|e| anyhow::anyhow!("cannot listen on {bind}: {e}"))?;
    tracing::info!("MemHouse listening on http://{bind}");
    eprintln!("MemHouse is running on http://{bind}  (console: http://{bind}/ , MCP: http://{bind}/mcp)");
    if embedded::enrichment_runs(&engine) {
        let e = &engine.cfg.enrich;
        eprintln!("Enrichment: {} worker(s), model {} ({})", e.effective_workers(), e.llm.model, e.llm.provider);
        if e.llm.is_subscription() {
            match e.llm.provider.as_str() {
                memhouse_core::harness::CHATGPT => eprintln!("  Using ChatGPT plan. Manage usage: {}", memhouse_core::harness::CHATGPT_USAGE),
                _ => eprintln!("  It runs on your own subscription, under that plan's terms of use: `memhouse enrich terms`"),
            }
        }
    }
    let guard = engine.cfg.governance.restore_guard.then(|| {
        let store = engine.store.clone();
        let deleted = engine.deleted.clone();
        tokio::spawn(async move {
            let home = memhouse_core::config::home_dir();
            let mut warned = false;
            loop {
                if let Err(e) = governance::record_watermark(store.as_ref(), &home).await {
                    if !warned {
                        tracing::warn!("the restore guard's state could not be written ({e:#}); a later restore would not be noticed here");
                        warned = true;
                    }
                }
                // Written again every minute, and at once after every deletion this process
                // carries out: a backup taken before a deletion is then older than the state.
                // (What other processes delete is covered by the minute.)
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
                    _ = deleted.notified() => {}
                }
            }
        })
    });
    if engine.cfg.siem.enabled() {
        eprintln!("SIEM export: audit events every {} s", engine.cfg.siem.interval_secs);
    }
    let mut background = embedded::Background::start(&engine);
    let store_at_exit = engine.store.clone();
    let own_machine_only = engine.cfg.enrich.enabled && engine.cfg.enrich.uses_subscription();
    let mut app = router(engine);
    if own_machine_only {
        app = app.layer(middleware::from_fn(local_requests_only));
    }
    let served = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await;
    // Also when serving failed: the workers end their jobs before the process does.
    background.stop().await;
    if let Some(guard) = guard {
        guard.abort();
        // Waited for: a write of its own that had begun must not land after the one below.
        let _ = guard.await;
        // The last state served, for the next start to compare with.
        let _ = governance::record_watermark(store_at_exit.as_ref(), &memhouse_core::config::home_dir()).await;
    }
    served?;
    Ok(())
}

/// Resolves when the process is asked to stop: Ctrl-C (SIGINT) or, on Unix, SIGTERM, which is
/// what a container runtime and Kubernetes send. Without a handler the first process of a
/// container ignores SIGTERM, so a pod would be killed at the end of its grace period with
/// requests and jobs cut off (DEP-08: a replica can be stopped at any time and nothing is lost).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Count and time every request by route template and status.
async fn http_metrics(req: Request, next: Next) -> Response {
    let start = std::time::Instant::now();
    let method = req.method().as_str().to_string();
    let route = req.extensions().get::<MatchedPath>().map(|p| p.as_str().to_string()).unwrap_or_else(|| "unmatched".into());
    let resp = next.run(req).await;
    let status = resp.status().as_u16().to_string();
    memhouse_core::metrics::inc("memhouse_http_requests_total", &[("method", &method), ("route", &route), ("status", &status)], 1.0);
    memhouse_core::metrics::observe("memhouse_http_request_duration_seconds", &[("route", &route)], start.elapsed().as_secs_f64());
    resp
}

/// Prometheus metrics (needs `ops:read`): the process registry, plus gauges read at scrape time.
async fn metrics(Who(c): Who) -> Result<Response, ApiError> {
    c.decide(&memhouse_core::access::AccessRequest::new(memhouse_core::access::Operation::Metrics)).await?;
    use memhouse_core::metrics::set;
    let q = c.engine.store.enrich_status(&c.who.principal.tenant, None).await?;
    for (state, n) in [("pending", q.pending), ("running", q.running), ("done", q.done), ("failed", q.failed), ("deferred", q.deferred)] {
        set("memhouse_enrich_jobs", &[("state", state)], n as f64);
    }
    set("memhouse_enrich_queue_lag_seconds", &[], q.oldest_pending_secs.unwrap_or(0.0));
    // TR-IN-06: the intake backlog and its lag.
    let i = c.engine.intake_status(Some(&c.who.principal.tenant)).await?;
    for (state, n) in [("pending", i.pending), ("running", i.running), ("done", i.done), ("dead", i.dead)] {
        set("memhouse_intake_proposals", &[("state", state)], n as f64);
    }
    set("memhouse_intake_lag_seconds", &[], i.oldest_pending_secs.unwrap_or(0.0));
    set("memhouse_build_info", &[("version", env!("CARGO_PKG_VERSION")), ("api_version", openapi::API_VERSION)], 1.0);
    let body = memhouse_core::metrics::render();
    Ok(([(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], body).into_response())
}

async fn explanation(Who(c): Who, PathParam(id): PathParam<Uuid>) -> ApiResult<RecallExplanation> {
    Ok(Json(c.explain(id).await?))
}

async fn health() -> Json<openapi::Health> {
    Json(openapi::Health { status: "ok".into(), version: env!("CARGO_PKG_VERSION").into(), api_version: openapi::API_VERSION.into() })
}

async fn enrich_status(Who(c): Who) -> ApiResult<EnrichStatus> {
    Ok(Json(c.enrich_status().await?))
}

async fn remember(Who(c): Who, headers: HeaderMap, Body(mut req): Body<RememberRequest>) -> ApiResult<RememberResult> {
    request_key(&headers, &mut req.request_key)?;
    Ok(Json(c.remember(req).await?))
}

/// The pre-v1 write answered with the gate's decision; it still waits for it.
async fn remember_legacy(Who(c): Who, headers: HeaderMap, Body(mut req): Body<RememberRequest>) -> ApiResult<RememberResult> {
    request_key(&headers, &mut req.request_key)?;
    req.wait = true;
    Ok(Json(c.remember(req).await?))
}

async fn revise(Who(c): Who, headers: HeaderMap, Body(mut req): Body<ReviseRequest>) -> ApiResult<RememberResult> {
    request_key(&headers, &mut req.request_key)?;
    Ok(Json(c.revise(req).await?))
}

async fn forget(Who(c): Who, headers: HeaderMap, Body(mut req): Body<ForgetRequest>) -> ApiResult<ForgetResult> {
    request_key(&headers, &mut req.request_key)?;
    Ok(Json(c.forget(req).await?))
}

async fn ingest(Who(c): Who, headers: HeaderMap, Body(mut req): Body<IngestRequest>) -> ApiResult<IngestResult> {
    request_key(&headers, &mut req.request_key)?;
    Ok(Json(c.ingest(req).await?))
}

async fn recall(Who(c): Who, Body(req): Body<RecallRequest>) -> ApiResult<RecallResult> {
    Ok(Json(c.recall(req).await?))
}

async fn promote(Who(c): Who, headers: HeaderMap, Body(mut req): Body<PromoteRequest>) -> ApiResult<RememberResult> {
    request_key(&headers, &mut req.request_key)?;
    Ok(Json(c.promote(req).await?))
}

#[derive(Deserialize)]
struct PreferenceParams {
    key: Option<String>,
    session: Option<String>,
}

async fn preferences(Who(c): Who, PathParam(subject): PathParam<String>, QueryParams(p): QueryParams<PreferenceParams>) -> ApiResult<Vec<EffectivePreference>> {
    Ok(Json(c.preferences(&subject, p.key.as_deref(), p.session).await?))
}

async fn grants(Who(c): Who) -> ApiResult<Vec<Grant>> {
    Ok(Json(c.grants().await?))
}

async fn grant_create(Who(c): Who, Body(req): Body<GrantRequest>) -> ApiResult<Grant> {
    Ok(Json(c.grant_create(&req).await?))
}

async fn grant_revoke(Who(c): Who, PathParam(id): PathParam<Uuid>) -> ApiResult<openapi::GrantRevoked> {
    c.grant_revoke(id).await?;
    Ok(Json(openapi::GrantRevoked { revoked: id }))
}

#[derive(Deserialize)]
struct RelationshipParams {
    id: Option<Uuid>,
    source: Option<String>,
    relation: Option<String>,
    object: Option<String>,
    consent: Option<String>,
    include_ended: Option<bool>,
    limit: Option<usize>,
    cursor: Option<Uuid>,
}

async fn relationships(Who(c): Who, QueryParams(p): QueryParams<RelationshipParams>) -> ApiResult<RelationshipPage> {
    let filter = RelationshipFilter { id: p.id, source: p.source, relation: p.relation, object: p.object, consent: p.consent };
    Ok(Json(c.relationships(&filter, p.include_ended.unwrap_or(false), p.limit.unwrap_or(50), p.cursor).await?))
}

async fn relationship_create(Who(c): Who, Body(req): Body<RelationshipRequest>) -> ApiResult<Relationship> {
    Ok(Json(c.relationship_create(&req).await?))
}

async fn relationship_end(Who(c): Who, Body(filter): Body<RelationshipFilter>) -> ApiResult<RelationshipsEnded> {
    Ok(Json(c.relationship_end(&filter).await?))
}

async fn links(Who(c): Who, PathParam(subject): PathParam<String>) -> ApiResult<LinkList> {
    Ok(Json(c.links(&subject).await?))
}

async fn link_create(Who(c): Who, Body(req): Body<LinkRequest>) -> ApiResult<Link> {
    Ok(Json(c.link_create(&req).await?))
}

async fn link_remove(Who(c): Who, Body(req): Body<LinkRequest>) -> ApiResult<LinkRemoved> {
    Ok(Json(c.link_remove(&req).await?))
}

async fn relabel(Who(c): Who, Body(req): Body<RelabelRequest>) -> ApiResult<Memory> {
    Ok(Json(c.relabel(req).await?))
}

/// File-touched recall (TPL-05): what a harness hook asks when the agent opens or edits a file.
async fn file_touched(Who(c): Who, Body(req): Body<FileTouchedRequest>) -> ApiResult<FileTouchedResult> {
    Ok(Json(c.file_touched(req).await?))
}

/// Files changed in batch (TPL-04): what a post-commit hook reports.
async fn files_changed(Who(c): Who, Body(req): Body<FilesChangedRequest>) -> ApiResult<FilesChangedResult> {
    Ok(Json(c.files_changed(req).await?))
}

async fn revalidate(Who(c): Who, Body(req): Body<RevalidateRequest>) -> ApiResult<RevalidateResult> {
    Ok(Json(c.revalidate(req).await?))
}

async fn review(Who(c): Who, Body(req): Body<ReviewRequest>) -> ApiResult<ReviewResult> {
    Ok(Json(c.review(req).await?))
}

async fn issue_token(Who(c): Who, Body(req): Body<TokenRequest>) -> ApiResult<memhouse_core::identity::TokenResponse> {
    Ok(Json(c.issue_token(req).await?))
}

async fn whoami(Who(c): Who) -> ApiResult<WhoAmI> {
    Ok(Json(c.whoami().await?))
}

async fn policies(Who(c): Who) -> ApiResult<PolicyStatus> {
    Ok(Json(c.policy_status().await?))
}

async fn policy_propose(Who(c): Who, Body(req): Body<PolicySpecRequest>) -> ApiResult<PolicySpecRecord> {
    Ok(Json(c.policy_propose(&req).await?))
}

async fn policy_validate(Who(c): Who, Body(req): Body<PolicySpecRequest>) -> ApiResult<PolicyValidation> {
    Ok(Json(c.policy_validate(&req.spec).await?))
}

async fn policy_diff(Who(c): Who, Body(req): Body<PolicyDiffRequest>) -> ApiResult<PolicyDiff> {
    Ok(Json(c.policy_diff(&req).await?))
}

async fn policy_approve(Who(c): Who, PathParam(version): PathParam<u32>) -> ApiResult<CompiledPolicy> {
    Ok(Json(c.policy_approve(version).await?))
}

async fn policy_rollback(Who(c): Who, Body(req): Body<RollbackRequest>) -> ApiResult<CompiledPolicy> {
    Ok(Json(c.policy_rollback(&req).await?))
}

async fn templates(Who(c): Who) -> ApiResult<memhouse_core::template_install::TemplateList> {
    Ok(Json(c.templates().await?))
}

/// An optional JSON body, read whole: the body of an install or an upgrade, without which
/// the highest version is taken. A body the server does not read (over the size limit, or
/// cut off) is refused in the error shape of every other route, as [`Body`] does, not in
/// the extractor's own plain text.
pub struct TemplateBody(pub memhouse_core::template_install::TemplateInstallRequest);

impl<S: Send + Sync> FromRequest<S> for TemplateBody {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let body = axum::body::Bytes::from_request(req, state).await.map_err(|e| ApiError(error::invalid(e.body_text())))?;
        if body.iter().all(u8::is_ascii_whitespace) {
            return Ok(TemplateBody(Default::default()));
        }
        serde_json::from_slice(&body).map(TemplateBody).map_err(|e| ApiError(error::invalid(e.to_string())))
    }
}

async fn template_install(Who(c): Who, PathParam(name): PathParam<String>, TemplateBody(req): TemplateBody) -> ApiResult<memhouse_core::template_install::TemplateResult> {
    Ok(Json(c.template_install(&name, &req, false).await?))
}

async fn template_upgrade(Who(c): Who, PathParam(name): PathParam<String>, TemplateBody(req): TemplateBody) -> ApiResult<memhouse_core::template_install::TemplateResult> {
    Ok(Json(c.template_install(&name, &req, true).await?))
}

async fn template_rollback(Who(c): Who, PathParam(name): PathParam<String>) -> ApiResult<memhouse_core::template_install::TemplateResult> {
    Ok(Json(c.template_rollback(&name).await?))
}

fn parse_kinds(list: &str) -> Result<Vec<MemoryKind>, ApiError> {
    list.split(',').filter(|k| !k.trim().is_empty()).map(|k| MemoryKind::parse(k).ok_or_else(|| ApiError(error::invalid(format!("unknown kind '{k}'"))))).collect()
}

#[derive(Deserialize)]
struct PageParams {
    kinds: Option<String>,
    include_inactive: Option<bool>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list_page(Who(c): Who, PathParam(subject): PathParam<String>, QueryParams(p): QueryParams<PageParams>) -> ApiResult<MemoryPage> {
    let kinds = p.kinds.as_deref().map(parse_kinds).transpose()?;
    Ok(Json(c.list(subject, kinds, p.include_inactive.unwrap_or(false), p.limit.unwrap_or(50), p.cursor.as_deref()).await?))
}

#[derive(Deserialize)]
struct ListParams {
    subject: Option<String>,
    kind: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    all: Option<bool>,
}

/// The pre-v1 list: offset paging, optionally over every subject the caller may use.
async fn list(Who(c): Who, QueryParams(p): QueryParams<ListParams>) -> ApiResult<Vec<Memory>> {
    let kinds = p.kind.as_deref().and_then(MemoryKind::parse).map(|k| vec![k]);
    Ok(Json(c.list_offset(p.subject, kinds, p.all.unwrap_or(false), p.limit.unwrap_or(50), p.offset.unwrap_or(0)).await?))
}

async fn get_memory(Who(c): Who, PathParam(id): PathParam<Uuid>) -> ApiResult<Memory> {
    Ok(Json(c.get(id).await?))
}

#[derive(Deserialize)]
struct UpdateBody {
    content: String,
}

async fn update(Who(c): Who, headers: HeaderMap, PathParam(id): PathParam<Uuid>, Body(b): Body<UpdateBody>) -> ApiResult<RememberResult> {
    let mut key = None;
    request_key(&headers, &mut key)?;
    // The pre-v1 update answered with the stored revision; it still waits for the gate.
    Ok(Json(c.revise(ReviseRequest { id, content: b.content, request_key: key, wait: true, ..Default::default() }).await?))
}

async fn forget_legacy(Who(c): Who, PathParam(id): PathParam<Uuid>) -> ApiResult<serde_json::Value> {
    let r = c.forget(ForgetRequest { id: Some(id), ..Default::default() }).await?;
    // This route's answer can only say "deleted": a record a legal hold keeps is not, so the
    // call is refused with what stands in its way (`POST /v1/forget` answers `held` instead).
    if r.deleted == 0 && r.held > 0 {
        return Err(ApiError(error::conflict(format!("memory {id} is under a legal hold and was not deleted; the deletion is carried out when the hold is released"))));
    }
    Ok(Json(json!({ "deleted": id })))
}

async fn erase_subject(Who(c): Who, PathParam(subject): PathParam<String>) -> ApiResult<serde_json::Value> {
    let r = c.forget(ForgetRequest { subject: Some(subject.clone()), ..Default::default() }).await?;
    Ok(Json(json!({ "subject": subject, "deleted": r.deleted })))
}

/// The usage meter and the budget state of the caller's tenant (ECON-01, ECON-06).
async fn usage(Who(c): Who, QueryParams(q): QueryParams<memhouse_core::economics::UsageQuery>) -> ApiResult<memhouse_core::economics::UsageReport> {
    Ok(Json(c.usage(&q).await?))
}

async fn subjects(Who(c): Who) -> ApiResult<Vec<openapi::SubjectCount>> {
    Ok(Json(c.subjects().await?.into_iter().map(|(subject, memories)| openapi::SubjectCount { subject, memories }).collect()))
}

async fn stats(Who(c): Who) -> ApiResult<Stats> {
    Ok(Json(c.stats().await?))
}

#[derive(Deserialize)]
struct AuditParams {
    limit: Option<usize>,
}

async fn audit(Who(c): Who, QueryParams(p): QueryParams<AuditParams>) -> ApiResult<Vec<AuditEvent>> {
    Ok(Json(c.audit_log(p.limit.unwrap_or(100).clamp(1, 1000)).await?))
}

async fn mcp_http(Who(c): Who, Body(msg): Body<serde_json::Value>) -> Response {
    let out = match msg {
        serde_json::Value::Array(batch) => {
            let mut v = vec![];
            for m in batch {
                if let Some(r) = mcp::handle(&c, m).await {
                    v.push(r);
                }
            }
            if v.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(v))
            }
        }
        m => mcp::handle(&c, m).await,
    };
    match out {
        Some(v) => Json(v).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

#[derive(Deserialize)]
struct QueueParams {
    status: Option<String>,
    subject: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// The review queue (GOV-11): candidates and quarantined records waiting for a reviewer.
async fn review_queue(Who(c): Who, QueryParams(p): QueryParams<QueueParams>) -> ApiResult<MemoryPage> {
    let statuses = p
        .status
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| MemoryStatus::parse(s.trim()).ok_or_else(|| ApiError(error::invalid(format!("unknown status '{s}'; expected candidate or quarantined")))))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(c.review_queue(statuses, p.subject, p.limit.unwrap_or(50), p.cursor.as_deref()).await?))
}

async fn principals(Who(c): Who) -> ApiResult<Vec<PrincipalInfo>> {
    Ok(Json(c.principals().await?))
}

async fn principal_put(Who(c): Who, PathParam(id): PathParam<String>, Body(req): Body<PrincipalRequest>) -> ApiResult<PrincipalInfo> {
    Ok(Json(c.principal_put(&id, &req).await?))
}

async fn principal_disable(Who(c): Who, PathParam(id): PathParam<String>) -> ApiResult<PrincipalInfo> {
    Ok(Json(c.principal_set_disabled(&id, true).await?))
}

async fn principal_enable(Who(c): Who, PathParam(id): PathParam<String>) -> ApiResult<PrincipalInfo> {
    Ok(Json(c.principal_set_disabled(&id, false).await?))
}

#[derive(Deserialize)]
struct KeyParams {
    principal: Option<String>,
}

async fn keys(Who(c): Who, QueryParams(p): QueryParams<KeyParams>) -> ApiResult<Vec<KeyInfo>> {
    Ok(Json(c.keys(p.principal.as_deref()).await?))
}

/// The answer holds a key: it is not to be stored by anything between the server and the caller.
fn secret_answer<T: serde::Serialize>(v: T) -> Response {
    ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}

async fn key_create(Who(c): Who, Body(req): Body<KeyRequest>) -> Result<Response, ApiError> {
    Ok(secret_answer::<KeyCreated>(c.key_create(&req).await?))
}

async fn key_revoke(Who(c): Who, PathParam(id): PathParam<String>) -> ApiResult<KeyRevoked> {
    Ok(Json(c.key_revoke(&id).await?))
}

async fn key_rotate(Who(c): Who, PathParam(id): PathParam<String>, body: axum::body::Bytes) -> Result<Response, ApiError> {
    // The body is optional: without one the old key keeps working for the default grace period.
    let req: KeyRotateRequest =
        if body.iter().all(u8::is_ascii_whitespace) { Default::default() } else { serde_json::from_slice(&body).map_err(|e| ApiError(error::invalid(e.to_string())))? };
    Ok(secret_answer::<KeyCreated>(c.key_rotate(&id, &req).await?))
}

async fn eval_suites(Who(c): Who) -> ApiResult<Vec<EvalSuiteInfo>> {
    Ok(Json(c.eval_suites().await?))
}

#[derive(Deserialize)]
struct EvalParams {
    suite: Option<String>,
    limit: Option<usize>,
}

async fn eval_runs(Who(c): Who, QueryParams(p): QueryParams<EvalParams>) -> ApiResult<Vec<EvalRunInfo>> {
    Ok(Json(c.eval_runs(p.suite.as_deref(), p.limit.unwrap_or(50)).await?))
}

async fn eval_trend(Who(c): Who, QueryParams(p): QueryParams<EvalParams>) -> ApiResult<EvalTrend> {
    Ok(Json(c.eval_trend(p.suite.as_deref()).await?))
}

/// The profile advisor (PROF-11).
async fn advisor(Who(c): Who) -> ApiResult<AdvisorReport> {
    Ok(Json(c.advisor().await?))
}

/// The tenant's context providers with their cursors and last-sync state (G23).
async fn providers(Who(c): Who) -> ApiResult<Vec<memhouse_core::provider::ProviderInfo>> {
    Ok(Json(c.providers().await?))
}

#[derive(Deserialize)]
struct IdParams {
    limit: Option<usize>,
    cursor: Option<String>,
}

/// A page of a provider's external-id map.
async fn provider_ids(Who(c): Who, PathParam(name): PathParam<String>, QueryParams(p): QueryParams<IdParams>) -> ApiResult<memhouse_core::provider::ExternalIdPage> {
    Ok(Json(c.provider_ids(&name, p.cursor.as_deref(), p.limit.unwrap_or(100)).await?))
}

/// Keep a handle to the trait so downstream crates can name it without importing core.
pub type DynStore = Arc<dyn Store>;

pub use embedded::{embedded_config, lite_defaults, Embedded};

#[cfg(test)]
mod subscription_tests {
    use super::*;

    #[tokio::test]
    async fn requests_that_came_through_a_proxy_are_refused() {
        use tower::ServiceExt;
        let app = Router::new().route("/", get(|| async { "ok" })).layer(middleware::from_fn(local_requests_only));
        let status = |headers: &[(&str, &str)]| {
            let mut r = Request::builder().uri("/");
            for (k, v) in headers {
                r = r.header(*k, *v);
            }
            let app = app.clone();
            async move { app.oneshot(r.body(axum::body::Body::empty()).unwrap()).await.unwrap().status().as_u16() }
        };
        assert_eq!(status(&[("host", "127.0.0.1:7077")]).await, 200);
        assert_eq!(status(&[("host", "localhost:7077")]).await, 200);
        assert_eq!(status(&[("host", "memhouse.example.com")]).await, 403);
        assert_eq!(status(&[("host", "127.0.0.1:7077"), ("x-forwarded-for", "203.0.113.9")]).await, 403);
        assert_eq!(status(&[]).await, 403);
    }

    #[test]
    fn a_subscription_serves_this_machine_only() {
        let ok = |provider: &str, bind: &str, public: Option<&str>| {
            let mut c = Config::default();
            c.enrich.enabled = true;
            c.enrich.llm.provider = provider.into();
            c.server.bind = bind.into();
            c.server.public_url = public.map(String::from);
            check_subscription_is_local(&c).is_ok()
        };
        for bind in ["127.0.0.1:7077", "[::1]:7077", "localhost:7077"] {
            assert!(ok("claude-code", bind, None) && ok("chatgpt", bind, None), "{bind}");
        }
        for bind in ["0.0.0.0:7077", "[::]:7077", "192.168.1.5:7077", "memhouse.example:7077"] {
            assert!(!ok("codex", bind, None) && !ok("chatgpt", bind, None), "{bind}");
            assert!(ok("openai", bind, None), "{bind}");
        }
        assert!(!ok("claude-code", "127.0.0.1:7077", Some("https://memhouse.example.com")));
        assert!(check_subscription_is_local(&Config::default()).is_ok());
        // The large model counts once it can be called, for the workers too.
        let mut c = Config::default();
        (c.enrich.enabled, c.enrich.workers) = (true, 4);
        c.enrich.large_llm.provider = "codex".into();
        c.server.bind = "0.0.0.0:7077".into();
        assert!(c.enrich.escalate || (check_subscription_is_local(&c).is_ok() && c.enrich.effective_workers() == 4));
        c.enrich.escalate = true;
        assert!(check_subscription_is_local(&c).is_err() && c.enrich.effective_workers() == 1);
        c.enrich.workers = 0;
        assert_eq!(c.enrich.effective_workers(), 0);
    }
}
