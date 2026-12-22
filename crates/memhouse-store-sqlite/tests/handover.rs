// SPDX-License-Identifier: Apache-2.0
//! The change of embedding model at its worst moment (INT-08): the database is switched between
//! two steps of one request, here by the embedder itself, while it makes the request's vectors.
//! The same under load, and on Postgres, is the governance check `reembed_under_load`.

use memhouse_core::reembed::{self, Outcome};
use memhouse_core::traits::EmbedKind;
use memhouse_core::types::*;
use memhouse_core::{Config, Embedder, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::path::Path;
use std::sync::{Arc, Mutex};

const SUBJECT: &str = "user:u";
const DIM: usize = 8;

/// The next model puts a text one place further than the old one, where the old one has another
/// text of these tests: a comparison across the two finds the wrong record.
struct Next;

#[async_trait::async_trait]
impl Embedder for Next {
    fn id(&self) -> &str {
        "test:next"
    }
    fn dim(&self) -> usize {
        DIM
    }
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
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
            let due = at.as_ref().is_some_and(|a| texts.iter().any(|t| t == a));
            if due {
                *at = None;
            }
            due
        };
        if due {
            assert!(matches!(reembed::run(&next_engine(&self.path), "test", 8, |_, _| {}).await?, Outcome::Done(_)));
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
    cfg
}

fn next_engine(path: &Path) -> Engine {
    Engine::new(Arc::new(SqliteStore::open(path, "passage: ").unwrap()), Arc::new(Next), None, next_config())
}

/// A serving engine with a next model, holding `texts`, that is switched while it embeds `at`.
async fn serving(path: &Path, texts: &[&str], at: &str) -> Engine {
    let old = Arc::new(Old { path: path.into(), at: Mutex::new(None) });
    let store = SqliteStore::open(path, "").unwrap();
    store.migrate(DIM, "test:old").await.unwrap();
    let e = Engine::new(Arc::new(store), old.clone(), None, config()).with_next(Arc::new(SqliteStore::open(path, "passage: ").unwrap()), Arc::new(Next), next_config()).unwrap();
    for t in texts {
        assert_eq!(remember(&e, t).await.status, MemoryStatus::Committed);
    }
    *old.at.lock().unwrap() = Some(at.into());
    e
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
    let e = Engine::new(Arc::new(store), Arc::new(Old { path: path.clone(), at: Mutex::new(None) }), None, config());
    remember(&e, "Biscuit is a greyhound").await;
    assert!(e.handed_over().await.unwrap().is_none());
    reembed::run(&next_engine(&path), "test", 8, |_, _| {}).await.unwrap();
    let refused = e.remember(RememberRequest { subject: Some(SUBJECT.into()), content: "Acme prefers email".into(), wait: true, ..Default::default() }).await;
    assert!(refused.unwrap_err().to_string().contains("now embedded with test:next"));
    let same = Engine::new(e.store.clone(), Arc::new(Next), None, next_config());
    assert!(same.with_next(e.store.clone(), Arc::new(Next), next_config()).is_err());
}
