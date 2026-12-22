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
//! - Tickets settle commitments (TR-TPL-05): a ticket whose status is `solved` or `closed`
//!   fulfils the commitments that name it, and a deleted one cancels them. Zendesk has no
//!   state for "closed without a solution" (a ticket is closed only after it was solved), so
//!   nothing else cancels.
//! - `GET /api/v2/help_center/incremental/articles`: help-centre articles, only when the
//!   object type `article` is asked for (it is not pulled by default). A published article
//!   that everyone may read becomes organisation knowledge: `document` memory in the subject
//!   `<prefix>help_center:articles`, not in any customer's. A draft, and an article limited
//!   to a user segment, is not imported, and one that becomes either is deleted here. The
//!   export does not list deleted articles: they are found by comparing the ids of
//!   `GET /api/v2/help_center/articles` with what was imported. Built against the public
//!   documentation of these two routes and a mock account, not against a real help centre.
//!
//! Authentication is an API token with the account's e-mail address (HTTP Basic,
//! `<email>/token:<token>`), or an OAuth access token (bearer) when no account is configured.
//! Not covered: organizations as subjects, private comments (internal notes are not
//! imported), attachments, satisfaction ratings, article translations, comments and
//! attachments of articles.

use crate::http::{enc, id_of, read_cursor, text, time, write_cursor, Api};
use async_trait::async_trait;
use memhouse_core::provider::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const KIND: &str = "zendesk";
/// Pages of 100 comments read for one ticket; a longer thread is imported up to here.
const COMMENT_PAGES: usize = 10;
/// The object types it pulls, and so those a configuration may name.
pub const PULLED: [&str; 3] = ["user", "ticket", "article"];
/// The object that stands for the help centre as a whole: its subject holds the articles.
pub const HELP_CENTER: &str = "help_center";
/// The one help centre of an account.
pub const HELP_CENTER_ID: &str = "articles";
/// Articles asked for in one request of the export, whatever a page of the sync holds.
const ARTICLE_PAGE: usize = 100;
/// An article's text is imported up to this many characters, in parts of `ARTICLE_PART`.
pub const ARTICLE_CHARS: usize = 24_000;
pub const ARTICLE_PART: usize = 2_000;

/// Where the articles' export stands: the change time (whole seconds, as the export counts)
/// and the articles of that second already handed over. The export is asked from that second
/// again, and those are passed over. By their ids, not by the highest of them: the API orders
/// by time, and does not say how it orders articles of one second. And by what they said
/// ([`article_state`]): one that changes again within that second comes back with the same id
/// and time, and may be a draft by then.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ArticleMark {
    at: i64,
    #[serde(default)]
    seen: BTreeMap<u64, String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    /// 0: users, 1: tickets, 2: articles.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    articles: Option<ArticleMark>,
}

pub struct Zendesk {
    api: Api,
    users: bool,
    tickets: bool,
    articles: bool,
}

impl Zendesk {
    pub fn new(api: Api, objects: &[String]) -> anyhow::Result<Zendesk> {
        if let Some(unknown) = objects.iter().find(|o| !PULLED.contains(&o.as_str())) {
            anyhow::bail!("zendesk pulls no object type {unknown:?} (it pulls: user, ticket, and article when asked for)");
        }
        let has = |o: &str| objects.is_empty() || objects.iter().any(|x| x == o);
        // Articles are opt-in: a provider added before they existed, or without naming its
        // object types, does not start importing a help centre.
        Ok(Zendesk { api, users: has("user"), tickets: has("ticket"), articles: objects.iter().any(|x| x == "article") })
    }

    /// The phase after `phase` that this configuration pulls; 0 when the round is over.
    fn next(&self, phase: u8) -> u8 {
        match phase {
            0 if self.tickets => 1,
            0 | 1 if self.articles => 2,
            _ => 0,
        }
    }

    /// Users are read whenever users or tickets are pulled: a ticket lives in its
    /// requester's subject, and a user deleted in Zendesk erases it.
    fn reads_users(&self) -> bool {
        self.users || self.tickets
    }
}

