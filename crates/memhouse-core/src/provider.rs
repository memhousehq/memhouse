// SPDX-License-Identifier: Apache-2.0
//! Context providers (roadmap G23; TPL-07, TR-TPL-06): the seam through which an outside system
//! (a CRM, a help desk, a shop) feeds memory.
//!
//! A [`ContextProvider`] only *reads* its system: it pulls changes after a cursor and hands
//! them over as [`Change`]s. It never touches the store. What it pulled is written by the sync
//! engine (the `memhouse-providers` crate) through [`crate::caller::Caller`] as the provider's
//! own principal, so the authorizer, the write gate, the policy and the audit log apply to a
//! connector exactly as they do to an agent.
//!
//! The store keeps two things for a provider (schema v13): its row ([`ProviderRecord`]: the
//! configuration, the cursor, the state of the last sync) and the external-id map
//! ([`ExternalId`]: which record holds which fact of which outside object), which is what
//! makes a change supersede the old fact and a deletion reach the right subject.
//!
//! Secrets: a configuration names the *environment variable* that holds a credential
//! ([`ProviderConfig::secret_env`]), never the credential. The value is read when a sync
//! starts, lives in a [`Secret`] and is cut out of every error text ([`scrub`]).

pub use crate::commitment::{Outcome, Settlement};
use crate::error;
use crate::types::{MemoryKind, Structured};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A credential read from the environment. It does not print, serialize or compare.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    /// The value, for the one place that sends it: an HTTP header.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// The shortest string [`scrub`] cuts: a shorter one would garble ordinary text. A sync
/// refuses a credential shorter than this, so that none is used that could not be cut from
/// what the outside system echoes (TPL-07, GOV-13).
pub const MIN_SECRET_LEN: usize = 4;

/// `text` without any literal occurrence of the given secrets: what an outside system echoes
/// back must not reach a log, the audit log or the sync status. Only the strings given are
/// cut, so a caller that sends a credential in another form passes that form too (HTTP Basic
/// sends Base64 of `user:secret`, which the Base64 of the secret alone would not match).
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets.iter().filter(|s| s.len() >= MIN_SECRET_LEN) {
        out = out.replace(s, "[secret]");
    }
    out
}

/// Whether `name` can be the name of an environment variable (`HUBSPOT_TOKEN`). A value that
/// is not one is refused when a provider is added: it is most likely the credential itself,
/// pasted where its variable's name belongs.
pub fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase() || c == '_') && name.len() <= 64 && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// A provider's base URL as the HTTP client will read it, or why it cannot be one: `https://`,
/// a host and an optional path, without credentials, query or fragment. The credential is
/// sent to it in a header, so plain `http://` is accepted only for this machine itself
/// (`localhost`, a name under `.localhost`, a loopback address), which is where mock accounts
/// and local test doubles listen: anywhere else the credential would cross a network
/// unencrypted.
///
/// The text is parsed with the parser the client uses (`url`, as `reqwest` does), and it is
/// the parsed host that is judged: that parser ends a host at `\` as at `/`, drops tabs and
/// line breaks and rewrites number forms of addresses, so a host read off the text can be
/// another than the one a request goes to. A text the parser reads differently than it is
/// written (apart from the case of letters and a trailing `/`) is refused, not corrected:
/// what is stored and shown is then what is used. The answer is the parsed URL without a
/// trailing `/`, for the caller to build requests from.
pub fn base_url_ok(url: &str) -> Result<String, &'static str> {
    const SHAPE: &str = "base_url is a scheme, a host and an optional path: no credentials, query or fragment";
    if url.chars().any(|c| c == '\\' || c.is_whitespace() || c.is_control()) {
        return Err("base_url holds a backslash, a space or a control character");
    }
    let parsed = url::Url::parse(url).map_err(|_| "base_url is not a URL: it starts with https:// (http:// only for localhost) and names a host")?;
    let tls = match parsed.scheme() {
        "https" => true,
        "http" => false,
        _ => return Err("base_url must start with https:// (http:// only for localhost)"),
    };
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() || url.contains(['?', '#', '@']) {
        return Err(SHAPE);
    }
    let Some(host) = parsed.host() else { return Err(SHAPE) };
    // Read as written: no dot segments resolved, no escapes added, no default port dropped,
    // no address rewritten. Then the text an administrator sees names the host that is used.
    let (read, written) = (parsed.as_str().trim_end_matches('/'), url.trim_end_matches('/'));
    if !read.eq_ignore_ascii_case(written) {
        return Err(
            "base_url is not written the way it is read (a dot segment, a default port, an address in another notation, a character that needs escaping): write it plainly",
        );
    }
    let local = match host {
        url::Host::Domain(d) => d == "localhost" || d.ends_with(".localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    if !tls && !local {
        return Err("base_url must use https://: the credential is sent to it, and http:// is accepted only for localhost and loopback addresses");
    }
    Ok(read.to_string())
}

