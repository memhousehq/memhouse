// SPDX-License-Identifier: Apache-2.0
//! Enrichment against an erasure (TR-WF-01): a fact extracted from a round is not stored once
//! the round is deleted, also when the deletion runs while the model is being called.

use memhouse_conformance::fakes::{EchoExtractor, HashEmbedder};
use memhouse_core::enrich::Spend;
use memhouse_core::traits::{ChatModel, MaySend};
use memhouse_core::types::*;
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const T: &str = "acme";
const S: &str = "user:ada";

/// Extracts as `EchoExtractor` does, after deleting the given records: an erasure that arrives
/// between the job reading its rounds and writing its facts.
struct DeletesDuringTheCall {
    store: SqliteStore,
    delete: Mutex<Vec<Uuid>>,
    prompts: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ChatModel for DeletesDuringTheCall {
    fn id(&self) -> String {
        "test:deletes-during-the-call".into()
    }
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.prompts.lock().unwrap().push(user.to_string());
        let ids = std::mem::take(&mut *self.delete.lock().unwrap());
        for id in ids {
            self.store.delete(T, id, "dpo").await?;
        }
        EchoExtractor.chat(system, user).await
    }
}

/// A remote model whose first request fails, after an erasure if there is something to erase, and
/// which sends the text again if it still may.
struct AsksAgain {
    store: SqliteStore,
    delete: Mutex<Vec<Uuid>>,
    sent: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl ChatModel for AsksAgain {
    fn id(&self) -> String {
        "test:asks-again".into()
    }
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        EchoExtractor.chat(system, user).await
    }
    async fn chat_while(&self, system: &str, user: &str, may: &dyn MaySend) -> anyhow::Result<(String, LlmUsage)> {
        self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ids = std::mem::take(&mut *self.delete.lock().unwrap());
        for id in ids {
            self.store.delete(T, id, "dpo").await?;
        }
        may.check().await?;
        self.chat(system, user).await
    }
}

/// A session that is erased while its extraction is under way is not sent to the model again.
#[tokio::test]
async fn an_erased_session_is_not_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.memory.tenant = T.into();
    cfg.embedding.dim = 8;
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.workers = 0;
    let chat = Arc::new(AsksAgain { store: store.clone(), delete: Default::default(), sent: Default::default() });
    let e = Engine::new(Arc::new(store), embedder, None, cfg).with_chat(Some(chat.clone()));
    for (session, erased) in [("s1", false), ("s2", true)] {
        let said = Message { role: "user".into(), content: format!("In {session} we adopted a kitten."), timestamp: None, id: None };
        let r = e.ingest(IngestRequest { subject: Some(S.into()), session_id: Some(session.into()), messages: vec![said], wait: true, ..Default::default() }).await.unwrap();
        if erased {
            *chat.delete.lock().unwrap() = r.ids;
        }
        e.enrich_once_for(T, S, &Spend::default()).await.unwrap();
        // The request that failed, and the second one only for the session that is still there.
        assert_eq!(chat.sent.swap(0, std::sync::atomic::Ordering::SeqCst), if erased { 1 } else { 2 });
    }
}

#[tokio::test]
async fn a_fact_is_not_stored_after_its_round_was_deleted_during_the_model_call() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.memory.tenant = T.into();
    cfg.embedding.dim = 8;
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.workers = 0;
    cfg.governance.audit_reads = false;
    let chat = Arc::new(DeletesDuringTheCall { store: store.clone(), delete: Mutex::new(vec![]), prompts: Mutex::new(vec![]) });
    let e = Engine::new(Arc::new(store.clone()), embedder, None, cfg).with_chat(Some(chat.clone()));
    let ingest = |session: &'static str, text: &'static str| {
        let e = e.clone();
        async move {
            e.ingest(IngestRequest {
                subject: Some(S.into()),
                session_id: Some(session.into()),
                messages: vec![Message { role: "user".into(), content: text.into(), timestamp: None, id: Some(format!("{session}-m1")) }],
                actor: Some("test".into()),
                wait: true,
                ..Default::default()
            })
            .await
            .unwrap()
        }
    };
    let derived = || async {
        e.list(Some(T.into()), Some(S.into()), None, 100, 0, true).await.unwrap().into_iter().filter(|m| m.metadata["derived"].as_bool() == Some(true)).collect::<Vec<_>>()
    };
    let spend = Spend::default();

    // Without a deletion the round's fact is stored: the setup extracts something.
    ingest("s1", "We adopted a kitten called Marzipan last weekend.").await;
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap());
    assert!(derived().await.iter().any(|m| m.content.contains("Marzipan")));
    // And its answer is cached.
    let cached = |n: usize| {
        let key = memhouse_core::enrich::cache_key(&chat.id(), &chat.prompts.lock().unwrap()[n]);
        let store = store.clone();
        async move { store.llm_cache_get(&key).await.unwrap() }
    };
    assert!(cached(0).await.is_some());

    // The round is deleted while the model reads it: its fact is not written afterwards.
    let erased = ingest("s2", "My bank card PIN is 4471.").await;
    *chat.delete.lock().unwrap() = erased.ids.clone();
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap());
    for id in &erased.ids {
        assert!(store.get(T, *id).await.unwrap().is_none());
    }
    let left = derived().await;
    assert!(left.iter().all(|m| !m.content.contains("4471")), "a fact of the deleted round was stored: {:?}", left.iter().map(|m| &m.content).collect::<Vec<_>>());
    // Nor is the model's answer, which holds the round's text, kept in the cache.
    assert_eq!(chat.prompts.lock().unwrap().len(), 2);
    assert_eq!(cached(1).await, None, "the extraction of a deleted round stayed in the cache");
    assert!(cached(0).await.is_some());
    // Nothing is left to retry: the job went with its round.
    let st = store.enrich_status(T, Some(S)).await.unwrap();
    assert_eq!(st.pending + st.running, 0);
}

