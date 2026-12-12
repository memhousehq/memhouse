// SPDX-License-Identifier: Apache-2.0
//! Mem0 (PROF-10). The file is what Mem0's "get all memories" returns, saved as JSON: a list
//! of memory objects (output format v1.0), or `{"results": [...]}` with an optional
//! `"relations"` list of the graph memory (output format v1.1, and the open-source
//! `Memory.get_all()`).
//!
//! | Mem0 | MemHouse |
//! |---|---|
//! | `memory` | the content of a `semantic` record |
//! | `user_id`, else `agent_id`, else `app_id`, else `run_id` | the subject: `user:<id>`, `agent:<id>`, `app:<id>`, `run:<id>` |
//! | `categories` | tags |
//! | `created_at` | `occurred_at` |
//! | `expiration_date` | `valid_to` |
//! | `id`, `hash`, `updated_at`, `metadata`, and the ids not used for the subject | `metadata.mem0` |
//! | a relation `source -relationship-> target` | a `semantic` record "source relationship target", tagged `relation` |
//!
//! Not mapped, and counted in the report's `fields`: `immutable` (a MemHouse record is revised
//! by superseding, whatever the flag says) and `score` (a search result's rank, not part of a
//! memory). An export made with a custom schema (Mem0's export jobs) has whatever shape that
//! schema gave it and is not read.

