// SPDX-License-Identifier: Apache-2.0
//! The change of embedding model at its worst moment (INT-08): the database is switched between
//! two steps of one request, here by the embedder itself, while it makes the request's vectors.
//! The same under load, and on Postgres, is the governance check `reembed_under_load`.

use memhouse_conformance::fakes::PricedChat;
use memhouse_core::reembed::{self, Outcome};
use memhouse_core::traits::EmbedKind;
use memhouse_core::types::*;
use memhouse_core::{Config, Embedder, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::path::Path;
use std::sync::{Arc, Mutex};

const SUBJECT: &str = "user:u";
const DIM: usize = 8;
const FACT: &str = r#"{"facts": [{"text": "Marzipan is a kitten.", "rounds": [1]}]}"#;

/// The next model puts a text one place further than the old one, where the old one has another
/// text of these tests: a comparison across the two finds the wrong record.
#[derive(Default)]
struct Next {
    /// How long a question takes it.
    asks: std::time::Duration,
    /// The passages it was given.
    given: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Embedder for Next {
    fn id(&self) -> &str {
        "test:next"
    }
    fn dim(&self) -> usize {
        DIM
    }
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        if kind == EmbedKind::Query {
            tokio::time::sleep(self.asks).await;
        } else {
            self.given.lock().unwrap().extend(texts.iter().cloned());
        }
        Ok(texts
            .iter()
            .map(|t| {
                assert_eq!(t.starts_with("passage: "), kind == EmbedKind::Passage, "a passage is embedded with the model's prefix: {t}");
                one_at((t.trim_start_matches("passage: ").len() + 1) % 4)
            })
            .collect())
    }
}

fn one_at(i: usize) -> Vec<f32> {
    (0..DIM).map(|d| if d == i { 1.0 } else { 0.0 }).collect()
}

/// The old model, which moves the database to the next one while it embeds the text it waits for.
struct Old {
    path: std::path::PathBuf,
    at: Mutex<Option<String>>,
    /// How long it goes on for after the switch.
    then: Mutex<std::time::Duration>,
    /// Right after the switch, erase the subject, or only the last record of a write in the queue
    /// that has more than one.
    erase: Mutex<bool>,
    /// The same, later: when the write gate reads a text after the switch, before the next model
    /// is given it.
    erase_at_gate: Mutex<bool>,
    /// The model the write gate asks, if it asks one.
    reads: Mutex<Option<Arc<PricedChat>>>,
}

/// The write gate's rules, and what happens meanwhile.
#[async_trait::async_trait]
impl memhouse_core::traits::Classifier for Old {
    fn id(&self) -> String {
        "test:meanwhile".into()
    }
    async fn classify(&self, text: &str, kind: MemoryKind, lang: &memhouse_core::lang::Detected) -> anyhow::Result<memhouse_core::classify::Classification> {
        let due = self.at.lock().unwrap().is_none() && std::mem::take(&mut *self.erase_at_gate.lock().unwrap());
        if due {
            erase(&self.path).await?;
        }
        memhouse_core::classify::RuleClassifier.classify(text, kind, lang).await
    }
    async fn classify_within(
        &self,
        gate: &memhouse_core::economics::ModelGate,
        who: &memhouse_core::economics::Spender<'_>,
        text: &str,
        kind: MemoryKind,
        lang: &memhouse_core::lang::Detected,
    ) -> anyhow::Result<memhouse_core::classify::Classification> {
        let reads = self.reads.lock().unwrap().clone();
        match reads {
            Some(chat) => memhouse_core::classify::ChatClassifier { chat }.classify_within(gate, who, text, kind, lang).await,
            None => self.classify(text, kind, lang).await,
        }
    }
}

async fn erase(path: &Path) -> anyhow::Result<()> {
    let queued: Option<String> = rusqlite::Connection::open(path)?.query_row("SELECT max(record_ids) FROM mh_intake WHERE status = 'running'", [], |r| r.get(0))?;
    let ids: Vec<String> = serde_json::from_str(queued.as_deref().unwrap_or("[]"))?;
    let e = next_engine(path);
    match &ids[..] {
        [_, .., last] => assert_eq!(e.store.intake_queue().unwrap().discard(&e.cfg.memory.tenant, ForgetScope::Record, last).await?, 1),
        _ => assert!(e.forget_by(ForgetRequest { subject: Some(SUBJECT.into()), ..Default::default() }).await?.deleted > 0),
    }
    Ok(())
}

#[async_trait::async_trait]
impl Embedder for Old {
    fn id(&self) -> &str {
        "test:old"
    }
    fn dim(&self) -> usize {
        DIM
    }
    async fn embed(&self, texts: &[String], _: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        let due = {
            let mut at = self.at.lock().unwrap();
            let due = at.as_ref().is_some_and(|a| texts.iter().any(|t| t.contains(a)));
            if due {
                *at = None;
            }
            due
        };
        if due {
            assert!(matches!(reembed::run(&next_engine(&self.path), "test", 8, None, |_, _| {}).await?, Outcome::Done(_)));
            if *self.erase.lock().unwrap() {
                erase(&self.path).await?;
            }
            let then = *self.then.lock().unwrap();
            tokio::time::sleep(then).await;
        }
        Ok(texts.iter().map(|t| one_at(t.len() % 4)).collect())
    }
}

fn next_config() -> Config {
    let mut cfg = config();
    cfg.embedding.passage_prefix = Some("passage: ".into());
    cfg
}

fn config() -> Config {
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    cfg.embedding.query_prefix = None;
    // The whole re-embedding runs inside a recall here, which a busy machine takes its time for.
    // The budget has a test of its own.
    cfg.memory.recall_timeout_ms = 0;
    cfg
}

fn next_engine(path: &Path) -> Engine {
    Engine::new(Arc::new(SqliteStore::open(path, "passage: ").unwrap()), Arc::new(Next::default()), None, next_config())
}

/// A serving engine with a next model, holding `texts`, that is switched while it embeds `at`.
async fn serving(path: &Path, texts: &[&str], at: &str) -> Engine {
    let (e, old) = serving_as(path, texts, Next::default(), config()).await;
    *old.at.lock().unwrap() = Some(at.into());
    e
}

/// The same, with the old model still to be told when to switch.
async fn serving_as(path: &Path, texts: &[&str], next: Next, cfg: Config) -> (Engine, Arc<Old>) {
    let old = Arc::new(Old {
        path: path.into(),
        at: Mutex::new(None),
        then: Default::default(),
        erase: Default::default(),
        erase_at_gate: Default::default(),
        reads: Default::default(),
    });
    let store = SqliteStore::open(path, "").unwrap();
    store.migrate(DIM, "test:old").await.unwrap();
    let after = Config { embedding: next_config().embedding, ..cfg.clone() };
    let e = Engine::new(Arc::new(store), old.clone(), None, cfg)
        .with_classifier(old.clone())
        .with_chat(Some(PricedChat::new("test:chat", 100, 20, (1.0, 2.0), |_| Ok(FACT.into()))))
        .with_next(Arc::new(SqliteStore::open(path, "passage: ").unwrap()), Arc::new(next), after)
        .unwrap();
    for t in texts {
        assert_eq!(remember(&e, t).await.status, MemoryStatus::Committed);
    }
    (e, old)
}

async fn remember(e: &Engine, text: &str) -> RememberResult {
    e.remember(RememberRequest { subject: Some(SUBJECT.into()), content: text.into(), wait: true, ..Default::default() }).await.unwrap()
}

async fn dense(e: &Engine, q: &str) -> RecallResult {
    e.recall(RecallRequest { subject: Some(SUBJECT.into()), query: q.into(), mode: Some(RetrievalMode::Dense), ..Default::default() }).await.unwrap()
}

#[tokio::test]
async fn a_recall_the_switch_falls_into_is_answered_by_the_next_model() {
    let dir = tempfile::tempdir().unwrap();
    let e = serving(&dir.path().join("m.db"), &["Biscuit is a greyhound", "Acme prefers mail"], "Biscuit is a greyhound").await;
    let r = dense(&e, "Biscuit is a greyhound").await;
    assert_eq!(r.degraded, None);
    assert_eq!(r.hits[0].memory.content, "Biscuit is a greyhound");
    assert!(r.hits[0].similarity.unwrap() > 0.99);
    assert_eq!(e.now().embedder.id(), "test:next");
}

/// A database that cannot say which model it holds degrades the recall, also when its message
/// reads like a refusal of the request (this one has the word `expected`).
#[tokio::test]
async fn a_recall_that_cannot_learn_the_model_is_degraded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let (e, _) = serving_as(&path, &["Biscuit is a greyhound"], Next::default(), config()).await;
    // Reading the value fails; the row is made while it does not, since an insert reads it too.
    let broken = "DROP TABLE mh_meta; CREATE TABLE mh_meta (key TEXT, value TEXT AS (json_extract('{}', '$.expected')));
        INSERT INTO mh_meta (key) VALUES ('embedder'); PRAGMA writable_schema = ON;
        UPDATE sqlite_master SET sql = replace(sql, '$.expected', 'expected') WHERE name = 'mh_meta'; PRAGMA schema_version = 9999";
    rusqlite::Connection::open(&path).unwrap().execute_batch(broken).unwrap();
    let r = dense(&e, "Biscuit is a greyhound").await;
    assert!(r.hits.is_empty());
    assert!(r.degraded.as_ref().unwrap().contains("which embedding model the database holds"), "{:?}", r.degraded);
}