/// A cached answer belongs to its job from the moment it is stored: a deletion of one of the
/// job's rounds at any later time removes it (also before the job has finished, and whichever
/// model gave it), and nothing is cached for a job that is gone.
#[tokio::test]
async fn a_cached_extraction_goes_with_its_job_whenever_a_round_is_deleted() {
    let store = SqliteStore::in_memory("").unwrap();
    let embedder = HashEmbedder::new(8);
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.memory.tenant = T.into();
    cfg.embedding.dim = 8;
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.workers = 0;
    cfg.governance.audit_reads = false;
    let e = Engine::new(Arc::new(store.clone()), Arc::new(embedder), None, cfg);
    let ingested = e
        .ingest(IngestRequest {
            subject: Some(S.into()),
            session_id: Some("s1".into()),
            messages: vec![Message { role: "user".into(), content: "My bank card PIN is 4471.".into(), timestamp: None, id: Some("m1".into()) }],
            actor: Some("test".into()),
            wait: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let round = ingested.ids[0];
    let job = store.enrich_claim_for(T, S, 1, 300).await.unwrap().pop().expect("the session's job").id;
    // Two models read the session (the small one, then the large one); the job is still running.
    assert!(store.llm_cache_put_for(job, "key-small", "small", "the PIN is 4471").await.unwrap());
    assert!(store.llm_cache_put_for(job, "key-large", "large", "PIN: 4471").await.unwrap());
    assert!(store.llm_cache_put_for(job, "key-small", "small", "the PIN is 4471").await.unwrap());
    assert!(store.llm_cache_get("key-small").await.unwrap().is_some() && store.llm_cache_get("key-large").await.unwrap().is_some());

    assert!(store.delete(T, round, "dpo").await.unwrap());
    assert_eq!((store.llm_cache_get("key-small").await.unwrap(), store.llm_cache_get("key-large").await.unwrap()), (None, None));
    // An answer that comes back after the deletion is not stored.
    assert!(!store.llm_cache_put_for(job, "key-small", "small", "the PIN is 4471").await.unwrap());
    assert_eq!(store.llm_cache_get("key-small").await.unwrap(), None);
}

/// A model that is out of reach (a subscription's usage limit) until it is given back.
struct OutOfReach(std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl ChatModel for OutOfReach {
    fn id(&self) -> String {
        "test:out-of-reach".into()
    }
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        if self.0.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(memhouse_core::traits::ModelUnavailable { reason: "the plan's usage limit is reached".into(), retry_after: std::time::Duration::from_secs(1) }.into());
        }
        EchoExtractor.chat(system, user).await
    }
}

/// A usage limit outlasts any number of retries: the job waits for it and is not given up,
/// even when it had one attempt only.
#[tokio::test]
async fn a_job_outlives_the_models_usage_limit() {
    let store = SqliteStore::in_memory("").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.memory.tenant = T.into();
    cfg.embedding.dim = 8;
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.max_attempts = 1;
    let chat = Arc::new(OutOfReach(true.into()));
    let e = Engine::new(Arc::new(store.clone()), embedder, None, cfg).with_chat(Some(chat.clone()));
    e.ingest(IngestRequest {
        subject: Some(S.into()),
        session_id: Some("s1".into()),
        messages: vec![Message { role: "user".into(), content: "We adopted a kitten called Marzipan last weekend.".into(), timestamp: None, id: Some("m1".into()) }],
        actor: Some("test".into()),
        wait: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let spend = Spend::default();
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap());
    let st = store.enrich_status(T, Some(S)).await.unwrap();
    assert_eq!((st.pending, st.failed), (1, 0));
    assert!(!e.enrich_once_for(T, S, &spend).await.unwrap(), "not before the model's time");
    chat.0.store(false, std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap());
    let st = store.enrich_status(T, Some(S)).await.unwrap();
    assert_eq!((st.pending, st.failed, st.done), (0, 0, 1));
}

/// A model whose plan is used up for an hour.
struct UsedUp;

#[async_trait::async_trait]
impl ChatModel for UsedUp {
    fn id(&self) -> String {
        "test:used-up".into()
    }
    async fn chat(&self, _system: &str, _user: &str) -> anyhow::Result<(String, LlmUsage)> {
        Err(memhouse_core::traits::ModelUnavailable { reason: "the plan's usage limit is reached".into(), retry_after: std::time::Duration::from_secs(3600) }.into())
    }
    fn paused(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(3600))
    }
}

/// An ingested replay ends at once when its model is out for longer than it would wait, but a
/// session that needs no model call is scored all the same.
#[tokio::test]
async fn a_replay_fails_on_a_paused_model_only_if_it_needs_the_model() {
    use memhouse_core::eval::{EvalTrigger, ReplayMode, Suite};
    let store = SqliteStore::in_memory("").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.memory.tenant = T.into();
    cfg.embedding.dim = 8;
    // Gathering stays on, as it is by default: a replay does not wait for more rounds.
    cfg.enrich.enabled = true;
    let e = Engine::new(Arc::new(store), embedder, None, cfg).with_chat(Some(Arc::new(UsedUp)));
    let replay = |say: &str| {
        let suite: Suite = serde_json::from_value(serde_json::json!({
            "name": "paused", "conversations": [{ "id": "c1", "sessions": [{ "turns": [{ "say": say, "expect": "commit", "key": "f1" }] }] }]
        }))
        .unwrap();
        let e = e.clone();
        async move { tokio::time::timeout(std::time::Duration::from_secs(30), e.eval_replay_as(T, &suite, None, EvalTrigger::Manual, ReplayMode::Ingest)).await.expect("no long wait") }
    };
    replay("I moved to Lisbon.").await.unwrap();
    let err = replay("We adopted a kitten called Marzipan last weekend, and it sleeps all day.").await.unwrap_err();
    assert!(format!("{err:#}").contains("the model can't be called"), "{err:#}");
}

/// Turns that arrive one by one are read in one call: when the chunk is full, when the
/// conversation has been quiet, or when the first of them has waited long enough (G14).
#[tokio::test]
async fn turns_of_a_conversation_are_read_together() {
    let start = |tokens: usize, quiet: u64, max_wait: u64| async move {
        let store = SqliteStore::in_memory("").unwrap();
        let embedder = Arc::new(HashEmbedder::new(8));
        store.migrate(8, &embedder.id).await.unwrap();
        let mut cfg = Config::default();
        cfg.memory.tenant = T.into();
        cfg.embedding.dim = 8;
        cfg.enrich.enabled = true;
        cfg.enrich.min_user_chars = 1;
        (cfg.enrich.gather_tokens, cfg.enrich.gather_quiet_secs, cfg.enrich.gather_max_wait_secs) = (tokens, quiet, max_wait);
        let chat = Arc::new(DeletesDuringTheCall { store: store.clone(), delete: Mutex::new(vec![]), prompts: Mutex::new(vec![]) });
        (Engine::new(Arc::new(store), embedder, None, cfg).with_chat(Some(chat.clone())), chat)
    };
    let turn = |e: &Engine, session: &'static str, text: String| {
        let e = e.clone();
        async move {
            let messages = vec![Message { role: "user".into(), content: text, timestamp: None, id: None }];
            e.ingest(IngestRequest { subject: Some(S.into()), session_id: Some(session.into()), messages, wait: true, ..Default::default() }).await.unwrap().ids[0]
        }
    };
    let spend = Spend::default();

    // Not full and not quiet: the turns wait in one job, and nothing is late.
    let (e, chat) = start(100, 3600, 3600).await;
    turn(&e, "s1", "We adopted a kitten.".into()).await;
    turn(&e, "s1", "She is called Marzipan.".into()).await;
    let st = e.store.enrich_status(T, Some(S)).await.unwrap();
    assert_eq!((st.pending, st.oldest_pending_secs), (1, None));
    assert!(!e.enrich_once_for(T, S, &spend).await.unwrap());
    // A turn that does not fit makes the chunk due, and starts the next one.
    turn(&e, "s1", format!("The vet said this: {}", "word ".repeat(70))).await;
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap() && !e.enrich_once_for(T, S, &spend).await.unwrap());
    let prompt = chat.prompts.lock().unwrap()[0].clone();
    let at = |t: &str| prompt.find(t);
    assert!(at("adopted a kitten.").unwrap() < at("called Marzipan.").unwrap() && at("The vet said").is_none(), "{prompt}");
    // Claimed rounds are not joined, and one ingest that fills a chunk is due at once.
    turn(&e, "s2", format!("I moved. {}", "word ".repeat(200))).await;
    assert_eq!(e.store.enrich_status(T, Some(S)).await.unwrap().pending, 2);

    // Two ingests of several rounds each, none with a time: read in the order they came.
    // (The clock plays no part: a turn that does not fit makes them due.)
    let (e, chat) = start(200, 3600, 3600).await;
    for pair in [["Alder is first.", "Birch is second."], ["Cedar is third.", "Dogwood is fourth."]] {
        let messages = pair.iter().map(|t| Message { role: "user".into(), content: t.to_string(), timestamp: None, id: None }).collect();
        e.ingest(IngestRequest { subject: Some(S.into()), session_id: Some("s1".into()), messages, wait: true, ..Default::default() }).await.unwrap();
    }
    assert!(!e.enrich_once_for(T, S, &spend).await.unwrap());
    turn(&e, "s1", format!("Elder is fifth. {}", "word ".repeat(400))).await;
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap());
    let prompt = chat.prompts.lock().unwrap()[0].clone();
    let at: Vec<_> = ["Alder", "Birch", "Cedar", "Dogwood"].iter().map(|t| prompt.find(t).unwrap()).collect();
    assert!(at.is_sorted() && prompt.contains("[round 4]") && !prompt.contains("Elder"), "{prompt}");

    // Quiet for long enough, or no waiting at all: due.
    let (e, chat) = start(2000, 1, 3600).await;
    turn(&e, "s1", "We adopted a kitten.".into()).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap());
    assert_eq!(chat.prompts.lock().unwrap().len(), 1);
    // A busy conversation does not push its first turn back for ever.
    let (e, _) = start(2000, 3600, 1).await;
    turn(&e, "s1", "We adopted a kitten.".into()).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    turn(&e, "s1", "She is called Marzipan.".into()).await;
    assert!(e.enrich_once_for(T, S, &spend).await.unwrap());
    assert_eq!(e.store.enrich_status(T, Some(S)).await.unwrap().pending, 1, "the later turn has a wait of its own");
    // Off: a call for every ingest.
    let (e, chat) = start(0, 3600, 3600).await;
    turn(&e, "s1", "We adopted a kitten.".into()).await;
    turn(&e, "s1", "She is called Marzipan.".into()).await;
    while e.enrich_once_for(T, S, &spend).await.unwrap() {}
    assert_eq!(chat.prompts.lock().unwrap().len(), 2);
}

