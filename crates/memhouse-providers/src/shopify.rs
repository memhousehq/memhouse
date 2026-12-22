// SPDX-License-Identifier: Apache-2.0
//! Shopify (TR-TPL-06), a thinner provider: customers from the REST Admin API.
//!
//! - **Changes**: `GET /admin/api/<version>/customers.json?updated_at_min=…`, paged with the
//!   `Link` header's `page_info`.
//! - **Deletions**: the API does not list deleted customers, so the provider offers a
//!   snapshot of the ids that exist (`customers.json?fields=id&since_id=…`) and the sync engine
//!   compares it with its id map. A comparison that would delete more than
//!   `[providers] max_delete_fraction` of the mapped customers is refused.
//!
//! Authentication is an Admin API access token in `X-Shopify-Access-Token`; the base URL is
//! the shop's (`https://<shop>.myshopify.com`). What is thinner than HubSpot and Zendesk:
//! customers only (no orders, products or conversations as objects: the number and total of a
//! customer's orders are facts of the customer); deletions are found by comparison, not
//! reported; webhooks (`customers/delete`, `customers/redact`) are not received. The REST Admin
//! API is the one Shopify calls legacy; the GraphQL Admin API is not used.

use crate::http::{enc, id_of, read_cursor, text, time, write_cursor, Api};
use async_trait::async_trait;
use memhouse_core::provider::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const KIND: &str = "shopify";
/// A request for a version Shopify no longer serves is answered with the oldest it does.
const API: &str = "2025-01";
/// How far behind the newest change seen `since` stays when a listing is through (seconds).
/// The margin is defensive: nothing here knows how soon after a change the listing by
/// `updated_at_min` returns a customer, and a `since` right at the newest change seen would
/// leave out for good one that changed just before it and was returned late. The price is
/// that each pull reads the last minute of changes again; they are left as they are.
pub const UPDATED_LAG_SECS: i64 = 60;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    /// Customers changed up to here were handed over (RFC 3339).
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    page_info: Option<String>,
    /// The newest change seen in the listing under way.
    #[serde(default)]
    seen: Option<String>,
    /// The newest change seen (milliseconds) when the listing under way first got a page with
    /// a change from the last [`UPDATED_LAG_SECS`] before that reading (by this machine's
    /// clock); 0 while it got none. It is no later than that reading.
    #[serde(default, skip_serializing_if = "is_zero")]
    recent: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// The time now, in milliseconds: this machine's clock, or a test's.
type Clock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct Shopify {
    api: Api,
    now: Clock,
}

impl Shopify {
    pub fn new(api: Api, objects: &[String]) -> anyhow::Result<Shopify> {
        if let Some(unknown) = objects.iter().find(|o| o.as_str() != "customer") {
            anyhow::bail!("shopify has no object type {unknown:?} (known: customer)");
        }
        Ok(Shopify { api, now: std::sync::Arc::new(|| chrono::Utc::now().timestamp_millis()) })
    }

    /// Another clock than this machine's, for tests of what depends on how long ago a change
    /// was (an account in a test has timestamps of its own).
    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Shopify {
        self.now = std::sync::Arc::new(now);
        self
    }
}

pub fn descriptor() -> Descriptor {
    Descriptor {
        kind: KIND,
        objects: vec![ObjectType { name: "customer", owns_subject: true, deletions: Deletions::Snapshot, settles: false, public_only: false }],
        default_base_url: None,
    }
}

/// `page_info` of the `rel="next"` entry of a `Link` header.
pub fn next_page(link: Option<&str>) -> Option<String> {
    link?.split(',').find(|part| part.contains("rel=\"next\"")).and_then(|part| {
        let url = part.split('>').next()?.trim().trim_start_matches('<');
        url.split(['?', '&']).find_map(|kv| kv.strip_prefix("page_info=")).map(String::from)
    })
}