/// The recall is done twice and answered once: the first answer is not counted, not audited and
/// has no explanation.
#[tokio::test]
async fn a_recall_done_again_is_one_recall_to_the_meter_and_the_logs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let mut cfg = config();
    cfg.governance.audit_reads = true;
    let (e, old) = serving_as(&path, &["Biscuit is a greyhound", "Acme prefers mail"], Next::default(), cfg).await;
    *old.at.lock().unwrap() = Some("Biscuit is a greyhound".into());
    *old.then.lock().unwrap() = std::time::Duration::from_millis(400);
    let asked = chrono::Utc::now();
    let r = dense(&e, "Biscuit is a greyhound").await;
    let (tenant, given) = (e.cfg.memory.tenant.clone(), r.hits.iter().map(|h| h.memory.id).collect::<Vec<_>>());
    assert_eq!((e.now().embedder.id(), given.is_empty()), ("test:next", false));

    e.usage_flush().await.unwrap();
    let t = e.usage_report(&tenant, &Default::default()).await.unwrap().totals;
    let ops: Vec<(&str, u64)> = t.operations.iter().filter(|o| o.op == "recall").map(|o| (o.outcome.as_str(), o.count)).collect();
    assert_eq!(ops, [("ok", 1)]);
    assert_eq!(t.recalls, 1);
    let read: Vec<_> = e.store.audit_log(&tenant, 100).await.unwrap().into_iter().filter(|a| a.action == "memory.recall").collect();
    assert_eq!(read.len(), 1, "{read:?}");
    assert_eq!(read[0].detail["returned"], serde_json::json!(given));
    // Written off the request path: the one explanation is the answer's.
    let kept = || {
        let c = rusqlite::Connection::open(&path).unwrap();
        let mut st = c.prepare("SELECT id FROM mh_recall").unwrap();
        let ids: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        ids
    };
    for _ in 0..200 {
        if !kept().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(kept(), [r.recall_id.unwrap().to_string()]);
    // Dated by when it was asked: an erasure during its first attempt covers it.
    let at = e.recall_record(&tenant, r.recall_id.unwrap()).await.unwrap().unwrap().at;
    assert!(at - asked < chrono::Duration::milliseconds(400), "asked at {asked}, dated {at}");
}

