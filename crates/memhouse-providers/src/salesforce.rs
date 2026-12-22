// SPDX-License-Identifier: Apache-2.0
//! Salesforce (TR-TPL-06), a thinner provider: accounts, contacts and cases from the REST
//! API's `queryAll`, which also returns rows in the recycle bin (`IsDeleted`), so deletions
//! are reported for as long as Salesforce keeps them there (15 days).
//!
//! Each pull is one SOQL query ordered by `SystemModstamp, Id` that continues after the last
//! row handed over, so a page can be asked for again and gives the same rows. A case lives in
//! the subject of its contact, else of its account, else in its own. When cases are pulled
//! and contacts or accounts are not, those stay types of the provider and their rows are
//! still read for deletions only: a case is written into its owner's subject, and an owner
//! deleted in Salesforce still erases that subject.
//!
//! When the reading of a type has caught up, its mark is put [`MODSTAMP_LAG_MS`] back: the
//! next pull reads that stretch again, and what was already written is left as it is.
//!
//! Authentication is an access token sent as a bearer token to the instance URL
//! (`https://<my-domain>.my.salesforce.com`). What is thinner than HubSpot and Zendesk: the
//! token is used as given (no OAuth flow and no refresh: when it expires the sync reports
//! `unauthorized` until the variable holds a new one); case comments, e-mails and feed items
//! are not read; leads, opportunities and custom objects and fields are not covered; a row
//! purged from the recycle bin before a sync saw it deleted is not noticed.

use crate::http::{enc, id_of, read_cursor, text, write_cursor, Api};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memhouse_core::provider::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const KIND: &str = "salesforce";
const API: &str = "v61.0";
/// How far behind the newest row seen the mark of a type stays once its reading has caught
/// up (milliseconds). `SystemModstamp` is set when a row is written; the row is returned by a
/// query only once its transaction has committed, which can be after rows with a later stamp
/// were already read. A mark right after the newest row would leave such a row out for good.
/// The margin is defensive: one minute covers ordinary transactions, not every long one (a
/// full sync reads everything again). It is kept behind the newest row seen and behind the
/// time the reading first got a row that recent, by this machine's clock.
pub const MODSTAMP_LAG_MS: i64 = 60_000;
/// The lowest id there is: a mark of a time alone continues with every row of that time.
const FIRST_ID: &str = "000000000000000";

struct Kind {
    object: &'static str,
    sobject: &'static str,
    fields: &'static str,
}

const KINDS: [Kind; 3] = [
    Kind { object: "account", sobject: "Account", fields: "Id, Name, Industry, Type, BillingCity, BillingCountry, NumberOfEmployees" },
    Kind { object: "contact", sobject: "Contact", fields: "Id, FirstName, LastName, Title, Department, AccountId, MailingCity, MailingCountry" },
    Kind { object: "case", sobject: "Case", fields: "Id, CaseNumber, Subject, Description, Status, Priority, ContactId, AccountId, CreatedDate" },
];

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    #[serde(default)]
    step: usize,
    /// Per object: the `SystemModstamp` (milliseconds) and `Id` of the last row handed over.
    #[serde(default)]
    marks: BTreeMap<String, (i64, String)>,
    /// What the provider read, in order, when it gave this cursor. `step` counts through it,
    /// so under another selection of object types it would name another query.
    #[serde(default)]
    plan: Vec<String>,
    /// The stamp of the newest row of the page with which the reading under way first got a
    /// row stamped within the last [`MODSTAMP_LAG_MS`] before that reading (by this machine's
    /// clock); 0 while it got none. From that reading on a row may be missing from what is
    /// read, and this time is no later than it.
    #[serde(default, skip_serializing_if = "is_zero")]
    recent: i64,
    /// Per object: the `recent` of a reading that a change of the selection interrupted, kept
    /// until that object is read again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    kept: BTreeMap<String, i64>,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// The time now, in milliseconds: this machine's clock, or a test's.
