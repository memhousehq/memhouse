// SPDX-License-Identifier: Apache-2.0
//! Mock accounts for provider tests, the provider conformance kit and the governance suite:
//! a local HTTP server on a loopback port that answers as the HubSpot, Zendesk (Support and
//! Help Center), Salesforce and Shopify APIs do, for the calls the providers make, over an in-memory account a test
//! creates, changes and deletes objects in. No test talks to a real service, and no real
//! credential exists: the token is whatever the test made up.
//!
//! The answers follow the vendors' public API documentation (shapes, paging, the 429 with
//! `Retry-After`). They were written for these tests; none is a recording of a real account.

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use memhouse_core::provider::{HttpClient, HttpRequest, HttpResponse};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

/// An [`HttpClient`] for tests that must not reach any network: every request fails.
pub struct NoNetwork;

#[async_trait]
impl HttpClient for NoNetwork {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, String> {
        Err(format!("no network in this test ({} request)", req.method))
    }
}

#[derive(Debug, Clone)]
struct Obj {
    props: Map<String, Value>,
    created: i64,
    updated: i64,
    deleted: Option<i64>,
    /// The object it belongs to (a ticket's contact or requester).
    owner: Option<String>,
    /// Not in the search index yet: the object exists, a search does not return it.
    unindexed: bool,
}

#[derive(Debug, Default)]
struct State {
    token: String,
    objects: BTreeMap<(String, String), Obj>,
    clock: i64,
    next_id: u64,
    throttle: (usize, u64),
    /// Requests let through before `throttle` begins.
    throttle_skip: usize,
    /// The query string of every request, as it arrived (not decoded).
    queries: Vec<String>,
    fail: usize,
    requests: usize,
    /// Shopify's id listing returns only this many customers (an incomplete answer).
    listing_cap: Option<usize>,
    /// Shopify: the most ids one page of the listing by id holds, whatever `limit` asks for.
    id_page: Option<usize>,
    /// While set, changes do not move the clock: they all carry one timestamp.
    clock_held: bool,
    /// The largest `after` + `limit` a search accepts (HubSpot: 10,000).
    search_window: usize,
    /// Salesforce: the most rows one answer of a query holds (0: all of them). A query with
    /// more is answered in part, with `done: false`.
    query_batch: usize,
}

impl State {
    fn tick(&mut self) -> i64 {
        // Whole seconds: the APIs that write timestamps without fractions lose nothing.
        if !self.clock_held {
            self.clock += 1000;
        }
        self.clock
    }

    fn insert(&mut self, object: &str, id: &str, props: Value) {
        let at = self.tick();
        self.objects.insert(
            (object.into(), id.into()),
            Obj { props: props.as_object().cloned().unwrap_or_default(), created: at, updated: at, deleted: None, owner: None, unindexed: false },
        );
    }

    /// Objects of a type in the order every export uses: by change, then id.
    fn sorted(&self, object: &str) -> Vec<(&String, &Obj)> {
        let mut v: Vec<(&String, &Obj)> = self.objects.iter().filter(|((o, _), _)| o == object).map(|((_, id), obj)| (id, obj)).collect();
        v.sort_by(|a, b| (a.1.updated, a.0).cmp(&(b.1.updated, b.0)));
        v
    }
}

/// An account of an outside system, served on `url` until it is dropped.
pub struct MockAccount {
    state: Arc<Mutex<State>>,
    /// `http://127.0.0.1:<port>`: the provider's `base_url`.
    pub url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for MockAccount {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms).unwrap_or(DateTime::UNIX_EPOCH).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query(uri: &Uri) -> HashMap<String, String> {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| kv.split_once('=').map(|(k, v)| (unescape(k), unescape(v))).unwrap_or((unescape(kv), String::new())))
        .collect()
}

fn answer(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), axum::Json(body)).into_response()
}

fn singular(plural: &str) -> &str {
    match plural {
        "contacts" => "contact",
        "companies" => "company",
        "tickets" => "ticket",
        other => other,
    }
}

/// An id as the API writes it: a number where it is one.
fn id_value(id: &str) -> Value {
    id.parse::<u64>().map(Value::from).unwrap_or_else(|_| Value::from(id))
}

