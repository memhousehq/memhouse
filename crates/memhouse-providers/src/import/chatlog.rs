// SPDX-License-Identifier: Apache-2.0
//! Chat logs (PROF-10). Four shapes are recognised from the file itself:
//!
//! 1. **JSON Lines**, one message per line: `{"session_id", "role", "content", "timestamp"}`
//!    (also read: `conversation_id` or `thread_id`; `speaker` or `author`; `text` or
//!    `message`; `created_at` or `time`; and `user_id` for the subject). Messages of one
//!    session id with different `user_id`s are one conversation for each user;
//! 2. **a JSON list of conversations**: `[{"id", "user_id", "messages": [{"role", "content",
//!    "timestamp"}]}]`, or `{"conversations": [...]}`, or a bare list of messages (one
//!    conversation, or one for each `user_id` the messages name);
//! 3. **a ChatGPT data export** (`conversations.json`): a list of conversations each with a
//!    `mapping` of message nodes. The branch that ends in `current_node` is read; text parts
//!    are joined;
//! 4. **plain text**: lines that begin `<speaker>:`; a line without a speaker continues the
//!    message above it. One file is one conversation.
//!
//! Each conversation is ingested as one session of episodic rounds. `user`, `human` and
//! `customer` are read as the user; `assistant`, `ai`, `bot`, `chatgpt` and `agent` as the
//! assistant; `system`, `tool`, `function` and `developer` messages are reported as unmapped
//! (they are not something a person or the assistant said); any other speaker keeps its name
//! and the conversation is stored message by message.
//!
//! The subject is the record's `user_id` (`user:<id>`) or the `--subject` given: a chat log
//! says nothing else about whose memory it is. A message without text, or with content that
//! is not text (an image, a file, code output in a ChatGPT export), is reported as unmapped.

use super::{subject_of, text_of, time_of, Item, Mapped, Session};
use memhouse_core::error;
use memhouse_core::types::Message;
use serde_json::Value;

enum Role {
    Speaker(String),
    NotSpoken(String),
}

fn role_of(raw: &str) -> Role {
    match raw.trim().to_lowercase().as_str() {
        "user" | "human" | "customer" => Role::Speaker("user".into()),
        "assistant" | "ai" | "bot" | "chatgpt" | "agent" => Role::Speaker("assistant".into()),
        r @ ("system" | "tool" | "function" | "developer") => Role::NotSpoken(r.to_string()),
        "" => Role::NotSpoken("roleless".into()),
        _ => Role::Speaker(raw.trim().to_string()),
    }
}

/// One conversation being put together.
struct Draft {
    id: String,
    subject: Option<String>,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    messages: Vec<Message>,
    /// The position in the source of each message kept, so that one reported later (a
    /// conversation left without a subject) is reported where the reader will find it.
    indexes: Vec<usize>,
}

impl Draft {
    fn new(id: String, subject: Option<String>, started_at: Option<chrono::DateTime<chrono::Utc>>) -> Draft {
        Draft { id, subject, started_at, messages: vec![], indexes: vec![] }
    }
}

struct Mapper<'a> {
    m: Mapped,
    default_subject: Option<&'a str>,
    index: usize,
}

