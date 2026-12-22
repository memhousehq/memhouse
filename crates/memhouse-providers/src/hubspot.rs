// SPDX-License-Identifier: Apache-2.0
//! HubSpot (TPL-07, TR-TPL-06): contacts, companies and tickets from the CRM API v3.
//!
//! - **Changes** come from `POST /crm/v3/objects/<type>/search`, filtered and sorted by the
//!   last-modified property, so a pull returns what changed since the cursor's watermark. The
//!   search API serves at most 10,000 results per query: before that the query is started
//!   again from the newest change seen, and a set of more than 10,000 objects changed in the
//!   same millisecond is read by object id instead. The search index trails the CRM by a few
//!   moments, so the watermark never passes a point [`SEARCH_LAG_MS`] before what the index
//!   may still be filling: behind the newest change seen, and behind the time at which the
//!   query first read a page that reached into that last stretch. This holds on every path
//!   that moves the watermark (the end of a query, a restart at the search window, a set of
//!   one timestamp); where a path cannot keep it and still get on, the query ends for this
//!   round and is asked again in the next. The next pull reads that stretch again, and what
//!   was already written is left as it is.
//! - **Deletions** come from `GET /crm/v3/objects/<type>?archived=true`, which lists what is in
//!   the recycle bin (HubSpot keeps it there for 90 days).
//! - A **ticket** lives in the subject of the contact it is associated with (the one with the
//!   lowest id when there are several)
//!   (`POST /crm/v4/associations/tickets/contacts/batch/read`), or in its own when it has none.
//!   When tickets are pulled and contacts are not, contacts stay a type of the provider and
//!   their recycle bin is still read: a ticket is written into its contact's subject, and a
//!   deleted contact still erases that subject.
//!
//! Authentication is a private-app access token sent as a bearer token. Not covered: deals,
//! notes, e-mails and calls on the timeline, custom objects and custom properties.

use crate::http::{enc, id_of, read_cursor, text, time, write_cursor, Api};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memhouse_core::provider::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const KIND: &str = "hubspot";
pub const DEFAULT_BASE_URL: &str = "https://api.hubapi.com";
/// The search API's cap on `after` + `limit`.
const SEARCH_WINDOW: usize = 10_000;
/// How far behind the newest change seen the watermark of a search stays (milliseconds).
/// HubSpot's search index is updated a few moments after the CRM: an object changed just
/// before the newest one that was visible may not be in the index yet, and a watermark put
/// right after the newest would leave it out for good. One minute is far more than the delay
/// HubSpot describes; the price is that each pull reads the last minute of changes again.
///
/// The rule the cursor keeps: an object can be missing from a page only if it changed less
/// than this long before the page was read. So a page whose results all lie further back is
/// complete, and the watermark may pass it; from the first page that reaches into the last
/// stretch on (`Cursor::recent`), the watermark stays this far behind that page's reading
/// and behind the newest change seen. It rests on this machine's clock and HubSpot's agreeing
/// to well within the margin.
///
/// What the rule does not cover: it takes a page to hold everything that sorts into it. A
/// search is paged by offset, and an object that changes between two pages moves to the end
/// of the order, so the objects after it shift up by one and one of them can fall between
/// the pages, however old its own change is. The mock account shows this; how HubSpot's
/// search behaves under concurrent changes is not established here. Such an object is
/// handed over when it changes again or by a full sync.
pub const SEARCH_LAG_MS: i64 = 60_000;

/// The time now, in milliseconds: this machine's clock, or a test's.
type Clock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

struct Kind {
    object: &'static str,
    plural: &'static str,
    modified: &'static str,
    properties: &'static [&'static str],
}