/// A tenant erased while the first attempt runs is not counted again by the second.
#[tokio::test]
async fn a_recall_done_again_after_its_tenant_was_erased_is_not_counted() {
    let dir = tempfile::tempdir().unwrap();
    let (e, old) = serving_as(&dir.path().join("m.db"), &["Biscuit is a greyhound"], Next::default(), config()).await;
    *old.at.lock().unwrap() = Some("Biscuit is a greyhound".into());
    *old.then.lock().unwrap() = std::time::Duration::from_millis(1000);
    let tenant = e.cfg.memory.tenant.clone();
    let erase = async {
        while old.at.lock().unwrap().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        e.forget_by(ForgetRequest { all: true, confirm: Some(tenant.clone()), ..Default::default() }).await
    };
    let (r, forgot) = tokio::join!(dense(&e, "Biscuit is a greyhound"), erase);
    assert_eq!((forgot.unwrap().deleted, r.hits.len(), e.now().embedder.id()), (1, 0, "test:next"));
    e.usage_flush().await.unwrap();
    let t = e.usage_report(&tenant, &Default::default()).await.unwrap().totals;
    assert!(t.recalls == 0 && t.operations.iter().all(|o| o.op != "recall"), "{:?}", t.operations);
}

/// An erasure that overtakes a recall leaves nothing of its query, though the recall ends, and
/// would keep its explanation, after the erasure has looked for what to remove.
#[tokio::test]
async fn a_recall_an_erasure_overtakes_keeps_no_explanation() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("m.db"), "passage: ").unwrap();
    store.migrate(DIM, "test:next").await.unwrap();
    let e = Engine::new(Arc::new(store), Arc::new(Next { asks: std::time::Duration::from_millis(500), ..Default::default() }), None, next_config());
    remember(&e, "Biscuit is a greyhound").await;
    let ask = |subject: &'static str| e.recall(RecallRequest { subject: Some(subject.into()), query: "Biscuit".into(), mode: Some(RetrievalMode::Dense), ..Default::default() });
    let erase = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        e.forget_by(ForgetRequest { subject: Some(SUBJECT.into()), ..Default::default() }).await
    };
    let (erased, other, forgot) = tokio::join!(ask(SUBJECT), ask("user:other"), erase);
    assert_eq!(forgot.unwrap().deleted, 1);
    let tenant = e.cfg.memory.tenant.clone();
    assert!(e.recall_record(&tenant, erased.unwrap().recall_id.unwrap()).await.unwrap().is_none());
    assert!(e.recall_record(&tenant, other.unwrap().recall_id.unwrap()).await.unwrap().is_some());
}