impl Mapper<'_> {
    /// Take one message of the source: counted, then kept in the draft or reported.
    fn message(&mut self, draft: &mut Draft, role: &str, content: Option<String>, at: Option<chrono::DateTime<chrono::Utc>>, id: Option<String>) {
        let index = self.index;
        self.index += 1;
        self.m.total += 1;
        let role = match role_of(role) {
            Role::Speaker(r) if r.len() <= 100 => r,
            Role::Speaker(_) => return self.m.skip("message", index, id, "the speaker's name is over 100 characters"),
            Role::NotSpoken(r) => return self.m.skip("message", index, id, format!("a {r} message is not something a person or the assistant said")),
        };
        match content {
            Some(content) => {
                draft.messages.push(Message { role, content, timestamp: at, id });
                draft.indexes.push(index);
            }
            None => self.m.skip("message", index, id, "the message has no text"),
        }
    }

    /// Close a conversation: a session, or its messages reported when it has no subject.
    fn close(&mut self, draft: Draft) {
        if draft.messages.is_empty() {
            return;
        }
        let Some(subject) = draft.subject.or_else(|| self.default_subject.map(String::from)) else {
            for (msg, index) in draft.messages.iter().zip(draft.indexes) {
                self.m.skip("message", index, msg.id.clone(), "the conversation names no user_id, and no --subject was given");
            }
            return;
        };
        let per_message = draft.messages.iter().any(|x| x.role != "user" && x.role != "assistant");
        self.m.items.push(Item::Session(Session { subject, session_id: format!("chatlog:{}", draft.id), started_at: draft.started_at, messages: draft.messages, per_message }));
    }
}

fn conversation_id(c: &Value, n: usize) -> String {
    text_of(c, &["session_id", "conversation_id", "thread_id", "id", "uuid"]).unwrap_or_else(|| format!("conversation-{}", n + 1))
}

/// The text of a ChatGPT export's message content, or why it has none.
fn chatgpt_text(content: &Value) -> Result<Option<String>, String> {
    match content["content_type"].as_str().unwrap_or("text") {
        "text" | "multimodal_text" => {
            let parts: Vec<&str> = content["parts"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|p| !p.trim().is_empty()).collect();
            let other = content["parts"].as_array().into_iter().flatten().any(|p| !p.is_string());
            match (parts.is_empty(), other) {
                (true, true) => Err("its content is not text (an image or a file)".into()),
                (true, false) => Ok(None),
                (false, _) => Ok(Some(parts.join("\n"))),
            }
        }
        other => Err(format!("its content is {other}, not text")),
    }
}

fn chatgpt(mapper: &mut Mapper<'_>, conversations: &[Value]) {
    for (n, c) in conversations.iter().enumerate() {
        let mapping = &c["mapping"];
        // From the node the conversation ended on back to its root: the branch that was kept.
        let mut branch = vec![];
        let mut at = c["current_node"].as_str().map(String::from);
        while let Some(id) = at.filter(|_| branch.len() < 100_000) {
            let node = &mapping[&id];
            branch.push(node.clone());
            at = node["parent"].as_str().map(String::from);
        }
        branch.reverse();
        let mut draft = Draft::new(conversation_id(c, n), None, time_of(c, &["create_time"]));
        for node in &branch {
            let msg = &node["message"];
            if msg.is_null() {
                continue;
            }
            let role = msg["author"]["role"].as_str().unwrap_or("");
            let id = text_of(msg, &["id"]);
            match chatgpt_text(&msg["content"]) {
                // The export's own scaffolding (an empty system message opens every
                // conversation): not a record. An empty message of any other author is one,
                // and is reported as a message without text.
                Ok(None) if role.trim().eq_ignore_ascii_case("system") => {}
                Ok(text) => mapper.message(&mut draft, role, text, time_of(msg, &["create_time"]), id),
                Err(why) => {
                    mapper.m.total += 1;
                    mapper.m.skip("message", mapper.index, id, why);
                    mapper.index += 1;
                }
            }
        }
        mapper.close(draft);
    }
}

fn conversations(mapper: &mut Mapper<'_>, list: &[Value]) {
    for (n, c) in list.iter().enumerate() {
        let mut draft = Draft::new(conversation_id(c, n), text_of(c, &["user_id"]).and_then(|u| subject_of("user", &u)), time_of(c, &["created_at", "timestamp", "create_time"]));
        for msg in c["messages"].as_array().into_iter().flatten() {
            let role = text_of(msg, &["role", "speaker", "author"]).unwrap_or_default();
            mapper.message(&mut draft, &role, text_of(msg, &["content", "text", "message"]), time_of(msg, &["timestamp", "created_at", "time"]), text_of(msg, &["id", "uuid"]));
        }
        mapper.close(draft);
    }
}

