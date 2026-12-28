// SPDX-License-Identifier: Apache-2.0
//! Enrichment on the user's ChatGPT plan through Sign in with ChatGPT, OpenAI's OAuth flow for
//! open-source apps that run on the user's machine
//! (<https://developers.openai.com/siwc/token-sharing-open-source>).
//!
//! Its terms (<https://openai.com/policies/sign-in-with-chatgpt-terms/>) shape this module:
//!
//! - background use needs the user's express consent: it is recorded with the sign-in, and
//!   without it nothing is sent;
//! - tokens come only from this flow and stay on the user's machine, in a file only they can
//!   read. They are never logged, and no error repeats what the service answered (T13);
//! - the plan is used for MemHouse's own enrichment, and for its benchmark when the user starts
//!   one on it, never offered to other programs;
//! - only what is needed is kept: no name and no email address.

use crate::throttle::{Throttle, PAUSE};
use anyhow::Context;
use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use memhouse_core::config::LlmConfig;
use memhouse_core::economics::Pricing;
use memhouse_core::harness::CHATGPT_USAGE;
use memhouse_core::types::LlmUsage;
use memhouse_core::ChatModel;
use ring::rand::SecureRandom;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const APP_NAME: &str = "MemHouse";
/// The client ID of a first sign-in; the callback brings the one to use from then on.
const NEW_CLIENT: &str = "dynamic_agent_client";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The scope that lets the plan be used; signing in alone does not.
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SIGN_IN_AGAIN: &str = "sign in again with `memhouse enrich use chatgpt`";
/// An access token is renewed when it has less than this left (it lives an hour).
const RENEW_BEFORE_SECS: i64 = 300;

/// What is kept of a sign-in. No `Debug`: it holds tokens.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    /// An opaque name for this machine, made before the first sign-in and kept.
    host_id: String,
    /// Issued at the first sign-in; belongs to one account.
    client_id: Option<String>,
    /// The account, as OpenAI's opaque identifier.
    subject: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    /// When the access token ends, in Unix seconds.
    expires_at: i64,
    /// Whether the user let MemHouse use the plan, at OpenAI's own prompt.
    plan_allowed: bool,
    /// When the user agreed to background use, at MemHouse's prompt.
    pub background_consent: Option<String>,
    /// A sign-out that OpenAI did not confirm; said again until the next sign-in.
    pub revoke_unconfirmed: bool,
}

impl Account {
    pub fn ready(&self) -> bool {
        self.refresh_token.is_some() && self.plan_allowed && self.background_consent.is_some()
    }
}

/// Reads an ID token's claims after checking its signature.
type Verify = fn(&str, &Value) -> anyhow::Result<Value>;

/// The sign-in on this machine: its file and the endpoints it is used with.
pub struct SignIn {
    dir: PathBuf,
    auth: String,
    api: String,
    http: reqwest::Client,
    verify: Verify,
    /// One renewal at a time in this process; [`SignIn::lock`] covers the others.
    renewing: tokio::sync::Mutex<()>,
}

/// An access token and the account it is for.
struct Access {
    token: String,
    subject: Option<String>,
}

/// The account whose turns a conversation is made of; empty until its first turn.
pub type ConversationAccount = OnceLock<Option<String>>;

/// Another account is signed in than the one a conversation began with. Asking again does not help.
#[derive(Debug, thiserror::Error)]
#[error("the ChatGPT account was changed during a conversation")]
pub struct AccountChanged;

/// Why no access token can be had.
enum TokenError {
    /// The user has to do something.
    SignIn(String),
    /// Expected to pass.
    Passing(String),
}

impl SignIn {
    pub fn new() -> anyhow::Result<SignIn> {
        SignIn::at(memhouse_core::config::home_dir().join("chatgpt"), "https://auth.openai.com", "https://api.openai.com/v1", verified_claims)
    }

