// SPDX-License-Identifier: Apache-2.0
//! Salesforce (TR-TPL-06), a thinner provider: accounts, contacts and cases from the REST
//! API's `queryAll`, which also returns rows in the recycle bin (`IsDeleted`), so deletions
//! are reported for as long as Salesforce keeps them there (15 days).
//!
//! Each pull is one SOQL query ordered by `SystemModstamp, Id` that continues after the last
//! row handed over, so a page can be asked for again and gives the same rows. A case lives in
//! the subject of its contact, else of its account, else in its own.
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
}

pub struct Salesforce {
    api: Api,
    kinds: Vec<&'static Kind>,
}

impl Salesforce {
    pub fn new(api: Api, objects: &[String]) -> anyhow::Result<Salesforce> {
        if let Some(unknown) = objects.iter().find(|o| !KINDS.iter().any(|k| k.object == o.as_str())) {
            anyhow::bail!("salesforce has no object type {unknown:?} (known: account, contact, case)");
        }
        Ok(Salesforce { api, kinds: KINDS.iter().filter(|k| objects.is_empty() || objects.iter().any(|o| o == k.object)).collect() })
    }
}

pub fn descriptor() -> Descriptor {
    Descriptor {
        kind: KIND,
        objects: vec![
            ObjectType { name: "account", owns_subject: true, deletions: Deletions::Reported },
            ObjectType { name: "contact", owns_subject: true, deletions: Deletions::Reported },
            ObjectType { name: "case", owns_subject: false, deletions: Deletions::Reported },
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
    Some(Change::Upsert(ExternalItem { object, owner, updated_at: stamp(r, "SystemModstamp"), facts, partial: false }))
}

/// The query of one pull.
fn soql(k: &Kind, mark: Option<&(i64, String)>, limit: usize) -> String {
    let after = match mark {
        Some((ms, id)) if sf_id(id) => {
            let t = DateTime::<Utc>::from_timestamp_millis(*ms).unwrap_or(DateTime::UNIX_EPOCH).format("%Y-%m-%dT%H:%M:%S%.3fZ");
            format!(" WHERE SystemModstamp > {t} OR (SystemModstamp = {t} AND Id > '{id}')")
        }
        _ => String::new(),
    };
    format!("SELECT {}, IsDeleted, SystemModstamp FROM {}{after} ORDER BY SystemModstamp, Id LIMIT {limit}", k.fields, k.sobject)
}

#[async_trait]
impl ContextProvider for Salesforce {
    fn descriptor(&self) -> Descriptor {
        let mut d = descriptor();
        d.objects.retain(|o| self.kinds.iter().any(|k| k.object == o.name));
        d
    }

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
        let mut c: Cursor = read_cursor(cursor)?;
        if c.step >= self.kinds.len() || c.marks.values().any(|(_, id)| !sf_id(id)) {
            return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
        }
        let limit = limit.clamp(1, 2000);
        let k = self.kinds[c.step];
        let (v, _) = self.api.get(&format!("/services/data/{API}/queryAll?q={}", enc(&soql(k, c.marks.get(k.object), limit)))).await?;
        let rows = v["records"].as_array().cloned().unwrap_or_default();
        let changes = rows.iter().filter_map(|r| change_of(k.object, r)).collect();
        if let Some((Some(t), Some(id))) = rows.last().map(|r| (stamp(r, "SystemModstamp"), id_of(r, "Id"))) {
            c.marks.insert(k.object.into(), (t.timestamp_millis(), id));
        }
        let mut done = false;
        if rows.len() < limit {
            c.step += 1;
            if c.step == self.kinds.len() {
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
            soql(k, None, 50),
            "SELECT Id, Name, Industry, Type, BillingCity, BillingCountry, NumberOfEmployees, IsDeleted, SystemModstamp FROM Account ORDER BY SystemModstamp, Id LIMIT 50"
        );
        let q = soql(k, Some(&(1_790_848_800_000, "001Aa00000A1bCdEFG".into())), 50);
        assert!(q.contains("WHERE SystemModstamp > 2026-10-01T10:00:00.000Z OR (SystemModstamp = 2026-10-01T10:00:00.000Z AND Id > '001Aa00000A1bCdEFG')"), "{q}");
        assert!(!sf_id("x' OR Name != '") && sf_id("001Aa00000A1bCdEFG") && sf_id("001Aa00000A1bCd"));
    }
}