/// A provider's name: lower-case letters, digits and `-`, as it appears in its principal's id
/// (`agent:provider-<name>`) and in subjects.
pub fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 40 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') && !name.starts_with('-')
}

/// What `memhouse provider add` stores for a provider. Nothing here is secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderConfig {
    /// The API's base URL (`https://api.hubapi.com`, `https://acme.zendesk.com`); the
    /// provider's public default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The NAME of the environment variable that holds the credential.
    pub secret_env: String,
    /// The account the credential belongs to, where the API asks for one beside it (the
    /// e-mail address of a Zendesk API token). Not a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Subjects are `<subject_prefix><object>:<id>` (`hubspot:contact:123`); the provider's
    /// principal may use no other.
    pub subject_prefix: String,
    /// The object types to pull; empty is every type the provider pulls by default (a type
    /// that is opt-in, such as Zendesk's `article`, is pulled only when named here).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<String>,
    /// Seconds between scheduled syncs; `[providers] interval_secs` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// Whether an object deleted in the outside system is erased here (TPL-07). On by default.
    #[serde(default = "yes")]
    pub propagate_deletions: bool,
    /// Sensitivity labels put on every record the provider writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

fn yes() -> bool {
    true
}

impl Default for ProviderConfig {
    fn default() -> Self {
        ProviderConfig {
            base_url: None,
            secret_env: String::new(),
            account: None,
            subject_prefix: String::new(),
            objects: vec![],
            interval_secs: None,
            propagate_deletions: true,
            labels: vec![],
        }
    }
}

impl ProviderConfig {
    pub fn check(&self) -> anyhow::Result<()> {
        if !env_name_ok(&self.secret_env) {
            // The value is not repeated: it may be the credential.
            return Err(error::invalid(
                "the credential is given as the NAME of an environment variable (capital letters, digits and _, for example HUBSPOT_TOKEN); what was given is not a variable name and was not stored",
            ));
        }
        if let Some(u) = &self.base_url {
            base_url_ok(u).map_err(error::invalid)?;
        }
        if self.subject_prefix.is_empty() || self.subject_prefix.len() > 80 || self.subject_prefix.contains('*') || self.subject_prefix.chars().any(char::is_control) {
            return Err(error::invalid("subject_prefix is 1 to 80 characters without * or control characters"));
        }
        if self.interval_secs.is_some_and(|s| s < 10) {
            return Err(error::invalid("interval_secs is at least 10"));
        }
        Ok(())
    }
}

/// Counters of one sync run (and, summed, of all runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
pub struct SyncCounts {
    /// Pages pulled.
    pub pages: u64,
    /// Changes the provider handed over.
    pub pulled: u64,
    /// Facts written for the first time.
    pub created: u64,
    /// Facts whose new value superseded the stored one.
    pub superseded: u64,
    /// Facts already stored with this value: nothing written.
    pub unchanged: u64,
    /// Records deleted because their fact or object is gone outside.
    pub deleted: u64,
    /// Subjects erased because their object was deleted outside.
    pub erased: u64,
    /// Records a legal hold kept back from such a deletion.
    pub held: u64,
    /// Facts not written because their object was deleted or erased here before.
    pub suppressed: u64,
    /// Facts the write gate did not commit (quarantined, held as candidates or rejected).
    pub not_committed: u64,
    /// Writes or deletions the authorizer refused.
    pub denied: u64,
    /// Changes left out because they cannot be mapped (an object type the provider did not
    /// declare, an id that cannot be part of a subject).
    #[serde(default)]
    pub skipped: u64,
    /// Commitments settled by the state of an outside object: fulfilled, cancelled, or
    /// noted as reopened (TR-TPL-05).
    #[serde(default)]
    pub settled: u64,
}