    fn at(dir: PathBuf, auth: &str, api: &str, verify: Verify) -> anyhow::Result<SignIn> {
        // No redirects: a token is only ever sent to the host it is meant for.
        let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).redirect(reqwest::redirect::Policy::none()).build()?;
        Ok(SignIn { dir, auth: auth.into(), api: api.into(), http, verify, renewing: Default::default() })
    }

    fn file(&self) -> PathBuf {
        self.dir.join("account.json")
    }

    pub fn account(&self) -> anyhow::Result<Account> {
        match std::fs::read_to_string(self.file()) {
            // The parser's message can quote the file.
            Ok(t) => serde_json::from_str(&t).map_err(|_| anyhow::anyhow!("{} is damaged: delete it and {SIGN_IN_AGAIN}", self.file().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Account::default()),
            Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", self.file().display()))),
        }
    }

    fn save(&self, a: &Account) -> anyhow::Result<()> {
        write_private(&self.dir, &self.file(), &serde_json::to_vec_pretty(a)?)
    }

    /// Held while the file is changed: a refresh token works once, so a server and a command
    /// must not both use the same one.
    // `File::lock` is in the standard library since 1.89; the workspace asks for 1.94.
    #[allow(clippy::incompatible_msrv)]
    async fn lock(&self) -> anyhow::Result<std::fs::File> {
        private_dir(&self.dir)?;
        let path = self.dir.join("lock");
        tokio::task::spawn_blocking(move || {
            let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
            f.lock()?;
            Ok(f)
        })
        .await?
    }

    /// Record that the user agreed to background use. Asked by the caller, in so many words.
    pub async fn consent(&self) -> anyhow::Result<()> {
        let _lock = self.lock().await?;
        let mut a = self.account()?;
        a.background_consent = Some(chrono::Utc::now().to_rfc3339());
        self.save(&a)
    }

    /// Sign in with the browser. `show` is given the address to open; the browser has to run on
    /// this machine, since OpenAI sends it back to a loopback address.
    pub async fn sign_in(&self, show: impl FnOnce(&str), wait: Duration) -> anyhow::Result<()> {
        let mut known = {
            let _lock = self.lock().await?;
            let mut a = self.account()?;
            if a.host_id.is_empty() {
                a.host_id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
                self.save(&a)?;
            }
            a
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.context("opening a local port for the sign-in")?;
        let redirect = format!("http://127.0.0.1:{}/auth/callback", listener.local_addr()?.port());
        let (state, nonce, verifier) = (random()?, random()?, random()?);
        let challenge = URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()));
        let mut url = reqwest::Url::parse(&format!("{}/api/accounts/authorize", self.auth))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("client_id", known.client_id.as_deref().unwrap_or(NEW_CLIENT));
            if known.client_id.is_none() {
                q.append_pair("agent_name_hint", APP_NAME);
            } else if !known.plan_allowed {
                // Signed in before without letting the plan be used: ask again.
                q.append_pair("prompt", "consent");
            }
            q.append_pair("ext_agent_host_id", &known.host_id)
                .append_pair("response_type", "code")
                .append_pair("redirect_uri", &redirect)
                .append_pair("scope", SCOPES)
                .append_pair("resource", &self.api)
                .append_pair("state", &state)
                .append_pair("nonce", &nonce)
                .append_pair("code_challenge_method", "S256")
                .append_pair("code_challenge", &challenge);
        }
        show(url.as_str());
        let back = tokio::time::timeout(wait, callback(&listener, &state)).await.map_err(|_| anyhow::anyhow!("no sign-in after {} minutes", wait.as_secs() / 60))??;
        let client_id = match (&known.client_id, back.client_id) {
            (None, Some(c)) if c != NEW_CLIENT => c,
            (None, _) => anyhow::bail!("the sign-in did not register {APP_NAME}: try again"),
            (Some(c), None) => c.clone(),
            (Some(c), Some(b)) => {
                anyhow::ensure!(*c == b, "the sign-in came back for another registration: try again");
                b
            }
        };
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", &client_id),
            ("code", &back.code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect),
            ("resource", &self.api),
        ];
        let tokens = self.token_request(&form).await.map_err(|e| match e {
            TokenError::SignIn(m) | TokenError::Passing(m) => anyhow::anyhow!("the sign-in was not completed: {m}"),
        })?;
        let keys: Value = self.http.get(format!("{}/.well-known/jwks.json", self.auth)).send().await?.error_for_status()?.json().await?;
        let claims = (self.verify)(tokens["id_token"].as_str().context("the sign-in brought no ID token")?, &keys)?;
        let subject = check_claims(&claims, &self.auth, &client_id, &nonce, chrono::Utc::now().timestamp())?;
        anyhow::ensure!(
            known.subject.as_ref().is_none_or(|s| *s == subject),
            "this is another ChatGPT account than before. To change accounts, run `memhouse enrich sign-out --forget` first"
        );
        let started_as = known.client_id.replace(client_id);
        known.subject = Some(subject);
        let before = known.clone();
        take_tokens(&mut known, &tokens);
        known.revoke_unconfirmed = false;
        let _lock = self.lock().await?;
        let now = self.account()?;
        // Signed out, or in again, while the browser was open: that stands, not this.
        if now.refresh_token != before.refresh_token || now.client_id != started_as || (before.background_consent.is_some() && now.background_consent.is_none()) {
            let revoked = self.revoke(&known).await;
            // Remembered for the next sign-out, unless another sign-in is in use by now.
            if !revoked && now.refresh_token.is_none() {
                self.save(&Account { revoke_unconfirmed: true, ..now })?;
            }
            anyhow::bail!(
                "the ChatGPT sign-in was changed by another command meanwhile: try again{}",
                if revoked { "" } else { ". OpenAI did not confirm that the access just granted is revoked: disconnect MemHouse in ChatGPT, Settings > Security and login" }
            );
        }
        known.background_consent = now.background_consent;
        self.save(&known)?;
        anyhow::ensure!(
            known.plan_allowed,
            "you are signed in, but {APP_NAME} was not allowed to use your ChatGPT plan. Run the command again and allow it, or use an API key. On ChatGPT Business an admin may have to turn it on"
        );
        anyhow::ensure!(known.refresh_token.is_some(), "the sign-in brought no lasting access: try again");
        Ok(())
    }

    /// Revoke the access at OpenAI and delete it here. The registration is kept for the next
    /// sign-in unless `forget`. Returns whether OpenAI confirmed.
    pub async fn sign_out(&self, forget: bool) -> anyhow::Result<bool> {
        let _lock = self.lock().await?;
        let mut a = self.account()?;
        let revoked = self.revoke(&a).await && !a.revoke_unconfirmed;
        let host_id = std::mem::take(&mut a.host_id);
        let kept = if forget { Account::default() } else { Account { client_id: a.client_id, subject: a.subject, plan_allowed: a.plan_allowed, ..Default::default() } };
        self.save(&Account { host_id, revoke_unconfirmed: !revoked, ..kept })?;
        Ok(revoked)
    }

    /// Whether OpenAI confirmed that the sign-in's access has ended, or there was none.
    async fn revoke(&self, a: &Account) -> bool {
        let (Some(t), Some(c)) = (&a.refresh_token, &a.client_id) else { return true };
        let form = [("token", t.as_str()), ("token_type_hint", "refresh_token"), ("client_id", c)];
        self.http.post(format!("{}/api/accounts/oauth/revoke", self.auth)).form(&form).send().await.is_ok_and(|r| r.status().is_success())
    }

    /// An access token that is good for a few minutes at least, renewed if it has to be or if
    /// it is `refused`, the one the service turned down.
    async fn access(&self, refused: Option<&str>) -> Result<Access, TokenError> {
        let signed_out = || TokenError::SignIn(format!("not signed in to ChatGPT: {SIGN_IN_AGAIN}"));
        let local = |e: anyhow::Error| TokenError::SignIn(format!("{e:#}"));
        let good = |a: &Account| {
            let t = a.access_token.clone().filter(|t| a.expires_at - RENEW_BEFORE_SECS > chrono::Utc::now().timestamp() && Some(t.as_str()) != refused)?;
            Some(Access { token: t, subject: a.subject.clone() })
        };
        let usable = |a: &Account| if a.ready() { Ok(()) } else { Err(signed_out()) };
        let a = self.account().map_err(local)?;
        usable(&a)?;
        if let Some(t) = good(&a) {
            return Ok(t);
        }
        let _here = self.renewing.lock().await;
        let _lock = self.lock().await.map_err(local)?;
        // Another call or process may have renewed it, or signed out, meanwhile.
        let mut a = self.account().map_err(local)?;
        usable(&a)?;
        if let Some(t) = good(&a) {
            return Ok(t);
        }
        let (Some(refresh), Some(client)) = (a.refresh_token.clone(), a.client_id.clone()) else { return Err(signed_out()) };
        let form = [("grant_type", "refresh_token"), ("client_id", &client), ("refresh_token", &refresh), ("resource", &self.api)];
        match self.token_request(&form).await {
            Ok(t) => {
                take_tokens(&mut a, &t);
                self.save(&a).map_err(local)?;
                let subject = a.subject.clone();
                a.access_token.filter(|_| a.plan_allowed).map(|token| Access { token, subject }).ok_or_else(signed_out)
            }
            Err(TokenError::SignIn(m)) => {
                a.access_token = None;
                a.refresh_token = None;
                self.save(&a).map_err(local)?;
                Err(TokenError::SignIn(m))
            }
            Err(e) => Err(e),
        }
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<Value, TokenError> {
        let r = self
            .http
            .post(format!("{}/api/accounts/oauth/token", self.auth))
            .form(form)
            .send()
            .await
            .map_err(|_| TokenError::Passing("OpenAI's sign-in service can't be reached".into()))?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or_default();
        if status.is_success() && v["access_token"].is_string() {
            return Ok(v);
        }
        const ENDED: &[&str] = &["invalid_grant", "invalid_refresh_token", "token_expired", "refresh_token_expired", "refresh_token_invalidated", "refresh_token_reused"];
        match error_code(&v) {
            Some(c) if ENDED.contains(&c.as_str()) => Err(TokenError::SignIn(format!("the ChatGPT sign-in has ended: {SIGN_IN_AGAIN}"))),
            c => Err(TokenError::Passing(format!("OpenAI's sign-in service answered {status}{}", c.map(|c| format!(" ({c})")).unwrap_or_default()))),
        }
    }

    /// The models the plan offers.
    pub async fn models(&self) -> anyhow::Result<Vec<String>> {
        let token = self.access(None).await.map_err(|e| match e {
            TokenError::SignIn(m) | TokenError::Passing(m) => anyhow::anyhow!(m),
        })?;
        let r = self.http.get(format!("{}/models", self.api)).bearer_auth(token.token).send().await?;
        anyhow::ensure!(r.status().is_success(), "OpenAI's list of models answered {}", r.status());
        let v: Value = r.json().await?;
        Ok(v["models"].as_array().into_iter().flatten().filter(|m| m["visibility"] == "list").filter_map(|m| m["slug"].as_str().map(String::from)).collect())
    }
}

