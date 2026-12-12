// SPDX-License-Identifier: Apache-2.0
//! Chat logs (PROF-10). Four shapes are recognised from the file itself:
//!
//! 1. **JSON Lines**, one message per line: `{"session_id", "role", "content", "timestamp"}`
//!    (also read: `conversation_id` or `thread_id`; `speaker` or `author`; `text` or
//!    `message`; `created_at` or `time`; and `user_id` for the subject);
//! 2. **a JSON list of conversations**: `[{"id", "user_id", "messages": [{"role", "content",
//!    "timestamp"}]}]`, or `{"conversations": [...]}`, or a bare list of messages (one
//!    conversation);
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
            Some(content) => draft.messages.push(Message { role, content, timestamp: at, id }),
            None => self.m.skip("message", index, id, "the message has no text"),
        }
    }

    /// Close a conversation: a session, or its messages reported when it has no subject.
    fn close(&mut self, draft: Draft, first_index: usize) {
        if draft.messages.is_empty() {
            return;
        }
        let Some(subject) = draft.subject.or_else(|| self.default_subject.map(String::from)) else {
            for (i, msg) in draft.messages.iter().enumerate() {
                self.m.skip("message", first_index + i, msg.id.clone(), "the conversation names no user_id, and no --subject was given");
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
        let first = mapper.index;
        let mut draft = Draft { id: conversation_id(c, n), subject: None, started_at: time_of(c, &["create_time"]), messages: vec![] };
        for node in &branch {
            let msg = &node["message"];
            if msg.is_null() {
                continue;
            }
            let role = msg["author"]["role"].as_str().unwrap_or("");
            let id = text_of(msg, &["id"]);
            match chatgpt_text(&msg["content"]) {
                // The export's own scaffolding (an empty system message opens every
                // conversation): not a record.
                Ok(None) => {}
                Ok(Some(text)) => mapper.message(&mut draft, role, Some(text), time_of(msg, &["create_time"]), id),
                Err(why) => {
                    mapper.m.total += 1;
                    mapper.m.skip("message", mapper.index, id, why);
                    mapper.index += 1;
                }
            }
        }
        mapper.close(draft, first);
    }
}

fn conversations(mapper: &mut Mapper<'_>, list: &[Value]) {
    for (n, c) in list.iter().enumerate() {
        let first = mapper.index;
        let mut draft = Draft {
            id: conversation_id(c, n),
            subject: text_of(c, &["user_id"]).and_then(|u| subject_of("user", &u)),
            started_at: time_of(c, &["created_at", "timestamp", "create_time"]),
            messages: vec![],
        };
        for msg in c["messages"].as_array().into_iter().flatten() {
            let role = text_of(msg, &["role", "speaker", "author"]).unwrap_or_default();
            mapper.message(&mut draft, &role, text_of(msg, &["content", "text", "message"]), time_of(msg, &["timestamp", "created_at", "time"]), text_of(msg, &["id", "uuid"]));
        }
        mapper.close(draft, first);
    }
}

/// JSON Lines: messages grouped by their session id, in the order sessions first appear.
fn lines(mapper: &mut Mapper<'_>, text: &str) -> anyhow::Result<()> {
    let mut drafts: Vec<(Draft, Vec<usize>)> = vec![];
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let msg: Value = serde_json::from_str(line).map_err(|e| error::invalid(format!("line {} is not a JSON object ({e})", n + 1)))?;
        let sid = text_of(&msg, &["session_id", "conversation_id", "thread_id"]).unwrap_or_else(|| "session-1".into());
        let at = match drafts.iter().position(|(d, _)| d.id == sid) {
            Some(i) => i,
            None => {
                drafts.push((Draft { id: sid, subject: None, started_at: time_of(&msg, &["timestamp", "created_at", "time"]), messages: vec![] }, vec![]));
                drafts.len() - 1
            }
        };
        let (draft, indexes) = &mut drafts[at];
        if draft.subject.is_none() {
            draft.subject = text_of(&msg, &["user_id"]).and_then(|u| subject_of("user", &u));
        }
        let (before, index) = (draft.messages.len(), mapper.index);
        let role = text_of(&msg, &["role", "speaker", "author"]).unwrap_or_default();
        mapper.message(draft, &role, text_of(&msg, &["content", "text", "message"]), time_of(&msg, &["timestamp", "created_at", "time"]), text_of(&msg, &["id", "uuid"]));
        if draft.messages.len() > before {
            indexes.push(index);
        }
    }
    for (draft, indexes) in drafts {
        // A conversation without a subject reports each of its messages at its own position.
        if draft.subject.is_none() && mapper.default_subject.is_none() {
            for (msg, index) in draft.messages.iter().zip(indexes) {
                mapper.m.skip("message", index, msg.id.clone(), "the conversation names no user_id, and no --subject was given");
            }
            continue;
        }
        mapper.close(draft, 0);
    }
    Ok(())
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
    let first = mapper.index;
    let mut draft = Draft { id: "transcript".into(), subject: None, started_at: None, messages: vec![] };
    for (speaker, body) in turns {
        mapper.message(&mut draft, &speaker, Some(body.trim().to_string()).filter(|b| !b.is_empty()), None, None);
    }
    mapper.close(draft, first);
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
        // A bare list of messages is one conversation.
        Ok(Value::Array(list)) => conversations(&mut mapper, &[serde_json::json!({ "messages": list })]),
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
}