impl SyncCounts {
    pub fn add(&mut self, o: &SyncCounts) {
        self.pages += o.pages;
        self.pulled += o.pulled;
        self.created += o.created;
        self.superseded += o.superseded;
        self.unchanged += o.unchanged;
        self.deleted += o.deleted;
        self.erased += o.erased;
        self.held += o.held;
        self.suppressed += o.suppressed;
        self.not_committed += o.not_committed;
        self.denied += o.denied;
        self.skipped += o.skipped;
        self.settled += o.settled;
    }
}

/// Where a provider stands: its cursor and the outcome of its last sync.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
pub struct SyncState {
    /// The provider's own cursor; opaque here. Absent before the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// `never`, `ok`, `partial` (more pages are waiting), `rate_limited`, `error`,
    /// `unauthorized`, `disabled` (its principal is disabled or gone) or `blocked` (a
    /// comparison of ids would have deleted more than `[providers] max_delete_fraction`).
    #[serde(default)]
    pub status: String,
    /// Why the last sync did not end `ok`. Never holds a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    /// The last sync that ended `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ok_at: Option<DateTime<Utc>>,
    /// When the ids outside were last compared with the id map (providers that learn of
    /// deletions that way).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciled_at: Option<DateTime<Utc>>,
    /// Syncs that failed in a row; the wait before the next one grows with it.
    #[serde(default)]
    pub failures: u32,
    /// The last run.
    #[serde(default)]
    pub last: SyncCounts,
    /// Every run.
    #[serde(default)]
    pub total: SyncCounts,
}

/// A provider as the store keeps it (`mh_provider`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderRecord {
    pub tenant: String,
    /// Unique within the tenant.
    pub name: String,
    /// `hubspot`, `zendesk`, `salesforce`, `shopify`, or another registered kind.
    pub kind: String,
    /// The principal its writes are made as.
    pub principal_id: String,
    pub config: ProviderConfig,
    /// A disabled provider is not scheduled; a sync started by hand still runs.
    pub enabled: bool,
    pub state: SyncState,
    /// When the scheduler runs it next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_due_at: Option<DateTime<Utc>>,
    /// While set and in the future, a sync of it is under way somewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_until: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub updated_at: DateTime<Utc>,
}

/// The state of one row of the external-id map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExternalStatus {
    /// Its record is the committed, current fact.
    Active,
    /// Its record was written but the gate did not commit it (quarantined, a candidate).
    Pending,
    /// The object or the fact was deleted outside, and its record here with it. The row stays
    /// so that a replayed page or a restored cursor cannot bring it back.
    Deleted,
    /// Deleted outside, but a legal hold keeps the record here until it is released.
    Held,
    /// The record was deleted here (a forget, retention) while the object still exists
    /// outside: a sync does not write it again.
    Erased,
}

impl ExternalStatus {
    pub const ALL: [ExternalStatus; 5] = [ExternalStatus::Active, ExternalStatus::Pending, ExternalStatus::Deleted, ExternalStatus::Held, ExternalStatus::Erased];

    pub fn as_str(&self) -> &'static str {
        match self {
            ExternalStatus::Active => "active",
            ExternalStatus::Pending => "pending",
            ExternalStatus::Deleted => "deleted",
            ExternalStatus::Held => "held",
            ExternalStatus::Erased => "erased",
        }
    }

    pub fn parse(s: &str) -> Option<ExternalStatus> {
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }

    /// Whether the object is gone for good here: nothing of it is written again.
    pub fn is_tombstone(&self) -> bool {
        matches!(self, ExternalStatus::Deleted | ExternalStatus::Held | ExternalStatus::Erased)
    }
}

