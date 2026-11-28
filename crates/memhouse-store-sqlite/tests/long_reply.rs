// SPDX-License-Identifier: Apache-2.0
//! Rounds with long replies and dated statements through the engine (G38): a conversation
//! stored before replies were kept whole is not stored again, the cached vector of a long reply
//! goes with its round, a revision does not keep what was read in the text it replaces, and the
//! answer context marks an earlier statement whether near-duplicates are removed or not.

use chrono::{DateTime, Utc};
use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::engine::{content_hash, vector_text};
use memhouse_core::types::*;
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

const S: &str = "user:ada";
const DIM: usize = 8;

async fn engine(dir: &std::path::Path, change: impl FnOnce(&mut Config)) -> (Engine, SqliteStore) {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(DIM));
    store.migrate(DIM, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    cfg.memory.assistant_chars = 100;
    change(&mut cfg);
    (Engine::new(Arc::new(store.clone()), embedder, None, cfg), store)
}

fn at(day: &str) -> DateTime<Utc> {
    format!("{day}T10:00:00Z").parse().unwrap()
}

fn msg(role: &str, content: &str) -> Message {
    Message { role: role.into(), content: content.into(), timestamp: None, id: None }
}

fn record(e: &Engine, kind: MemoryKind, content: &str, metadata: serde_json::Value) -> Memory {
    let now = Utc::now();
    Memory {
        id: Uuid::now_v7(),
        tenant: e.cfg.memory.tenant.clone(),
        subject: S.into(),
        kind,
        status: MemoryStatus::Committed,
        content: content.into(),
        session_id: None,
        turn_ref: None,
        occurred_at: None,
        valid_from: now - chrono::Duration::seconds(1),
        valid_to: None,
        supersedes: None,
        labels: vec![],
        tags: vec![],
        source: "test".into(),
        confidence: 0.9,
        metadata,
        created_at: now,
        expires_at: None,
        scope: Scope::default(),
        provenance: Provenance::default(),
        language: None,
        stale_since: None,
    }
}

async fn ingest(e: &Engine, session: &str, messages: Vec<Message>) -> IngestResult {
    e.ingest(IngestRequest { subject: Some(S.into()), session_id: Some(session.into()), messages, actor: Some("test".into()), wait: true, ..Default::default() }).await.unwrap()
}

fn long_reply() -> String {
    format!("Here are ten ideas. {}The tenth is the Sugar Factory.", "More of them. ".repeat(30))
}

/// The round as it was stored before G38: every reply cut to `assistant_chars`, with the hash
/// made from that text. The same conversation sent again is found by it.
#[tokio::test]
async fn a_conversation_stored_before_replies_were_kept_whole_is_not_stored_again() {
    let dir = tempfile::tempdir().unwrap();
    let (e, store) = engine(dir.path(), |_| {}).await;
    let conversation = || vec![msg("user", "Any dessert places in Orlando for me?"), msg("assistant", &long_reply()), msg("assistant", "Anything else?")];
    let cut: String = long_reply().chars().take(100).collect();
    let before = format!("user: Any dessert places in Orlando for me?\nassistant: {}\nassistant: Anything else?", cut.trim());
    let mut old = record(&e, MemoryKind::Episodic, &before, json!({ "round": 0, "message_refs": ["0", "1", "2"] }));
    old.session_id = Some("s1".into());
    store.insert(&[NewMemory::new(old, content_hash(&format!("episodic\u{1f}s1\u{1f}0\u{1f}{before}")))]).await.unwrap();

    let again = ingest(&e, "s1", conversation()).await;
    assert_eq!((again.stored, again.deduplicated), (0, 1), "the round stored before was stored again");
    assert_eq!(e.list(None, Some(S.into()), None, 10, 0, true).await.unwrap().len(), 1);

    // The same holds for what is stored now: sent twice, stored once, with the reply whole.
    let first = ingest(&e, "s2", conversation()).await;
    assert_eq!((first.stored, first.deduplicated), (1, 0));
    let round = e.get_record(&e.cfg.memory.tenant, first.ids[0]).await.unwrap().unwrap();
    assert!(round.content.ends_with("assistant: Anything else?") && round.content.contains("The tenth is the Sugar Factory."));
    assert!(vector_text(&round).len() < round.content.len() && !vector_text(&round).contains("Anything else?"));
    let second = ingest(&e, "s2", conversation()).await;
    assert_eq!((second.stored, second.deduplicated), (0, 1));
    // A round that differs after its long reply is another round, as it was before.
    let mut other = conversation();
    other[2] = msg("assistant", "Shall I book one of them?");
    let third = ingest(&e, "s3", conversation()).await;
    let fourth = ingest(&e, "s3", other).await;
    assert_eq!((third.stored, fourth.stored, fourth.deduplicated), (1, 1, 0));
}

/// The vector of a round with a long reply is cached under the key of the part it was made
/// from; forgetting the round, or its subject, removes it (TR-WF-01).
#[tokio::test]
async fn the_cached_vector_of_a_long_reply_goes_with_its_round() {
    let dir = tempfile::tempdir().unwrap();
    let (e, store) = engine(dir.path(), |_| {}).await;
    let cached = |key: String| {
        let (store, model) = (store.clone(), e.embedder.id().to_string());
        async move { store.embed_cache_get(&model, &[key]).await.unwrap().len() }
    };
    for by_subject in [false, true] {
        let r = ingest(&e, "s1", vec![msg("user", "Any dessert places in Orlando for me?"), msg("assistant", &long_reply())]).await;
        let round = e.get_record(&e.cfg.memory.tenant, r.ids[0]).await.unwrap().unwrap();
        let key = content_hash(vector_text(&round));
        assert!(vector_text(&round).len() < round.content.len());
        assert_eq!(cached(key.clone()).await, 1, "the vector is cached under the key of its part");
        if by_subject {
            e.forget_subject(None, S, Some("test".into())).await.unwrap();
        } else {
            e.forget(None, round.id, Some("test".into())).await.unwrap();
        }
        assert_eq!(cached(key).await, 0, "the cached vector of an erased long reply is left (by subject: {by_subject})");
    }
}