const KINDS: [Kind; 3] = [
    Kind {
        object: "contact",
        plural: "contacts",
        modified: "lastmodifieddate",
        properties: &["firstname", "lastname", "jobtitle", "company", "lifecyclestage", "hs_lead_status", "city", "country"],
    },
    Kind {
        object: "company",
        plural: "companies",
        modified: "hs_lastmodifieddate",
        properties: &["name", "domain", "industry", "lifecyclestage", "numberofemployees", "city", "country"],
    },
    Kind { object: "ticket", plural: "tickets", modified: "hs_lastmodifieddate", properties: &["subject", "content", "hs_pipeline_stage", "hs_ticket_priority", "createdate"] },
];

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    /// Which query is under way: the changes of object `step`, then the archive of object
    /// `step - n`.
    #[serde(default)]
    step: usize,
    /// Per object: changes up to this time (milliseconds) were handed over.
    #[serde(default)]
    since: BTreeMap<String, i64>,
    /// Paging within the query under way.
    #[serde(default)]
    after: Option<String>,
    /// The newest change seen in the query under way.
    #[serde(default)]
    seen: i64,
    /// Per object: archived objects up to this time were handed over.
    #[serde(default)]
    archived: BTreeMap<String, i64>,
    /// The object types the provider pulled when it gave this cursor. `step` counts through
    /// them, so under another selection it would name another query.
    #[serde(default)]
    kinds: Vec<String>,
    /// Set while more objects than the search window holds share one last-modified time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bucket: Option<Bucket>,
    /// The newest change seen when the query under way first read a page with a change from
    /// the last [`SEARCH_LAG_MS`] before that reading (by this machine's clock); 0 while it
    /// has read none. From that reading on the index may be missing objects of what is
    /// being read, and this time is no later than it.
    #[serde(default, skip_serializing_if = "is_zero")]
    recent: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Cursor {
    /// End the query under way for this round, with its watermark where the index is sure
    /// to be complete: behind the newest change seen and behind the first reading that
    /// reached into the last stretch, never back before the query's own start.
    fn close(&mut self, object: &str, since: i64) {
        if self.seen > 0 {
            let safe = if self.recent != 0 { (self.seen + 1).min(self.recent) } else { self.seen + 1 };
            self.since.insert(object.into(), since.max(safe - SEARCH_LAG_MS));
        }
        self.after = None;
        self.bucket = None;
        self.seen = 0;
        self.recent = 0;
        self.step += 1;
    }
}

/// The objects last modified at exactly `at`, read in the order of their ids: those after
/// `last` are still to come. A query by time alone cannot get past such a set, because every
/// restart from the newest change seen begins at the same objects.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Bucket {
    at: i64,
    last: String,
}

pub struct HubSpot {
    api: Api,
    /// The types whose changes are pulled.
    kinds: Vec<&'static Kind>,
    /// The types whose recycle bin is read: those, and the contacts that tickets live with.
    archives: Vec<&'static Kind>,
    window: usize,
    now: Clock,
}

impl HubSpot {
    pub fn new(api: Api, objects: &[String]) -> anyhow::Result<HubSpot> {
        let kinds: Vec<&Kind> = if objects.is_empty() { KINDS.iter().collect() } else { KINDS.iter().filter(|k| objects.iter().any(|o| o == k.object)).collect() };
        if let Some(unknown) = objects.iter().find(|o| !KINDS.iter().any(|k| k.object == o.as_str())) {
            anyhow::bail!("hubspot has no object type {unknown:?} (known: contact, company, ticket)");
        }
        // A ticket is written into the subject of its contact. With contacts left out of the
        // selection that subject is still a contact's: the type stays known to the sync
        // engine, and its deletions are still learned, so that a contact deleted in HubSpot
        // takes its tickets with it (TPL-07).
        let selected = |name: &str| kinds.iter().any(|k| k.object == name);
        let archives = KINDS.iter().filter(|k| selected(k.object) || (k.object == "contact" && selected("ticket"))).collect();
        Ok(HubSpot { api, kinds, archives, window: SEARCH_WINDOW, now: std::sync::Arc::new(|| Utc::now().timestamp_millis()) })
    }

    /// Another clock than this machine's, for tests of what depends on how long ago a change
    /// was (an account in a test has timestamps of its own).
    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> HubSpot {
        self.now = std::sync::Arc::new(now);
        self
    }