impl MockAccount {
    /// Start an account that accepts `token` (as a bearer token, as the password of HTTP
    /// Basic with any user, or as `X-Shopify-Access-Token`).
    pub async fn start(token: &str) -> MockAccount {
        MockAccount::try_start(token).await.expect("a loopback port")
    }

    /// [`MockAccount::start`] for a caller that reports a failure instead of panicking (the
    /// governance suite, which still has a scratch database to drop).
    pub async fn try_start(token: &str) -> std::io::Result<MockAccount> {
        let state = Arc::new(Mutex::new(State { token: token.to_string(), clock: 1_790_812_800_000, next_id: 1000, search_window: 10_000, ..Default::default() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let (st, base) = (state.clone(), url.clone());
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let (st, base) = (st.clone(), base.clone());
            async move { serve(&st, &base, method, uri, headers, body) }
        });
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(MockAccount { state, url, server })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("the mock account's state")
    }

    /// Create an object with a new numeric id: one that no object of the account has, also
    /// not one a test chose itself with [`MockAccount::create_as`].
    pub fn create(&self, object: &str, props: Value) -> String {
        // Chosen and taken under one lock: two callers never get the same id.
        let mut s = self.lock();
        let id = loop {
            s.next_id += 1;
            let id = s.next_id.to_string();
            if !s.objects.keys().any(|(_, taken)| *taken == id) {
                break id;
            }
        };
        s.insert(object, &id, props);
        id
    }

    /// Create an object under an id of the test's choosing (Salesforce ids are not numbers).
    pub fn create_as(&self, object: &str, id: &str, props: Value) {
        self.lock().insert(object, id, props);
    }

    /// Set the clock to the present: what changes from now on changed after what a test has
    /// already written. The account's time starts at a fixed date and moves only with its
    /// changes.
    pub fn catch_up(&self) {
        let mut s = self.lock();
        s.clock = s.clock.max(chrono::Utc::now().timestamp_millis());
    }

    /// While held, every change carries the same timestamp (a bulk change).
    pub fn hold_clock(&self, held: bool) {
        self.lock().clock_held = held;
    }

    /// The largest `after` + `limit` a search accepts; a search beyond it is refused with 400,
    /// as HubSpot refuses one beyond 10,000.
    pub fn search_window(&self, window: usize) {
        self.lock().search_window = window;
    }

    /// Salesforce answers a query in batches of at most `rows` (it chooses the size; large
    /// fields make it small): the rest is not in the answer, which says `done: false`.
    pub fn query_batch(&self, rows: usize) {
        self.lock().query_batch = rows;
    }

    /// Keep an object out of search results and queries, or let it in again: a search index
    /// trails its account and a row is seen only once its transaction has committed, so an
    /// object can exist and change before a listing of changes returns it.
    pub fn index(&self, object: &str, id: &str, indexed: bool) {
        self.lock().objects.get_mut(&(object.to_string(), id.to_string())).expect("the object exists").unindexed = !indexed;
    }

    /// Change properties of an object: the given ones replace the old, `null` removes one.
    pub fn update(&self, object: &str, id: &str, props: Value) {
        let mut s = self.lock();
        let at = s.tick();
        let o = s.objects.get_mut(&(object.to_string(), id.to_string())).expect("the object exists");
        for (k, v) in props.as_object().cloned().unwrap_or_default() {
            if v.is_null() {
                o.props.remove(&k);
            } else {
                o.props.insert(k, v);
            }
        }
        o.updated = at;
    }

    /// Say which object another belongs to (a ticket's contact, requester or customer).
    pub fn set_owner(&self, object: &str, id: &str, owner: &str) {
        let mut s = self.lock();
        let at = s.tick();
        let o = s.objects.get_mut(&(object.to_string(), id.to_string())).expect("the object exists");
        o.owner = Some(owner.to_string());
        o.updated = at;
    }

    /// Delete an object as the outside system does: archived, inactive, in the recycle bin,
    /// or simply gone from the listing.
    pub fn delete(&self, object: &str, id: &str) {
        let mut s = self.lock();
        let at = s.tick();
        let o = s.objects.get_mut(&(object.to_string(), id.to_string())).expect("the object exists");
        o.deleted = Some(at);
        o.updated = at;
    }

    /// Answer the next `requests` requests with 429 and this `Retry-After`.
    pub fn throttle(&self, requests: usize, retry_after_secs: u64) {
        self.lock().throttle = (requests, retry_after_secs);
    }

    /// Let `skip` requests through, then answer the next `requests` with 429 and this
    /// `Retry-After`: a rate limit in the middle of something.
    pub fn throttle_after(&self, skip: usize, requests: usize, retry_after_secs: u64) {
        let mut s = self.lock();
        s.throttle_skip = skip;
        s.throttle = (requests, retry_after_secs);
    }

    /// The query strings of the requests received so far, as they arrived (not decoded).
    pub fn queries(&self) -> Vec<String> {
        self.lock().queries.clone()
    }

    /// Answer the next `requests` requests with 503.
    pub fn fail(&self, requests: usize) {
        self.lock().fail = requests;
    }

    /// Requests received so far, refused ones included.
    pub fn requests(&self) -> usize {
        self.lock().requests
    }

    /// Make the listing of existing ids incomplete: only the first `n` are returned.
    pub fn cap_listing(&self, n: Option<usize>) {
        self.lock().listing_cap = n;
    }

    /// Shopify hands out at most `n` ids a page of its listing by id, though more were asked
    /// for: `limit` is the most a page holds, not what it holds.
    pub fn id_page(&self, n: usize) {
        self.lock().id_page = Some(n);
    }
}

fn serve(state: &Mutex<State>, base: &str, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let mut s = state.lock().expect("the mock account's state");
    s.requests += 1;
    s.queries.push(uri.query().unwrap_or_default().to_string());
    if s.fail > 0 {
        s.fail -= 1;
        return answer(503, json!({ "error": "service unavailable" }));
    }
    if s.throttle.0 > 0 && s.throttle_skip > 0 {
        s.throttle_skip -= 1;
    } else if s.throttle.0 > 0 {
        s.throttle.0 -= 1;
        let mut r = answer(429, json!({ "error": "rate limit exceeded" }));
        r.headers_mut().insert("retry-after", s.throttle.1.to_string().parse().expect("a number is a header value"));
        return r;
    }
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let authorization = header("authorization");
    let basic_ok = authorization.strip_prefix("Basic ").is_some_and(|b| {
        // Any user with the token as the password.
        let expect_suffix = format!(":{}", s.token);
        decode_base64(b).is_some_and(|d| d.ends_with(&expect_suffix))
    });
    let ok = authorization == format!("Bearer {}", s.token) || basic_ok || header("x-shopify-access-token") == s.token;
    if !ok {
        // What a careless API does: it repeats what it was sent. A provider's error must not.
        let presented = if authorization.is_empty() { header("x-shopify-access-token") } else { authorization };
        return answer(401, json!({ "error": format!("invalid credentials: {presented}") }));
    }
    let path = uri.path().to_string();
    let q = query(&uri);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let limit = |key: &str, default: usize| q.get(key).and_then(|v| v.parse::<usize>().ok()).unwrap_or(default).max(1);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method.as_str(), parts.as_slice()) {
        // ---- HubSpot CRM v3 ----
        ("POST", ["crm", "v3", "objects", plural, "search"]) => {
            let limit = body["limit"].as_u64().unwrap_or(10) as usize;
            let after: usize = body["after"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0);
            if after + limit > s.search_window {
                return answer(400, json!({ "status": "error", "message": format!("a search serves at most {} results: page further with a narrower filter", s.search_window) }));
            }
            // The property a type keeps its last change in: a search by another name is a
            // search HubSpot would not answer the same way, so it is refused here.
            let modified = if *plural == "contacts" { "lastmodifieddate" } else { "hs_lastmodifieddate" };
            let known = |name: &Value| name.as_str() == Some("hs_object_id") || name.as_str() == Some(modified);
            let asked: Vec<&Value> = body["filterGroups"][0]["filters"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| &f["propertyName"])
                .chain(body["sorts"].as_array().into_iter().flatten().map(|s| &s["propertyName"]))
                .collect();
            if let Some(unknown) = asked.iter().find(|name| !known(name)) {
                return answer(
                    400,
                    json!({ "status": "error", "message": format!("the mock account filters and sorts {plural} by {modified} and hs_object_id, not by {unknown}") }),
                );
            }
            // Every filter of the one group holds: on the object's id, or on its last change.
            let number = |f: &Value| f["value"].as_str().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            let filters: Vec<Value> = body["filterGroups"][0]["filters"].as_array().cloned().unwrap_or_default();
            let matches = |id: &str, o: &Obj| {
                filters.iter().all(|f| {
                    let have = if f["propertyName"] == "hs_object_id" { id.parse::<i64>().unwrap_or(0) } else { o.updated };
                    match f["operator"].as_str().unwrap_or("") {
                        "GTE" => have >= number(f),
                        "GT" => have > number(f),
                        "EQ" => have == number(f),
                        _ => false,
                    }
                })
            };
            let mut all: Vec<_> = s.sorted(singular(plural)).into_iter().filter(|(id, o)| o.deleted.is_none() && !o.unindexed && matches(id.as_str(), o)).collect();
            if body["sorts"][0]["propertyName"] == "hs_object_id" {
                all.sort_by_key(|(id, _)| id.parse::<i64>().unwrap_or(0));
            }
            let results: Vec<Value> = all
                .iter()
                .skip(after)
                .take(limit)
                .map(|(id, o)| json!({ "id": id, "properties": o.props, "createdAt": iso(o.created), "updatedAt": iso(o.updated), "archived": false }))
                .collect();
            let mut out = json!({ "total": all.len(), "results": results });
            if after + limit < all.len() {
                out["paging"] = json!({ "next": { "after": (after + limit).to_string() } });
            }
            answer(200, out)
        }
        ("GET", ["crm", "v3", "objects", plural]) if q.get("archived").map(String::as_str) == Some("true") => {
            let (limit, after) = (limit("limit", 10), q.get("after").and_then(|a| a.parse::<usize>().ok()).unwrap_or(0));
            let mut all: Vec<_> = s.sorted(singular(plural)).into_iter().filter(|(_, o)| o.deleted.is_some()).collect();
            all.sort_by_key(|(id, o)| (o.deleted, (*id).clone()));
            let results: Vec<Value> = all
                .iter()
                .skip(after)
                .take(limit)
                .map(|(id, o)| json!({ "id": id, "properties": {}, "archived": true, "archivedAt": iso(o.deleted.unwrap_or(0)), "createdAt": iso(o.created), "updatedAt": iso(o.updated) }))
                .collect();
            let mut out = json!({ "results": results });
            if after + limit < all.len() {
                out["paging"] = json!({ "next": { "after": (after + limit).to_string() } });
            }
            answer(200, out)
        }
        ("POST", ["crm", "v4", "associations", "tickets", "contacts", "batch", "read"]) => {
            let results: Vec<Value> = body["inputs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i["id"].as_str())
                .filter_map(|id| {
                    let owner = s.objects.get(&("ticket".to_string(), id.to_string()))?.owner.clone()?;
                    Some(json!({ "from": { "id": id }, "to": [{ "toObjectId": id_value(&owner), "associationTypes": [{ "category": "HUBSPOT_DEFINED", "typeId": 16 }] }] }))
                })
                .collect();
            answer(200, json!({ "status": "COMPLETE", "results": results }))
        }
        // ---- Zendesk Support v2 ----
        ("GET", ["api", "v2", "incremental", what, "cursor.json"]) => {
            let object = if *what == "users" { "user" } else { "ticket" };
            // A cursor is "<changed>:<id>" of the last object handed over.
            let mark: Option<(i64, String)> = q.get("cursor").and_then(|c| c.split_once(':')).and_then(|(t, id)| Some((t.parse().ok()?, id.to_string())));
            let rest: Vec<_> = s.sorted(object).into_iter().filter(|(id, o)| mark.as_ref().is_none_or(|(t, last)| (o.updated, *id) > (*t, last))).collect();
            let page: Vec<_> = rest.iter().take(limit("per_page", 1000)).collect();
            let items: Vec<Value> = page
                .iter()
                .map(|(id, o)| {
                    let mut v = Value::Object(o.props.clone());
                    v["id"] = id_value(id);
                    v["created_at"] = json!(iso(o.created));
                    v["updated_at"] = json!(iso(o.updated));
                    if object == "user" {
                        v["active"] = json!(o.deleted.is_none());
                        if v.get("role").is_none() {
                            v["role"] = json!("end-user");
                        }
                    } else {
                        if o.deleted.is_some() {
                            v["status"] = json!("deleted");
                        }
                        if let Some(owner) = &o.owner {
                            v["requester_id"] = id_value(owner);
                        }
                        // Comments are served by their own route.
                        if let Some(m) = v.as_object_mut() {
                            m.remove("comments");
                        }
                    }
                    v
                })
                .collect();
            let after = page.last().map(|(id, o)| format!("{}:{id}", o.updated)).or_else(|| q.get("cursor").cloned());
            answer(200, json!({ what.to_string(): items, "after_cursor": after, "end_of_stream": page.len() == rest.len() }))
        }
        // ---- Zendesk Help Center v2 ----
        // The incremental export: every article that exists and changed at or after
        // `start_time` (whole seconds). Without `sort_by=updated_at&sort_order=asc` they come
        // by position, as the API's default is: here, the last one changed first. A deleted
        // article is not in it.
        ("GET", ["api", "v2", "help_center", "incremental", "articles"]) => {
            let since = q.get("start_time").and_then(|t| t.parse::<i64>().ok()).unwrap_or(0);
            let per_page = limit("per_page", 1000);
            let mut rest: Vec<_> = s.sorted("article").into_iter().filter(|(_, o)| o.deleted.is_none() && o.updated / 1000 >= since).collect();
            let sorted = q.get("sort_by").is_some_and(|v| v == "updated_at") && q.get("sort_order").is_some_and(|v| v == "asc");
            if !sorted {
                rest.reverse();
            }
            let page: Vec<Value> = rest.iter().take(per_page).map(|(id, o)| article(id, o)).collect();
            let end_time = rest.iter().take(per_page).next_back().map(|(_, o)| o.updated / 1000).unwrap_or(since);
            let next = (rest.len() > per_page).then(|| {
                format!(
                    "{base}/api/v2/help_center/incremental/articles?start_time={end_time}&per_page={per_page}{}",
                    if sorted { "&sort_by=updated_at&sort_order=asc" } else { "" }
                )
            });
            answer(200, json!({ "articles": page, "count": page.len(), "end_time": end_time, "next_page": next }))
        }
        // Every article that exists now, drafts among them, by id, with cursor paging.
        ("GET", ["api", "v2", "help_center", "articles"]) => {
            let size = limit("page[size]", 30);
            let after: u64 = q.get("page[after]").and_then(|a| a.parse().ok()).unwrap_or(0);
            let mut all: Vec<_> = s.sorted("article").into_iter().filter(|(id, o)| o.deleted.is_none() && id.parse::<u64>().is_ok_and(|n| n > after)).collect();
            all.sort_by_key(|(id, _)| id.parse::<u64>().unwrap_or(0));
            if let Some(cap) = s.listing_cap {
                all.truncate(cap);
            }
            let page: Vec<Value> = all.iter().take(size).map(|(id, o)| article(id, o)).collect();
            let more = all.len() > size;
            let last = all.iter().take(size).next_back().map(|(id, _)| (*id).clone());
            answer(
                200,
                json!({
                    "articles": page,
                    "meta": { "has_more": more, "after_cursor": last.clone().filter(|_| more), "before_cursor": null },
                    "links": { "next": last.filter(|_| more).map(|l| format!("{base}/api/v2/help_center/articles?page[size]={size}&page[after]={l}")), "prev": null },
                }),
            )
        }
        ("GET", ["api", "v2", "tickets", id, "comments.json"]) => match s.objects.get(&("ticket".to_string(), id.to_string())) {
            Some(o) => answer(200, json!({ "comments": o.props.get("comments").cloned().unwrap_or_else(|| json!([])), "next_page": null, "count": 0 })),
            None => answer(404, json!({ "error": "RecordNotFound" })),
        },
        // ---- Salesforce REST ----
        ("GET", ["services", "data", _version, "queryAll"]) => {
            let soql = q.get("q").cloned().unwrap_or_default();
            let word_after = |key: &str| soql.split(key).nth(1).and_then(|r| r.split_whitespace().next()).map(str::to_string);
            let Some(sobject) = word_after(" FROM ") else { return answer(400, json!([{ "errorCode": "MALFORMED_QUERY" }])) };
            let limit = word_after(" LIMIT ").and_then(|l| l.parse::<usize>().ok()).unwrap_or(2000);
            let mark = word_after("SystemModstamp > ").and_then(|t| DateTime::parse_from_rfc3339(&t).ok()).map(|t| t.timestamp_millis());
            let mark_id = soql.split("Id > '").nth(1).and_then(|r| r.split('\'').next()).unwrap_or("").to_string();
            let object = sobject.to_ascii_lowercase();
            let records: Vec<Value> = s
                .sorted(&object)
                .into_iter()
                // A row whose transaction has not committed yet is not returned.
                .filter(|(id, o)| !o.unindexed && mark.is_none_or(|t| (o.updated, id.as_str()) > (t, mark_id.as_str())))
                .take(limit)
                .map(|(id, o)| {
                    let mut v = Value::Object(o.props.clone());
                    v["attributes"] = json!({ "type": sobject, "url": format!("/services/data/v61.0/sobjects/{sobject}/{id}") });
                    v["Id"] = json!(id);
                    v["IsDeleted"] = json!(o.deleted.is_some());
                    v["CreatedDate"] = json!(iso(o.created).replace('Z', ".000+0000"));
                    v["SystemModstamp"] = json!(iso(o.updated).replace('Z', ".000+0000"));
                    if let Some(owner) = &o.owner {
                        v["ContactId"] = json!(owner);
                    }
                    v
                })
                .collect();
            let total = records.len();
            let mut records = records;
            let done = s.query_batch == 0 || total <= s.query_batch;
            if !done {
                records.truncate(s.query_batch);
            }
            let mut body = json!({ "totalSize": total, "done": done, "records": records });
            if !done {
                body["nextRecordsUrl"] = json!("/services/data/v61.0/query/01gMOCK-2000");
            }
            answer(200, body)
        }
        // ---- Shopify REST Admin ----
        ("GET", ["admin", "api", version, "customers.json"]) => {
            if let Some(since_id) = q.get("since_id").and_then(|v| v.parse::<u64>().ok()) {
                let mut ids: Vec<u64> = s.objects.iter().filter(|((o, _), obj)| o == "customer" && obj.deleted.is_none()).filter_map(|((_, id), _)| id.parse().ok()).collect();
                ids.sort_unstable();
                if let Some(cap) = s.listing_cap {
                    ids.truncate(cap);
                }
                let most = s.id_page.map_or(limit("limit", 50), |n| n.min(limit("limit", 50)));
                let page: Vec<Value> = ids.into_iter().filter(|id| *id > since_id).take(most).map(|id| json!({ "id": id })).collect();
                return answer(200, json!({ "customers": page }));
            }
            // `page_info` is "<offset>:<changed since>" of the listing it continues.
            let (offset, since) = match q.get("page_info").and_then(|p| p.split_once(':')) {
                Some((o, t)) => (o.parse::<usize>().unwrap_or(0), t.parse::<i64>().unwrap_or(0)),
                None => (0, q.get("updated_at_min").and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp_millis()).unwrap_or(0)),
            };
            let limit = limit("limit", 50);
            let all: Vec<_> = s.sorted("customer").into_iter().filter(|(_, o)| o.deleted.is_none() && !o.unindexed && o.updated >= since).collect();
            let customers: Vec<Value> = all
                .iter()
                .skip(offset)
                .take(limit)
                .map(|(id, o)| {
                    let mut v = Value::Object(o.props.clone());
                    v["id"] = id_value(id);
                    v["created_at"] = json!(iso(o.created).replace('Z', "+00:00"));
                    v["updated_at"] = json!(iso(o.updated).replace('Z', "+00:00"));
                    v
                })
                .collect();
            let mut r = answer(200, json!({ "customers": customers }));
            if offset + limit < all.len() {
                // The token is percent-escaped in the URL, as a real one is where it has
                // padding: it comes back right only if it is sent back as it stands here.
                let link = format!("<{base}/admin/api/{version}/customers.json?limit={limit}&page_info={}%3A{since}>; rel=\"next\"", offset + limit);
                r.headers_mut().insert("link", link.parse().expect("a link header"));
            }
            r
        }
        _ => answer(404, json!({ "error": format!("the mock account has no route {} {path}", method.as_str()) })),
    }
}