pub fn descriptor() -> Descriptor {
    Descriptor {
        kind: KIND,
        objects: vec![
            ObjectType { name: "user", owns_subject: true, deletions: Deletions::Reported, settles: false, public_only: false },
            // A solved or closed ticket fulfils what was promised about it (TR-TPL-05).
            ObjectType { name: "ticket", owns_subject: false, deletions: Deletions::Reported, settles: true, public_only: false },
            // The help centre itself is never pulled or deleted: it is the owner whose
            // subject the articles are kept in (the org partition, TPL-02).
            ObjectType { name: HELP_CENTER, owns_subject: true, deletions: Deletions::Reported, settles: false, public_only: false },
            ObjectType { name: "article", owns_subject: false, deletions: Deletions::Snapshot, settles: false, public_only: true },
        ],
        // Every Zendesk account has its own host: there is no default.
        default_base_url: None,
    }
}

/// The text of an HTML fragment (an article's body): what a reader of the page would read.
///
/// - Elements whose content is not text for a reader are dropped with their content:
///   `script`, `style`, `template`, `noscript`, `iframe`, `object`, `svg`, `head`, `title`,
///   and comments. One that is never closed is dropped to the end.
/// - Every other tag is dropped and its content kept; a tag that ends a block (`p`, `br`,
///   `li`, a heading, ...) ends a line.
/// - Character references are decoded after the tags are gone, so `&lt;script&gt;` is the
///   text `<script>`, never a tag. Control characters are dropped, runs of blanks collapse.
/// - At most `max` characters.
///
/// The result is text for the write gate, not markup: it is redacted, screened for
/// injection and stored like any other write.
pub fn html_text(html: &str, max: usize) -> String {
    const DROPPED: [&str; 9] = ["script", "style", "template", "noscript", "iframe", "object", "svg", "head", "title"];
    const BLOCKS: [&str; 22] =
        ["p", "br", "div", "li", "ul", "ol", "tr", "table", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "pre", "section", "article", "hr", "dt", "dd", "td"];
    let lower = html.to_ascii_lowercase();
    let b = html.as_bytes();
    let mut text = String::with_capacity(html.len().min(max * 2));
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            // Up to the next tag, as it is (UTF-8 is kept whole: `<` is never inside a character).
            let end = html[i..].find('<').map(|n| i + n).unwrap_or(b.len());
            text.push_str(&html[i..end]);
            i = end;
            continue;
        }
        if lower[i..].starts_with("<!--") {
            i = lower[i + 4..].find("-->").map(|n| i + 4 + n + 3).unwrap_or(b.len());
            continue;
        }
        let name_at = if b.get(i + 1) == Some(&b'/') { i + 2 } else { i + 1 };
        // Not a tag (`a < b`): the character itself.
        if !b.get(name_at).is_some_and(|c| c.is_ascii_alphabetic()) && !matches!(b.get(i + 1), Some(b'!') | Some(b'?')) {
            text.push('<');
            i += 1;
            continue;
        }
        let name: String = lower[name_at..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        let close = html[i..].find('>').map(|n| i + n + 1).unwrap_or(b.len());
        if name_at == i + 1 && DROPPED.contains(&name.as_str()) {
            // To the end of the element; of the document when it is never closed.
            let end_tag = format!("</{name}");
            i = lower[close.min(b.len())..].find(&end_tag).map(|n| close + n).map(|at| html[at..].find('>').map(|n| at + n + 1).unwrap_or(b.len())).unwrap_or(b.len());
            text.push(' ');
            continue;
        }
        text.push(if BLOCKS.contains(&name.as_str()) { '\n' } else { ' ' });
        i = close;
    }
    // Character references, once: what they decode to is text and is not read again.
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // A reference is short and ASCII: looked for in the next few bytes only.
        let end = rest.as_bytes().iter().take(12).position(|b| *b == b';');
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .map(|h| u32::from_str_radix(h, 16))
                    .or_else(|| name.strip_prefix('#').map(|d| d.parse::<u32>()))
                    .and_then(Result::ok)
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, e + 1))
        });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    // Lines trimmed and blanks collapsed; nothing a terminal or a prompt would act on.
    let mut lines: Vec<String> = vec![];
    for line in out.split('\n') {
        let words: Vec<&str> = line.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect();
        if !words.is_empty() {
            lines.push(words.join(" "));
        }
    }
    lines.join("\n").chars().take(max).collect()
}