/// JSON Lines: one message per line.
fn lines(mapper: &mut Mapper<'_>, text: &str) -> anyhow::Result<()> {
    let mut messages = vec![];
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        messages.push(serde_json::from_str::<Value>(line).map_err(|e| error::invalid(format!("line {} is not a JSON object ({e})", n + 1)))?);
    }
    grouped(mapper, &messages, None);
    Ok(())
}

/// Messages that each say where they belong, grouped into conversations by their session id
/// and their `user_id`, in the order the conversations first appear. With `one` every message
/// is of that one session (a bare list of messages), and only the `user_id` divides them.
///
/// A session id alone does not make a conversation: two users' messages under one session id
/// are two conversations, each in its own user's subject, so that nobody's words are stored as
/// somebody else's memory. A message without a `user_id` (the assistant's lines usually have
/// none) belongs to the conversation of the message before it in its session.
fn grouped(mapper: &mut Mapper<'_>, messages: &[Value], one: Option<&str>) {
    // Each conversation with the `user_id` it was opened for or took later, as written.
    let mut drafts: Vec<(Draft, Option<String>)> = vec![];
    // The conversation each session's latest message went to.
    let mut latest: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    // Where a session's conversation of a user is, and which of a session's conversations no
    // user has claimed yet, in the order they were opened.
    let mut owned: std::collections::HashMap<(String, String), usize> = std::collections::HashMap::new();
    let mut unclaimed: std::collections::HashMap<String, Vec<usize>> = std::collections::HashMap::new();
    for msg in messages {
        let sid = one.map(String::from).or_else(|| text_of(msg, &["session_id", "conversation_id", "thread_id"])).unwrap_or_else(|| "session-1".into());
        let user = text_of(msg, &["user_id"]);
        let found = match &user {
            // The user's own conversation of this session, or one that no user has claimed yet
            // (it began with lines that name none): of the two, the one that was opened first.
            // Looked up, not searched for: an export has as many conversations as it has
            // sessions and users.
            Some(u) => {
                let own = owned.get(&(sid.clone(), u.clone())).copied();
                let free = unclaimed.get(&sid).and_then(|v| v.first().copied());
                match (own, free) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            }
            None => latest.get(&sid).copied(),
        };
        let at = found.unwrap_or_else(|| {
            drafts.push((Draft::new(sid.clone(), None, time_of(msg, &["timestamp", "created_at", "time"])), None));
            unclaimed.entry(sid.clone()).or_default().push(drafts.len() - 1);
            drafts.len() - 1
        });
        latest.insert(sid.clone(), at);
        let (draft, owner) = &mut drafts[at];
        if owner.is_none() && user.is_some() {
            draft.subject = user.as_deref().and_then(|u| subject_of("user", u));
            if let Some(free) = unclaimed.get_mut(&sid) {
                free.retain(|i| *i != at);
            }
            if let Some(u) = &user {
                owned.insert((sid.clone(), u.clone()), at);
            }
            *owner = user;
        }
        let role = text_of(msg, &["role", "speaker", "author"]).unwrap_or_default();
        mapper.message(draft, &role, text_of(msg, &["content", "text", "message"]), time_of(msg, &["timestamp", "created_at", "time"]), text_of(msg, &["id", "uuid"]));
    }
    for (draft, _) in drafts {
        mapper.close(draft);
    }
}