/// A job an older version tried and put back has no record of when it was first due: claimed
/// again, its lag still counts from its enqueueing, not from the end of its last wait.
#[tokio::test]
async fn a_job_put_back_by_an_older_version_keeps_its_lag() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.db");
    let store = SqliteStore::open(&file, "").unwrap();
    store.migrate(8, "test").await.unwrap();
    let id = store.enrich_enqueue(T, S, "s1", &[Uuid::now_v7()]).await.unwrap();
    let job = store.enrich_claim_for(T, S, 1, 60).await.unwrap().remove(0);
    store.enrich_release(id, job.attempts, "the model is out of reach", 0).await.unwrap();
    let hour = 3_600_000_000_i64;
    let n = rusqlite::Connection::open(&file).unwrap().execute("UPDATE mh_enrich_job SET outcome = NULL, enqueued_at = enqueued_at - ?1", [hour]).unwrap();
    assert_eq!(n, 1);
    let lag = || async { store.enrich_status(T, Some(S)).await.unwrap().oldest_pending_secs.unwrap() };
    assert!(lag().await >= 3600.0);
    assert_eq!(store.enrich_claim_for(T, S, 1, 60).await.unwrap().len(), 1);
    assert!(lag().await >= 3600.0, "the claim took the wait before it off the lag");
}