/// `text` in parts of at most `size` characters, cut at the end of a line or a word where
/// there is one in the second half of a part.
fn parts(text: &str, size: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = vec![];
    let mut at = 0;
    while at < chars.len() {
        let mut end = (at + size).min(chars.len());
        if end < chars.len() {
            let half = at + size / 2;
            if let Some(cut) = (half..end).rev().find(|i| chars[*i] == '\n').or_else(|| (half..end).rev().find(|i| chars[*i] == ' ')) {
                end = cut + 1;
            }
        }
        let part: String = chars[at..end].iter().collect();
        if !part.trim().is_empty() {
            out.push(part.trim().to_string());
        }
        at = end;
    }
    out
}

/// Whether an article is one to import: published, and readable by everyone. An article
/// that does not say it is not a draft is taken for one. Its audience is one segment
/// (`user_segment_id`) or a list of them (`user_segment_ids`): both must name none.
fn article_is_public(a: &Value) -> bool {
    a.get("draft").and_then(Value::as_bool) == Some(false)
        && a.get("user_segment_id").is_none_or(Value::is_null)
        && a.get("user_segment_ids").is_none_or(|ids| ids.is_null() || ids.as_array().is_some_and(Vec::is_empty))
}

/// A digest of what is read of an article: two versions of one that differ in it are two
/// changes, whatever their times.
fn article_state(a: &Value) -> String {
    let read = ["draft", "user_segment_id", "user_segment_ids", "title", "name", "body", "label_names"].map(|k| &a[k]);
    memhouse_core::engine::content_hash(&serde_json::json!(read).to_string())
}

/// A help-centre article as the export returns one. A draft, and an article limited to a
/// user segment, is a deletion: it is not imported, and what was imported of it goes.
pub fn article_change(a: &Value) -> Option<Change> {
    let id = id_of(a, "id")?;
    let object = ObjectRef::new("article", id.clone());
    if !article_is_public(a) {
        return Some(Change::Delete(object));
    }
    // A title is text, but it comes from the same editor: read the same way, on one line.
    let title = html_text(&text(a, "title").or_else(|| text(a, "name")).unwrap_or_default(), 200).replace('\n', " ");
    let what = if title.is_empty() { format!("Help-centre article {id}") } else { format!("Help-centre article \"{title}\"") };
    let body = parts(&html_text(&text(a, "body").unwrap_or_default(), ARTICLE_CHARS), ARTICLE_PART);
    let mut tags = vec!["help-centre".to_string()];
    for l in a["label_names"].as_array().into_iter().flatten().filter_map(Value::as_str).take(10) {
        let l: String = l.trim().chars().filter(|c| !c.is_control()).take(50).collect();
        if !l.is_empty() && !tags.contains(&l) {
            tags.push(l);
        }
    }
    let n = body.len();
    let facts = body
        .into_iter()
        .enumerate()
        .map(|(i, part)| ExternalFact {
            facet: format!("body:{}", i + 1),
            content: if n == 1 { format!("{what}: {part}") } else { format!("{what} (part {} of {n}): {part}", i + 1) },
            kind: memhouse_core::MemoryKind::Document,
            occurred_at: time(a, "updated_at"),
            structured: None,
            tags: tags.clone(),
        })
        .collect();
    Some(Change::Upsert(ExternalItem { object, owner: Some(ObjectRef::new(HELP_CENTER, HELP_CENTER_ID)), updated_at: time(a, "updated_at"), facts, partial: false, settles: None }))
}

