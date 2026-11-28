// SPDX-License-Identifier: Apache-2.0
//! The reranking step's own deadline (G38, PERF-07): a reranker that is slower than retrieval's
//! deadline still reranks; one that passes `[rerank] timeout_ms`, or fails, leaves the fused
//! results as the answer, marked. Reranking never empties a recall.

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::types::*;
use memhouse_core::{Config, Engine, Reranker, Store};
use memhouse_store_sqlite::SqliteStore;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const S: &str = "user:ada";

/// What the reranker does with a request.
enum Does {
    /// Answers after this long, scoring the documents in reverse of the order given.
    ReversesAfter(Duration),
    Hangs,
    Fails,
}

struct Fake(Does);

#[async_trait::async_trait]
impl Reranker for Fake {
    fn id(&self) -> &str {
        "test:fake"
    }
    async fn rerank(&self, _query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
        match &self.0 {
            Does::ReversesAfter(d) => {
                tokio::time::sleep(*d).await;
                Ok((0..docs.len()).map(|i| i as f32).collect())
            }
            Does::Hangs => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                anyhow::bail!("unreachable")
            }
            Does::Fails => anyhow::bail!("the model could not be run"),
        }
    }
}

async fn engine(dir: &std::path::Path, change: impl FnOnce(&mut Config)) -> Engine {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 8;
    // Reads are audited: a step after reranking that runs under retrieval's deadline.
    cfg.governance.audit_reads = true;
    change(&mut cfg);
    let e = Engine::new(Arc::new(store), embedder, None, cfg);
    for text in ["The renewal of Acme is in March", "Acme pays by invoice, net 30", "The contact at Acme is Dana", "Acme asked for a renewal quote"] {
        let r = e.remember(RememberRequest { subject: Some(S.into()), content: text.into(), wait: true, actor: Some("test".into()), ..Default::default() }).await.unwrap();
        assert_eq!(r.status, MemoryStatus::Committed, "{text}");
    }
    e
}

fn with(e: &Engine, does: Does) -> Engine {
    let mut e = e.clone();
    e.reranker = Some(Arc::new(Fake(does)));
    e
}

async fn recall(e: &Engine, rerank: bool) -> RecallResult {
    e.recall(RecallRequest { subject: Some(S.into()), query: "Acme renewal".into(), rerank: Some(rerank), actor: Some("test".into()), ..Default::default() }).await.unwrap()
}

fn ids(r: &RecallResult) -> Vec<Uuid> {
    r.hits.iter().map(|h| h.memory.id).collect()
}

#[tokio::test]
async fn a_reranker_slower_than_the_retrieval_deadline_still_reranks_under_the_default_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), |_| {}).await;
    let defaults = Config::default();
    assert_eq!((defaults.memory.recall_timeout_ms, defaults.rerank.timeout_ms), (450, 5000));
    let fused = recall(&e, false).await;
    assert!(fused.hits.len() >= 3 && fused.degraded.is_none() && !fused.reranked && fused.rerank_skipped.is_none());

    // 700 ms of reranking: past the 450 ms retrieval has, well inside reranking's own budget.
    let slow = with(&e, Does::ReversesAfter(Duration::from_millis(700)));
    let r = recall(&slow, true).await;
    assert!(r.degraded.is_none(), "degraded: {:?}", r.degraded);
    assert!(r.reranked && r.rerank_skipped.is_none() && r.rerank_ms >= 700.0);
    // The reranker's order (the reverse of the fused one), with its scores on the hits.
    let mut reversed = ids(&fused);
    reversed.reverse();
    assert_eq!(ids(&r), reversed);
    assert!(r.hits.iter().all(|h| h.rerank_score.is_some()));
    let record = slow.recall_record(&slow.cfg.memory.tenant, r.recall_id.unwrap()).await.unwrap().unwrap();
    assert!(record.reranked && record.rerank_skipped.is_none());
}

#[tokio::test]
async fn a_reranker_out_of_time_or_failing_leaves_the_fused_results_marked() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), |c| c.rerank.timeout_ms = 150).await;
    let fused = recall(&e, false).await;
    assert!(fused.hits.len() >= 3);
    for (does, why) in [(Does::Hangs, "deadline"), (Does::Fails, "failed")] {
        let e = with(&e, does);
        let t = std::time::Instant::now();
        let r = recall(&e, true).await;
        assert!(r.degraded.is_none(), "{why}: degraded {:?}", r.degraded);
        assert_eq!(r.rerank_skipped.as_deref(), Some(why));
        assert!(!r.reranked && r.hits.iter().all(|h| h.rerank_score.is_none()));
        // What retrieval found, in the order it ranked it.
        assert_eq!(ids(&r), ids(&fused), "{why}");
        assert_eq!(r.hits.iter().map(|h| h.score).collect::<Vec<_>>(), fused.hits.iter().map(|h| h.score).collect::<Vec<_>>(), "{why}");
        // Within reranking's budget and retrieval's, not an hour.
        assert!(t.elapsed() < Duration::from_millis(150 + 450 + 400), "{why}: {:?}", t.elapsed());
        // The explanation says so.
        let record = e.recall_record(&e.cfg.memory.tenant, r.recall_id.unwrap()).await.unwrap().unwrap();
        assert_eq!((record.reranked, record.rerank_skipped.as_deref()), (false, Some(why)));
        assert_eq!(serde_json::to_value(&record).unwrap()["rerank_skipped"], why);
    }
    // A recall that was not asked to rerank says nothing about it.
    assert!(serde_json::to_value(&fused).unwrap().get("rerank_skipped").is_none());
}

/// With one hit or none there is nothing to order: the reranker is not called, and the recall
/// does not say it reranked. Nothing was left out either.
#[tokio::test]
async fn a_recall_with_nothing_to_order_is_not_called_reranked() {
    let dir = tempfile::tempdir().unwrap();
    let e = with(&engine(dir.path(), |_| {}).await, Does::Fails);
    let one = "user:one";
    e.remember(RememberRequest { subject: Some(one.into()), content: "The renewal of Acme is in March".into(), wait: true, actor: Some("test".into()), ..Default::default() })
        .await
        .unwrap();
    for (subject, hits) in [(one, 1), ("user:nobody", 0)] {
        let r = e
            .recall(RecallRequest { subject: Some(subject.into()), query: "Acme renewal".into(), rerank: Some(true), actor: Some("test".into()), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(r.hits.len(), hits);
        assert!(!r.reranked && r.rerank_skipped.is_none() && r.degraded.is_none(), "{subject}: reranked {}, skipped {:?}", r.reranked, r.rerank_skipped);
        let record = e.recall_record(&e.cfg.memory.tenant, r.recall_id.unwrap()).await.unwrap().unwrap();
        assert!(!record.reranked);
    }
}

#[tokio::test]
async fn no_rerank_deadline_waits_for_the_reranker() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), |c| c.rerank.timeout_ms = 0).await;
    let r = recall(&with(&e, Does::ReversesAfter(Duration::from_millis(300))), true).await;
    assert!(r.reranked && r.rerank_skipped.is_none() && r.degraded.is_none());
}