/// Plain text: `<speaker>: text`, continued by the lines below it.
fn plain(mapper: &mut Mapper<'_>, text: &str) {
    let mut turns: Vec<(String, String)> = vec![];
    let mut stray = 0;
    for line in text.lines() {
        let speaker = line.split_once(':').filter(|(s, _)| {
            let s = s.trim();
            !s.is_empty() && s.len() <= 40 && s.split_whitespace().count() <= 3 && s.chars().all(|c| c.is_alphanumeric() || " _-.'()".contains(c))
        });
        match (speaker, turns.last_mut()) {
            (Some((s, rest)), _) => turns.push((s.trim().to_string(), rest.trim().to_string())),
            (None, Some((_, body))) => {
                body.push('\n');
                body.push_str(line.trim_end());
            }
            (None, None) if !line.trim().is_empty() => stray += 1,
            (None, None) => {}
        }
    }
    for _ in 0..stray {
        mapper.m.total += 1;
        mapper.m.skip("line", mapper.index, None, "a line before the first `<speaker>:` belongs to no message");
        mapper.index += 1;
    }
    let mut draft = Draft::new("transcript".into(), None, None);
    for (speaker, body) in turns {
        mapper.message(&mut draft, &speaker, Some(body.trim().to_string()).filter(|b| !b.is_empty()), None, None);
    }
    mapper.close(draft);
}

