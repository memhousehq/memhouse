// SPDX-License-Identifier: Apache-2.0
//! Zep (PROF-10). Zep has no export file of its own: its data is read through its API. The
//! file this importer reads is those API objects saved together as one JSON object, each
//! list optional:
//!
//! ```json
//! { "users": [...], "sessions": [{ "session_id": "...", "user_id": "...", "messages": [...] }],
//!   "facts": [...], "edges": [...], "nodes": [...] }
//! ```
//!
//! (`threads` and `thread_id` are read as `sessions` and `session_id`, the names of the newer
//! API.) The records of the file are its messages, facts, edges and nodes; users only say
//! which subjects there are.
//!
//! | Zep | MemHouse |
//! |---|---|
//! | a session's messages with `role_type` `user` or `assistant` | one ingested conversation in `user:<user_id>`: episodic rounds, each message at its `created_at` |
//! | a fact or an edge: `fact` | the content of a `semantic` record |
//! | its `valid_at` (else `created_at`) | `occurred_at` |
//! | its `invalid_at` (else `expired_at`) | `valid_to`: a fact Zep has invalidated is stored as no longer valid |
//! | an edge's `name` | a tag |
//! | a node with a `summary` | a `semantic` record "name: summary" |
//! | `uuid`, `rating`, node names and labels | `metadata.zep` |
//!
//! Not mapped, each reported with its reason: messages of any other role type (`system`,
//! `tool`, `function`, `norole`), which are not what a person or the assistant said; a node
//! without a summary; anything without a user when no `--subject` is given. Episodes are not
//! read: they repeat the sessions' messages.

use super::{subject_of, text_of, time_of, Fact, Item, Mapped, Origin, Session};
use memhouse_core::error;
use memhouse_core::types::{MemoryKind, Message};
use serde_json::{json, Value};

fn owner(v: &Value, default_subject: Option<&str>) -> Result<String, &'static str> {
    if let Some(u) = text_of(v, &["user_id"]) {
        return subject_of("user", &u).ok_or("the user's id cannot be a subject (empty, too long or with control characters)");
    }
    if let Some(g) = text_of(v, &["group_id", "graph_id"]) {
        return subject_of("group", &g).ok_or("the group's id cannot be a subject (empty, too long or with control characters)");
    }
    default_subject.map(String::from).ok_or("it names no user_id or group_id, and no --subject was given")
}