/// Take a token answer over into the record. A renewal can leave out what did not change.
fn take_tokens(a: &mut Account, t: &Value) {
    let s = |k: &str| t[k].as_str().map(String::from);
    a.access_token = s("access_token");
    a.refresh_token = s("refresh_token").or(a.refresh_token.take());
    a.expires_at = chrono::Utc::now().timestamp() + t["expires_in"].as_i64().unwrap_or(0);
    if let Some(scope) = t["scope"].as_str() {
        a.plan_allowed = scope.split_whitespace().any(|x| x == PLAN_SCOPE);
    }
}

fn random() -> anyhow::Result<String> {
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut b).map_err(|_| anyhow::anyhow!("no random numbers"))?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}

fn private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Replace a file in one step, readable by its owner only from the start.
fn write_private(dir: &Path, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    private_dir(dir)?;
    let tmp = dir.join(format!("account-{}.tmp", uuid::Uuid::new_v4()));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let written = open.open(&tmp).and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all())).and_then(|_| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {}", path.display()))
}

struct Callback {
    code: String,
    client_id: Option<String>,
}

/// Wait for the browser to come back. Anything else that reaches the port (another page, a
/// wrong `state`) is turned away and the wait goes on.
async fn callback(listener: &tokio::net::TcpListener, state: &str) -> anyhow::Result<Callback> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let Ok(Some(target)) = tokio::time::timeout(Duration::from_secs(5), request_target(&mut sock)).await else { continue };
        let Ok(url) = reqwest::Url::parse("http://127.0.0.1").and_then(|b| b.join(&target)) else { continue };
        let get = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
        if url.path() != "/auth/callback" || get("state").as_deref() != Some(state) {
            answer(&mut sock, "404 Not Found", "Nothing here.").await;
            continue;
        }
        if let Some(e) = get("error") {
            answer(&mut sock, "200 OK", "MemHouse was not connected. You can close this page.").await;
            anyhow::bail!(if e == "access_denied" { "the sign-in was declined" } else { "OpenAI refused the sign-in" });
        }
        let Some(code) = get("code") else {
            answer(&mut sock, "400 Bad Request", "The sign-in is incomplete.").await;
            continue;
        };
        answer(&mut sock, "200 OK", "Signed in. You can close this page and go back to MemHouse in the terminal.").await;
        return Ok(Callback { code, client_id: get("client_id") });
    }
}

