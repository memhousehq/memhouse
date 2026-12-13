// SPDX-License-Identifier: Apache-2.0
//! The network side of a provider: the shipped [`HttpClient`] (`reqwest`), and [`Api`], which
//! turns an HTTP answer into JSON or a [`ProviderError`] the same way for every provider
//! (429 with `Retry-After`, a refused credential, a server error), with the credential cut
//! out of whatever text the outside system sent back.

use async_trait::async_trait;
use memhouse_core::provider::{scrub, HttpClient, HttpRequest, HttpResponse, ProviderError, Secret};
use std::sync::Arc;

/// The HTTP client providers use outside tests. It follows no redirect: a provider's base URL
/// is the one host its credential is sent to.
pub struct ReqwestClient {
    client: reqwest::Client,
}

impl ReqwestClient {
    pub fn new(timeout_secs: u64) -> anyhow::Result<ReqwestClient> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(timeout_secs.max(1)))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("memhouse-providers/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(ReqwestClient { client })
    }
}

#[async_trait]
impl HttpClient for ReqwestClient {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, String> {
        let mut b = match req.method {
            "POST" => self.client.post(&req.url),
            _ => self.client.get(&req.url),
        };
        for (k, v) in &req.headers {
            b = b.header(k, v);
        }
        if let Some(body) = &req.body {
            b = b.json(body);
        }
        // The error without its URL, and never the request: neither carries a header, but a
        // message is kept in the sync status, so it says only what failed.
        let resp = b.send().await.map_err(|e| e.without_url().to_string())?;
        let status = resp.status().as_u16();
        let headers = resp.headers().iter().filter_map(|(k, v)| Some((k.as_str().to_ascii_lowercase(), v.to_str().ok()?.to_string()))).collect();
        let body = resp.text().await.map_err(|e| e.without_url().to_string())?;
        Ok(HttpResponse { status, headers, body })
    }
}

/// Percent-encode a query value (RFC 3986 unreserved characters are kept).
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Base64 (RFC 4648, padded), for HTTP Basic.
pub fn base64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// One outside API: its base URL, the header that authenticates, and the client.
#[derive(Clone)]
pub struct Api {
    http: Arc<dyn HttpClient>,
    base: String,
    auth: (String, String),
    /// Every form the credential takes on the wire, to cut from error texts.
    secrets: Vec<String>,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The base URL only: the header value is the credential.
        write!(f, "Api({})", self.base)
    }
}

impl Api {
    /// `Authorization: Bearer <secret>`.
    pub fn bearer(http: Arc<dyn HttpClient>, base: &str, secret: &Secret) -> Api {
        Api::with_header(http, base, "authorization", format!("Bearer {}", secret.expose()), secret)
    }

    /// `Authorization: Basic base64(<user>:<secret>)`.
    pub fn basic(http: Arc<dyn HttpClient>, base: &str, user: &str, secret: &Secret) -> Api {
        let encoded = base64(format!("{user}:{}", secret.expose()).as_bytes());
        let mut api = Api::with_header(http, base, "authorization", format!("Basic {encoded}"), secret);
        api.secrets.push(encoded);
        api
    }