    /// Another cap on `after` + `limit` than HubSpot's 10,000, for tests of what happens at
    /// the cap against an account that enforces a small one.
    pub fn with_search_window(mut self, window: usize) -> HubSpot {
        self.window = window.max(2);
        self
    }
}

pub fn descriptor() -> Descriptor {
    Descriptor {
        kind: KIND,
        objects: vec![
            ObjectType { name: "contact", owns_subject: true, deletions: Deletions::Reported, settles: false, public_only: false },
            ObjectType { name: "company", owns_subject: true, deletions: Deletions::Reported, settles: false, public_only: false },
            ObjectType { name: "ticket", owns_subject: false, deletions: Deletions::Reported, settles: false, public_only: false },
        ],
        default_base_url: Some(DEFAULT_BASE_URL),
    }
}

fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

fn place(p: &Value) -> Option<String> {
    match (text(p, "city"), text(p, "country")) {
        (Some(c), Some(n)) => Some(format!("{c}, {n}")),
        (c, n) => c.or(n),
    }
}

/// The facts of one CRM object as the search API returns it. `owner` is the contact a ticket
/// is associated with.
pub fn item_of(kind: &str, o: &Value, owner: Option<String>) -> Option<ExternalItem> {
    let id = id_of(o, "id")?;
    let p = o.get("properties").cloned().unwrap_or_else(|| json!({}));
    let mut facts = vec![];
    match kind {
        "contact" => {
            let name = [text(&p, "firstname"), text(&p, "lastname")].into_iter().flatten().collect::<Vec<_>>().join(" ");
            let who = if name.is_empty() { format!("HubSpot contact {id}") } else { format!("{name} (HubSpot contact {id})") };
            if !name.is_empty() {
                facts.push(ExternalFact::semantic("name", format!("HubSpot contact {id} is {name}.")));
            }
            if let Some(v) = text(&p, "jobtitle") {
                facts.push(ExternalFact::semantic("jobtitle", format!("{who} has the job title {v}.")));
            }
            if let Some(v) = text(&p, "company") {
                facts.push(ExternalFact::semantic("company", format!("{who} works at {v}.")));
            }
            if let Some(v) = text(&p, "lifecyclestage") {
                facts.push(ExternalFact::semantic("lifecyclestage", format!("{who} is at the lifecycle stage {v}.")));
            }
            if let Some(v) = text(&p, "hs_lead_status") {
                facts.push(ExternalFact::semantic("hs_lead_status", format!("{who} has the lead status {v}.")));
            }
            if let Some(v) = place(&p) {
                facts.push(ExternalFact::semantic("location", format!("{who} is located in {v}.")));
            }
        }
        "company" => {
            let name = text(&p, "name");
            let who = match &name {
                Some(n) => format!("{n} (HubSpot company {id})"),
                None => format!("HubSpot company {id}"),
            };
            if let Some(n) = &name {
                facts.push(ExternalFact::semantic("name", format!("HubSpot company {id} is {n}.")));
            }
            if let Some(v) = text(&p, "domain") {
                facts.push(ExternalFact::semantic("domain", format!("{who} has the website {v}.")));
            }
            if let Some(v) = text(&p, "industry") {
                facts.push(ExternalFact::semantic("industry", format!("{who} is in the industry {v}.")));
            }
            if let Some(v) = text(&p, "lifecyclestage") {
                facts.push(ExternalFact::semantic("lifecyclestage", format!("{who} is at the lifecycle stage {v}.")));
            }
            if let Some(v) = text(&p, "numberofemployees") {
                facts.push(ExternalFact::semantic("numberofemployees", format!("{who} has {v} employees.")));
            }
            if let Some(v) = place(&p) {
                facts.push(ExternalFact::semantic("location", format!("{who} is located in {v}.")));
            }
        }
        "ticket" => {
            let subject = text(&p, "subject");
            let what = match &subject {
                Some(s) => format!("HubSpot ticket {id} (\"{s}\")"),
                None => format!("HubSpot ticket {id}"),
            };
            let opened = time(&p, "createdate").or_else(|| time(o, "createdAt"));
            // What the customer wrote is something said at a time: episodic memory (TPL-07).
            if let Some(body) = text(&p, "content") {
                facts.push(ExternalFact::episodic("description", format!("{what} was opened with the message: {body}"), opened));
            } else if subject.is_some() {
                facts.push(ExternalFact::episodic("description", format!("{what} was opened."), opened));
            }
            if let Some(v) = text(&p, "hs_pipeline_stage") {
                facts.push(ExternalFact::semantic("status", format!("{what} is at the pipeline stage {v}.")));
            }
            if let Some(v) = text(&p, "hs_ticket_priority") {
                facts.push(ExternalFact::semantic("priority", format!("{what} has the priority {v}.")));
            }
        }
        _ => return None,
    }
    Some(ExternalItem {
        object: ObjectRef::new(kind, id),
        owner: owner.map(|c| ObjectRef::new("contact", c)),
        updated_at: time(o, "updatedAt"),
        facts,
        partial: false,
        settles: None,
    })
}