/// One row of the external-id map (`mh_external_id`): one fact of one outside object, and the
/// record that holds it. Identifiers and a hash only, never content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExternalId {
    pub tenant: String,
    pub provider: String,
    /// The object type (`contact`, `ticket`).
    pub object: String,
    /// The object's id in the outside system.
    pub external_id: String,
    /// Which fact of the object (`lifecyclestage`, `status`, `comment:812`); empty for the
    /// row that stands for the object itself once it is deleted.
    pub facet: String,
    pub subject: String,
    /// The current record; absent on a tombstone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<Uuid>,
    /// Hash of the fact as it was last written: an unchanged fact is not written again.
    /// Cleared on a tombstone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    pub status: ExternalStatus,
    /// When the object last changed outside, as the provider reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_updated_at: Option<DateTime<Utc>>,
    pub synced_at: DateTime<Utc>,
}

/// A page of the id map for the console and the API.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExternalIdPage {
    pub items: Vec<ExternalId>,
    /// Pass back as `cursor` for the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A provider as `GET /v1/providers` shows it: the row, and how many id-map rows it has in
/// each state.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProviderInfo {
    #[serde(flatten)]
    pub provider: ProviderRecord,
    /// Rows of the id map by status (`active`, `pending`, `deleted`, `held`, `erased`).
    pub ids: std::collections::BTreeMap<String, u64>,
}

// ---- the seam -----------------------------------------------------------------------------

/// One kind of object a provider pulls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectType {
    pub name: &'static str,
    /// The object has a subject of its own (a contact, a customer): deleting it outside
    /// erases that subject. An object without one (a ticket) lives in its owner's subject,
    /// and deleting it removes only its own records.
    pub owns_subject: bool,
    /// How the provider learns of deletions of this type.
    pub deletions: Deletions,
    /// Objects of this type settle commitments (TR-TPL-05): the provider reports when one
    /// reached a state that fulfils or cancels what was promised about it
    /// ([`ExternalItem::settles`]), and a deleted one cancels. A settlement reported for a
    /// type that does not declare this is left out by the sync engine.
    pub settles: bool,
    /// Only objects everyone may read are imported, and a [`Change::Delete`] from `pull`
    /// says that one is no longer such (an article unpublished, or limited to some readers).
    /// That is an access decision, not a clean-up: the records go also where
    /// [`ProviderConfig::propagate_deletions`] is off.
    pub public_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deletions {
    /// `pull` reports them as [`Change::Delete`].
    Reported,
    /// The API does not list deletions: the sync engine compares [`ContextProvider::snapshot`]
    /// with the id map.
    Snapshot,
}

/// What a provider is: its kind and the objects it knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    pub kind: &'static str,
    pub objects: Vec<ObjectType>,
    /// The public API's base URL, used when the configuration names none.
    pub default_base_url: Option<&'static str>,
}

/// An object's type and id in the outside system.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObjectRef {
    pub object: String,
    pub id: String,
}

impl ObjectRef {
    pub fn new(object: &str, id: impl Into<String>) -> ObjectRef {
        ObjectRef { object: object.into(), id: id.into() }
    }
}

/// One fact of an outside object, written so it stands alone.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalFact {
    /// Stable within the object: the same facet next time is the same fact, changed or not.
    pub facet: String,
    pub content: String,
    /// `semantic` for a property, `episodic` for something said (a ticket comment),
    /// `document` for a text of the organisation's own (a help-centre article).
    pub kind: MemoryKind,
    pub occurred_at: Option<DateTime<Utc>>,
    pub structured: Option<Structured>,
    pub tags: Vec<String>,
}

impl ExternalFact {
    pub fn semantic(facet: &str, content: impl Into<String>) -> ExternalFact {
        ExternalFact { facet: facet.into(), content: content.into(), kind: MemoryKind::Semantic, occurred_at: None, structured: None, tags: vec![] }
    }

    pub fn episodic(facet: impl Into<String>, content: impl Into<String>, at: Option<DateTime<Utc>>) -> ExternalFact {
        ExternalFact { facet: facet.into(), content: content.into(), kind: MemoryKind::Episodic, occurred_at: at, structured: None, tags: vec![] }
    }
}