/// The path and query of a GET request.
async fn request_target(sock: &mut tokio::net::TcpStream) -> Option<String> {
    let (mut head, mut chunk) = (Vec::new(), [0u8; 2048]);
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 || head.len() > 32 * 1024 {
            return None;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8(head).ok()?;
    let mut line = head.lines().next()?.split(' ');
    (line.next()? == "GET").then(|| line.next().map(String::from)).flatten()
}

async fn answer(sock: &mut tokio::net::TcpStream, status: &str, text: &str) {
    let r = format!("HTTP/1.1 {status}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{text}", text.len());
    let _ = sock.write_all(r.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// The claims of an ID token signed (RS256) by one of `keys`, a JSON Web Key Set.
fn verified_claims(token: &str, keys: &Value) -> anyhow::Result<Value> {
    let bad = || anyhow::anyhow!("the sign-in's ID token is not valid");
    let decode = |s: &str| URL_SAFE_NO_PAD.decode(s).map_err(|_| bad());
    let [head, body, sig] = token.split('.').collect::<Vec<_>>()[..] else { return Err(bad()) };
    let header: Value = serde_json::from_slice(&decode(head)?).map_err(|_| bad())?;
    anyhow::ensure!(header["alg"] == "RS256", "the sign-in's ID token is not signed with RS256");
    let key = keys["keys"].as_array().into_iter().flatten().find(|k| k["kty"] == "RSA" && k["kid"] == header["kid"]).ok_or_else(bad)?;
    let part = |k: &str| decode(key[k].as_str().unwrap_or_default());
    ring::signature::RsaPublicKeyComponents { n: part("n")?, e: part("e")? }
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, format!("{head}.{body}").as_bytes(), &decode(sig)?)
        .map_err(|_| bad())?;
    serde_json::from_slice(&decode(body)?).map_err(|_| bad())
}

/// Whether the claims are for this sign-in; returns the account's identifier.
fn check_claims(c: &Value, issuer: &str, client_id: &str, nonce: &str, now: i64) -> anyhow::Result<String> {
    let audience = c["aud"] == client_id || c["aud"].as_array().is_some_and(|a| a.iter().any(|x| x == client_id));
    anyhow::ensure!(c["iss"] == issuer && audience && c["nonce"] == nonce && c["exp"].as_i64().is_some_and(|e| e > now - 60), "the sign-in's ID token is not for this sign-in");
    c["sub"].as_str().filter(|s| !s.is_empty()).map(String::from).context("the sign-in names no account")
}

/// The machine-readable code of an error answer; its message is never used (T13).
fn error_code(v: &Value) -> Option<String> {
    [&v["error"]["code"], &v["error"]["type"], &v["error"], &v["code"]]
        .into_iter()
        .filter_map(|c| c.as_str())
        .find(|c| !c.is_empty() && c.len() <= 64 && c.chars().all(|x| x.is_ascii_alphanumeric() || "_-.".contains(x)))
        .map(String::from)
}

/// A failed call: the status (0 inside a stream), the code, the field it is about, and OpenAI's id
/// of the request, which its support asks for.
#[derive(Default)]
struct Refusal {
    status: u16,
    code: String,
    param: String,
    request_id: String,
}

impl Refusal {
    /// What to quote when a refusal has to be looked into.
    fn details(&self) -> String {
        let status = if self.status == 0 { String::new() } else { self.status.to_string() };
        let request = if self.request_id.is_empty() { String::new() } else { format!("request {}", self.request_id) };
        [status, self.code.clone(), request].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
    }
}

pub struct ChatGpt {
    model: String,
    extra: Option<Value>,
    timeout: Duration,
    account: Arc<SignIn>,
    throttle: Arc<Throttle>,
}

impl ChatGpt {
    pub fn new(cfg: &LlmConfig) -> anyhow::Result<ChatGpt> {
        ChatGpt::with(cfg, SignIn::new()?)
    }

    fn with(cfg: &LlmConfig, account: SignIn) -> anyhow::Result<ChatGpt> {
        anyhow::ensure!(!cfg.model.is_empty(), "provider = \"chatgpt\" needs a model here");
        Ok(ChatGpt {
            model: cfg.model.clone(),
            extra: cfg.extra.clone(),
            timeout: Duration::from_secs(cfg.subscription.timeout_secs.max(1)),
            account: Arc::new(account),
            throttle: Arc::new(Throttle::new(cfg.subscription.max_calls_per_hour)),
        })
    }

    /// This one under the hourly cap and the pauses of `other`: two uses of one model in a
    /// process are one allowance.
    pub fn sharing(&self, other: &ChatGpt) -> ChatGpt {
        ChatGpt { model: self.model.clone(), extra: self.extra.clone(), timeout: self.timeout, account: other.account.clone(), throttle: other.throttle.clone() }
    }

    pub fn shares_with(&self, other: &ChatGpt) -> bool {
        Arc::ptr_eq(&self.throttle, &other.throttle)
    }

    /// `temperature` and `max_output_tokens` are left out: the plan's route refuses them.
    fn body(&self, system: &str, user: &str) -> Value {
        let mut body = json!({ "model": self.model, "instructions": system, "input": [{ "role": "user", "content": user }], "reasoning": { "effort": "low" } });
        if let (Some(extra), Some(b)) = (self.extra.as_ref().and_then(|e| e.as_object()), body.as_object_mut()) {
            b.extend(extra.clone());
        }
        // Required on this route, and nothing is to be kept at OpenAI.
        body["store"] = false.into();
        body["stream"] = true.into();
        body
    }

    /// One turn of a conversation in which the model may call `tools`, in the shape of
    /// [`crate::Llm::converse`]: messages, tools and the answer are those of chat completions,
    /// written here as the Responses API's items. For MemHouse's own benchmark, which its owner
    /// starts by hand; the consent and the limits are those of every other call. The first turn
    /// sets `account`, the same cell for the whole conversation: once another account is signed
    /// in, no further turn is sent, since it would carry what was said under the first.
    pub async fn converse(&self, messages: &[Value], tools: &Value, calls: crate::ToolCalls, account: &ConversationAccount) -> anyhow::Result<crate::Turn> {
        self.throttle.admit("chatgpt")?;
        let start = Instant::now();
        let mut body = self.body("", "");
        let (instructions, input) = as_items(messages);
        body["instructions"] = instructions.into();
        body["input"] = input.into();
        body["tools"] = tools
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| {
                let f = &t["function"];
                json!({ "type": "function", "name": f["name"], "description": f["description"], "parameters": f["parameters"], "strict": false })
            })
            .collect();
        body["tool_choice"] = calls.as_str().into();
        let a = self.call(body, Some(account)).await?;
        self.throttle.succeeded();
        let mut message = json!({ "role": "assistant", "content": a.text });
        if !a.calls.is_empty() {
            message["tool_calls"] = a.calls.into();
        }
        Ok(crate::Turn { message, usage: LlmUsage { ms: start.elapsed().as_secs_f64() * 1000.0, ..a.usage } })
    }

    /// [`ChatModel::chat`] as a part of the conversation of `account` (see [`Self::converse`]).
    pub async fn chat_as(&self, system: &str, user: &str, account: &ConversationAccount) -> anyhow::Result<(String, LlmUsage)> {
        self.text(system, user, Some(account)).await
    }

    async fn text(&self, system: &str, user: &str, conversation: Option<&ConversationAccount>) -> anyhow::Result<(String, LlmUsage)> {
        self.throttle.admit("chatgpt")?;
        let start = Instant::now();
        let Answer { text, mut usage, .. } = self.call(self.body(system, user), conversation).await?;
        // This request offers no tools, so nothing but text can be an answer.
        anyhow::ensure!(!text.trim().is_empty(), "chatgpt failed (empty_answer) without an answer");
        self.throttle.succeeded();
        usage.ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok((text, usage))
    }

    async fn call(&self, body: Value, conversation: Option<&ConversationAccount>) -> anyhow::Result<Answer> {
        // One deadline for the whole call: renewing the token, the request and its repetition.
        let deadline = tokio::time::Instant::now() + self.timeout;
        let mut refused: Option<Access> = None;
        loop {
            let access = self.access(refused.as_ref(), deadline).await?;
            if refused.as_ref().is_some_and(|r| r.subject != access.subject) {
                // The text was on its way under one account; another gets it as a call of its own.
                return Err(self.throttle.back_off("the ChatGPT account was changed during a call".into()));
            }
            if let Some(account) = conversation {
                if *account.get_or_init(|| access.subject.clone()) != access.subject {
                    return Err(AccountChanged.into());
                }
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let sent = self.account.http.post(format!("{}/responses", self.account.api)).timeout(left).bearer_auth(&access.token).json(&body).send().await;
            let r = match sent {
                Ok(r) => r,
                Err(e) if e.is_timeout() => anyhow::bail!("chatgpt gave no answer in {} s", self.timeout.as_secs()),
                Err(_) => return Err(self.throttle.back_off("OpenAI can't be reached".into())),
            };
            let status = r.status();
            let request_id = r.headers().get("x-request-id").and_then(|h| h.to_str().ok()).map(plain).unwrap_or_default();
            if status.as_u16() == 401 && refused.is_none() {
                refused = Some(access);
                continue;
            }
            let text = r.text().await.map_err(|e| {
                if e.is_timeout() {
                    anyhow::anyhow!("chatgpt gave no answer in {} s", self.timeout.as_secs())
                } else {
                    self.throttle.back_off("OpenAI's answer broke off".into())
                }
            })?;
            if !status.is_success() {
                let v: Value = serde_json::from_str(&text).unwrap_or_default();
                return Err(self.refusal(Refusal { status: status.as_u16(), code: error_code(&v).unwrap_or_default(), param: param(&v["error"]), request_id }));
            }
            return read_stream(&text).map_err(|r| self.refusal(Refusal { request_id, ..r }));
        }
    }

    /// An access token, waited for until `deadline`. A renewal that takes longer goes on by
    /// itself: its refresh token works once, so the new one must still be saved.
    async fn access(&self, refused: Option<&Access>, deadline: tokio::time::Instant) -> anyhow::Result<Access> {
        let (account, refused) = (self.account.clone(), refused.map(|a| a.token.clone()));
        let renewal = tokio::spawn(async move { account.access(refused.as_deref()).await });
        match tokio::time::timeout_at(deadline, renewal).await {
            Ok(Ok(Ok(a))) => Ok(a),
            Ok(Ok(Err(TokenError::SignIn(m)))) => Err(self.throttle.pause(m, PAUSE)),
            Ok(Ok(Err(TokenError::Passing(m)))) => Err(self.throttle.back_off(m)),
            Ok(Err(_)) => anyhow::bail!("renewing the ChatGPT sign-in failed"),
            Err(_) => Err(self.throttle.back_off("OpenAI's sign-in service is slow to answer".into())),
        }
    }

    /// What a refusal means for the queue. The provider's own message is not repeated.
    fn refusal(&self, r: Refusal) -> anyhow::Error {
        let long = |m: String| self.throttle.pause(m, PAUSE);
        let details = r.details();
        match (r.status, r.code.as_str()) {
            // One code for the plan's 5-hour and weekly limits and the app's own cap.
            (_, "subscription_sharing_usage_limit_exceeded") => long(format!(
                "a usage limit is reached: your ChatGPT plan's 5-hour or weekly one, or the one set for MemHouse ({details}). \
                 See which one, and when it resets: {CHATGPT_USAGE}"
            )),
            // Too many requests at once, not a used-up plan.
            (429, _) => self.throttle.back_off(format!("OpenAI asks to slow down ({details})")),
            (_, "broken_off") => self.throttle.back_off("OpenAI's answer broke off".into()),
            (_, "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" | "server_error") | (500..=599, _) => {
                self.throttle.back_off("ChatGPT plan use is not available at the moment".into())
            }
            (_, "subscription_sharing_user_not_eligible") => long("this ChatGPT account or workspace can't share its plan with apps. Use an API key instead".into()),
            (_, "model_not_found") | (404, _) => long(format!("your ChatGPT plan does not offer the model {:?}: set another one", self.model)),
            (_, "subscription_sharing_unsupported_capability") if r.param == "model" => {
                long(format!("the model {:?} can't be used on a ChatGPT plan by apps: set another one", self.model))
            }
            (_, "subscription_sharing_unsupported_capability") => long(format!("OpenAI does not accept {:?} on a ChatGPT plan: check [enrich.llm] extra", r.param)),
            (401, _) => long(format!("OpenAI does not accept the ChatGPT sign-in: {SIGN_IN_AGAIN}")),
            (403, code) => long(format!("OpenAI does not allow this use of the ChatGPT plan ({})", if code.is_empty() { "403" } else { code })),
            _ => anyhow::anyhow!("chatgpt failed ({details}) without an answer"),
        }
    }
}

/// What came back: text, or calls of the tools the request offered (as chat completions have them).
struct Answer {
    text: String,
    calls: Vec<Value>,
    usage: LlmUsage,
}

/// Chat-completions messages as the Responses API takes them: the system text apart, a tool call
/// and its output as items of their own. The model's reasoning is not sent back: nothing is stored
/// (`store: false`), and the plan's route takes a function call without the reasoning before it
/// (seen in the benchmark's runs with `--answer-steps`, docs/benchmarks.md).
fn as_items(messages: &[Value]) -> (String, Vec<Value>) {
    let (mut system, mut items) = (String::new(), vec![]);
    for m in messages {
        let text = m["content"].as_str().unwrap_or_default();
        match m["role"].as_str() {
            Some("system") => system.push_str(text),
            Some("tool") => items.push(json!({ "type": "function_call_output", "call_id": m["tool_call_id"], "output": text })),
            role => {
                if !text.is_empty() {
                    items.push(json!({ "role": role, "content": text }));
                }
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    items.push(json!({ "type": "function_call", "call_id": c["id"], "name": c["function"]["name"], "arguments": c["function"]["arguments"] }));
                }
            }
        }
    }
    (system, items)
}

fn param(e: &Value) -> String {
    plain(e["param"].as_str().unwrap_or_default())
}

/// A short machine-readable word from the service, or nothing: free text is not repeated (T13).
fn plain(s: &str) -> String {
    let word = s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-.[]".contains(c));
    if word {
        s.to_string()
    } else {
        String::new()
    }
}

/// The answer in a stream of Responses API events. Only `response.completed` is a success.
fn read_stream(text: &str) -> Result<Answer, Refusal> {
    let mut answer = String::new();
    let mut calls: Vec<Value> = vec![];
    let failed = |e: &Value| Refusal { code: error_code(&json!({ "error": e })).unwrap_or_default(), param: param(e), ..Refusal::default() };
    for v in text.lines().filter_map(|l| serde_json::from_str::<Value>(l.strip_prefix("data:")?.trim()).ok()) {
        match v["type"].as_str() {
            Some("response.output_text.delta") => answer.push_str(v["delta"].as_str().unwrap_or_default()),
            Some("response.output_item.done") if v["item"]["type"] == "function_call" => {
                let i = &v["item"];
                calls.push(json!({ "id": i["call_id"], "type": "function", "function": { "name": i["name"], "arguments": i["arguments"] } }));
            }
            Some("response.completed") => {
                let r = &v["response"];
                if answer.is_empty() {
                    let parts = r["output"].as_array().into_iter().flatten().filter_map(|o| o["content"].as_array()).flatten();
                    answer = parts.filter(|c| c["type"] == "output_text").filter_map(|c| c["text"].as_str()).collect();
                }
                if answer.trim().is_empty() && calls.is_empty() {
                    return Err(Refusal { code: "empty_answer".into(), ..Refusal::default() });
                }
                let n = |k: &str| r["usage"][k].as_u64().unwrap_or(0);
                let usage = LlmUsage { prompt_tokens: n("input_tokens"), completion_tokens: n("output_tokens"), cost_usd: Some(0.0), cost_reported: true, ms: 0.0, attempts: 1 };
                return Ok(Answer { text: answer, calls, usage });
            }
            Some("response.failed") => return Err(failed(&v["response"]["error"])),
            Some("response.incomplete") => return Err(Refusal { code: "incomplete".into(), ..Refusal::default() }),
            Some("error") => return Err(failed(if v["error"].is_object() { &v["error"] } else { &v })),
            _ => {}
        }
    }
    Err(Refusal { code: "broken_off".into(), ..Refusal::default() })
}

#[async_trait]
impl ChatModel for ChatGpt {
    fn id(&self) -> String {
        format!("chatgpt:{}", self.model)
    }

    /// The plan covers the call, so it adds nothing to `max_cost_usd`; `max_calls_per_hour` is
    /// the limit here, and the cap the user can set for MemHouse at OpenAI.
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.text(system, user, None).await
    }

    /// Nothing: the plan covers the call, so a tenant's budget reserves next to nothing for it.
    fn pricing(&self) -> Option<Pricing> {
        Some(Pricing::COVERED)
    }

    fn paused(&self) -> Option<Duration> {
        self.throttle.paused()
    }
}

#[cfg(test)]
mod tests;