/// The same when another process erases: this one has no list of that erasure, and asks the
/// database before it gives out what it holds in memory. Here the recall is done again by the
/// next model, and dated by when it was asked.
#[tokio::test]
async fn an_erasure_by_another_process_covers_the_explanations_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let (e, old) = serving_as(&path, &["Biscuit is a greyhound"], Next::default(), config()).await;
    (*old.at.lock().unwrap(), *old.erase.lock().unwrap()) = (Some("Biscuit is a greyhound".into()), true);
    let tenant = e.cfg.memory.tenant.clone();
    let r = dense(&e, "Biscuit is a greyhound").await;
    assert_eq!((r.hits.len(), e.now().embedder.id()), (0, "test:next"));
    assert!(e.recall_record(&tenant, r.recall_id.unwrap()).await.unwrap().is_none());

    // One that was kept, and is erased later.
    let ask = || e.recall(RecallRequest { subject: Some("user:other".into()), query: "Biscuit".into(), ..Default::default() });
    let kept = ask().await.unwrap().recall_id.unwrap();
    assert!(e.recall_record(&tenant, kept).await.unwrap().is_some());
    next_engine(&path).forget_by(ForgetRequest { subject: Some("user:other".into()), ..Default::default() }).await.unwrap();
    assert!(e.recall_record(&tenant, kept).await.unwrap().is_none());
}

/// One budget for the whole recall: the second attempt gets what the first one left.
#[tokio::test]
async fn a_recall_done_again_has_one_retrieval_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg.memory.recall_timeout_ms = 1500;
    let (e, old) = serving_as(&dir.path().join("m.db"), &["Biscuit is a greyhound"], Next { asks: std::time::Duration::from_millis(1000), ..Default::default() }, cfg).await;
    *old.at.lock().unwrap() = Some("Biscuit is a greyhound".into());
    *old.then.lock().unwrap() = std::time::Duration::from_millis(700);
    let r = dense(&e, "Biscuit is a greyhound").await;
    assert!(r.degraded.is_some() && r.hits.is_empty() && r.took_ms > 1400.0, "{:?} after {} ms", r.degraded, r.took_ms);
    // With the budget to itself the next model answers.
    assert_eq!(dense(&e, "Biscuit is a greyhound").await.degraded, None);
}

/// Facts whose insert the switch refused are stored with the next model's vectors; the job keeps
/// the calls and the cost of its extraction.
#[tokio::test]
async fn facts_the_switch_falls_into_keep_their_extraction() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.workers = 0;
    let (e, old) = serving_as(&dir.path().join("m.db"), &[], Next::default(), cfg).await;
    let said = Message { role: "user".into(), content: "We adopted a kitten called Marzipan.".into(), timestamp: None, id: None };
    e.ingest(IngestRequest { subject: Some(SUBJECT.into()), session_id: Some("s1".into()), messages: vec![said], wait: true, ..Default::default() }).await.unwrap();
    *old.at.lock().unwrap() = Some("Marzipan is a kitten.".into());
    let tenant = e.cfg.memory.tenant.clone();
    assert!(e.enrich_once_for(&tenant, SUBJECT, &Default::default()).await.unwrap());
    assert_eq!(e.now().embedder.id(), "test:next");
    let outcomes = e.store.enrich_outcomes(&tenant, SUBJECT).await.unwrap();
    assert_eq!(outcomes.iter().map(|o| (o.calls, o.cached, o.facts, o.usage.cost_usd.is_some_and(|c| c > 0.0))).collect::<Vec<_>>(), [(1, false, 1, true)]);
    let found = dense(&e, "Marzipan is a kitten.").await;
    assert!(found.hits.iter().any(|h| h.memory.content == "Marzipan is a kitten." && h.similarity.unwrap() > 0.99));
}