impl HubSpot {
    /// The contact each ticket is associated with: the one with the lowest id of several.
    async fn ticket_contacts(&self, tickets: &[String]) -> Result<BTreeMap<String, String>, ProviderError> {
        if tickets.is_empty() {
            return Ok(BTreeMap::new());
        }
        let inputs: Vec<Value> = tickets.iter().map(|id| json!({ "id": id })).collect();
        let (v, _) = self.api.post("/crm/v4/associations/tickets/contacts/batch/read", json!({ "inputs": inputs })).await?;
        let mut out = BTreeMap::new();
        for r in v["results"].as_array().into_iter().flatten() {
            let (Some(from), Some(to)) =
                (id_of(&r["from"], "id"), r["to"].as_array().and_then(|t| t.iter().filter_map(|x| id_of(x, "toObjectId")).min_by(|a, b| (a.len(), a).cmp(&(b.len(), b)))))
            else {
                continue;
            };
            out.insert(from, to);
        }
        Ok(out)
    }
}

#[async_trait]
impl ContextProvider for HubSpot {
    fn descriptor(&self) -> Descriptor {
        let mut d = descriptor();
        // The types pulled, and the type a pulled ticket's owner has.
        d.objects.retain(|o| self.kinds.iter().chain(&self.archives).any(|k| k.object == o.name));
        d
    }

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
        let mut c: Cursor = read_cursor(cursor)?;
        let selection: Vec<String> = self.kinds.iter().map(|k| k.object.to_string()).collect();
        if c.kinds != selection {
            // Given under another selection of object types (the provider's configuration was
            // changed): its position names a query of that selection, not of this one. The
            // watermarks are kept per type and still hold, so the round starts again from
            // them; a type that is new to the selection is pulled from its beginning.
            c = Cursor { since: std::mem::take(&mut c.since), archived: std::mem::take(&mut c.archived), kinds: selection, ..Default::default() };
        }
        let n = self.kinds.len();
        let mut limit = limit.clamp(1, 100).min(self.window);
        if c.step >= n + self.archives.len() {
            return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
        }
        if c.step < n {
            // A search continues at an offset, and the API refuses `after` + `limit` beyond
            // its window. The offset was saved by a pull that may have asked for pages of
            // another size: this request is cut to what the window still holds, so a saved
            // cursor can be continued with any page size. This provider never saves an
            // offset at the window's end (it starts the query again before that).
            if let Some(at) = c.after.as_deref().and_then(|a| a.parse::<usize>().ok()) {
                if at >= self.window {
                    return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
                }
                limit = limit.min(self.window - at);
            }
        }
        let mut changes = vec![];
        if c.step < n {
            let k = self.kinds[c.step];
            let since = c.since.get(k.object).copied().unwrap_or(0);
            let (filters, sort) = match &c.bucket {
                Some(b) => (
                    json!([{ "propertyName": k.modified, "operator": "EQ", "value": b.at.to_string() }, { "propertyName": "hs_object_id", "operator": "GT", "value": b.last }]),
                    "hs_object_id",
                ),
                None => (json!([{ "propertyName": k.modified, "operator": "GTE", "value": since.to_string() }]), k.modified),
            };
            let mut body = json!({
                "filterGroups": [{ "filters": filters }],
                "sorts": [{ "propertyName": sort, "direction": "ASCENDING" }],
                "properties": k.properties,
                "limit": limit,
            });
            if let Some(a) = &c.after {
                body["after"] = json!(a);
            }
            let (v, _) = self.api.post(&format!("/crm/v3/objects/{}/search", k.plural), body).await?;
            let results = v["results"].as_array().cloned().unwrap_or_default();
            let owners = if k.object == "ticket" { self.ticket_contacts(&results.iter().filter_map(|o| id_of(o, "id")).collect::<Vec<_>>()).await? } else { BTreeMap::new() };
            let mut last_id = None;
            for o in &results {
                let Some(id) = id_of(o, "id") else { continue };
                if let Some(t) = time(o, "updatedAt") {
                    c.seen = c.seen.max(ms(t));
                }
                if let Some(item) = item_of(k.object, o, owners.get(&id).cloned()) {
                    changes.push(Change::Upsert(item));
                }
                last_id = Some(id);
            }
            // This page reaches into the stretch the index may still be filling: from here
            // on the watermark stays behind this reading (see SEARCH_LAG_MS).
            // What is kept is the newest change seen, not the clock's reading: it is no later
            // than this reading, so the watermark only stays further back, and pulling the same
            // page again gives the same cursor however the clock moved meanwhile.
            //
            // Known limit: whether the page is recent is still asked of the clock, so two
            // pulls of one page give cursors that differ in this one field when the page's
            // newest change passes out of the margin between them. Their changes are the
            // same and both cursors go on to the same objects. A predicate without the clock
            // would have to treat every page as recent (the watermark of a long first sync
            // would then never get past its first page) or none (the margin would not hold
            // for a query that goes on for long).
            if c.recent == 0 && c.seen > (self.now)() - SEARCH_LAG_MS {
                c.recent = c.seen;
            }
            let next = id_of(&v["paging"]["next"], "after");
            // Near the search window's end the query cannot be paged further.
            let window_ends = next.as_deref().is_some_and(|a| a.parse::<usize>().is_ok_and(|a| a + limit > self.window));
            match (next, c.bucket.take()) {
                // Within a set of one timestamp: the same query again, after the last id seen.
                (Some(_), Some(b)) if window_ends => {
                    c.bucket = Some(Bucket { last: last_id.unwrap_or(b.last), ..b });
                    c.after = None;
                }
                // The window holds changes of the last stretch. Starting again from the newest
                // change seen, or reading one timestamp by id and going on after it, would put
                // the watermark past objects the index does not show yet. The query ends here
                // for this round, with its watermark behind them; the next round asks again,
                // and gets on once these changes are old enough for the index to be complete.
                (Some(_), None) if window_ends && c.recent != 0 => c.close(k.object, since),
                // The same query again from the newest change seen: all of the window lies
                // far enough back that the index has everything up to it.
                (Some(_), None) if window_ends && c.seen > since => {
                    c.since.insert(k.object.into(), c.seen);
                    c.after = None;
                }
                // Everything in the window was changed at `since`: starting again from the
                // newest change seen would return the same window for ever, and paging on is
                // refused by the API. The objects of that one timestamp are read by id. (The
                // timestamp lies far enough back, or the arm above would have ended the query.)
                (Some(_), None) if window_ends => {
                    c.bucket = Some(Bucket { at: since, last: "0".into() });
                    c.after = None;
                }
                (Some(a), bucket) => {
                    c.bucket = bucket;
                    c.after = Some(a);
                }
                // The set is through: the query by time goes on after its timestamp.
                (None, Some(b)) => {
                    c.since.insert(k.object.into(), b.at + 1);
                    c.seen = c.seen.max(b.at);
                    c.after = None;
                }
                (None, None) => c.close(k.object, since),
            }
            return Ok(Page { changes, next_cursor: write_cursor(&c), done: false });
        }
        // The recycle bin of one object type.
        let k = self.archives[c.step - n];
        let from = c.archived.get(k.object).copied().unwrap_or(0);
        let after = c.after.as_deref().map(|a| format!("&after={}", enc(a))).unwrap_or_default();
        let (v, _) = self.api.get(&format!("/crm/v3/objects/{}?archived=true&limit={limit}{after}", k.plural)).await?;
        for o in v["results"].as_array().into_iter().flatten() {
            let Some(id) = id_of(o, "id") else { continue };
            let at = time(o, "archivedAt").map(ms).unwrap_or(i64::MAX);
            if at >= from {
                changes.push(Change::Delete(ObjectRef::new(k.object, id)));
            }
            if at != i64::MAX {
                c.seen = c.seen.max(at);
            }
        }
        let mut done = false;
        match id_of(&v["paging"]["next"], "after") {
            Some(a) => c.after = Some(a),
            None => {
                if c.seen > 0 {
                    c.archived.insert(k.object.into(), c.seen.max(from));
                }
                c.after = None;
                c.seen = 0;
                c.step += 1;
                if c.step == n + self.archives.len() {
                    c.step = 0;
                    done = true;
                }
            }
        }
        Ok(Page { changes, next_cursor: write_cursor(&c), done })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_contact_becomes_one_fact_per_property() {
        let o: Value = serde_json::from_str(include_str!("../fixtures/hubspot_contact.json")).unwrap();
        let item = item_of("contact", &o, None).unwrap();
        assert_eq!(item.object, ObjectRef::new("contact", "501"));
        let facets: Vec<&str> = item.facts.iter().map(|f| f.facet.as_str()).collect();
        assert_eq!(facets, ["name", "jobtitle", "company", "lifecyclestage", "location"]);
        assert_eq!(item.facts[3].content, "Ana Lima (HubSpot contact 501) is at the lifecycle stage lead.");
        assert_eq!(item.updated_at.unwrap().to_rfc3339(), "2026-10-02T09:15:00+00:00");
        // A property that is null or blank is no fact.
        assert!(!facets.contains(&"hs_lead_status"));
    }