/// An object as it is now in the outside system: every fact it has. A facet that was there
/// before and is not now is gone, and its record is deleted, unless `partial` is set.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalItem {
    pub object: ObjectRef,
    /// The object whose subject this one lives in (a ticket's requester); itself when absent.
    pub owner: Option<ObjectRef>,
    pub updated_at: Option<DateTime<Utc>>,
    pub facts: Vec<ExternalFact>,
    /// The facts are additions (new comments), not the whole object: nothing is removed.
    pub partial: bool,
    /// The object is, right now, in a state that settles the commitments that name it
    /// (a ticket that is solved): only for a type that declares [`ObjectType::settles`], and
    /// only the state the outside system returned, never one the provider concluded.
    /// `None` while the object is in no such state (still open, or open again).
    pub settles: Option<Settlement>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Upsert(ExternalItem),
    Delete(ObjectRef),
}

/// One page of changes. `next_cursor` is where the following pull continues, also when the
/// page is empty; `done` says nothing more is waiting right now.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub changes: Vec<Change>,
    pub next_cursor: String,
    pub done: bool,
}

/// One page of the ids that exist outside right now, for [`Deletions::Snapshot`].
#[derive(Debug, Clone, PartialEq)]
pub struct IdPage {
    pub ids: Vec<String>,
    pub next_cursor: Option<String>,
}

/// Why a pull failed. The text of every variant is free of credentials ([`scrub`]).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProviderError {
    /// The API asked to slow down (HTTP 429): try again after the wait it named.
    #[error("rate limited{}", .retry_after_secs.map(|s| format!(": retry after {s} s")).unwrap_or_default())]
    RateLimited { retry_after_secs: Option<u64> },
    /// The credential was refused (401, 403). Retrying does not help.
    #[error("the credential was refused: {0}")]
    Unauthorized(String),
    /// The system did not answer or answered with a server error: retry later.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// An answer that cannot be read, or a cursor that is not this provider's.
    #[error("invalid: {0}")]
    Invalid(String),
    /// The provider does not do this (a snapshot, an object type).
    #[error("unsupported: {0}")]
    Unsupported(String),
}

impl ProviderError {
    pub fn retryable(&self) -> bool {
        matches!(self, ProviderError::RateLimited { .. } | ProviderError::Unavailable(_))
    }
}

/// A connector to an outside system (the `ContextProvider` seam of roadmap section 2). It
/// reads; the sync engine writes.
///
/// The contract, which the provider conformance kit checks:
/// - `pull(None)` starts from the beginning; `pull(Some(c))` continues after cursor `c`,
///   which is a cursor an earlier pull of this provider returned, and nothing else;
/// - pulling from the same cursor again returns the same changes (a page can be replayed);
/// - every object that exists is handed over at least once, a changed one again after its
///   change, a deleted one as [`Change::Delete`] (or it is missing from `snapshot`);
/// - a page holds at most `limit` changes;
/// - no error text, cursor or `Debug` output contains the credential.
#[async_trait]
pub trait ContextProvider: Send + Sync {
    fn descriptor(&self) -> Descriptor;

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError>;

    /// The ids of every object of a type that exists now, page by page.
    async fn snapshot(&self, object: &str, _cursor: Option<&str>) -> Result<IdPage, ProviderError> {
        Err(ProviderError::Unsupported(format!("no snapshot of {object}")))
    }
}

// ---- the HTTP seam ------------------------------------------------------------------------