/// A revision that names no metadata takes its predecessor's, without what was read in the
/// old text: the date its words resolved to, and where its vector ended.
#[tokio::test]
async fn a_revision_is_dated_and_embedded_by_its_own_text() {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = engine(dir.path(), |_| {}).await;
    let said = at("2023-07-15");
    let get = |id: Uuid| {
        let e = e.clone();
        async move { e.get_record(&e.cfg.memory.tenant, id).await.unwrap().unwrap() }
    };
    let revise = |id: Uuid, content: &str, metadata: Option<serde_json::Value>| {
        let (e, content) = (e.clone(), content.to_string());
        async move {
            let req: ReviseRequest =
                serde_json::from_value(json!({ "id": id, "content": content, "occurred_at": said, "metadata": metadata, "actor": "test", "wait": true })).unwrap();
            e.revise(req).await.unwrap().id
        }
    };
    let written = e
        .remember(RememberRequest {
            subject: Some(S.into()),
            content: "I adopted a kitten called Marzipan yesterday.".into(),
            occurred_at: Some(said),
            metadata: Some(json!({ "team": "blue" })),
            actor: Some("test".into()),
            wait: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let first = get(written.id).await;
    assert_eq!((first.metadata["event_date"].as_str(), first.metadata["team"].as_str()), (Some("2023-07-14"), Some("blue")));
    assert!(first.metadata.get("observed_at").is_some());

    // Other words, another date; what the caller put in the metadata is still there.
    let second = get(revise(first.id, "I adopted a kitten called Marzipan three days ago.", None).await).await;
    assert_eq!((second.metadata["event_date"].as_str(), second.metadata["team"].as_str()), (Some("2023-07-12"), Some("blue")));
    // Words that name no time: no date is carried over from the version before.
    let third = get(revise(second.id, "I adopted a kitten called Marzipan.", None).await).await;
    assert!(third.metadata.get("event_date").is_none() && third.metadata.get("observed_at").is_none(), "{}", third.metadata);
    assert_eq!(third.metadata["team"], "blue");
    // A date the caller gives is the caller's: kept as given, and inherited by the next revision.
    let fourth = get(revise(third.id, "I adopted a kitten called Marzipan a while back.", Some(json!({ "event_date": "2023-05" }))).await).await;
    assert_eq!(fourth.metadata["event_date"], "2023-05");
    let fifth = get(revise(fourth.id, "I adopted a kitten called Marzipan in spring.", None).await).await;
    assert_eq!(fifth.metadata["event_date"], "2023-05");

    // A round with a long reply, revised: the vector is made from the new text, all of it.
    let r = ingest(&e, "s1", vec![msg("user", "Any dessert places in Orlando for me?"), msg("assistant", &long_reply())]).await;
    let round = get(r.ids[0]).await;
    assert!(round.metadata.get("vector_chars").is_some());
    let revised = get(revise(round.id, &format!("user: Any dessert places in Orlando for me?\nassistant: {} And one more: Gideon's.", long_reply()), None).await).await;
    assert!(revised.metadata.get("vector_chars").is_none(), "{}", revised.metadata);
    assert_eq!(vector_text(&revised), revised.content);
    assert_eq!(revised.metadata["round"], round.metadata["round"]);
}

/// The answer context marks the earlier of two statements by their vectors: also where the
/// policy does not remove near-duplicates, and the recall would not need vectors otherwise.
#[tokio::test]
async fn the_answer_context_marks_an_earlier_statement_without_duplicate_removal() {
    for dedup in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (e, store) = engine(dir.path(), |c| c.memory.recall_dedup = dedup).await;
        let fact = |text: &str, day: &str, tilt: f32| {
            let mut m = record(&e, MemoryKind::Semantic, text, json!({ "derived": true, "observed_at": at(day) }));
            m.occurred_at = Some(at(day));
            let mut v = vec![0.0; DIM];
            (v[0], v[1]) = (1.0, tilt);
            let mut n = NewMemory::new(m, content_hash(text));
            n.embedding = Some(v);
            n
        };
        // Two statements about the same thing (cosine 0.89), said three months apart.
        store.insert(&[fact("The user lives downtown near the harbour.", "2023-03-02", 0.0), fact("The user moved out to the suburbs.", "2023-06-10", 0.5)]).await.unwrap();
        let r = e
            .recall(RecallRequest {
                subject: Some(S.into()),
                query: "Where does the user live: downtown or the suburbs?".into(),
                mode: Some(RetrievalMode::Keyword),
                render_format: Some(RenderFormat::Context),
                actor: Some("test".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let block = r.rendered.unwrap_or_default();
        let line = |word: &str| block.lines().find(|l| l.contains(word)).unwrap_or_else(|| panic!("no line with {word:?} (dedup {dedup}):\n{block}")).to_string();
        assert!(line("downtown").contains("earlier statement, see the one said 2023-06-10"), "dedup {dedup}:\n{block}");
        assert!(!line("suburbs").contains("earlier statement"), "dedup {dedup}:\n{block}");
    }
}