/// The next model may be a remote one: what an erasure removed while the old model embedded it is
/// not sent there by the second try, neither a session's facts nor a queued write.
#[tokio::test]
async fn what_was_erased_meanwhile_is_not_given_to_the_next_model() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.workers = 0;
    // Before the second try, and while it is under way.
    for at_gate in [false, true] {
        let next = Next::default();
        let given = next.given.clone();
        let (e, old) = serving_as(&dir.path().join(format!("facts-{at_gate}.db")), &[], next, cfg.clone()).await;
        let said = Message { role: "user".into(), content: "We adopted a kitten called Marzipan.".into(), timestamp: None, id: None };
        e.ingest(IngestRequest { subject: Some(SUBJECT.into()), session_id: Some("s1".into()), messages: vec![said], wait: true, ..Default::default() }).await.unwrap();
        *old.at.lock().unwrap() = Some("Marzipan is a kitten.".into());
        (*old.erase.lock().unwrap(), *old.erase_at_gate.lock().unwrap()) = (!at_gate, at_gate);
        e.enrich_once_for(&e.cfg.memory.tenant, SUBJECT, &Default::default()).await.unwrap();
        assert_eq!((e.now().embedder.id(), old.at.lock().unwrap().is_none(), *old.erase_at_gate.lock().unwrap()), ("test:next", true, false));
        assert_eq!(*given.lock().unwrap(), Vec::<String>::new());
        assert!(e.list(None, Some(SUBJECT.into()), None, 10, 0, true).await.unwrap().is_empty());
    }

    let next = Next::default();
    let given = next.given.clone();
    let (e, old) = serving_as(&dir.path().join("write.db"), &[], next, config()).await;
    (*old.at.lock().unwrap(), *old.erase.lock().unwrap()) = (Some("Acme prefers a phone call".into()), true);
    let messages = ["Acme prefers a phone call.", "My number is on the last invoice."].map(|t| Message { role: "user".into(), content: t.into(), timestamp: None, id: None });
    e.ingest(IngestRequest { subject: Some(SUBJECT.into()), session_id: Some("s1".into()), messages: messages.into(), ..Default::default() }).await.unwrap();
    // The first attempt runs in the background; what is left of the write is tried again.
    assert!(e.settle_subject(None, SUBJECT, std::time::Duration::from_secs(20)).await.unwrap());
    let kept = e.list(None, Some(SUBJECT.into()), None, 10, 0, false).await.unwrap();
    assert_eq!((e.now().embedder.id(), old.at.lock().unwrap().is_none()), ("test:next", true));
    let given = given.lock().unwrap().join("\n");
    assert!(kept.len() == 1 && kept[0].content.contains("phone call"), "{kept:?}");
    assert!(given.contains("phone call") && !given.contains("invoice"), "{given}");
}