    #[test]
    fn a_ticket_is_episodic_and_lives_with_its_contact() {
        let o: Value = serde_json::from_str(include_str!("../fixtures/hubspot_ticket.json")).unwrap();
        let item = item_of("ticket", &o, Some("501".into())).unwrap();
        assert_eq!(item.owner, Some(ObjectRef::new("contact", "501")));
        assert_eq!(item.facts[0].kind, memhouse_core::MemoryKind::Episodic);
        assert!(item.facts[0].content.starts_with("HubSpot ticket 9001 (\"Export fails\") was opened with the message: "));
        assert_eq!(item.facts[0].occurred_at.unwrap().to_rfc3339(), "2026-10-03T08:00:00+00:00");
        assert_eq!(item.facts[1].facet, "status");
    }

    #[test]
    fn an_unknown_object_type_is_refused_when_the_provider_is_built() {
        let api = Api::bearer(std::sync::Arc::new(crate::testing::NoNetwork), DEFAULT_BASE_URL, &Secret::new("x"));
        assert!(HubSpot::new(api.clone(), &["deal".into()]).is_err());
        assert_eq!(HubSpot::new(api, &["contact".into()]).unwrap().descriptor().objects.len(), 1);
    }

    #[test]
    fn tickets_alone_keep_the_contact_they_live_with() {
        let api = Api::bearer(std::sync::Arc::new(crate::testing::NoNetwork), DEFAULT_BASE_URL, &Secret::new("x"));
        let names = |objects: &[&str]| -> Vec<&'static str> {
            let objects: Vec<String> = objects.iter().map(|o| o.to_string()).collect();
            HubSpot::new(api.clone(), &objects).unwrap().descriptor().objects.iter().map(|o| o.name).collect()
        };
        assert_eq!(names(&["ticket"]), ["contact", "ticket"]);
        assert_eq!(names(&["company", "ticket"]), ["contact", "company", "ticket"]);
        assert_eq!(names(&["company"]), ["company"]);
        assert_eq!(names(&[]), ["contact", "company", "ticket"]);
    }
}