pub fn item_of(c: &Value) -> Option<ExternalItem> {
    let id = id_of(c, "id")?;
    let name = [text(c, "first_name"), text(c, "last_name")].into_iter().flatten().collect::<Vec<_>>().join(" ");
    let who = if name.is_empty() { format!("Shopify customer {id}") } else { format!("{name} (Shopify customer {id})") };
    let mut facts = vec![];
    if !name.is_empty() {
        facts.push(ExternalFact::semantic("name", format!("Shopify customer {id} is {name}.")));
    }
    if let Some(v) = text(c, "state") {
        facts.push(ExternalFact::semantic("state", format!("{who} has a customer account in the state {v}.")));
    }
    if let Some(n) = text(c, "orders_count") {
        let total = match (text(c, "total_spent"), text(c, "currency")) {
            (Some(t), Some(cur)) => format!(" totalling {t} {cur}"),
            (Some(t), None) => format!(" totalling {t}"),
            _ => String::new(),
        };
        facts.push(ExternalFact::semantic("orders", format!("{who} has placed {n} orders{total}.")));
    }
    if let Some(v) = text(c, "tags") {
        facts.push(ExternalFact::semantic("tags", format!("{who} is tagged {v} in Shopify.")));
    }
    if let Some(v) = text(&c["email_marketing_consent"], "state") {
        facts.push(ExternalFact::semantic("email_marketing", format!("{who} has the e-mail marketing consent state {v}.")));
    }
    let a = &c["default_address"];
    if let Some(v) = match (text(a, "city"), text(a, "country")) {
        (Some(city), Some(country)) => Some(format!("{city}, {country}")),
        (x, y) => x.or(y),
    } {
        facts.push(ExternalFact::semantic("location", format!("{who} is located in {v}.")));
    }
    Some(ExternalItem { object: ObjectRef::new("customer", id), owner: None, updated_at: time(c, "updated_at"), facts, partial: false, settles: None })
}

/// One page of the listing by id, asked for after the id `since`.
///
/// A customer that is not in the listing is taken for deleted, so a page that cannot be
/// trusted is refused whole rather than read as far as it goes:
/// - the listing has ended when a page comes back empty, not when one is short (`limit` is the
///   most a page holds, and a page may hold fewer with more to come);
/// - a row without a usable id is not passed over;
/// - the ids must come in rising order after `since`: the next page is asked for after the
///   last of them, which leaves nothing out only then.
pub fn id_page_of(v: &Value, since: u64) -> Result<IdPage, ProviderError> {
    let broken = |why: &str| ProviderError::Invalid(format!("the listing of customer ids cannot be trusted ({why}): nothing is compared"));
    let rows = v["customers"].as_array().ok_or_else(|| broken("no list of customers in the answer"))?;
    let mut ids = Vec::with_capacity(rows.len());
    let mut last = since;
    for row in rows {
        let id = id_of(row, "id").and_then(|id| id.parse::<u64>().ok()).ok_or_else(|| broken("a row without a usable id"))?;
        if id <= last {
            return Err(broken("the ids are not in rising order"));
        }
        last = id;
        ids.push(id.to_string());
    }
    let next_cursor = (!ids.is_empty()).then(|| last.to_string());
    Ok(IdPage { ids, next_cursor })
}

