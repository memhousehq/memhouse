// SPDX-License-Identifier: Apache-2.0
//! Zendesk Support (TPL-07, TR-TPL-06): end users and their tickets, from the cursor-based
//! incremental exports.
//!
//! - `GET /api/v2/incremental/users/cursor.json`: every user created or changed since the
//!   cursor. An end user is a subject; a user who is no longer active (deleted in Zendesk) is
//!   a deletion. Agents and administrators are staff, not subjects, and are left out.
//! - `GET /api/v2/incremental/tickets/cursor.json`: every ticket created or changed. A ticket
//!   lives in its requester's subject: what was said (the description, each public comment
//!   from `GET /api/v2/tickets/<id>/comments.json`) as episodic memory, its status, priority
//!   and type as facts that are superseded when they change. A ticket with the status
//!   `deleted` is a deletion.
//! - When tickets are pulled and users are not, users stay a type of the provider and their
//!   export is still read for deletions only: a ticket is written into its requester's
//!   subject, and a user deleted in Zendesk still erases that subject.
//!
//! Authentication is an API token with the account's e-mail address (HTTP Basic,
//! `<email>/token:<token>`), or an OAuth access token (bearer) when no account is configured.
//! Not covered: organizations as subjects, private comments (internal notes are not
//! imported), attachments, satisfaction ratings, the help centre.

use crate::http::{enc, id_of, read_cursor, text, time, write_cursor, Api};
use async_trait::async_trait;
use memhouse_core::provider::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const KIND: &str = "zendesk";
/// Pages of 100 comments read for one ticket; a longer thread is imported up to here.
const COMMENT_PAGES: usize = 10;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    /// 0: users, 1: tickets.
    #[serde(default)]
    phase: u8,
    #[serde(default)]
    users: Option<String>,
    #[serde(default)]
    tickets: Option<String>,
    /// Where the users' export stands when it is read for deletions only (users are not
    /// pulled). Kept apart from `users`: users whose facts were passed over here are still
    /// ahead of that cursor when the configuration asks for users later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_deletions: Option<String>,
}

pub struct Zendesk {
    api: Api,
    users: bool,
    tickets: bool,
}

impl Zendesk {
    pub fn new(api: Api, objects: &[String]) -> anyhow::Result<Zendesk> {
        if let Some(unknown) = objects.iter().find(|o| !["user", "ticket"].contains(&o.as_str())) {
            anyhow::bail!("zendesk has no object type {unknown:?} (known: user, ticket)");
        }
        let has = |o: &str| objects.is_empty() || objects.iter().any(|x| x == o);
        Ok(Zendesk { api, users: has("user"), tickets: has("ticket") })
    }
}

pub fn descriptor() -> Descriptor {
    Descriptor {
        kind: KIND,
        objects: vec![
            ObjectType { name: "user", owns_subject: true, deletions: Deletions::Reported },
            ObjectType { name: "ticket", owns_subject: false, deletions: Deletions::Reported },
        ],
        // Every Zendesk account has its own host: there is no default.
        default_base_url: None,
    }
}