/// A request a provider makes. `GET` or `POST` with a JSON body.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    /// Header names in lower case. The `authorization` header carries the credential and is
    /// never logged.
    pub headers: Vec<(String, String)>,
    pub body: Option<serde_json::Value>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> HttpRequest {
        HttpRequest { method: "GET", url: url.into(), headers: vec![], body: None }
    }

    pub fn post(url: impl Into<String>, body: serde_json::Value) -> HttpRequest {
        HttpRequest { method: "POST", url: url.into(), headers: vec![], body: Some(body) }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> HttpRequest {
        self.headers.push((name.to_ascii_lowercase(), value.into()));
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// How providers reach the network. The shipped implementation is `reqwest`; tests give
/// recorded answers or a local mock server, so no provider test leaves the machine.
#[async_trait]
pub trait HttpClient: Send + Sync {
    /// The answer, whatever its status. An error is a failure to get any answer; its text
    /// must not contain request headers.
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, String>;
}

// ---- reading providers (the console, the API, the command line) ---------------------------

fn page_cursor(e: &ExternalId) -> String {
    hex::encode(serde_json::to_vec(&(&e.object, &e.external_id, &e.facet)).expect("a key serializes"))
}

impl crate::Engine {
    /// A tenant's providers, each with the size of its id map by status.
    pub async fn provider_infos(&self, tenant: &str) -> anyhow::Result<Vec<ProviderInfo>> {
        let mut out = vec![];
        for provider in self.store.providers(Some(tenant)).await? {
            let ids = self.store.external_id_counts(tenant, &provider.name).await?.into_iter().map(|(s, n)| (s.as_str().to_string(), n)).collect();
            out.push(ProviderInfo { provider, ids });
        }
        Ok(out)
    }

    /// One page of a provider's id map, in key order: the whole map, for the operator.
    pub async fn provider_ids(&self, tenant: &str, name: &str, cursor: Option<&str>, limit: usize) -> anyhow::Result<ExternalIdPage> {
        self.provider_ids_where(tenant, name, cursor, limit, None).await
    }

    /// One page of the rows of a provider's id map that `visible` lets through (every row
    /// without it), in key order.
    ///
    /// The cursor is always the key of a row that was returned, never of one that was passed
    /// over: a cursor is the row's object, external id and facet in hex, so a cursor at a
    /// hidden row would hand out what the filter withholds. The price is that the map is read
    /// on, in batches, until the page is full and one more visible row is found or the map
    /// ends; a caller who may see little of a large map pays for the rows between.
    pub async fn provider_ids_where(
        &self,
        tenant: &str,
        name: &str,
        cursor: Option<&str>,
        limit: usize,
        visible: Option<&(dyn Fn(&ExternalId) -> bool + Sync)>,
    ) -> anyhow::Result<ExternalIdPage> {
        if self.store.provider_get(tenant, name).await?.is_none() {
            return Err(error::not_found(format!("provider {name} not found")));
        }
        let mut after: Option<(String, String, String)> = match cursor {
            None => None,
            Some(c) => Some(hex::decode(c).ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or_else(|| error::invalid("cursor is not one this list returned"))?),
        };
        let limit = limit.clamp(1, 500);
        // Without a filter one read answers: the page and the row that says there is more.
        let batch = if visible.is_some() { FILTERED_BATCH.max(limit + 1) } else { limit + 1 };
        let mut items = Vec::with_capacity(limit + 1);
        'map: loop {
            let rows = self.store.external_ids_page(tenant, name, after.as_ref().map(|(o, e, f)| (o.as_str(), e.as_str(), f.as_str())), batch).await?;
            let last = rows.len() < batch;
            for e in rows {
                after = Some((e.object.clone(), e.external_id.clone(), e.facet.clone()));
                if visible.is_none_or(|v| v(&e)) {
                    items.push(e);
                    if items.len() > limit {
                        break 'map;
                    }
                }
            }
            if last {
                break;
            }
        }
        let more = items.len() > limit;
        items.truncate(limit);
        Ok(ExternalIdPage { next_cursor: items.last().filter(|_| more).map(page_cursor), items })
    }
}

/// How many rows of an id map are read at a time when only some may be shown.
const FILTERED_BATCH: usize = 500;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_does_not_print_and_is_cut_from_text() {
        let s = Secret::new("pat-na1-abcdef");
        assert_eq!(format!("{s:?}"), "Secret(…)");
        assert_eq!(scrub("401 for token pat-na1-abcdef, again pat-na1-abcdef", &[s.expose()]), "401 for token [secret], again [secret]");
        // Every form given is cut; a form that was not given is not guessed.
        assert_eq!(scrub("Basic dXNlcjpwYXNz for user:pass", &["user:pass", "dXNlcjpwYXNz"]), "Basic [secret] for [secret]");
        // Too short to be a credential: cutting it would garble ordinary text.
        assert_eq!(scrub("abc", &["ab"]), "abc");
    }

    #[test]
    fn a_credential_is_not_accepted_as_a_variable_name() {
        for ok in ["HUBSPOT_TOKEN", "_X", "ZD_TOKEN_2"] {
            assert!(env_name_ok(ok), "{ok}");
        }
        for bad in ["", "pat-na1-abcdef", "hubspot_token", "TOKEN VALUE", "9TOKEN", "dG9rZW4="] {
            assert!(!env_name_ok(bad), "{bad}");
        }
        let cfg = ProviderConfig { secret_env: "pat-na1-abcdef".into(), subject_prefix: "hubspot:".into(), ..Default::default() };
        let e = cfg.check().unwrap_err().to_string();
        assert!(!e.contains("pat-na1"), "{e}");
    }

    #[test]
    fn a_base_url_carries_no_credentials() {
        let cfg = |u: &str| ProviderConfig { secret_env: "T".into(), subject_prefix: "p:".into(), base_url: Some(u.into()), ..Default::default() };
        assert!(cfg("https://acme.zendesk.com").check().is_ok());
        for bad in ["acme.zendesk.com", "https://user:pw@host", "https://host/x?token=1", "ftp://host", "https://"] {
            assert!(cfg(bad).check().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_credential_is_not_sent_over_plain_http_except_to_this_machine() {
        let cfg = |u: &str| ProviderConfig { secret_env: "T".into(), subject_prefix: "p:".into(), base_url: Some(u.into()), ..Default::default() };
        for local in ["http://127.0.0.1:9000/mock", "http://localhost:8080", "http://LOCALHOST", "http://crm.localhost:9000/x", "http://[::1]:9000", "http://127.8.0.1"] {
            assert!(cfg(local).check().is_ok(), "{local}");
        }
        // What is answered is what the client parsed, for requests to be built from.
        assert_eq!(base_url_ok("http://127.0.0.1:9000/mock/"), Ok("http://127.0.0.1:9000/mock".to_string()));
        assert_eq!(base_url_ok("https://Acme.Zendesk.com"), Ok("https://acme.zendesk.com".to_string()));
        assert_eq!(base_url_ok("http://LOCALHOST"), Ok("http://localhost".to_string()));
        for https in ["https://acme.zendesk.com/api/", "https://[2001:db8::1]:8443", "https://10.0.0.5"] {
            assert!(base_url_ok(https).is_ok(), "{https}");
        }
        for bad in ["https://example.test\\x", "https://host:443", "https://host/a/./b", "https://ho st", "https://host/%zz^"] {
            assert!(base_url_ok(bad).is_err(), "{bad}");
        }
        for remote in [
            // What a host read off the text would take for local, and the client does not:
            // it ends the host at the backslash and sends the request to example.test.
            "http://example.test\\mock.localhost",
            "http://example.test\\@127.0.0.1",
            "http://example.test\\.localhost/api",
            "http://127.0.0.1\\@example.test",
            "http://example.test\t.localhost",
            "http://example.test/..\\localhost",
            "http://localhost.",
            "http://0x7f.1:9000",
            "http://2130706433",
            "http://127.1",
            "http://[::ffff:10.0.0.5]",
            " http://localhost",
            "http://localhost:9000/a/../b",
            "http://crm.example.test",
            "http://acme.zendesk.com/api",
            "http://localhost.example.test",
            "http://127.0.0.1.example.test:9000",
            "http://10.0.0.5:9000",
            "http://[2001:db8::1]:9000",
            "http://localhost:9000@example.test",
        ] {
            assert!(cfg(remote).check().is_err(), "{remote}");
        }
    }

    #[test]
    fn names_and_statuses() {
        assert!(name_ok("hubspot") && name_ok("zendesk-eu2") && !name_ok("Hub") && !name_ok("") && !name_ok("-a") && !name_ok("a:b"));
        for s in ExternalStatus::ALL {
            assert_eq!(ExternalStatus::parse(s.as_str()), Some(s));
        }
        assert!(ProviderError::RateLimited { retry_after_secs: Some(3) }.retryable() && !ProviderError::Unauthorized("x".into()).retryable());
    }
}