pub(super) fn map(text: &str, default_subject: Option<&str>) -> anyhow::Result<Mapped> {
    let v: Value = serde_json::from_str(text).map_err(|e| error::invalid(format!("not a Zep export: the file is not JSON ({e})")))?;
    let list = |keys: &[&str]| keys.iter().find_map(|k| v.get(*k).and_then(Value::as_array)).cloned();
    let (sessions, facts, edges, nodes) = (list(&["sessions", "threads"]), list(&["facts"]), list(&["edges"]), list(&["nodes"]));
    if !v.is_object() || (sessions.is_none() && facts.is_none() && edges.is_none() && nodes.is_none()) {
        return Err(error::invalid("not a Zep export: expected an object with at least one of \"sessions\", \"facts\", \"edges\" and \"nodes\""));
    }
    let mut m = Mapped::default();
    if let Some(users) = v.get("users").and_then(Value::as_array) {
        m.notes.push(format!("{} user profiles were read for their ids only; names and e-mail addresses are not imported", users.len()));
    }
    if v.get("episodes").is_some() {
        m.notes.push("episodes are not read: they repeat the sessions' messages".into());
    }
    let mut message_index = 0;
    for s in sessions.iter().flatten() {
        let messages = s["messages"].as_array().cloned().unwrap_or_default();
        m.total += messages.len();
        let sid = text_of(s, &["session_id", "thread_id", "uuid"]);
        let subject = owner(s, default_subject);
        let mut kept = vec![];
        for msg in &messages {
            let (index, id) = (message_index, text_of(msg, &["uuid", "id"]));
            message_index += 1;
            let role = text_of(msg, &["role_type"]).or_else(|| text_of(msg, &["role"])).unwrap_or_default().to_lowercase();
            let role = match role.as_str() {
                "user" | "human" => "user",
                "assistant" | "ai" => "assistant",
                other => {
                    m.skip("message", index, id, format!("a {} message is not something the user or the assistant said", if other.is_empty() { "roleless" } else { other }));
                    continue;
                }
            };
            let Some(content) = text_of(msg, &["content"]) else {
                m.skip("message", index, id, "the message has no content");
                continue;
            };
            match (&subject, &sid) {
                (Err(why), _) => m.skip("message", index, id, format!("its session cannot be placed: {why}")),
                (_, None) => m.skip("message", index, id, "its session has no id"),
                (Ok(_), Some(_)) => kept.push(Message { role: role.into(), content, timestamp: time_of(msg, &["created_at"]), id }),
            }
        }
        if let (Ok(subject), Some(sid), false) = (subject, sid, kept.is_empty()) {
            m.items.push(Item::Session(Session { subject, session_id: format!("zep:{sid}"), started_at: time_of(s, &["created_at"]), messages: kept, per_message: false }));
        }
    }
    for (kind, records) in [("fact", facts), ("edge", edges)] {
        let records = records.unwrap_or_default();
        m.total += records.len();
        for (index, f) in records.iter().enumerate() {
            let id = text_of(f, &["uuid", "id"]);
            let Some(content) = text_of(f, &["fact", "content"]) else {
                m.skip(kind, index, id, "it has no fact text");
                continue;
            };
            let subject = match owner(f, default_subject) {
                Ok(s) => s,
                Err(why) => {
                    m.skip(kind, index, id, why);
                    continue;
                }
            };
            let mut meta = json!({});
            for key in ["uuid", "rating", "source_node_name", "target_node_name", "source_node_uuid", "target_node_uuid", "expired_at"] {
                if let Some(x) = f.get(key).filter(|x| !x.is_null()) {
                    meta[key] = x.clone();
                }
            }
            m.items.push(Item::Fact(Fact {
                subject,
                content,
                kind: MemoryKind::Semantic,
                occurred_at: time_of(f, &["valid_at", "created_at"]),
                valid_to: time_of(f, &["invalid_at", "expired_at"]),
                tags: text_of(f, &["name"]).map(|n| vec![n.to_lowercase()]).unwrap_or_default(),
                metadata: meta,
                origin: Origin { kind, index, id },
            }));
        }
    }
    let nodes = nodes.unwrap_or_default();
    m.total += nodes.len();
    for (index, n) in nodes.iter().enumerate() {
        let id = text_of(n, &["uuid", "id"]);
        let (Some(name), Some(summary)) = (text_of(n, &["name"]), text_of(n, &["summary"])) else {
            m.skip("node", index, id, "an entity without a name and a summary states nothing");
            continue;
        };
        let subject = match owner(n, default_subject) {
            Ok(s) => s,
            Err(why) => {
                m.skip("node", index, id, why);
                continue;
            }
        };
        m.items.push(Item::Fact(Fact {
            subject,
            content: format!("{name}: {summary}"),
            kind: MemoryKind::Semantic,
            occurred_at: time_of(n, &["created_at"]),
            valid_to: None,
            tags: vec!["entity".into()],
            metadata: json!({ "uuid": n.get("uuid"), "labels": n.get("labels") }),
            origin: Origin { kind: "node", index, id },
        }));
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_facts_and_nodes_map() {
        let file = json!({
            "users": [{ "user_id": "u1", "email": "u1@customer.example", "first_name": "Uma" }],
            "sessions": [{ "session_id": "s1", "user_id": "u1", "created_at": "2025-05-01T10:00:00Z", "messages": [
                { "uuid": "m1", "role": "Uma", "role_type": "user", "content": "I moved to Porto last month.", "created_at": "2025-05-01T10:00:00Z" },
                { "uuid": "m2", "role": "assistant", "role_type": "assistant", "content": "Noted, Porto it is.", "created_at": "2025-05-01T10:00:05Z" },
                { "uuid": "m3", "role": "lookup", "role_type": "tool", "content": "{\"city\":\"Porto\"}", "created_at": "2025-05-01T10:00:06Z" }
            ] }],
            "facts": [{ "uuid": "f1", "user_id": "u1", "fact": "Uma lives in Lisbon.", "valid_at": "2023-01-01T00:00:00Z", "invalid_at": "2025-04-01T00:00:00Z", "rating": 0.8 }],
            "edges": [{ "uuid": "e1", "user_id": "u1", "name": "LIVES_IN", "fact": "Uma lives in Porto.", "valid_at": "2025-04-01T00:00:00Z", "created_at": "2025-05-01T10:00:10Z" }],
            "nodes": [{ "uuid": "n1", "user_id": "u1", "name": "Porto", "summary": "The city Uma moved to in April 2025.", "labels": ["Entity", "City"] }, { "uuid": "n2", "user_id": "u1", "name": "Lisbon", "summary": "" }]
        });
        let m = map(&file.to_string(), None).unwrap();
        // 3 messages, 1 fact, 1 edge, 2 nodes; the tool message and the empty node are not mapped.
        assert_eq!((m.total, m.unmapped.len()), (7, 2));
        assert_eq!(m.unmapped[0].reason, "a tool message is not something the user or the assistant said");
        assert_eq!((m.unmapped[1].origin.kind, m.unmapped[1].origin.id.as_deref()), ("node", Some("n2")));
        let Item::Session(s) = &m.items[0] else { panic!() };
        assert_eq!((s.subject.as_str(), s.session_id.as_str(), s.messages.len(), s.messages[0].role.as_str()), ("user:u1", "zep:s1", 2, "user"));
        let Item::Fact(old) = &m.items[1] else { panic!() };
        assert_eq!(old.valid_to.unwrap().to_rfc3339(), "2025-04-01T00:00:00+00:00", "a fact Zep invalidated is no longer valid here");
        let Item::Fact(edge) = &m.items[2] else { panic!() };
        assert_eq!((edge.tags.clone(), edge.valid_to), (vec!["lives_in".to_string()], None));
        let Item::Fact(node) = &m.items[3] else { panic!() };
        assert_eq!(node.content, "Porto: The city Uma moved to in April 2025.");
        assert!(m.notes[0].starts_with("1 user profiles"));
    }

    #[test]
    fn a_file_that_is_not_a_zep_export_is_refused() {
        assert!(map("[]", None).is_err() && map("{\"results\": []}", None).is_err());
        let ownerless = json!({ "facts": [{ "uuid": "f", "fact": "Something." }] }).to_string();
        assert_eq!(map(&ownerless, None).unwrap().unmapped.len(), 1);
        assert_eq!(map(&ownerless, Some("user:me")).unwrap().unmapped.len(), 0);
    }
}