/// A help-centre article as the Help Center API writes one. What the test did not set is
/// what a published article for everyone has: `draft: false`, no user segment.
fn article(id: &str, o: &Obj) -> Value {
    let mut v = Value::Object(o.props.clone());
    v["id"] = id_value(id);
    v["created_at"] = json!(iso(o.created));
    v["updated_at"] = json!(iso(o.updated));
    v["edited_at"] = json!(iso(o.updated));
    for (key, default) in [("draft", json!(false)), ("user_segment_id", Value::Null), ("locale", json!("en-us")), ("label_names", json!([])), ("outdated", json!(false))] {
        if v.get(key).is_none() {
            v[key] = default;
        }
    }
    v["html_url"] = json!(format!("https://mock.example/hc/en-us/articles/{id}"));
    v
}

fn decode_base64(s: &str) -> Option<String> {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let vals: Vec<u32> = s.trim_end_matches('=').bytes().map(|b| T.iter().position(|&x| x == b).map(|p| p as u32)).collect::<Option<_>>()?;
    let mut out = vec![];
    for c in vals.chunks(4) {
        if c.len() == 1 {
            return None;
        }
        let n = c.iter().enumerate().fold(0u32, |n, (i, v)| n | v << (18 - 6 * i));
        out.extend(&[(n >> 16) as u8, (n >> 8) as u8, n as u8][..c.len() - 1]);
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_search_by_another_types_modified_property_is_refused() {
        let account = MockAccount::start("t").await;
        account.create("company", json!({ "name": "Firm" }));
        let search = |plural: &str, property: &str| {
            let body = json!({ "filterGroups": [{ "filters": [{ "propertyName": property, "operator": "GTE", "value": "0" }] }], "sorts": [{ "propertyName": property, "direction": "ASCENDING" }], "limit": 10 });
            let uri: Uri = format!("/crm/v3/objects/{plural}/search").parse().unwrap();
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "Bearer t".parse().unwrap());
            serve(&account.state, &account.url, Method::POST, uri, headers, Bytes::from(body.to_string())).status().as_u16()
        };
        assert_eq!(search("companies", "hs_lastmodifieddate"), 200);
        assert_eq!(search("companies", "lastmodifieddate"), 400, "a company's last change is in hs_lastmodifieddate");
        assert_eq!(search("contacts", "lastmodifieddate"), 200);
        assert_eq!(search("contacts", "hs_lastmodifieddate"), 400);
        assert_eq!(search("tickets", "hs_object_id"), 200);
    }

    #[tokio::test]
    async fn a_generated_id_is_never_one_a_test_chose() {
        let account = MockAccount::start("t").await;
        account.create_as("contact", "1001", json!({ "firstname": "Chosen" }));
        account.create_as("company", "1002", json!({ "name": "Chosen too" }));
        let made = account.create("contact", json!({ "firstname": "Made" }));
        assert_eq!(made, "1003", "1001 and 1002 are taken");
        let s = account.lock();
        assert_eq!(s.objects.len(), 3);
        assert_eq!(s.objects[&("contact".to_string(), "1001".to_string())].props["firstname"], "Chosen");
    }

    #[test]
    fn query_values_are_decoded() {
        assert_eq!(unescape("a%20b%3D%27c%27+d%"), "a b='c' d%");
        assert_eq!(decode_base64(&crate::http::base64(b"me@x.example/token:tok")).as_deref(), Some("me@x.example/token:tok"));
    }
}