type Clock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct Salesforce {
    api: Api,
    /// What one round reads, in order: each type, and whether its rows are pulled (`true`)
    /// or only its deletions are learned (`false`: an owner of cases that was not selected).
    plan: Vec<(&'static Kind, bool)>,
    now: Clock,
}

impl Salesforce {
    pub fn new(api: Api, objects: &[String]) -> anyhow::Result<Salesforce> {
        if let Some(unknown) = objects.iter().find(|o| !KINDS.iter().any(|k| k.object == o.as_str())) {
            anyhow::bail!("salesforce has no object type {unknown:?} (known: account, contact, case)");
        }
        let selected = |name: &str| objects.is_empty() || objects.iter().any(|o| o == name);
        // A case is written into the subject of its contact or account. With those left out
        // of the selection the subject is still theirs: the types stay known to the sync
        // engine, and their deletions are still learned, so that an owner deleted in
        // Salesforce takes its cases with it (TPL-07).
        let plan = KINDS.iter().filter(|k| selected(k.object) || (k.object != "case" && selected("case"))).map(|k| (k, selected(k.object))).collect();
        Ok(Salesforce { api, plan, now: std::sync::Arc::new(|| Utc::now().timestamp_millis()) })
    }

    /// Another clock than this machine's, for tests of what depends on how long ago a row
    /// was stamped (an account in a test has timestamps of its own).
    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Salesforce {
        self.now = std::sync::Arc::new(now);
        self
    }
}

pub fn descriptor() -> Descriptor {
    Descriptor {
        kind: KIND,
        objects: vec![
            ObjectType { name: "account", owns_subject: true, deletions: Deletions::Reported, settles: false, public_only: false },
            ObjectType { name: "contact", owns_subject: true, deletions: Deletions::Reported, settles: false, public_only: false },
            ObjectType { name: "case", owns_subject: false, deletions: Deletions::Reported, settles: false, public_only: false },
        ],
        default_base_url: None,
    }
}

/// Salesforce writes `2026-10-01T10:00:00.000+0000`.
fn stamp(v: &Value, key: &str) -> Option<DateTime<Utc>> {
    let s = v.get(key)?.as_str()?;
    DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z").or_else(|_| DateTime::parse_from_rfc3339(s)).ok().map(|t| t.with_timezone(&Utc))
}

/// An id is 15 or 18 letters and digits: anything else is not put into a query.
fn sf_id(s: &str) -> bool {
    (s.len() == 15 || s.len() == 18) && s.chars().all(|c| c.is_ascii_alphanumeric())
}

fn place(r: &Value, city: &str, country: &str) -> Option<String> {
    match (text(r, city), text(r, country)) {
        (Some(c), Some(n)) => Some(format!("{c}, {n}")),
        (c, n) => c.or(n),
    }
}

/// One row of a `queryAll` answer.
pub fn change_of(kind: &str, r: &Value) -> Option<Change> {
    let id = id_of(r, "Id")?;
    let object = ObjectRef::new(kind, id.clone());
    if r.get("IsDeleted").and_then(Value::as_bool) == Some(true) {
        return Some(Change::Delete(object));
    }
    let mut facts = vec![];
    let mut owner = None;
    match kind {
        "account" => {
            let name = text(r, "Name");
            let who = match &name {
                Some(n) => format!("{n} (Salesforce account {id})"),
                None => format!("Salesforce account {id}"),
            };
            if let Some(n) = &name {
                facts.push(ExternalFact::semantic("name", format!("Salesforce account {id} is {n}.")));
            }
            for (facet, key, verb) in [("industry", "Industry", "is in the industry"), ("type", "Type", "is of the account type")] {
                if let Some(v) = text(r, key) {
                    facts.push(ExternalFact::semantic(facet, format!("{who} {verb} {v}.")));
                }
            }
            if let Some(v) = text(r, "NumberOfEmployees") {
                facts.push(ExternalFact::semantic("employees", format!("{who} has {v} employees.")));
            }
            if let Some(v) = place(r, "BillingCity", "BillingCountry") {
                facts.push(ExternalFact::semantic("location", format!("{who} is located in {v}.")));
            }
        }
        "contact" => {
            let name = [text(r, "FirstName"), text(r, "LastName")].into_iter().flatten().collect::<Vec<_>>().join(" ");
            let who = if name.is_empty() { format!("Salesforce contact {id}") } else { format!("{name} (Salesforce contact {id})") };
            if !name.is_empty() {
                facts.push(ExternalFact::semantic("name", format!("Salesforce contact {id} is {name}.")));
            }
            for (facet, key, verb) in
                [("title", "Title", "has the job title"), ("department", "Department", "works in the department"), ("account", "AccountId", "belongs to the Salesforce account")]
            {
                if let Some(v) = text(r, key) {
                    facts.push(ExternalFact::semantic(facet, format!("{who} {verb} {v}.")));
                }
            }
            if let Some(v) = place(r, "MailingCity", "MailingCountry") {
                facts.push(ExternalFact::semantic("location", format!("{who} is located in {v}.")));
            }
        }
        "case" => {
            let number = text(r, "CaseNumber").unwrap_or_else(|| id.clone());
            let what = match text(r, "Subject") {
                Some(s) => format!("Salesforce case {number} (\"{s}\")"),
                None => format!("Salesforce case {number}"),
            };
            if let Some(d) = text(r, "Description") {
                facts.push(ExternalFact::episodic("description", format!("{what} was opened with the message: {d}"), stamp(r, "CreatedDate")));
            }
            for (facet, key) in [("status", "Status"), ("priority", "Priority")] {
                if let Some(v) = text(r, key) {
                    facts.push(ExternalFact::semantic(facet, format!("{what} has the {facet} {v}.")));
                }
            }
            owner = text(r, "ContactId").map(|c| ObjectRef::new("contact", c)).or_else(|| text(r, "AccountId").map(|a| ObjectRef::new("account", a)));
        }
        _ => return None,
    }
    Some(Change::Upsert(ExternalItem { object, owner, updated_at: stamp(r, "SystemModstamp"), facts, partial: false, settles: None }))
}

/// The query of one pull. `fields` is `k.fields`, or `Id` alone where only deletions are learned.
fn soql(k: &Kind, fields: &str, mark: Option<&(i64, String)>, limit: usize) -> String {
    let after = match mark {
        Some((ms, id)) if sf_id(id) => {
            let t = DateTime::<Utc>::from_timestamp_millis(*ms).unwrap_or(DateTime::UNIX_EPOCH).format("%Y-%m-%dT%H:%M:%S%.3fZ");
            format!(" WHERE SystemModstamp > {t} OR (SystemModstamp = {t} AND Id > '{id}')")
        }
        _ => String::new(),
    };
    format!("SELECT {fields}, IsDeleted, SystemModstamp FROM {}{after} ORDER BY SystemModstamp, Id LIMIT {limit}", k.sobject)
}

#[async_trait]
impl ContextProvider for Salesforce {
    fn descriptor(&self) -> Descriptor {
        let mut d = descriptor();
        // The types pulled, and the types a pulled case's owner has.
        d.objects.retain(|o| self.plan.iter().any(|(k, _)| k.object == o.name));
        d
    }

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
        let mut c: Cursor = read_cursor(cursor)?;
        // A type read for deletions only has a mark of its own: when it is selected later,
        // its rows are pulled from the beginning, not from where the deletions were read to.
        let key = |(k, full): &(&Kind, bool)| if *full { k.object.to_string() } else { format!("{}:deleted", k.object) };
        let plan: Vec<String> = self.plan.iter().map(key).collect();
        // Every cursor this provider gives names what it was reading. A text that parses as a
        // cursor without that (`{}`) is not one of its own, and is not taken for a start.
        if cursor.is_some() && c.plan.is_empty() {
            return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
        }
        if c.plan != plan {
            // Given under another selection of object types (the provider's configuration was
            // changed): its position names a query of that selection. The marks are kept per
            // type and still hold, so the round starts again from them.
            //
            // The reading that was under way may have reached recent rows (`recent`): that
            // bound is its type's and is kept for it, to be taken up again when that type is
            // read next. It is not carried into the reading of another type.
            let mut kept = std::mem::take(&mut c.kept);
            if c.recent != 0 {
                if let Some(key) = c.plan.get(c.step) {
                    kept.insert(key.clone(), c.recent);
                }
            }
            c = Cursor { marks: std::mem::take(&mut c.marks), plan, kept, ..Default::default() };
        }
        if c.step >= self.plan.len() || c.marks.values().any(|(_, id)| !sf_id(id)) {
            return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
        }
        let limit = limit.clamp(1, 2000);
        let (k, full) = self.plan[c.step];
        let mark = key(&(k, full));
        // The bound of a reading of this type that a change of the selection interrupted.
        if let Some(bound) = c.kept.remove(&mark) {
            if c.recent == 0 {
                c.recent = bound;
            }
        }
        let (v, _) = self.api.get(&format!("/services/data/{API}/queryAll?q={}", enc(&soql(k, if full { k.fields } else { "Id" }, c.marks.get(&mark), limit)))).await?;
        let rows = v["records"].as_array().cloned().unwrap_or_default();
        let changes = rows.iter().filter_map(|r| change_of(k.object, r)).filter(|c| full || matches!(c, Change::Delete(_))).collect();
        if let Some((Some(t), Some(id))) = rows.last().map(|r| (stamp(r, "SystemModstamp"), id_of(r, "Id"))) {
            c.marks.insert(mark.clone(), (t.timestamp_millis(), id));
        }
        // This page reaches into the stretch in which a row may not be visible yet: when the
        // reading has caught up, its mark stays behind this moment too, not only behind the
        // newest row seen (a reading that goes on for long sees rows stamped much later).
        // What is kept is the stamp of the row, not the clock's reading: it is no later than
        // this reading, and the same page pulled again gives the same cursor.
        let now = (self.now)();
        if let Some((t, _)) = c.marks.get(&mark).filter(|(t, id)| c.recent == 0 && id != FIRST_ID && *t > now - MODSTAMP_LAG_MS) {
            c.recent = *t;
        }
        let mut done = false;
        // Whether the type is read through. Salesforce answers in batches of a size it chooses
        // and says `done: false` while rows are left, so fewer rows than were asked for do not
        // mean the end; and an answer cut by the query's own LIMIT says `done: true` with
        // rows left, so that does not either.
        let exhausted = rows.len() < limit && v["done"].as_bool() != Some(false);
        if exhausted {
            // Caught up: not right after the newest row seen (see MODSTAMP_LAG_MS). A mark
            // that names a row is put back once; one that was put back already stays.
            if let Some((t, _)) = c.marks.get(&mark).filter(|(_, id)| id != FIRST_ID).cloned() {
                let safe = if c.recent != 0 { t.min(c.recent) } else { t };
                c.marks.insert(mark, (safe - MODSTAMP_LAG_MS, FIRST_ID.into()));
            }
            c.recent = 0;
            c.step += 1;
            if c.step == self.plan.len() {
                c.step = 0;
                done = true;
            }
        }
        Ok(Page { changes, next_cursor: write_cursor(&c), done })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_become_changes_and_a_deleted_row_a_deletion() {
        let v: Value = serde_json::from_str(include_str!("../fixtures/salesforce_query.json")).unwrap();
        let rows = v["records"].as_array().unwrap();
        let Some(Change::Upsert(account)) = change_of("account", &rows[0]) else { panic!() };
        assert_eq!(account.facts.iter().map(|f| f.facet.as_str()).collect::<Vec<_>>(), ["name", "industry", "type", "employees", "location"]);
        assert_eq!(account.updated_at.unwrap().to_rfc3339(), "2026-10-01T10:00:00+00:00");
        assert_eq!(change_of("account", &rows[1]), Some(Change::Delete(ObjectRef::new("account", "001Aa00000B2cDeFGH"))));
        let case = serde_json::json!({ "Id": "500Aa00000C3dEfGHI", "CaseNumber": "00001042", "Subject": "Login loop", "Description": "I am sent back to the login page.",
            "Status": "New", "ContactId": "003Aa00000D4eFgHIJ", "AccountId": "001Aa00000A1bCdEFG", "CreatedDate": "2026-10-02T08:00:00.000+0000", "SystemModstamp": "2026-10-02T08:00:00.000+0000" });
        let Some(Change::Upsert(case)) = change_of("case", &case) else { panic!() };
        assert_eq!(case.owner, Some(ObjectRef::new("contact", "003Aa00000D4eFgHIJ")));
        assert_eq!(case.facts[1].content, "Salesforce case 00001042 (\"Login loop\") has the status New.");
    }

    #[test]
    fn the_query_continues_after_the_last_row_and_takes_no_text_from_a_cursor() {
        let k = &KINDS[0];
        assert_eq!(
            soql(k, k.fields, None, 50),
            "SELECT Id, Name, Industry, Type, BillingCity, BillingCountry, NumberOfEmployees, IsDeleted, SystemModstamp FROM Account ORDER BY SystemModstamp, Id LIMIT 50"
        );
        let q = soql(k, k.fields, Some(&(1_790_848_800_000, "001Aa00000A1bCdEFG".into())), 50);
        assert!(q.contains("WHERE SystemModstamp > 2026-10-01T10:00:00.000Z OR (SystemModstamp = 2026-10-01T10:00:00.000Z AND Id > '001Aa00000A1bCdEFG')"), "{q}");
        assert!(!sf_id("x' OR Name != '") && sf_id("001Aa00000A1bCdEFG") && sf_id("001Aa00000A1bCd"));
        assert!(sf_id(FIRST_ID));
        assert_eq!(soql(&KINDS[1], "Id", None, 5), "SELECT Id, IsDeleted, SystemModstamp FROM Contact ORDER BY SystemModstamp, Id LIMIT 5");
    }

    #[test]
    fn cases_alone_keep_the_owners_they_live_with() {
        let api = Api::bearer(std::sync::Arc::new(crate::testing::NoNetwork), "https://acme.my.salesforce.com", &Secret::new("x"));
        let names = |objects: &[&str]| -> Vec<&'static str> {
            let objects: Vec<String> = objects.iter().map(|o| o.to_string()).collect();
            Salesforce::new(api.clone(), &objects).unwrap().descriptor().objects.iter().map(|o| o.name).collect()
        };
        assert_eq!(names(&["case"]), ["account", "contact", "case"]);
        assert_eq!(names(&["contact", "case"]), ["account", "contact", "case"]);
        assert_eq!(names(&["contact"]), ["contact"]);
        assert_eq!(names(&[]), ["account", "contact", "case"]);
    }
}