use super::{subject_of, text_of, time_of, Fact, Item, Mapped, Origin};
use memhouse_core::error;
use memhouse_core::types::MemoryKind;
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) fn map(text: &str, default_subject: Option<&str>) -> anyhow::Result<Mapped> {
    let v: Value = serde_json::from_str(text).map_err(|e| error::invalid(format!("not a Mem0 export: the file is not JSON ({e})")))?;
    let (memories, relations) = match &v {
        Value::Array(a) => (a.clone(), vec![]),
        Value::Object(o) => {
            let list = |k: &str| o.get(k).and_then(Value::as_array).cloned();
            let memories =
                list("results").or_else(|| list("memories")).ok_or_else(|| error::invalid("not a Mem0 export: expected a list of memories, or an object with \"results\""))?;
            (memories, list("relations").unwrap_or_default())
        }
        _ => return Err(error::invalid("not a Mem0 export: expected a list of memories, or an object with \"results\"")),
    };
    let mut m = Mapped { total: memories.len() + relations.len(), ..Default::default() };
    let mut subjects: BTreeSet<String> = BTreeSet::new();
    for (index, mem) in memories.iter().enumerate() {
        let id = text_of(mem, &["id"]);
        let Some(content) = text_of(mem, &["memory", "text", "data"]) else {
            m.skip("memory", index, id, "the memory has no text");
            continue;
        };
        let owners = [("user", "user_id"), ("agent", "agent_id"), ("app", "app_id"), ("run", "run_id")];
        let owner = owners.iter().find_map(|(prefix, key)| text_of(mem, &[key]).map(|v| (*prefix, *key, v)));
        let subject = match &owner {
            Some((prefix, _, value)) => subject_of(prefix, value),
            None => default_subject.map(String::from),
        };
        let Some(subject) = subject else {
            let why = if owner.is_some() {
                "the owner's id cannot be a subject (empty, too long or with control characters)"
            } else {
                "the memory names no user_id, agent_id, app_id or run_id, and no --subject was given"
            };
            m.skip("memory", index, id, why);
            continue;
        };
        for field in ["immutable", "score"] {
            if mem.get(field).is_some_and(|x| !x.is_null()) {
                m.field(field);
            }
        }
        let mut meta = json!({});
        for key in ["id", "hash", "updated_at", "metadata", "user_id", "agent_id", "app_id", "run_id"] {
            if owner.as_ref().is_some_and(|(_, used, _)| *used == key) {
                continue;
            }
            if let Some(x) = mem.get(key).filter(|x| !x.is_null()) {
                meta[key] = x.clone();
            }
        }
        subjects.insert(subject.clone());
        m.items.push(Item::Fact(Fact {
            subject,
            content,
            kind: MemoryKind::Semantic,
            occurred_at: time_of(mem, &["created_at"]),
            valid_to: time_of(mem, &["expiration_date"]),
            tags: mem["categories"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect(),
            metadata: meta,
            origin: Origin { kind: "memory", index, id },
        }));
    }
    // A relation of the graph names no owner: it goes to the one subject the memories have,
    // and only when they have none or several to the subject given. The memories say whose
    // graph it is; `--subject` is for what nothing in the file places.
    let sole = (subjects.len() == 1).then(|| subjects.iter().next().cloned()).flatten();
    let relation_subject = sole.or_else(|| default_subject.map(String::from));
    for (index, r) in relations.iter().enumerate() {
        let (Some(source), Some(rel), Some(target)) = (text_of(r, &["source"]), text_of(r, &["relationship", "relation"]), text_of(r, &["target", "destination"])) else {
            m.skip("relation", index, None, "the relation lacks a source, a relationship or a target");
            continue;
        };
        let Some(subject) = text_of(r, &["user_id"]).and_then(|u| subject_of("user", &u)).or_else(|| relation_subject.clone()) else {
            m.skip("relation", index, None, "the relation names no owner, the memories do not have exactly one subject, and no --subject was given");
            continue;
        };
        m.items.push(Item::Fact(Fact {
            subject,
            content: format!("{source} {} {target}.", rel.replace('_', " ").to_lowercase()),
            kind: MemoryKind::Semantic,
            occurred_at: None,
            valid_to: None,
            tags: vec!["relation".into()],
            metadata: json!({ "source": source, "relationship": rel, "target": target }),
            origin: Origin { kind: "relation", index, id: None },
        }));
    }
    if !relations.is_empty() {
        m.notes.push("graph relations are written as one sentence each; MemHouse stores no graph".into());
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_memory_maps_field_by_field() {
        let file = json!({ "results": [{
            "id": "0a1b", "memory": "Prefers window seats on long flights", "hash": "h1", "user_id": "alex", "agent_id": "travel-bot", "categories": ["travel", "preferences"],
            "metadata": { "confidence": "high" }, "created_at": "2025-03-01T09:00:00-08:00", "updated_at": "2025-03-02T09:00:00-08:00", "expiration_date": "2026-03-01", "immutable": false
        }], "relations": [{ "source": "alex", "relationship": "works_at", "target": "acme" }] });
        let m = map(&file.to_string(), None).unwrap();
        assert_eq!((m.total, m.unmapped.len(), m.items.len()), (2, 0, 2));
        let Item::Fact(f) = &m.items[0] else { panic!() };
        assert_eq!((f.subject.as_str(), f.content.as_str(), f.tags.len()), ("user:alex", "Prefers window seats on long flights", 2));
        assert_eq!(f.occurred_at.unwrap().to_rfc3339(), "2025-03-01T17:00:00+00:00");
        assert_eq!(f.valid_to.unwrap().to_rfc3339(), "2026-03-01T00:00:00+00:00");
        assert_eq!(f.metadata, json!({ "id": "0a1b", "hash": "h1", "updated_at": "2025-03-02T09:00:00-08:00", "metadata": { "confidence": "high" }, "agent_id": "travel-bot" }));
        assert_eq!(m.fields.get("immutable"), Some(&1));
        let Item::Fact(r) = &m.items[1] else { panic!() };
        assert_eq!((r.subject.as_str(), r.content.as_str()), ("user:alex", "alex works at acme."));
    }

    #[test]
    fn what_cannot_be_mapped_is_reported_with_its_reason() {
        let file = json!([{ "id": "a", "memory": "  " }, { "id": "b", "memory": "No owner" }, { "id": "c", "memory": "Owned", "agent_id": "bot" }]);
        let m = map(&file.to_string(), None).unwrap();
        assert_eq!((m.total, m.items.len()), (3, 1));
        assert_eq!(m.unmapped[0].reason, "the memory has no text");
        assert_eq!((m.unmapped[1].origin.id.as_deref(), m.unmapped[1].origin.index), (Some("b"), 1));
        assert!(m.unmapped[1].reason.contains("no --subject"));
        // With a subject given, the ownerless memory maps.
        assert_eq!(map(&file.to_string(), Some("user:me")).unwrap().unmapped.len(), 1);
        assert!(map("{\"x\": 1}", None).is_err() && map("not json", None).is_err());
    }

    #[test]
    fn an_ownerless_relation_goes_to_the_sole_subject_of_the_memories_before_the_default() {
        let relation = json!({ "source": "alex", "relationship": "works_at", "target": "acme" });
        let subject_of_relation = |file: Value, default: Option<&str>| {
            let m = map(&file.to_string(), default).unwrap();
            m.items.iter().find_map(|i| match i {
                Item::Fact(f) if f.origin.kind == "relation" => Some(f.subject.clone()),
                _ => None,
            })
        };
        let one = json!({ "results": [{ "id": "1", "memory": "Likes tea", "user_id": "alex" }], "relations": [relation] });
        assert_eq!(subject_of_relation(one.clone(), Some("user:fallback")).as_deref(), Some("user:alex"));
        assert_eq!(subject_of_relation(one, None).as_deref(), Some("user:alex"));
        // The relation's own owner comes first; with no sole subject the default is used.
        let own = json!({ "results": [{ "id": "1", "memory": "Likes tea", "user_id": "alex" }], "relations": [{ "source": "a", "relationship": "knows", "target": "b", "user_id": "bo" }] });
        assert_eq!(subject_of_relation(own, Some("user:fallback")).as_deref(), Some("user:bo"));
        let two = json!({ "results": [{ "id": "1", "memory": "Likes tea", "user_id": "alex" }, { "id": "2", "memory": "Likes rye", "user_id": "bo" }], "relations": [relation] });
        assert_eq!(subject_of_relation(two.clone(), Some("user:fallback")).as_deref(), Some("user:fallback"));
        assert_eq!(subject_of_relation(two, None), None);
    }
}