pub(super) fn map(text: &str, default_subject: Option<&str>) -> anyhow::Result<Mapped> {
    let mut mapper = Mapper { m: Mapped::default(), default_subject, index: 0 };
    let trimmed = text.trim_start();
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(list)) if list.iter().any(|c| c.get("mapping").is_some()) => {
            mapper.m.notes.push("read as a ChatGPT data export: the branch each conversation ended on".into());
            chatgpt(&mut mapper, &list)
        }
        Ok(Value::Array(list)) if list.iter().any(|c| c.get("messages").is_some()) => conversations(&mut mapper, &list),
        // A bare list of messages is one conversation, or one for each `user_id` its messages name.
        Ok(Value::Array(list)) => grouped(&mut mapper, &list, Some("conversation-1")),
        Ok(Value::Object(o)) if o.get("conversations").is_some_and(Value::is_array) => {
            conversations(&mut mapper, o["conversations"].as_array().map(Vec::as_slice).unwrap_or_default())
        }
        Ok(Value::Object(o)) if o.get("messages").is_some_and(Value::is_array) => conversations(&mut mapper, &[Value::Object(o)]),
        // One JSON object that is a single message: a one-line JSON Lines file.
        Ok(Value::Object(_)) => lines(&mut mapper, text)?,
        Ok(_) => return Err(error::invalid("not a chat log: expected JSON Lines of messages, a list of conversations, a ChatGPT export, or `<speaker>: text` lines")),
        Err(_) if trimmed.starts_with('{') => lines(&mut mapper, text)?,
        Err(e) if trimmed.starts_with('[') => return Err(error::invalid(format!("not a chat log: the file starts as JSON but does not parse ({e})"))),
        Err(_) => plain(&mut mapper, text),
    }
    if mapper.m.total == 0 {
        return Err(error::invalid(
            "not a chat log: no message was found (expected JSON Lines of messages, a list of conversations, a ChatGPT export, or `<speaker>: text` lines)",
        ));
    }
    Ok(mapper.m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sessions(m: &Mapped) -> Vec<&Session> {
        m.items.iter().map(|i| if let Item::Session(s) = i { s } else { panic!() }).collect()
    }

    #[test]
    fn json_lines_group_by_session() {
        let text = [
            json!({ "session_id": "a", "user_id": "kim", "role": "user", "content": "Where is my order?", "timestamp": "2026-02-01T10:00:00Z" }),
            json!({ "session_id": "b", "role": "user", "content": "Second conversation" }),
            json!({ "session_id": "a", "role": "assistant", "content": "It ships tomorrow.", "timestamp": "2026-02-01T10:00:05Z" }),
            json!({ "session_id": "a", "role": "tool", "content": "{}" }),
        ]
        .map(|v| v.to_string())
        .join("\n");
        let m = map(&text, None).unwrap();
        // Session b has no user and no subject was given; the tool message is not spoken.
        assert_eq!((m.total, m.unmapped.len()), (4, 2));
        assert_eq!(m.unmapped.iter().map(|u| u.origin.index).collect::<Vec<_>>(), [3, 1]);
        let s = sessions(&m);
        assert_eq!((s.len(), s[0].subject.as_str(), s[0].session_id.as_str(), s[0].messages.len(), s[0].per_message), (1, "user:kim", "chatlog:a", 2, false));
        assert_eq!(sessions(&map(&text, Some("user:me")).unwrap()).len(), 2);
    }

    #[test]
    fn a_chatgpt_export_follows_the_branch_that_was_kept() {
        let export = json!([{ "title": "Trip", "create_time": 1_750_000_000.0, "conversation_id": "c1", "current_node": "n4", "mapping": {
            "root": { "message": null, "parent": null, "children": ["n1"] },
            "n1": { "message": { "id": "n1", "author": { "role": "system" }, "content": { "content_type": "text", "parts": [""] } }, "parent": "root" },
            "n2": { "message": { "id": "n2", "author": { "role": "user" }, "create_time": 1_750_000_001.0, "content": { "content_type": "text", "parts": ["Plan three days in Kyoto."] } }, "parent": "n1" },
            "n3x": { "message": { "id": "n3x", "author": { "role": "assistant" }, "content": { "content_type": "text", "parts": ["An answer that was regenerated."] } }, "parent": "n2" },
            "n3": { "message": { "id": "n3", "author": { "role": "assistant" }, "content": { "content_type": "text", "parts": ["Day one: Fushimi Inari."] } }, "parent": "n2" },
            "n4": { "message": { "id": "n4", "author": { "role": "user" }, "content": { "content_type": "multimodal_text", "parts": [{ "asset_pointer": "file-service://x" }] } }, "parent": "n3" }
        } }]);
        let m = map(&export.to_string(), Some("user:me")).unwrap();
        // The empty system message is scaffolding; the regenerated answer is on another branch.
        assert_eq!((m.total, m.unmapped.len()), (3, 1));
        assert_eq!(m.unmapped[0].reason, "its content is not text (an image or a file)");
        let s = sessions(&m);
        assert_eq!(s[0].messages.iter().map(|x| x.content.as_str()).collect::<Vec<_>>(), ["Plan three days in Kyoto.", "Day one: Fushimi Inari."]);
        assert_eq!(s[0].session_id, "chatlog:c1");
    }

    #[test]
    fn plain_text_and_named_speakers() {
        let text =
            "Exported on Monday\nCustomer: My router keeps dropping.\nIt happens every evening.\nAgent: Thanks, I will check the line.\nDana (tier 2): Line fault confirmed.\n";
        let m = map(text, Some("customer:42")).unwrap();
        assert_eq!((m.total, m.unmapped.len()), (4, 1));
        assert_eq!(m.unmapped[0].origin.kind, "line");
        let s = sessions(&m);
        assert_eq!(s[0].messages[0].content, "My router keeps dropping.\nIt happens every evening.");
        assert_eq!((s[0].messages[1].role.as_str(), s[0].messages[2].role.as_str(), s[0].per_message), ("assistant", "Dana (tier 2)", true));
        assert!(map("", None).is_err() && map("42", None).is_err());
    }

    #[test]
    fn a_message_left_without_a_subject_is_reported_at_its_own_position() {
        // The tool message is reported first and not kept, so the user message is the first one
        // kept: its position in the source is still 1.
        let file = json!([{ "id": "c", "messages": [{ "role": "tool", "content": "{}" }, { "role": "user", "content": "Hello" }] }]);
        let m = map(&file.to_string(), None).unwrap();
        assert_eq!((m.total, m.items.len()), (2, 0));
        assert_eq!(m.unmapped.iter().map(|u| u.origin.index).collect::<Vec<_>>(), [0, 1]);
        assert!(m.unmapped[1].reason.contains("no --subject"));
    }

    #[test]
    fn an_empty_message_of_a_chatgpt_export_is_reported_unless_it_is_the_system_scaffolding() {
        let export = json!([{ "conversation_id": "c1", "current_node": "n3", "mapping": {
            "n1": { "message": { "id": "n1", "author": { "role": "system" }, "content": { "content_type": "text", "parts": [""] } }, "parent": null },
            "n2": { "message": { "id": "n2", "author": { "role": "user" }, "content": { "content_type": "text", "parts": [""] } }, "parent": "n1" },
            "n3": { "message": { "id": "n3", "author": { "role": "assistant" }, "content": { "content_type": "text", "parts": ["A reply to nothing."] } }, "parent": "n2" }
        } }]);
        let m = map(&export.to_string(), Some("user:me")).unwrap();
        assert_eq!((m.total, m.unmapped.len()), (2, 1));
        assert_eq!((m.unmapped[0].origin.index, m.unmapped[0].origin.id.as_deref(), m.unmapped[0].reason.as_str()), (0, Some("n2"), "the message has no text"));
        assert_eq!(sessions(&m)[0].messages.len(), 1);
    }

    #[test]
    fn json_lines_of_one_session_and_two_users_are_two_conversations() {
        let text = [
            json!({ "session_id": "s", "user_id": "alice", "role": "user", "content": "Alice asks." }),
            json!({ "session_id": "s", "role": "assistant", "content": "A reply to Alice." }),
            json!({ "session_id": "s", "user_id": "bob", "role": "user", "content": "Bob asks." }),
            json!({ "session_id": "s", "role": "assistant", "content": "A reply to Bob." }),
            json!({ "session_id": "s", "user_id": "alice", "role": "user", "content": "Alice again." }),
        ]
        .map(|v| v.to_string())
        .join("\n");
        // A default subject does not change whose the messages are.
        for default in [None, Some("user:fallback")] {
            let m = map(&text, default).unwrap();
            assert_eq!((m.total, m.unmapped.len()), (5, 0));
            let s = sessions(&m);
            let said = |i: usize| s[i].messages.iter().map(|x| x.content.as_str()).collect::<Vec<_>>();
            assert_eq!(s.iter().map(|x| (x.subject.as_str(), x.session_id.as_str())).collect::<Vec<_>>(), [("user:alice", "chatlog:s"), ("user:bob", "chatlog:s")]);
            // A line without a user_id (the assistant's) belongs with the message before it.
            assert_eq!(said(0), ["Alice asks.", "A reply to Alice.", "Alice again."]);
            assert_eq!(said(1), ["Bob asks.", "A reply to Bob."]);
        }
    }

    #[test]
    fn a_bare_list_of_messages_keeps_the_messages_own_user() {
        let one = json!([{ "user_id": "kim", "role": "user", "content": "hello" }, { "role": "assistant", "content": "Hello, Kim." }]);
        let m = map(&one.to_string(), None).unwrap();
        assert_eq!((m.total, m.unmapped.len()), (2, 0));
        let s = sessions(&m);
        assert_eq!((s.len(), s[0].subject.as_str(), s[0].session_id.as_str(), s[0].messages.len()), (1, "user:kim", "chatlog:conversation-1", 2));
        // Two users in the list: each keeps their own messages.
        let two = json!([{ "user_id": "kim", "role": "user", "content": "hello" }, { "user_id": "lee", "role": "user", "content": "hi" }]);
        let m = map(&two.to_string(), Some("user:fallback")).unwrap();
        assert_eq!(sessions(&m).iter().map(|x| (x.subject.as_str(), x.messages[0].content.as_str())).collect::<Vec<_>>(), [("user:kim", "hello"), ("user:lee", "hi")]);
        // Without any user_id it is one conversation of the subject given, as before.
        let none = json!([{ "role": "user", "content": "hello" }, { "role": "assistant", "content": "Hello." }]);
        assert_eq!(map(&none.to_string(), None).unwrap().unmapped.iter().map(|u| u.origin.index).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(sessions(&map(&none.to_string(), Some("user:me")).unwrap())[0].subject, "user:me");
    }
}