    /// The credential in a header of the API's own (`x-shopify-access-token`).
    pub fn with_header(http: Arc<dyn HttpClient>, base: &str, name: &str, value: String, secret: &Secret) -> Api {
        // The Base64 of the credential too: an outside system that echoes a credential may
        // echo it encoded, whatever the scheme it was sent with (GOV-13).
        let secrets = vec![secret.expose().to_string(), base64(secret.expose().as_bytes())];
        Api { http, base: base.trim_end_matches('/').to_string(), auth: (name.to_string(), value), secrets }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn clean(&self, text: &str) -> String {
        let secrets: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        let cut: String = scrub(text, &secrets).chars().filter(|c| !c.is_control()).take(200).collect();
        cut
    }

    /// `GET <base><path>`.
    pub async fn get(&self, path: &str) -> Result<(serde_json::Value, HttpResponse), ProviderError> {
        self.send(HttpRequest::get(format!("{}{path}", self.base))).await
    }

    /// `POST <base><path>` with a JSON body.
    pub async fn post(&self, path: &str, body: serde_json::Value) -> Result<(serde_json::Value, HttpResponse), ProviderError> {
        self.send(HttpRequest::post(format!("{}{path}", self.base), body)).await
    }

    /// A URL the API itself gave (a next-page link): followed only on the base URL's own
    /// host, so the credential is never sent anywhere else.
    pub async fn get_url(&self, url: &str) -> Result<(serde_json::Value, HttpResponse), ProviderError> {
        if !url.starts_with(&format!("{}/", self.base)) {
            return Err(ProviderError::Invalid("the API named a next page on another host; it was not followed".into()));
        }
        self.send(HttpRequest::get(url)).await
    }

    async fn send(&self, req: HttpRequest) -> Result<(serde_json::Value, HttpResponse), ProviderError> {
        let req = req.header(&self.auth.0, self.auth.1.clone()).header("accept", "application/json");
        let resp = self.http.send(req).await.map_err(|e| ProviderError::Unavailable(self.clean(&e)))?;
        match resp.status {
            200..=299 => {
                let v = serde_json::from_str(&resp.body).map_err(|e| ProviderError::Invalid(format!("the answer is not JSON: {}", self.clean(&e.to_string()))))?;
                Ok((v, resp))
            }
            429 => Err(ProviderError::RateLimited { retry_after_secs: resp.header("retry-after").and_then(|v| v.trim().parse::<f64>().ok()).map(|s| s.ceil().max(0.0) as u64) }),
            401 | 403 => Err(ProviderError::Unauthorized(format!("HTTP {}: {}", resp.status, self.clean(&resp.body)))),
            500..=599 => Err(ProviderError::Unavailable(format!("HTTP {}: {}", resp.status, self.clean(&resp.body)))),
            s => Err(ProviderError::Invalid(format!("HTTP {s}: {}", self.clean(&resp.body)))),
        }
    }
}

/// A provider's cursor: JSON of its own shape. Anything else is not this provider's cursor.
pub fn read_cursor<T: serde::de::DeserializeOwned + Default>(cursor: Option<&str>) -> Result<T, ProviderError> {
    match cursor {
        None => Ok(T::default()),
        Some(c) => serde_json::from_str(c).map_err(|_| ProviderError::Invalid("the cursor is not one this provider gave".into())),
    }
}

pub fn write_cursor<T: serde::Serialize>(c: &T) -> String {
    serde_json::to_string(c).expect("a cursor serializes")
}

/// A text property of a JSON object: absent, null and blank are all "not set".
pub fn text(v: &serde_json::Value, key: &str) -> Option<String> {
    match v.get(key)? {
        serde_json::Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// An id as the API gives it: a string or a number.
pub fn id_of(v: &serde_json::Value, key: &str) -> Option<String> {
    text(v, key)
}

/// An RFC 3339 timestamp property.
pub fn time(v: &serde_json::Value, key: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    v.get(key)?.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&chrono::Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(HttpResponse);

    #[async_trait]
    impl HttpClient for Fixed {
        async fn send(&self, _req: HttpRequest) -> Result<HttpResponse, String> {
            Ok(self.0.clone())
        }
    }

    fn api(status: u16, headers: &[(&str, &str)], body: &str) -> Api {
        let resp = HttpResponse { status, headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), body: body.into() };
        Api::bearer(Arc::new(Fixed(resp)), "https://api.example.test/", &Secret::new("tok-12345678"))
    }

    #[tokio::test]
    async fn statuses_become_the_errors_a_sync_acts_on() {
        assert_eq!(api(429, &[("retry-after", "7")], "").get("/x").await.unwrap_err(), ProviderError::RateLimited { retry_after_secs: Some(7) });
        assert_eq!(api(429, &[], "").get("/x").await.unwrap_err(), ProviderError::RateLimited { retry_after_secs: None });
        assert!(matches!(api(503, &[], "down").get("/x").await.unwrap_err(), ProviderError::Unavailable(_)));
        assert!(matches!(api(400, &[], "bad").get("/x").await.unwrap_err(), ProviderError::Invalid(_)));
        assert!(matches!(api(200, &[], "<html>").get("/x").await.unwrap_err(), ProviderError::Invalid(_)));
        assert_eq!(api(200, &[], "{\"a\":1}").get("/x").await.unwrap().0["a"], 1);
    }

    #[tokio::test]
    async fn an_echoed_credential_is_cut_from_the_error() {
        let e = api(401, &[], "invalid token tok-12345678 for Bearer tok-12345678").get("/x").await.unwrap_err();
        let text = format!("{e} {e:?}");
        assert!(matches!(e, ProviderError::Unauthorized(_)) && !text.contains("tok-12345678") && text.contains("[secret]"), "{text}");
        let basic = Api::basic(
            Arc::new(Fixed(HttpResponse { status: 403, headers: vec![], body: format!("got {}", base64(b"a@b.example/token:tok-12345678")) })),
            "https://x.test",
            "a@b.example/token",
            &Secret::new("tok-12345678"),
        );
        let text = format!("{:?} {basic:?}", basic.get("/x").await.unwrap_err());
        assert!(!text.contains("tok-12345678") && !text.contains(&base64(b"a@b.example/token:tok-12345678")), "{text}");
        // A bearer token echoed in Base64 is cut too.
        let encoded = base64(b"tok-12345678");
        let e = api(403, &[], &format!("refused {encoded}")).get("/x").await.unwrap_err();
        let text = format!("{e} {e:?}");
        assert!(!text.contains(&encoded) && text.contains("[secret]"), "{text}");
    }

    #[tokio::test]
    async fn a_next_page_on_another_host_is_not_followed() {
        let a = api(200, &[], "{}");
        assert!(a.get_url("https://api.example.test/next?page=2").await.is_ok());
        assert!(matches!(a.get_url("https://evil.example/next").await.unwrap_err(), ProviderError::Invalid(_)));
        assert!(matches!(a.get_url("https://api.example.test.evil.example/next").await.unwrap_err(), ProviderError::Invalid(_)));
    }

    #[test]
    fn encodings() {
        assert_eq!(enc("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
