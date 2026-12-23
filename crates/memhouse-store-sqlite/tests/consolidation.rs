// SPDX-License-Identifier: Apache-2.0
//! Consolidation through the engine on the Lite store (G25; MEM-06, ECON-05), with a stand-in
//! summariser. The safety properties are governance checks (`consolidation_checks`) and store
//! conformance cases; here are the acceptance at 10,000 events, the schedule and the answers
//! that are not stored.

use chrono::{Duration, SubsecRound, Utc};
use memhouse_conformance::fakes::{HashEmbedder, PricedChat};
use memhouse_core::consolidation::{is_summary, ConsolidationJob, ConsolidationLimits};
use memhouse_core::traits::EmbedKind;
use memhouse_core::types::*;
use memhouse_core::{Config, Embedder, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

const T: &str = "acme";

fn config() -> Config {
    let mut cfg = Config::default();
    cfg.memory.tenant = T.into();
    cfg.embedding.dim = 64;
    cfg.governance.audit_reads = false;
    cfg.consolidation.enabled = true;
    cfg
}

async fn engine_at(path: &Path, cfg: Config, chat: Arc<PricedChat>) -> Engine {
    let store = SqliteStore::open(path, "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(64));
    store.migrate(64, &embedder.id).await.unwrap();
    Engine::new(Arc::new(store), embedder, None, cfg).with_consolidation_chat(Some(chat))
}

async fn insert(e: &Engine, subject: &str, texts: &[String], days: i64) -> Vec<Uuid> {
    let vectors = HashEmbedder::new(64).embed(texts, EmbedKind::Passage).await.unwrap();
    let at = (Utc::now() - Duration::days(days)).trunc_subsecs(6);
    let recs: Vec<NewMemory> = texts
        .iter()
        .zip(vectors)
        .enumerate()
        .map(|(i, (text, v))| {
            let m: Memory = serde_json::from_value(serde_json::json!({
                "id": Uuid::now_v7(), "tenant": T, "subject": subject, "kind": "episodic", "status": "committed", "content": text,
                "session_id": "s-1", "occurred_at": null, "valid_from": at + Duration::seconds(i as i64), "valid_to": null, "supersedes": null,
                "labels": [], "tags": [], "source": "test", "confidence": 1.0, "metadata": {}, "created_at": at + Duration::seconds(i as i64),
                "expires_at": null, "scope": {}, "provenance": { "agent": "agent:a" }
            }))
            .unwrap();
            let mut n = NewMemory::new(m, memhouse_core::engine::content_hash(&format!("{subject}/{i}/{text}")));
            n.embedding = Some(v);
            n
        })
        .collect();
    e.store.insert(&recs).await.unwrap();
    recs.into_iter().map(|r| r.memory.id).collect()
}

async fn summaries(e: &Engine, subject: &str) -> Vec<Memory> {
    e.list(None, Some(subject.into()), None, 5000, 0, true).await.unwrap().into_iter().filter(is_summary).collect()
}

/// MEM-06's acceptance at its size: 10,000 events, every summary linked to its sources, and
/// the recall of a fact stated in an event not worse than before (QUAL-05: at most 2 points).
#[tokio::test]
async fn ten_thousand_events_are_summarised_and_still_found() {
    let dir = tempfile::tempdir().unwrap();
    let chat = PricedChat::summariser();
    let e = engine_at(&dir.path().join("m.db"), config(), chat.clone()).await;
    let word = |s: usize, i: usize, k: usize| format!("w{}", &memhouse_core::engine::content_hash(&format!("{s}/{i}/{k}"))[..7]);
    let (subjects, each) = (20, 500);
    let mut ids = vec![];
    for s in 0..subjects {
        let texts: Vec<String> = (0..each).map(|i| format!("Visit {i} noted {} and {} at {}", word(s, i, 0), word(s, i, 1), word(s, i, 2))).collect();
        ids.push(insert(&e, &format!("user:{s}"), &texts, 200).await);
    }
    // Events asked for by words only they have: how often the event is among the first ten.
    let found = || async {
        let (mut n, mut all) = (0, 0);
        for (s, ids) in ids.iter().enumerate() {
            for i in (0..each).step_by(50) {
                let r = RecallRequest { subject: Some(format!("user:{s}")), query: format!("{} {}", word(s, i, 0), word(s, i, 2)), k: Some(10), ..Default::default() };
                n += e.recall(r).await.unwrap().hits.iter().any(|h| h.memory.id == ids[i]) as u32;
                all += 1;
            }
        }
        n as f64 / all as f64
    };
    let before = found().await;
    let r = e.consolidate(&ConsolidationLimits::default()).await.unwrap();
    assert_eq!((r.summaries, r.sources, r.failed, r.refused, r.backlog.records), (500, 10_000, 0, 0, 0), "{r:?}");
    assert!((r.cost_usd - 500.0 * chat.call_cost_usd()).abs() < 1e-9);
    let mut linked = HashSet::new();
    for s in 0..subjects {
        for m in summaries(&e, &format!("user:{s}")).await {
            for id in m.metadata["source_ids"].as_array().unwrap() {
                assert!(linked.insert(id.as_str().unwrap().parse::<Uuid>().unwrap()), "an event has two summaries");
            }
        }
    }
    assert_eq!(linked, ids.iter().flatten().copied().collect::<HashSet<_>>());
    let after = found().await;
    println!("found before {before:.3}, after {after:.3}");
    assert!(before > 0.9 && after >= before - 0.02, "found before {before}, after {after}");
}

/// ECON-05's acceptance: a nightly window. Outside it nothing runs, inside it the batches do,
/// and the interval keeps a second pass from following at once.
#[tokio::test]
async fn the_job_keeps_to_its_window() {
    use memhouse_core::intake::Job;
    let dir = tempfile::tempdir().unwrap();
    let chat = PricedChat::summariser();
    let mut cfg = config();
    cfg.consolidation.window = "01:00-05:00".into();
    let e = engine_at(&dir.path().join("m.db"), cfg, chat.clone()).await;
    let texts: Vec<String> = (0..10).map(|i| format!("The meeting {i} agreed on item {i}")).collect();
    insert(&e, "user:n", &texts, 120).await;
    let job = ConsolidationJob::new(e.clone(), Default::default()).unwrap();
    let day = Utc::now().date_naive();
    assert!(job.run_at(day.and_hms_opt(12, 0, 0).unwrap().and_utc()).await.unwrap().is_none());
    assert_eq!(chat.calls(), 0);
    let r = job.run_at(day.and_hms_opt(2, 0, 0).unwrap().and_utc()).await.unwrap().unwrap();
    assert_eq!((r.summaries, r.sources, r.more), (1, 10, false));
    // Through the runner's own entry: a window that is open now.
    let mut cfg = config();
    cfg.consolidation.window = String::new();
    let e = engine_at(&dir.path().join("m.db"), cfg, chat.clone()).await;
    insert(&e, "user:o", &texts, 120).await;
    let job = ConsolidationJob::new(e.clone(), Default::default()).unwrap();
    assert!(!job.run_once().await.unwrap());
    assert_eq!(summaries(&e, "user:o").await.len(), 1);
    insert(&e, "user:p", &texts, 120).await;
    job.run_once().await.unwrap();
    assert_eq!(chat.calls(), 2, "the interval has not passed");
    // A process that is stopping starts no batch.
    let stop: Arc<std::sync::atomic::AtomicBool> = Default::default();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let r = e.consolidate(&ConsolidationLimits { stop: Some(stop), ..Default::default() }).await.unwrap();
    assert_eq!((r.batches, r.more), (0, true));
}

/// An answer that is no summary is not stored, is audited, and is not paid for twice; a model
/// that fails is asked again by the next pass.
#[tokio::test]
async fn an_answer_that_is_no_summary_is_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let texts: Vec<String> = (0..6).map(|i| format!("The garden walk {i} passed the old mill and the bridge")).collect();
    for (n, answer) in ["", "Quarterly revenue doubled across every overseas subsidiary.", &"mill ".repeat(4000)].into_iter().enumerate() {
        let a = answer.to_string();
        let chat = PricedChat::new("stub:bad", 10, 10, (1.0, 1.0), move |_| Ok(a.clone()));
        let e = engine_at(&dir.path().join(format!("{n}.db")), config(), chat.clone()).await;
        insert(&e, "user:g", &texts, 120).await;
        let r = e.consolidate(&Default::default()).await.unwrap();
        assert_eq!((r.refused, r.summaries), (1, 0), "{answer:.20}");
        e.consolidate(&Default::default()).await.unwrap();
        assert_eq!(chat.calls(), 1);
        assert_eq!(e.store.consolidation_counts(T).await.unwrap().kept_out, 6);
        assert_eq!(e.store.audit_log(T, 50).await.unwrap().iter().filter(|a| a.action == "consolidation.refuse").count(), 1);
    }
    let down = PricedChat::new("stub:down", 10, 10, (1.0, 1.0), |_| anyhow::bail!("503"));
    let e = engine_at(&dir.path().join("down.db"), config(), down.clone()).await;
    insert(&e, "user:g", &texts, 120).await;
    for _ in 0..2 {
        assert_eq!(e.consolidate(&Default::default()).await.unwrap().failed, 1);
    }
    assert_eq!(down.calls(), 2);
    // An account with no credit left ends the pass: that is no fault of the batch.
    let broke = PricedChat::new("stub:broke", 10, 10, (1.0, 1.0), |_| {
        Err(memhouse_core::traits::ModelUnavailable { reason: "no credit left".into(), retry_after: std::time::Duration::from_secs(900) }.into())
    });
    let e = engine_at(&dir.path().join("broke.db"), config(), broke).await;
    insert(&e, "user:g", &texts, 120).await;
    let r = e.consolidate(&Default::default()).await.unwrap();
    assert_eq!((r.failed, r.stopped.as_deref()), (0, Some("no credit left")));
}

/// Without a model nothing runs; a configuration that is wrong is refused when it is read.
#[tokio::test]
async fn off_and_misconfigured() {
    assert!(!Config::default().consolidation.enabled);
    for f in [
        (|c: &mut Config| c.consolidation.window = "late".into()) as fn(&mut Config),
        |c| c.consolidation.min_records = 1,
        |c| c.consolidation.batch_records = 3,
        |c| c.consolidation.interval_secs = 0,
        |c| c.consolidation.max_input_chars = 10,
    ] {
        let mut c = Config::default();
        f(&mut c);
        assert!(c.check_ranges().is_err());
    }
    let dir = tempfile::tempdir().unwrap();
    let e = engine_at(&dir.path().join("m.db"), config(), PricedChat::summariser()).await.with_consolidation_chat(None);
    assert!(e.consolidate(&Default::default()).await.is_err());
}

/// A summary and its links move with an export: imported elsewhere, its events have it.
#[tokio::test]
async fn an_import_keeps_the_links() {
    let dir = tempfile::tempdir().unwrap();
    let a = engine_at(&dir.path().join("a.db"), config(), PricedChat::summariser()).await;
    let texts: Vec<String> = (0..6).map(|i| format!("The ferry crossing {i} was late because of fog")).collect();
    insert(&a, "user:f", &texts, 120).await;
    a.consolidate(&Default::default()).await.unwrap();
    let mut out = vec![];
    memhouse_core::format::export(&a, &mut out, T, None).await.unwrap();
    let chat = PricedChat::summariser();
    let b = engine_at(&dir.path().join("b.db"), config(), chat.clone()).await;
    memhouse_core::format::import(&b, out.as_slice(), "test").await.unwrap();
    assert_eq!(summaries(&b, "user:f").await.len(), 1);
    b.consolidate(&Default::default()).await.unwrap();
    assert_eq!(chat.calls(), 0, "the events were summarised again");
    // The import again changes nothing.
    memhouse_core::format::import(&b, out.as_slice(), "test").await.unwrap();
    assert_eq!(b.store.consolidation_counts(T).await.unwrap().sources, 6);
}
