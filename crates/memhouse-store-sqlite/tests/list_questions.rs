// SPDX-License-Identifier: Apache-2.0
//! `ranking.list_extra` (G26): a question that asks for a count or a list is answered with more
//! of the best-ranked memories. Every other recall, and every caller that names `k`, gets what
//! it got before.

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::types::*;
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::sync::Arc;
use uuid::Uuid;

const S: &str = "user:ada";
const COUNT: &str = "How many weddings did I attend?";
const OTHER: &str = "Where was the wedding of my cousin?";

async fn engine(dir: &std::path::Path, list_extra: usize) -> Engine {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 8;
    cfg.memory.default_k = 3;
    cfg.memory.list_extra = list_extra;
    Engine::new(Arc::new(store), embedder, None, cfg)
}

async fn fill(e: &Engine) {
    for (i, who) in ["Rachel", "Tom", "Emily", "Jen", "Priya", "Marcus", "Lena", "Omar"].iter().enumerate() {
        let content = format!("Attended the wedding of {who} in town number {i}, wedding guests danced until late");
        let r = e.remember(RememberRequest { subject: Some(S.into()), content, wait: true, actor: Some("test".into()), ..Default::default() }).await.unwrap();
        assert_eq!(r.status, MemoryStatus::Committed);
    }
}

async fn recall(e: &Engine, query: &str, change: impl FnOnce(&mut RecallRequest)) -> Vec<Uuid> {
    let mut req = RecallRequest { subject: Some(S.into()), query: query.into(), actor: Some("test".into()), ..Default::default() };
    change(&mut req);
    e.recall(req).await.unwrap().hits.iter().map(|h| h.memory.id).collect()
}

#[tokio::test]
async fn a_count_gets_more_of_the_best_ranked() {
    let dir = tempfile::tempdir().unwrap();
    let off = engine(dir.path(), 0).await;
    fill(&off).await;
    let on = engine(dir.path(), 2).await;

    let before = recall(&off, COUNT, |_| {}).await;
    assert_eq!(before.len(), 3);
    let after = recall(&on, COUNT, |_| {}).await;
    assert_eq!(after.len(), 5);
    assert_eq!(after[..3], before[..], "the first places do not change");

    // The rest of recall is as it was.
    assert_eq!(recall(&on, OTHER, |_| {}).await, recall(&off, OTHER, |_| {}).await);
    // A caller that names `k` gets that many, and one that turns question analysis off too.
    assert_eq!(recall(&on, COUNT, |r| r.k = Some(3)).await, before);
    assert_eq!(recall(&on, COUNT, |r| r.analyze = Some(false)).await.len(), 3);
}

#[tokio::test]
async fn the_token_budget_still_caps_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), 2).await;
    fill(&e).await;
    assert_eq!(recall(&e, COUNT, |_| {}).await.len(), 5);
    assert!(recall(&e, COUNT, |r| r.token_budget = Some(60)).await.len() < 5);
}

#[tokio::test]
async fn the_explanation_names_the_number_used() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(dir.path(), 2).await;
    e.explain_recalls = true;
    fill(&e).await;
    let r = e.recall(RecallRequest { subject: Some(S.into()), query: COUNT.into(), actor: Some("test".into()), ..Default::default() }).await.unwrap();
    let (tenant, id) = (e.cfg.memory.tenant.clone(), r.recall_id.unwrap());
    // Written off the request path, so it is waited for.
    for _ in 0..500 {
        if let Some(record) = e.store.recall_get(&tenant, id).await.unwrap() {
            return assert_eq!(record.k, 5);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the explanation was not stored");
}