/// An end user as the incremental export returns one; `None` for staff.
pub fn user_change(u: &Value) -> Option<Change> {
    let id = id_of(u, "id")?;
    if text(u, "role").as_deref() != Some("end-user") {
        return None;
    }
    let object = ObjectRef::new("user", id.clone());
    if u.get("active").and_then(Value::as_bool) == Some(false) {
        return Some(Change::Delete(object));
    }
    let name = text(u, "name");
    let who = match &name {
        Some(n) => format!("{n} (Zendesk user {id})"),
        None => format!("Zendesk user {id}"),
    };
    let mut facts = vec![];
    if let Some(n) = &name {
        facts.push(ExternalFact::semantic("name", format!("Zendesk user {id} is {n}.")));
    }
    if let Some(v) = id_of(u, "organization_id") {
        facts.push(ExternalFact::semantic("organization", format!("{who} belongs to the Zendesk organization {v}.")));
    }
    if let Some(v) = text(u, "time_zone") {
        facts.push(ExternalFact::semantic("time_zone", format!("{who} is in the time zone {v}.")));
    }
    if let Some(v) = text(u, "locale") {
        facts.push(ExternalFact::semantic("locale", format!("{who} uses the locale {v}.")));
    }
    let tags: Vec<&str> = u["tags"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !tags.is_empty() {
        facts.push(ExternalFact::semantic("tags", format!("{who} is tagged {} in Zendesk.", tags.join(", "))));
    }
    if u.get("suspended").and_then(Value::as_bool) == Some(true) {
        facts.push(ExternalFact::semantic("suspended", format!("{who} is suspended in Zendesk.")));
    }
    Some(Change::Upsert(ExternalItem { object, owner: None, updated_at: time(u, "updated_at"), facts, partial: false }))
}

/// A ticket with its public comments. `complete` is false when the thread was longer than
/// what was read: then nothing of it is taken for removed.
pub fn ticket_change(t: &Value, comments: &[Value], complete: bool) -> Option<Change> {
    let id = id_of(t, "id")?;
    let object = ObjectRef::new("ticket", id.clone());
    if text(t, "status").as_deref() == Some("deleted") {
        return Some(Change::Delete(object));
    }
    let requester = id_of(t, "requester_id");
    let subject = text(t, "subject");
    let what = match &subject {
        Some(s) => format!("Zendesk ticket {id} (\"{s}\")"),
        None => format!("Zendesk ticket {id}"),
    };
    // The description is the ticket's first comment, and that one can be an internal note (a
    // ticket an agent opened with a private comment): then it is not imported, like any other
    // internal note. `is_public` is false while no comment of the ticket is public.
    let opening = comments.first();
    let opened_in_private = t.get("is_public").and_then(Value::as_bool) == Some(false) || opening.and_then(|c| c.get("public")).and_then(Value::as_bool) == Some(false);
    let description = text(t, "description").filter(|_| !opened_in_private);
    let mut facts = vec![];
    if let Some(d) = &description {
        facts.push(ExternalFact::episodic("description", format!("{what} was opened by the requester with the message: {d}"), time(t, "created_at")));
    }
    for key in ["status", "priority", "type"] {
        if let Some(v) = text(t, key) {
            facts.push(ExternalFact::semantic(key, format!("{what} has the {key} {v}.")));
        }
    }
    for (i, c) in comments.iter().enumerate() {
        let (Some(cid), Some(body)) = (id_of(c, "id"), text(c, "body").or_else(|| text(c, "plain_body"))) else { continue };
        // Internal notes are the support team's own: not imported.
        if c.get("public").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        // The first comment of a ticket is its description: that one comment, not a later one
        // that happens to say the same.
        if i == 0 && description.as_deref() == Some(body.as_str()) {
            continue;
        }
        let by = if id_of(c, "author_id").is_some() && id_of(c, "author_id") == requester { "the requester" } else { "a support agent" };
        facts.push(ExternalFact::episodic(format!("comment:{cid}"), format!("On {what}, {by} wrote: {body}"), time(c, "created_at")));
    }
    Some(Change::Upsert(ExternalItem { object, owner: requester.map(|r| ObjectRef::new("user", r)), updated_at: time(t, "updated_at"), facts, partial: !complete }))
}

impl Zendesk {
    async fn comments(&self, ticket: &str) -> Result<(Vec<Value>, bool), ProviderError> {
        let mut out = vec![];
        let (mut v, _) = self.api.get(&format!("/api/v2/tickets/{}/comments.json?per_page=100", enc(ticket))).await?;
        for page in 1..=COMMENT_PAGES {
            out.extend(v["comments"].as_array().cloned().unwrap_or_default());
            match v["next_page"].as_str().map(String::from) {
                None => return Ok((out, true)),
                // The last page that is read: the one after it is not asked for, so its
                // failure cannot cost the pages that were read.
                Some(_) if page == COMMENT_PAGES => break,
                Some(next) => v = self.api.get_url(&next).await?.0,
            }
        }
        Ok((out, false))
    }

    async fn export(&self, what: &str, cursor: &Option<String>, limit: usize) -> Result<Value, ProviderError> {
        let from = match cursor {
            Some(c) => format!("cursor={}", enc(c)),
            None => "start_time=0".to_string(),
        };
        Ok(self.api.get(&format!("/api/v2/incremental/{what}/cursor.json?per_page={}&{from}", limit.clamp(1, 1000))).await?.0)
    }
}

#[async_trait]
impl ContextProvider for Zendesk {
    fn descriptor(&self) -> Descriptor {
        let mut d = descriptor();
        // Users also when only tickets are pulled: a ticket's owner is a user, and the sync
        // engine leaves out an object whose owner's type the provider does not name.
        d.objects.retain(|o| o.name == "user" || self.tickets);
        d
    }

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
        let mut c: Cursor = read_cursor(cursor)?;
        if c.phase > 1 {
            return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
        }
        let mut changes = vec![];
        let end = |v: &Value| v.get("end_of_stream").and_then(Value::as_bool).unwrap_or(true);
        if c.phase == 0 {
            // Without users in the selection the export is read all the same, for the users
            // who are gone: their subjects hold the tickets that are pulled (TPL-07).
            let at = if self.users { &mut c.users } else { &mut c.user_deletions };
            let v = self.export("users", at, limit).await?;
            changes.extend(v["users"].as_array().into_iter().flatten().filter_map(user_change).filter(|c| self.users || matches!(c, Change::Delete(_))));
            if let Some(next) = text(&v, "after_cursor") {
                *at = Some(next);
            }
            let mut done = false;
            if end(&v) {
                c.phase = 1;
                done = !self.tickets;
                if done {
                    c.phase = 0;
                }
            }
            return Ok(Page { changes, next_cursor: write_cursor(&c), done });
        }
        let mut done = !self.tickets;
        if self.tickets {
            let v = self.export("tickets", &c.tickets, limit).await?;
            for t in v["tickets"].as_array().into_iter().flatten() {
                let Some(id) = id_of(t, "id") else { continue };
                let (comments, complete) = if text(t, "status").as_deref() == Some("deleted") { (vec![], true) } else { self.comments(&id).await? };
                changes.extend(ticket_change(t, &comments, complete));
            }
            if let Some(next) = text(&v, "after_cursor") {
                c.tickets = Some(next);
            }
            done = end(&v);
        }
        if done {
            c.phase = 0;
        }
        Ok(Page { changes, next_cursor: write_cursor(&c), done })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memhouse_core::MemoryKind;

    fn facets(c: &Change) -> Vec<String> {
        let Change::Upsert(item) = c else { panic!("{c:?}") };
        item.facts.iter().map(|f| f.facet.clone()).collect()
    }

    #[test]
    fn a_ticket_opened_with_an_internal_note_does_not_give_its_description() {
        let ticket = |public: Option<bool>| {
            let mut t =
                serde_json::json!({ "id": 9, "requester_id": 7001, "subject": "Chargeback", "description": "Internal: the customer disputes invoice 44.", "status": "open" });
            if let Some(p) = public {
                t["is_public"] = p.into();
            }
            t
        };
        let note = serde_json::json!({ "id": 1, "author_id": 5, "body": "Internal: the customer disputes invoice 44.", "public": false });
        let reply = serde_json::json!({ "id": 2, "author_id": 5, "body": "We are looking into your invoice.", "public": true });
        // The opening comment is private: neither it nor the description made of it is taken.
        let private = ticket_change(&ticket(None), &[note.clone(), reply.clone()], true).unwrap();
        assert_eq!(facets(&private), ["status", "comment:2"]);
        let Change::Upsert(item) = &private else { unreachable!() };
        assert!(item.facts.iter().all(|f| !f.content.contains("disputes invoice 44")), "{item:?}");
        // The same when only the ticket says so (no comment of it is public).
        assert_eq!(facets(&ticket_change(&ticket(Some(false)), &[], true).unwrap()), ["status"]);
        // A public opening comment is the description, once.
        let mut open = note.clone();
        open["public"] = true.into();
        assert_eq!(facets(&ticket_change(&ticket(Some(true)), &[open, reply], true).unwrap()), ["description", "status", "comment:2"]);
    }

    #[test]
    fn a_later_comment_that_repeats_the_opening_message_is_kept() {
        let t = serde_json::json!({ "id": 9, "requester_id": 7001, "description": "It still does not work.", "status": "open" });
        let c = |id: u64| serde_json::json!({ "id": id, "author_id": 7001, "body": "It still does not work.", "public": true });
        assert_eq!(facets(&ticket_change(&t, &[c(1), c(2)], true).unwrap()), ["description", "status", "comment:2"]);
    }

    #[test]
    fn end_users_are_subjects_and_inactive_ones_are_deletions() {
        let v: Value = serde_json::from_str(include_str!("../fixtures/zendesk_users.json")).unwrap();
        let changes: Vec<Change> = v["users"].as_array().unwrap().iter().filter_map(user_change).collect();
        // Three users in the fixture: an end user, an agent (left out), a deleted end user.
        assert_eq!(changes.len(), 2);
        let Change::Upsert(item) = &changes[0] else { panic!("{changes:?}") };
        assert_eq!(item.object, ObjectRef::new("user", "7001"));
        assert_eq!(item.facts.iter().map(|f| f.facet.as_str()).collect::<Vec<_>>(), ["name", "organization", "time_zone", "locale", "tags"]);
        assert!(item.facts.iter().all(|f| !f.content.contains('@')), "an e-mail address is not made a fact");
        assert_eq!(changes[1], Change::Delete(ObjectRef::new("user", "7003")));
    }

    #[test]
    fn a_ticket_is_what_was_said_and_how_it_stands() {
        let v: Value = serde_json::from_str(include_str!("../fixtures/zendesk_ticket.json")).unwrap();
        let comments = v["comments"].as_array().unwrap();
        let Some(Change::Upsert(item)) = ticket_change(&v["ticket"], comments, true) else { panic!() };
        assert_eq!(item.owner, Some(ObjectRef::new("user", "7001")));
        let facets: Vec<&str> = item.facts.iter().map(|f| f.facet.as_str()).collect();
        // The first comment repeats the description and the private note is left out.
        assert_eq!(facets, ["description", "status", "priority", "type", "comment:9102"]);
        assert_eq!(item.facts[0].kind, MemoryKind::Episodic);
        assert_eq!(item.facts[1].content, "Zendesk ticket 3301 (\"Invoice shows the wrong plan\") has the status open.");
        assert!(item.facts[4].content.starts_with("On Zendesk ticket 3301 (\"Invoice shows the wrong plan\"), a support agent wrote: "));
        assert!(!item.partial);
        assert!(matches!(ticket_change(&serde_json::json!({ "id": 5, "status": "deleted" }), &[], true), Some(Change::Delete(_))));
    }

    #[test]
    fn tickets_alone_keep_the_user_they_live_with() {
        let api = Api::bearer(std::sync::Arc::new(crate::testing::NoNetwork), "https://acme.zendesk.com", &Secret::new("x"));
        let names = |objects: &[&str]| -> Vec<&'static str> {
            let objects: Vec<String> = objects.iter().map(|o| o.to_string()).collect();
            Zendesk::new(api.clone(), &objects).unwrap().descriptor().objects.iter().map(|o| o.name).collect()
        };
        assert_eq!(names(&["ticket"]), ["user", "ticket"]);
        assert_eq!(names(&["user"]), ["user"]);
        assert_eq!(names(&[]), ["user", "ticket"]);
    }
}
