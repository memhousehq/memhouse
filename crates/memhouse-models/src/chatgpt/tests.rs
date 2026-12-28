// SPDX-License-Identifier: Apache-2.0
//! Against a local stand-in for OpenAI's sign-in and API.

use super::*;
use memhouse_core::traits::ModelUnavailable;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

type Replies = Arc<Mutex<VecDeque<(u16, String)>>>;

struct Fake {
    dir: PathBuf,
    url: String,
    replies: Replies,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The claims without a signature check, which has its own test.
fn unsigned(token: &str, _: &Value) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(token)?)?)
}

impl Fake {
    async fn new() -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (replies, seen) = (Replies::default(), Arc::new(Mutex::new(vec![])));
        let (r, s) = (replies.clone(), seen.clone());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (mut buf, mut chunk) = (vec![], [0u8; 4096]);
                loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(end) = text.find("\r\n\r\n") else { continue };
                    let len = text[..end].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok()).unwrap_or(0);
                    if buf.len() >= end + 4 + len {
                        s.lock().unwrap().push(text);
                        break;
                    }
                }
                let (status, body) = r.lock().unwrap().pop_front().unwrap_or((599, "{}".into()));
                let head = format!("HTTP/1.1 {status} X\r\nx-request-id: req_1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                sock.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
            }
        });
        Fake { dir: std::env::temp_dir().join(format!("memhouse-chatgpt-{}", uuid::Uuid::new_v4())), url, replies, seen }
    }

    fn account(&self) -> SignIn {
        SignIn::at(self.dir.clone(), &self.url, &format!("{}/v1", self.url), unsigned).unwrap()
    }

    fn chat(&self) -> ChatGpt {
        let cfg: LlmConfig = serde_json::from_value(json!({ "provider": "chatgpt" })).unwrap();
        ChatGpt::with(&cfg, self.account()).unwrap()
    }

    fn reply(&self, status: u16, body: impl ToString) {
        self.replies.lock().unwrap().push_back((status, body.to_string()));
    }

    fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }

    fn signed_in(&self, expires_in: i64) {
        let a = Account {
            host_id: "urn:uuid:h".into(),
            client_id: Some("oaiapp_1".into()),
            subject: Some("user-1".into()),
            access_token: Some("access-1".into()),
            refresh_token: Some("refresh-1".into()),
            expires_at: chrono::Utc::now().timestamp() + expires_in,
            plan_allowed: true,
            background_consent: Some("2026-12-22".into()),
            revoke_unconfirmed: false,
        };
        self.account().save(&a).unwrap();
    }

    /// Sign in, with a browser that comes back with `extra` in its query, and the ID token of
    /// `subject`.
    async fn sign_in(&self, scope: &str, extra: &str, subject: &str) -> (anyhow::Result<()>, reqwest::Url) {
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let account = self.account();
        let browser = async {
            let url = reqwest::Url::parse(&rx.await.unwrap()).unwrap();
            let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).unwrap().1.into_owned();
            let client = q("client_id").replace(NEW_CLIENT, "oaiapp_1");
            let claims = json!({ "iss": self.url, "aud": client, "nonce": q("nonce"), "exp": chrono::Utc::now().timestamp() + 60, "sub": subject });
            let id_token = URL_SAFE_NO_PAD.encode(claims.to_string());
            self.reply(200, json!({ "access_token": "access-1", "refresh_token": "refresh-1", "id_token": id_token, "expires_in": 3600, "scope": scope }));
            self.reply(200, json!({ "keys": [] }));
            let back = q("redirect_uri");
            // A stranger's request to the port does not end the wait.
            assert_eq!(reqwest::get(format!("{back}?code=evil&state=wrong")).await.unwrap().status(), 404);
            let _ = reqwest::get(format!("{back}?state={}{extra}", q("state"))).await.unwrap();
            url
        };
        let (done, url) = tokio::join!(account.sign_in(|u| tx.send(u.to_string()).unwrap(), Duration::from_secs(20)), browser);
        (done, url)
    }
}

fn stream(events: &[Value]) -> String {
    events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
}

fn answered(text: &str) -> String {
    stream(&[
        json!({ "type": "response.created" }),
        json!({ "type": "response.output_text.delta", "delta": &text[..1] }),
        json!({ "type": "response.output_text.delta", "delta": &text[1..] }),
        json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 11, "output_tokens": 7 } } }),
    ])
}