/// What a ticket's status settles (TR-TPL-05): `solved` and `closed` fulfil. Only the status
/// the export returned is read; nothing is concluded from comments or tags.
pub fn ticket_settles(t: &Value) -> Option<Settlement> {
    matches!(text(t, "status").as_deref(), Some("solved") | Some("closed")).then(|| Settlement { outcome: Outcome::Fulfilled, at: time(t, "updated_at") })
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
    Some(Change::Upsert(ExternalItem { object, owner: None, updated_at: time(u, "updated_at"), facts, partial: false, settles: None }))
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
    Some(Change::Upsert(ExternalItem {
        object,
        owner: requester.map(|r| ObjectRef::new("user", r)),
        updated_at: time(t, "updated_at"),
        facts,
        partial: !complete,
        settles: ticket_settles(t),
    }))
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

impl Zendesk {
    /// One page of the articles' export after the cursor's mark, at most `limit` of them.
    async fn articles(&self, c: &mut Cursor, limit: usize) -> Result<(Vec<Change>, bool), ProviderError> {
        let mark = c.articles.clone().unwrap_or_default();
        let (v, _) = self.api.get(&format!("/api/v2/help_center/incremental/articles?start_time={}&per_page={ARTICLE_PAGE}&sort_by=updated_at&sort_order=asc", mark.at)).await?;
        let key = |a: &Value| Some((time(a, "updated_at")?.timestamp(), id_of(a, "id")?.parse::<u64>().ok()?));
        let returned = v["articles"].as_array().map(Vec::len).unwrap_or(0);
        // In order of time, whatever order the page came in; what the mark covers was handed
        // over before.
        let new = |&(at, id): &(i64, u64), a: &Value| at > mark.at || (at == mark.at && mark.seen.get(&id) != Some(&article_state(a)));
        let mut fresh: Vec<((i64, u64), &Value)> = v["articles"].as_array().into_iter().flatten().filter_map(|a| Some((key(a)?, a))).filter(|(k, a)| new(k, a)).collect();
        fresh.sort_by_key(|(k, _)| *k);
        let more_here = fresh.len() > limit;
        fresh.truncate(limit);
        // A full page with a next one: the export has more than it returned.
        let more_there = returned >= ARTICLE_PAGE && v["next_page"].is_string();
        match fresh.last() {
            Some(((at, _), _)) => {
                let mut seen = if *at == mark.at { mark.seen.clone() } else { BTreeMap::new() };
                seen.extend(fresh.iter().filter(|((t, _), _)| t == at).map(|((_, id), a)| (*id, article_state(a))));
                c.articles = Some(ArticleMark { at: *at, seen });
            }
            // A full page of articles that all changed in the mark's own second, and more
            // behind it: asking from that second again returns the same page. Said, not
            // skipped: going on one second later would pass over the articles behind it.
            None if more_there => {
                return Err(ProviderError::Invalid(format!("more than {ARTICLE_PAGE} help-centre articles changed in one second; the export cannot be read past them")))
            }
            None => {}
        }
        Ok((fresh.iter().filter_map(|(_, a)| article_change(a)).collect(), !more_here && !more_there))
    }
}

#[async_trait]
impl ContextProvider for Zendesk {
    fn descriptor(&self) -> Descriptor {
        let mut d = descriptor();
        // Users also when only tickets are pulled: a ticket's owner is a user, and the sync
        // engine leaves out an object whose owner's type the provider does not name. The
        // help centre goes with its articles for the same reason.
        d.objects.retain(|o| match o.name {
            "user" => self.reads_users(),
            "ticket" => self.tickets,
            _ => self.articles,
        });
        d
    }

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
        let mut c: Cursor = read_cursor(cursor)?;
        if c.phase > 2 {
            return Err(ProviderError::Invalid("the cursor is not one this provider gave".into()));
        }
        // A cursor may stand in a phase this configuration does not pull (the object types
        // changed since, or nothing but articles is pulled): go on with the next that is.
        let skip = match c.phase {
            0 => !self.reads_users(),
            1 => !self.tickets,
            _ => !self.articles,
        };
        if skip {
            let from = c.phase;
            c.phase = self.next(from);
            // Back at the start: a round is over, and an empty one says so.
            if c.phase <= from {
                c.phase = 0;
                return Ok(Page { changes: vec![], next_cursor: write_cursor(&c), done: true });
            }
        }
        let mut changes = vec![];
        let end = |v: &Value| v.get("end_of_stream").and_then(Value::as_bool).unwrap_or(true);
        let done = match c.phase {
            0 => {
                // Without users in the selection the export is read all the same, for the users
                // who are gone: their subjects hold the tickets that are pulled (TPL-07).
                let at = if self.users { &mut c.users } else { &mut c.user_deletions };
                let v = self.export("users", at, limit).await?;
                changes.extend(v["users"].as_array().into_iter().flatten().filter_map(user_change).filter(|c| self.users || matches!(c, Change::Delete(_))));
                if let Some(next) = text(&v, "after_cursor") {
                    *at = Some(next);
                }
                end(&v)
            }
            1 => {
                let v = self.export("tickets", &c.tickets, limit).await?;
                for t in v["tickets"].as_array().into_iter().flatten() {
                    let Some(id) = id_of(t, "id") else { continue };
                    let (comments, complete) = if text(t, "status").as_deref() == Some("deleted") { (vec![], true) } else { self.comments(&id).await? };
                    changes.extend(ticket_change(t, &comments, complete));
                }
                if let Some(next) = text(&v, "after_cursor") {
                    c.tickets = Some(next);
                }
                end(&v)
            }
            _ => {
                let (found, done) = self.articles(&mut c, limit).await?;
                changes = found;
                done
            }
        };
        // The phase is over: on to the next one this configuration pulls, or the round ends.
        let mut round_over = false;
        if done {
            c.phase = self.next(c.phase);
            round_over = c.phase == 0;
        }
        Ok(Page { changes, next_cursor: write_cursor(&c), done: round_over })
    }

    /// The ids of the articles that are published for everyone now: what is imported and
    /// not among them was deleted, archived, unpublished or restricted since.
    async fn snapshot(&self, object: &str, cursor: Option<&str>) -> Result<IdPage, ProviderError> {
        if object != "article" || !self.articles {
            return Err(ProviderError::Unsupported(format!("no snapshot of {object}")));
        }
        let after = cursor.map(|c| format!("&page[after]={}", enc(c))).unwrap_or_default();
        let (v, _) = self.api.get(&format!("/api/v2/help_center/articles?page[size]={ARTICLE_PAGE}{after}")).await?;
        // An answer without the list is not "no articles": taken for one, it would erase
        // every article that was imported.
        let Some(articles) = v["articles"].as_array() else {
            return Err(ProviderError::Invalid("the list of help-centre articles has no articles field".into()));
        };
        let ids = articles.iter().filter(|a| article_is_public(a)).filter_map(|a| id_of(a, "id")).collect();
        let more = v["meta"]["has_more"].as_bool() == Some(true);
        let next = text(&v["meta"], "after_cursor").filter(|_| more);
        if more && next.is_none() {
            return Err(ProviderError::Invalid("the list of help-centre articles says there is more and names no cursor".into()));
        }
        Ok(IdPage { ids, next_cursor: next })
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
    fn an_article_body_is_read_as_text() {
        let t = |html: &str| html_text(html, 10_000);
        assert_eq!(
            t("<h2>Reset</h2><p>Hold the <b>reset</b>&nbsp;button for 10&#160;s &amp; wait.</p><ul><li>One</li><li>Two</li></ul>"),
            "Reset\nHold the reset button for 10 s & wait.\nOne\nTwo"
        );
        // What is not text for a reader goes with its content, closed or not, in any case.
        assert_eq!(t("Before<script>steal(document.cookie)</script>After"), "Before After");
        assert_eq!(t("A<STYLE type=\"text/css\">p { color: red }</STYLE>B<!-- a note -->C"), "A BC");
        assert_eq!(t("Keep<script>never closed <p>lost</p>"), "Keep");
        assert_eq!(t("x<iframe src=\"https://evil.example\">inner</iframe>y<svg><text>drawn</text></svg>z"), "x y z");
        // A tag inside a tag, attributes with script in them, an unclosed tag: no markup is left.
        for hostile in [
            "<scr<script>ipt>alert(1)</scr</script>ipt>",
            "<img src=x onerror=\"alert(1)\">text",
            "<a href=\"javascript:alert(1)\">link</a>",
            "<p>open <b>never closed",
            "<div <p>odd</p>",
        ] {
            let out = t(hostile);
            assert!(!out.contains("<script") && !out.contains("onerror") && !out.contains("javascript:") && !out.contains("<img") && !out.contains("<a "), "{hostile} -> {out}");
        }
        // A reference decodes to text once: it never becomes a tag, and is not decoded again.
        assert_eq!(t("&lt;script&gt;alert(1)&lt;/script&gt;"), "<script>alert(1)</script>");
        assert_eq!(t("&amp;lt;b&amp;gt; &#x41;&#66; &unknown; & alone &#xD800; 5 < 6"), "&lt;b&gt; AB &unknown; & alone &#xD800; 5 < 6");
        // Control characters go, text in other scripts stays whole, and the length is bounded.
        assert_eq!(t("a\u{0}b\u{7}c\u{1b}[31m &#0;d"), "a b c [31m d");
        assert_eq!(t("<p>Grüße, 日本語</p>&é"), "Grüße, 日本語\n&é");
        assert_eq!(html_text(&"wörter ".repeat(100), 20).chars().count(), 20);
        assert_eq!(t(""), "");
    }

    #[test]
    fn only_a_published_article_for_everyone_is_imported() {
        let a = |extra: Value| {
            let mut v = serde_json::json!({ "id": 360001, "title": "Reset &amp; restart", "body": "<p>Hold the button.</p>", "updated_at": "2026-11-02T10:00:00Z", "label_names": ["routers", " ", "routers"] });
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            v
        };
        let Some(Change::Upsert(item)) = article_change(&a(serde_json::json!({ "draft": false, "user_segment_id": null }))) else { panic!() };
        assert_eq!((item.object.clone(), item.owner.clone()), (ObjectRef::new("article", "360001"), Some(ObjectRef::new(HELP_CENTER, HELP_CENTER_ID))));
        assert_eq!(item.facts.len(), 1);
        assert_eq!(
            (item.facts[0].facet.as_str(), item.facts[0].kind, item.facts[0].content.as_str()),
            ("body:1", MemoryKind::Document, "Help-centre article \"Reset & restart\": Hold the button.")
        );
        assert_eq!(item.facts[0].tags, ["help-centre", "routers"]);
        assert!(!item.partial && item.settles.is_none());
        // A draft, an article for a user segment, and one that does not say it is published.
        for not_public in [
            serde_json::json!({ "draft": true }),
            serde_json::json!({ "draft": false, "user_segment_id": 12 }),
            serde_json::json!({ "draft": false, "user_segment_id": null, "user_segment_ids": [12, 13] }),
            serde_json::json!({}),
        ] {
            assert_eq!(article_change(&a(not_public.clone())), Some(Change::Delete(ObjectRef::new("article", "360001"))), "{not_public}");
        }
        // An empty list of segments is everyone.
        assert!(matches!(article_change(&a(serde_json::json!({ "draft": false, "user_segment_id": null, "user_segment_ids": [] }))), Some(Change::Upsert(_))));
        // A long body comes in parts, cut between words, each with the title.
        let long = a(serde_json::json!({ "draft": false, "body": format!("<p>{}</p>", "The router has four ports. ".repeat(400)) }));
        let Some(Change::Upsert(item)) = article_change(&long) else { panic!() };
        assert!(item.facts.len() >= 5 && item.facts.len() <= ARTICLE_CHARS / ARTICLE_PART + 1, "{}", item.facts.len());
        assert!(
            item.facts.iter().enumerate().all(|(i, f)| f.facet == format!("body:{}", i + 1) && f.content.contains("(part ") && f.content.ends_with("ports.")),
            "{:?}",
            item.facts[1].content
        );
        let total: usize = item.facts.iter().map(|f| f.content.chars().count()).sum();
        assert!(total <= ARTICLE_CHARS + item.facts.len() * 80);
    }

    #[test]
    fn a_ticket_settles_only_in_the_statuses_zendesk_has_for_done() {
        let t = |status: &str| serde_json::json!({ "id": 9, "requester_id": 7001, "status": status, "updated_at": "2026-11-02T10:00:00Z" });
        for open in ["new", "open", "pending", "hold"] {
            let Some(Change::Upsert(item)) = ticket_change(&t(open), &[], true) else { panic!() };
            assert_eq!(item.settles, None, "{open}");
        }
        for done in ["solved", "closed"] {
            let Some(Change::Upsert(item)) = ticket_change(&t(done), &[], true) else { panic!() };
            assert_eq!(item.settles.map(|s| (s.outcome, s.at.map(|a| a.to_rfc3339()))), Some((Outcome::Fulfilled, Some("2026-11-02T10:00:00+00:00".into()))), "{done}");
        }
        // A deleted ticket is a deletion: the engine cancels what named it.
        assert!(matches!(ticket_change(&t("deleted"), &[], true), Some(Change::Delete(_))));
        // The descriptor says which types settle: tickets, and nothing else.
        assert_eq!(descriptor().objects.iter().filter(|o| o.settles).map(|o| o.name).collect::<Vec<_>>(), ["ticket"]);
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
        // Articles are opt-in, and bring the help centre they are kept with.
        assert_eq!(names(&["article"]), [HELP_CENTER, "article"]);
        assert_eq!(names(&["user", "ticket", "article"]), ["user", "ticket", HELP_CENTER, "article"]);
        let help_centre = Zendesk::new(api.clone(), &[HELP_CENTER.to_string()]).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(help_centre.contains("pulls no object type"), "{help_centre}");
    }
}