#[async_trait]
impl ContextProvider for Shopify {
    fn descriptor(&self) -> Descriptor {
        descriptor()
    }

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
        let mut c: Cursor = read_cursor(cursor)?;
        let limit = limit.clamp(1, 250);
        // With `page_info` the API takes no other filter: the page continues the listing it began.
        let query = match (&c.page_info, &c.since) {
            // As the `Link` header gave it, percent-escapes and all: escaping it again would
            // make it another token (`%3D` would arrive as `%3D`, not as `=`). Only what can
            // stand in a query value is let through, so a cursor from elsewhere adds nothing
            // to the request.
            (Some(p), _) if p.chars().all(|ch| ch.is_ascii_alphanumeric() || "%-._~:+".contains(ch)) => format!("&page_info={p}"),
            (Some(_), _) => return Err(ProviderError::Invalid("the cursor is not one this provider gave".into())),
            (None, Some(s)) => format!("&updated_at_min={}", enc(s)),
            (None, None) => String::new(),
        };
        let (v, resp) = self.api.get(&format!("/admin/api/{API}/customers.json?limit={limit}{query}")).await?;
        let mut changes = vec![];
        let mut seen = c.seen.as_deref().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&chrono::Utc));
        for customer in v["customers"].as_array().into_iter().flatten() {
            let Some(item) = item_of(customer) else { continue };
            seen = seen.max(item.updated_at);
            changes.push(Change::Upsert(item));
        }
        // What is kept is the newest change seen, not the clock's reading: it is no later than
        // this reading, and the same page pulled again gives the same cursor.
        let now = (self.now)();
        if let Some(t) = seen.map(|t| t.timestamp_millis()).filter(|t| c.recent == 0 && *t > now - UPDATED_LAG_SECS * 1000) {
            c.recent = t;
        }
        c.seen = seen.map(|t| t.to_rfc3339());
        c.page_info = next_page(resp.header("link"));
        let done = c.page_info.is_none();
        if done {
            // Behind the newest change seen (see UPDATED_LAG_SECS): the customers of that
            // last stretch are handed over again next time, unchanged.
            // And behind the moment the listing first reached changes that recent: a listing
            // that goes on for long sees changes made much later.
            c.seen = None;
            let reached = chrono::DateTime::from_timestamp_millis(c.recent).filter(|_| c.recent != 0);
            c.recent = 0;
            c.since = seen.map(|t| (reached.map_or(t, |r| t.min(r)) - chrono::Duration::seconds(UPDATED_LAG_SECS)).to_rfc3339()).or(c.since);
        }
        Ok(Page { changes, next_cursor: write_cursor(&c), done })
    }

    async fn snapshot(&self, object: &str, cursor: Option<&str>) -> Result<IdPage, ProviderError> {
        if object != "customer" {
            return Err(ProviderError::Unsupported(format!("no snapshot of {object}")));
        }
        let since = cursor.unwrap_or("0");
        if !since.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
        }
        let (v, _) = self.api.get(&format!("/admin/api/{API}/customers.json?fields=id&limit=250&since_id={since}")).await?;
        id_page_of(&v, since.parse().unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_customer_becomes_facts() {
        let v: Value = serde_json::from_str(include_str!("../fixtures/shopify_customers.json")).unwrap();
        let item = item_of(&v["customers"][0]).unwrap();
        assert_eq!(item.object, ObjectRef::new("customer", "6101"));
        assert_eq!(item.facts.iter().map(|f| f.facet.as_str()).collect::<Vec<_>>(), ["name", "state", "orders", "tags", "email_marketing", "location"]);
        assert_eq!(item.facts[2].content, "Noor Haddad (Shopify customer 6101) has placed 4 orders totalling 318.40 EUR.");
    }

    #[test]
    fn a_page_of_ids_that_cannot_be_trusted_is_refused_whole() {
        let page = |ids: &[Value]| serde_json::json!({ "customers": ids.iter().map(|id| serde_json::json!({ "id": id })).collect::<Vec<_>>() });
        let n = |n: u64| serde_json::json!(n);
        // In rising order after the cursor: taken, and continued after the last.
        let ok = id_page_of(&page(&[n(4), n(7)]), 3).unwrap();
        assert_eq!((ok.ids, ok.next_cursor.as_deref()), (vec!["4".to_string(), "7".to_string()], Some("7")));
        // An empty page ends the listing; a short one does not.
        assert_eq!(id_page_of(&page(&[]), 7).unwrap().next_cursor, None);
        assert!(id_page_of(&page(&[n(8)]), 7).unwrap().next_cursor.is_some());
        // A row without a usable id, ids out of order, an id at or before the cursor, no list.
        for bad in [page(&[n(4), serde_json::json!(null)]), page(&[n(4), serde_json::json!("x")]), page(&[n(5), n(4)]), page(&[n(3)]), serde_json::json!({})] {
            assert!(matches!(id_page_of(&bad, 3), Err(ProviderError::Invalid(_))), "{bad}");
        }
    }

    #[test]
    fn the_next_page_is_read_from_the_link_header() {
        let link = "<https://shop.example/admin/api/2025-01/customers.json?limit=2&page_info=prevtok>; rel=\"previous\", <https://shop.example/admin/api/2025-01/customers.json?limit=2&page_info=nexttok>; rel=\"next\"";
        assert_eq!(next_page(Some(link)).as_deref(), Some("nexttok"));
        assert_eq!(next_page(Some("<https://shop.example/x?page_info=p>; rel=\"previous\"")), None);
        assert_eq!(next_page(None), None);
        // The token is kept as the header has it, escapes included: it is sent back unchanged.
        let padded = "<https://shop.example/admin/api/2025-01/customers.json?limit=2&page_info=eyJsYXN0IjoxfQ%3D%3D>; rel=\"next\"";
        assert_eq!(next_page(Some(padded)).as_deref(), Some("eyJsYXN0IjoxfQ%3D%3D"));
    }
}