/// The write gate may ask a remote model too: the second try does not send it what was erased.
#[tokio::test]
async fn what_was_erased_meanwhile_is_not_given_to_the_classifier_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.workers = 0;
    for erased in [false, true] {
        let reads = PricedChat::new("test:gate", 10, 2, (1.0, 2.0), |_| Ok(r#"{"statement": "fact", "confidence": 0.9}"#.into()));
        let (e, old) = serving_as(&dir.path().join(format!("{erased}.db")), &[], Next::default(), cfg.clone()).await;
        *old.reads.lock().unwrap() = Some(reads.clone());
        let said = Message { role: "user".into(), content: "We adopted a kitten called Marzipan.".into(), timestamp: None, id: None };
        e.ingest(IngestRequest { subject: Some(SUBJECT.into()), session_id: Some("s1".into()), messages: vec![said], wait: true, ..Default::default() }).await.unwrap();
        (*old.at.lock().unwrap(), *old.erase.lock().unwrap()) = (Some("Marzipan is a kitten.".into()), erased);
        e.enrich_once_for(&e.cfg.memory.tenant, SUBJECT, &Default::default()).await.unwrap();
        assert_eq!((e.now().embedder.id(), old.at.lock().unwrap().is_none()), ("test:next", true));
        // Once for each try, or for the first alone.
        assert_eq!(reads.calls(), if erased { 1 } else { 2 });
    }
}

/// A remote embedder that takes one text a request. A record is forgotten after the first.
struct OneByOne {
    path: std::path::PathBuf,
    given: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Embedder for OneByOne {
    fn id(&self) -> &str {
        "test:next"
    }
    fn dim(&self) -> usize {
        DIM
    }
    async fn embed(&self, texts: &[String], _: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| one_at(t.len() % 4)).collect())
    }
    async fn embed_while(&self, texts: &[String], kind: EmbedKind, may: &dyn memhouse_core::traits::MaySend) -> anyhow::Result<Vec<Vec<f32>>> {
        for t in texts {
            may.check().await?;
            let first = {
                let mut given = self.given.lock().unwrap();
                given.push(t.clone());
                given.len() == 1
            };
            if first {
                erase(&self.path).await?;
            }
        }
        self.embed(texts, kind).await
    }
}

/// The first attempt at a queued write is asked for each request as well, with no change of
/// model in sight.
#[tokio::test]
async fn a_record_forgotten_during_a_write_is_in_no_later_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let store = SqliteStore::open(&path, "passage: ").unwrap();
    store.migrate(DIM, "test:next").await.unwrap();
    let given = Arc::new(Mutex::new(vec![]));
    let e = Engine::new(Arc::new(store), Arc::new(OneByOne { path, given: given.clone() }), None, next_config());
    let messages = ["Acme prefers a phone call.", "My number is on the last invoice."].map(|t| Message { role: "user".into(), content: t.into(), timestamp: None, id: None });
    e.ingest(IngestRequest { subject: Some(SUBJECT.into()), session_id: Some("s1".into()), messages: messages.into(), ..Default::default() }).await.unwrap();
    assert!(e.settle_subject(None, SUBJECT, std::time::Duration::from_secs(20)).await.unwrap());
    let kept = e.list(None, Some(SUBJECT.into()), None, 10, 0, false).await.unwrap();
    assert!(kept.len() == 1 && kept[0].content.contains("phone call"), "{kept:?}");
    let given = given.lock().unwrap().join("\n");
    assert!(given.contains("phone call") && !given.contains("invoice"), "{given}");
}

/// The write's near-duplicates are looked for after the switch with a vector of the old model:
/// whatever that comparison says, the write is judged again and kept.
#[tokio::test]
async fn a_write_the_switch_falls_into_is_stored_with_the_next_models_vector() {
    let dir = tempfile::tempdir().unwrap();
    let new = "Acme prefers a phone call";
    let e = serving(&dir.path().join("m.db"), &["Biscuit is a greyhound", "The office opens at nine"], new).await;
    let r = remember(&e, new).await;
    assert_eq!((r.status, r.deduplicated), (MemoryStatus::Committed, false));
    assert_eq!(e.now().embedder.id(), "test:next");
    let found = dense(&e, new).await;
    assert!(found.hits.iter().any(|h| h.memory.content == new && h.similarity.unwrap() > 0.99));
}

#[tokio::test]
async fn an_engine_without_a_next_model_still_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let store = SqliteStore::open(&path, "").unwrap();
    store.migrate(DIM, "test:old").await.unwrap();
    let e = Engine::new(
        Arc::new(store),
        Arc::new(Old {
            path: path.clone(),
            at: Mutex::new(None),
            then: Default::default(),
            erase: Default::default(),
            erase_at_gate: Default::default(),
            reads: Default::default(),
        }),
        None,
        config(),
    );
    remember(&e, "Biscuit is a greyhound").await;
    assert!(e.handed_over().await.unwrap().is_none());
    reembed::run(&next_engine(&path), "test", 8, None, |_, _| {}).await.unwrap();
    let refused = e.remember(RememberRequest { subject: Some(SUBJECT.into()), content: "Acme prefers email".into(), wait: true, ..Default::default() }).await;
    assert!(refused.unwrap_err().to_string().contains("now embedded with test:next"));
    let same = Engine::new(e.store.clone(), Arc::new(Next::default()), None, next_config());
    assert!(same.with_next(e.store.clone(), Arc::new(Next::default()), next_config()).is_err());
}