#[tokio::test]
async fn a_first_sign_in_registers_this_machine_and_keeps_its_tokens_private() {
    let f = Fake::new().await;
    let (done, url) = f.sign_in(SCOPES, "&code=c1&client_id=oaiapp_1", "user-1").await;
    done.unwrap();
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!((q["client_id"].as_str(), q["agent_name_hint"].as_str(), q["code_challenge_method"].as_str()), (NEW_CLIENT, "MemHouse", "S256"));
    assert!(q["redirect_uri"].starts_with("http://127.0.0.1:") && q["scope"].contains(PLAN_SCOPE) && q["ext_agent_host_id"].starts_with("urn:uuid:"));
    let exchange = f.requests().remove(0);
    assert!(exchange.contains("client_id=oaiapp_1") && exchange.contains("code=c1") && exchange.contains("code_verifier="), "{exchange}");
    // Without consent to background use the tokens are not used.
    let a = f.account().account().unwrap();
    assert!(!a.ready() && a.refresh_token.is_some());
    assert!(f.chat().chat("s", "u").await.unwrap_err().is::<ModelUnavailable>() && f.requests().is_empty());
    f.account().consent().await.unwrap();
    assert!(f.account().account().unwrap().ready());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&f.dir), mode(&f.dir.join("account.json"))), (0o700, 0o600));
    }
    // The next sign-in is the same registration and machine, and must be the same account.
    let (done, again) = f.sign_in(SCOPES, "&code=c2", "user-1").await;
    done.unwrap();
    let id = |u: &reqwest::Url| u.query_pairs().find(|(k, _)| k == "ext_agent_host_id").unwrap().1.into_owned();
    assert!(again.as_str().contains("client_id=oaiapp_1") && !again.as_str().contains("agent_name_hint") && id(&again) == id(&url));
    assert!(f.account().account().unwrap().ready(), "consent is kept");
    let (other, _) = f.sign_in(SCOPES, "&code=c3", "user-2").await;
    assert!(other.unwrap_err().to_string().contains("another ChatGPT account"));
    assert_eq!(f.account().account().unwrap().subject.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn a_sign_in_that_is_declined_or_leaves_out_the_plan_gives_no_access() {
    let f = Fake::new().await;
    let (declined, _) = f.sign_in(SCOPES, "&error=access_denied", "user-1").await;
    assert!(declined.unwrap_err().to_string().contains("declined"));
    f.replies.lock().unwrap().clear();
    let (unregistered, _) = f.sign_in(SCOPES, "&code=c", "user-1").await;
    assert!(unregistered.is_err());
    f.replies.lock().unwrap().clear();
    f.account().consent().await.unwrap();
    let (no_plan, _) = f.sign_in("openid profile", "&code=c&client_id=oaiapp_1", "user-1").await;
    assert!(no_plan.unwrap_err().to_string().contains("not allowed to use your ChatGPT plan"));
    assert!(!f.account().account().unwrap().ready());
    let (_, url) = f.sign_in(SCOPES, "&code=c", "user-1").await;
    assert!(url.as_str().contains("prompt=consent"));
}

#[tokio::test]
async fn a_call_is_what_the_plans_route_takes() {
    let f = Fake::new().await;
    f.signed_in(3600);
    f.reply(200, answered("{\"facts\": []}"));
    let chat = f.chat();
    let (text, usage) = chat.chat("RULES", "text").await.unwrap();
    assert_eq!((text.as_str(), usage.prompt_tokens, usage.completion_tokens, usage.cost_usd), ("{\"facts\": []}", 11, 7, Some(0.0)));
    assert_eq!(chat.id(), "chatgpt:gpt-6-luna");
    let r = f.requests().remove(0);
    assert!(r.starts_with("POST /v1/responses ") && r.to_lowercase().contains("authorization: bearer access-1"));
    let body: Value = serde_json::from_str(r.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!((&body["store"], &body["stream"], &body["instructions"]), (&json!(false), &json!(true), &json!("RULES")));
    for refused in ["temperature", "max_output_tokens", "metadata", "user", "tools"] {
        assert!(body.get(refused).is_none(), "{refused}");
    }
}

#[tokio::test]
async fn an_old_token_is_renewed_once_and_the_new_one_kept() {
    let f = Fake::new().await;
    f.signed_in(60);
    f.reply(200, json!({ "access_token": "access-2", "refresh_token": "refresh-2", "expires_in": 3600 }));
    f.reply(200, json!({ "models": [{ "slug": "gpt-6-luna", "visibility": "list" }, { "slug": "x", "visibility": "hide" }] }));
    let account = f.account();
    let renewed = tokio::join!(account.access(None), account.access(None));
    assert!(matches!(renewed, (Ok(a), Ok(b)) if a.token == "access-2" && b.token == "access-2"));
    assert_eq!(f.account().models().await.unwrap(), ["gpt-6-luna"]);
    let seen = f.requests();
    assert!(seen.len() == 2 && seen[0].contains("grant_type=refresh_token") && seen[0].contains("refresh_token=refresh-1") && !seen[0].contains("scope="));
    assert_eq!(f.account().account().unwrap().refresh_token.as_deref(), Some("refresh-2"));

    // A token turned down early is renewed and the call sent again, once.
    f.reply(401, "{}");
    f.reply(200, json!({ "access_token": "access-3", "refresh_token": "refresh-3", "expires_in": 3600 }));
    f.reply(200, answered("ok"));
    assert_eq!(f.chat().chat("s", "u").await.unwrap().0, "ok");
    assert!(f.requests()[2].contains("access-3"));

    // A renewal that fails for now keeps the sign-in; one that says it has ended clears it.
    f.signed_in(0);
    f.reply(503, "{}");
    assert!(f.chat().chat("s", "u").await.unwrap_err().is::<ModelUnavailable>());
    assert!(f.account().account().unwrap().ready());
    f.reply(400, json!({ "error": "invalid_grant", "error_description": "PRIVATE" }));
    let e = f.chat().chat("s", "u").await.unwrap_err();
    assert!(e.is::<ModelUnavailable>() && e.to_string().contains("sign in again") && !e.to_string().contains("PRIVATE"), "{e}");
    assert!(!f.account().account().unwrap().ready());
}

#[tokio::test]
async fn refusals_of_the_plan_pause_the_queue_and_repeat_nothing() {
    let f = Fake::new().await;
    f.signed_in(3600);
    let error = |code: &str, param: &str| json!({ "error": { "code": code, "param": param, "message": "PRIVATE words" } });
    let in_stream = stream(&[
        json!({ "type": "response.output_text.delta", "delta": "half" }),
        json!({ "type": "response.failed", "response": { "error": { "code": "subscription_sharing_usage_limit_exceeded", "message": "PRIVATE" } } }),
    ]);
    for (status, body, says, waits) in [
        (429, error("subscription_sharing_usage_limit_exceeded", "").to_string(), "429, subscription_sharing_usage_limit_exceeded, request req_1", 900),
        (200, in_stream, CHATGPT_USAGE, 900),
        (429, error("rate_limit_exceeded", "").to_string(), "slow down (429, rate_limit_exceeded, request req_1)", 30),
        (200, String::new(), "broke off", 30),
        (503, error("subscription_sharing_usage_unavailable", "").to_string(), "at the moment", 30),
        (403, error("subscription_sharing_user_not_eligible", "").to_string(), "API key", 900),
        (400, error("subscription_sharing_unsupported_capability", "model").to_string(), "gpt-6-luna", 900),
        (400, error("subscription_sharing_unsupported_capability", "reasoning").to_string(), "reasoning", 900),
    ] {
        f.reply(status, body);
        let chat = f.chat();
        let e = chat.chat("s", "u").await.unwrap_err();
        let u = e.downcast_ref::<ModelUnavailable>().unwrap_or_else(|| panic!("{says}: {e:#}"));
        assert!(u.reason.contains(says) && !u.reason.contains("PRIVATE") && u.retry_after.as_secs() == waits, "{u}");
        assert!(chat.paused().is_some());
    }
    // These are the job's own: retried a few times, then given up.
    for (status, body) in [(400, error("context_length_exceeded", "input").to_string()), (200, stream(&[json!({ "type": "response.incomplete" })])), (200, answered("  "))] {
        f.reply(status, body);
        let e = f.chat().chat("s", "u").await.unwrap_err();
        assert!(!e.is::<ModelUnavailable>() && !format!("{e:#}").contains("PRIVATE"), "{e:#}");
    }
}

#[tokio::test]
async fn signing_out_revokes_and_deletes_the_tokens() {
    let f = Fake::new().await;
    f.signed_in(3600);
    f.reply(200, "");
    assert!(f.account().sign_out(false).await.unwrap());
    let r = f.requests().remove(0);
    assert!(r.starts_with("POST /api/accounts/oauth/revoke ") && r.contains("token=refresh-1"));
    let a = f.account().account().unwrap();
    assert!(!a.ready() && a.access_token.is_none() && a.background_consent.is_none() && a.client_id.is_some());
    // Unreachable: deleted here all the same, and the caller is told.
    f.signed_in(3600);
    f.reply(500, "");
    assert!(!f.account().sign_out(true).await.unwrap());
    // It is said again: with the token gone, nothing here can confirm it later.
    assert!(!f.account().sign_out(false).await.unwrap());
    let a = f.account().account().unwrap();
    assert!(a.refresh_token.is_none() && a.client_id.is_none() && a.subject.is_none() && a.host_id == "urn:uuid:h");
}

#[tokio::test]
async fn a_sign_out_while_the_browser_is_open_stands() {
    signed_out_meanwhile(200).await;
    signed_out_meanwhile(500).await;
}

/// `revoked`: what OpenAI answers when the access just granted is given back.
async fn signed_out_meanwhile(revoked: u16) {
    let f = Fake::new().await;
    f.account().consent().await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let account = f.account();
    let browser = async {
        let url = reqwest::Url::parse(&rx.await.unwrap()).unwrap();
        let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).unwrap().1.into_owned();
        assert!(f.account().sign_out(true).await.unwrap());
        let claims = json!({ "iss": f.url, "aud": "oaiapp_1", "nonce": q("nonce"), "exp": chrono::Utc::now().timestamp() + 60, "sub": "user-1" });
        let id_token = URL_SAFE_NO_PAD.encode(claims.to_string());
        f.reply(200, json!({ "access_token": "access-1", "refresh_token": "refresh-1", "id_token": id_token, "expires_in": 3600, "scope": SCOPES }));
        f.reply(200, json!({ "keys": [] }));
        f.reply(revoked, "");
        let _ = reqwest::get(format!("{}?state={}&code=c&client_id=oaiapp_1", q("redirect_uri"), q("state"))).await.unwrap();
    };
    let (done, ()) = tokio::join!(account.sign_in(|u| tx.send(u.to_string()).unwrap(), Duration::from_secs(20)), browser);
    let e = done.unwrap_err().to_string();
    assert!(e.contains("another command") && e.contains("disconnect") == (revoked != 200), "{e}");
    assert!(f.account().account().unwrap().refresh_token.is_none());
    // The access just granted is given back.
    assert!(f.requests().last().unwrap().contains("oauth/revoke"));
    // Unconfirmed, the next sign-out says so too.
    assert_eq!(f.account().sign_out(false).await.unwrap(), revoked == 200);
}

#[tokio::test]
async fn a_repeated_call_stays_with_its_account_and_within_its_time() {
    let f = Fake::new().await;
    f.signed_in(3600);
    // Refused; by the time the token is looked up again, another account has signed in.
    let mut other = f.account().account().unwrap();
    (other.subject, other.access_token) = (Some("user-2".into()), Some("access-9".into()));
    f.reply(401, "{}");
    let (file, text) = (f.dir.join("account.json"), serde_json::to_string(&other).unwrap());
    let seen = f.seen.clone();
    let change = async {
        while seen.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        std::fs::write(file, text).unwrap();
    };
    let chat = f.chat();
    let (e, ()) = tokio::join!(chat.chat("s", "u"), change);
    assert!(e.unwrap_err().is::<ModelUnavailable>());
    assert_eq!(f.requests().iter().filter(|r| r.contains("/v1/responses")).count(), 1);

    // Another process holds the file for longer than a call may take.
    f.signed_in(0);
    let _held = f.account().lock().await.unwrap();
    let mut chat = f.chat();
    chat.timeout = Duration::from_millis(100);
    let start = Instant::now();
    assert!(chat.chat("s", "u").await.unwrap_err().is::<ModelUnavailable>() && start.elapsed() < Duration::from_secs(5));
}

/// The RS256 example of RFC 7515, appendix A.2.
#[test]
fn an_id_token_is_checked_against_the_published_keys() {
    let head = "eyJhbGciOiJSUzI1NiJ9";
    let body = "eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
    let sig = "cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqvhJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrBp0igcN_IoypGlUPQGe77Rw";
    let n = "ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddxHmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMsD1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSHSXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdVMTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ";
    let keys = json!({ "keys": [{ "kty": "RSA", "n": n, "e": "AQAB" }] });
    assert_eq!(verified_claims(&format!("{head}.{body}.{sig}"), &keys).unwrap()["iss"], "joe");
    let forged = URL_SAFE_NO_PAD.encode(r#"{"iss":"eve"}"#);
    let none = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    for bad in [format!("{head}.{forged}.{sig}"), format!("{none}.{body}."), "x".into()] {
        assert!(verified_claims(&bad, &keys).is_err(), "{bad}");
    }
    assert!(verified_claims(&format!("{head}.{body}.{sig}"), &json!({ "keys": [] })).is_err());

    let good = json!({ "iss": "i", "aud": ["c"], "nonce": "n", "exp": 100, "sub": "s" });
    assert_eq!(check_claims(&good, "i", "c", "n", 50).unwrap(), "s");
    for (iss, client, nonce, now) in [("x", "c", "n", 50), ("i", "x", "n", 50), ("i", "c", "x", 50), ("i", "c", "n", 500)] {
        assert!(check_claims(&good, iss, client, nonce, now).is_err());
    }
}

#[tokio::test]
async fn a_tool_call_and_its_answer_go_through_the_plan() {
    let f = Fake::new().await;
    f.signed_in(3600);
    let chat = f.chat();
    f.reply(
        200,
        stream(&[
            json!({ "type": "response.output_item.done", "item": { "type": "reasoning", "summary": [] } }),
            json!({ "type": "response.output_item.done", "item": { "type": "function_call", "call_id": "c1", "name": "recall", "arguments": "{\"query\":\"fern\"}" } }),
            json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 5, "output_tokens": 3 } } }),
        ]),
    );
    f.reply(200, answered("Two ferns."));
    let tools = json!([{ "type": "function", "function": { "name": "recall", "description": "d", "parameters": { "type": "object" } } }]);
    let mut messages = vec![json!({ "role": "system", "content": "rules" }), json!({ "role": "user", "content": "how many ferns?" })];
    let account = Default::default();
    let first = chat.converse(&messages, &tools, crate::ToolCalls::Must, &account).await.unwrap();
    assert_eq!(first.message["tool_calls"][0]["function"]["arguments"], "{\"query\":\"fern\"}");
    messages.push(first.message);
    messages.push(json!({ "role": "tool", "tool_call_id": "c1", "content": "two" }));
    let last = chat.converse(&messages, &tools, crate::ToolCalls::No, &account).await.unwrap();
    assert_eq!(last.message, json!({ "role": "assistant", "content": "Two ferns." }));
    // Another account that has agreed as well is not sent what was said under the first.
    let mut other = f.account().account().unwrap();
    (other.subject, other.access_token) = (Some("user-2".into()), Some("access-2".into()));
    f.account().save(&other).unwrap();
    let refused = chat.converse(&messages, &tools, crate::ToolCalls::No, &account).await.err().unwrap();
    assert!(refused.is::<AccountChanged>(), "{refused:#}");
    // Nor is what was answered under it, when that is to be judged.
    assert!(chat.chat_as("judge", "Two ferns.", &account).await.unwrap_err().is::<AccountChanged>());
    let sent: Vec<Value> = f.requests().iter().map(|r| serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap()).collect();
    assert_eq!(sent.len(), 2);
    assert_eq!((&sent[0]["instructions"], &sent[0]["store"], &sent[0]["tool_choice"]), (&json!("rules"), &json!(false), &json!("required")));
    assert_eq!(sent[0]["tools"][0]["name"], "recall");
    assert_eq!(sent[1]["tool_choice"], "none");
    assert_eq!(
        sent[1]["input"],
        json!([
            { "role": "user", "content": "how many ferns?" },
            { "type": "function_call", "call_id": "c1", "name": "recall", "arguments": "{\"query\":\"fern\"}" },
            { "type": "function_call_output", "call_id": "c1", "output": "two" },
        ])
    );
}
