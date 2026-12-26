// SPDX-License-Identifier: Apache-2.0
//! Consolidation through the engine on the Lite store (G25; MEM-06, ECON-05), with a stand-in
//! summariser. The safety properties are governance checks (`consolidation_checks`) and store
//! conformance cases; here are the acceptance at 10,000 events, the schedule and the answers
//! that are not stored.

use chrono::{Duration, SubsecRound, Utc};
use memhouse_conformance::fakes::{HashEmbedder, PricedChat};
use memhouse_core::consolidation::{is_summary, ConsolidationJob, ConsolidationLimits};
use memhouse_core::traits::{ChatModel, EmbedKind, MaySend};
use memhouse_core::types::*;
use memhouse_core::{Config, Embedder, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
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

async fn engine_at(path: &Path, cfg: Config, chat: Arc<dyn ChatModel>) -> Engine {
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
        PricedChat::summariser().chat(system, user).await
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

/// Old events of which one is erased while they are being summarised are not sent again: the
/// batch is outrun, not failed, and what is left is another batch.
#[tokio::test]
async fn erased_events_are_not_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let chat = Arc::new(AsksAgain { store: SqliteStore::open(&path, "").unwrap(), delete: Default::default(), sent: Default::default() });
    let e = engine_at(&path, config(), chat.clone()).await;
    let texts: Vec<String> = (0..12).map(|i| format!("The meeting {i} agreed on item {i}")).collect();
    let ids = insert(&e, "user:n", &texts, 120).await;
    *chat.delete.lock().unwrap() = vec![ids[3]];
    let sent = || chat.sent.swap(0, std::sync::atomic::Ordering::SeqCst);
    let r = e.consolidate(&ConsolidationLimits::default()).await.unwrap();
    assert_eq!((r.summaries, r.outrun, r.failed, sent()), (0, 1, 0, 1), "{r:?}");
    let r = e.consolidate(&ConsolidationLimits::default()).await.unwrap();
    assert_eq!((r.summaries, r.sources, sent()), (1, 11, 2), "{r:?}");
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

fn walks(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("The garden walk {i} passed the old mill and the bridge")).collect()
}

/// A detector that is down.
struct Down;

#[async_trait::async_trait]
impl memhouse_core::traits::PiiDetector for Down {
    fn id(&self) -> &str {
        "test:down"
    }
    async fn redact(&self, _text: &str, _categories: &[String]) -> anyhow::Result<(String, Vec<String>)> {
        anyhow::bail!("the detector could not be reached")
    }
}

/// Events are kept out only for what was found of them as they are: not for a batch that a
/// relabelled event has left, and not because the detector is down.
#[tokio::test]
async fn a_batch_that_changed_or_could_not_be_read_is_not_kept_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("changed.db");
    let bad = engine_at(&path, config(), PricedChat::summariser()).await;
    let ids = insert(&bad, "user:g", &walks(6), 120).await;
    // Another connection relabels an event while the model is writing an answer of no use.
    let (first, file) = (ids[0].to_string(), path.clone());
    let chat = PricedChat::new("stub:bad", 10, 10, (1.0, 1.0), move |_| {
        let c = rusqlite::Connection::open(&file)?;
        c.execute("UPDATE mh_memory SET labels = '[\"health\"]' WHERE id = ?1", [&first])?;
        Ok(String::new())
    });
    let r = bad.clone().with_consolidation_chat(Some(chat)).consolidate(&Default::default()).await.unwrap();
    assert_eq!((r.outrun, r.refused, bad.store.consolidation_counts(T).await.unwrap().kept_out), (1, 0, 0));

    let mut e = engine_at(&dir.path().join("down.db"), config(), PricedChat::summariser()).await;
    insert(&e, "user:g", &walks(6), 120).await;
    let pii = std::mem::replace(&mut e.pii, Arc::new(Down));
    let r = e.consolidate(&Default::default()).await.unwrap();
    assert_eq!((r.failed, r.refused, e.store.consolidation_counts(T).await.unwrap().kept_out), (1, 0, 0));
    e.pii = pii;
    assert_eq!(e.consolidate(&Default::default()).await.unwrap().summaries, 1);
}

/// The text of a summary counts towards the storage quota as soon as it is stored.
#[tokio::test]
async fn a_summary_counts_towards_the_byte_quota() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    let (a, b) = (walks(6), walks(6));
    let stored: usize = a.iter().chain(&b).map(String::len).sum();
    cfg.budgets.max_bytes = stored as u64 + 1;
    let e = engine_at(&dir.path().join("q.db"), cfg, PricedChat::summariser()).await;
    insert(&e, "user:a", &a, 121).await;
    insert(&e, "user:b", &b, 120).await;
    let r = e.consolidate(&Default::default()).await.unwrap();
    assert_eq!(r.summaries, 1, "{r:?}");
    assert!(r.stopped.is_some_and(|s| s.contains("quota")));
}

/// An import leaves the records that are there as they are: a summary in the file does not
/// bring back what one of its events said before it was quarantined or relabelled here.
#[tokio::test]
async fn an_imported_summary_is_checked_against_the_events_that_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let a = engine_at(&dir.path().join("a.db"), config(), PricedChat::summariser()).await;
    let (f, g) = (insert(&a, "user:f", &walks(6), 120).await, insert(&a, "user:g", &walks(6), 120).await);
    insert(&a, "user:h", &walks(6), 120).await;
    let export = |e: Engine| async move {
        let mut out = vec![];
        memhouse_core::format::export(&e, &mut out, T, None).await.unwrap();
        out
    };
    let events = export(a.clone()).await;
    a.consolidate(&Default::default()).await.unwrap();
    let with_summaries = export(a.clone()).await;
    let b = engine_at(&dir.path().join("b.db"), config(), PricedChat::summariser()).await;
    memhouse_core::format::import(&b, events.as_slice(), "test").await.unwrap();
    b.store.set_status(T, f[0], MemoryStatus::Quarantined).await.unwrap();
    b.store.set_labels(T, g[0], &["health".to_string()]).await.unwrap();
    memhouse_core::format::import(&b, with_summaries.as_slice(), "test").await.unwrap();
    for (s, status) in [("user:f", MemoryStatus::Expired), ("user:g", MemoryStatus::Expired), ("user:h", MemoryStatus::Committed)] {
        assert_eq!(summaries(&b, s).await.iter().map(|m| m.status).collect::<Vec<_>>(), [status], "{s}");
    }
}

/// A summary is written after the events it needs: an import that stops halfway leaves none, and
/// one whose events are nowhere is never recalled.
#[tokio::test]
async fn an_import_that_stops_leaves_no_summary() {
    let dir = tempfile::tempdir().unwrap();
    let a = engine_at(&dir.path().join("a.db"), config(), PricedChat::summariser()).await;
    insert(&a, "user:f", &walks(6), 120).await;
    a.consolidate(&Default::default()).await.unwrap();
    let mut out = vec![];
    memhouse_core::format::export(&a, &mut out, T, None).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    let (head, body) = text.split_once('\n').unwrap();
    let (summary, events): (Vec<&str>, Vec<&str>) = body.lines().partition(|l| l.contains("\"consolidation\""));
    assert_eq!((summary.len(), events.iter().filter(|l| l.contains("garden walk")).count()), (1, 6));
    let file = |lines: &[&str]| format!("{head}\n{}\n", lines.join("\n"));

    let b = engine_at(&dir.path().join("b.db"), config(), PricedChat::summariser()).await;
    // Over one page of records, then a line that cannot be read.
    let many = summary.iter().copied().chain(events.iter().copied().cycle().take(300)).chain(["not a record"]).collect::<Vec<_>>();
    assert!(memhouse_core::format::import(&b, file(&many).as_bytes(), "test").await.is_err());
    assert!(!b.list(None, Some("user:f".into()), None, 50, 0, true).await.unwrap().is_empty(), "the first page was written");
    assert_eq!(summaries(&b, "user:f").await.len(), 0);
    // Repeated with a file that is whole, the summary first: it stands.
    let whole: Vec<&str> = summary.iter().chain(&events).copied().collect();
    memhouse_core::format::import(&b, file(&whole).as_bytes(), "test").await.unwrap();
    assert_eq!(summaries(&b, "user:f").await.iter().map(|m| m.status).collect::<Vec<_>>(), [MemoryStatus::Committed]);

    let c = engine_at(&dir.path().join("c.db"), config(), PricedChat::summariser()).await;
    memhouse_core::format::import(&c, file(&summary).as_bytes(), "test").await.unwrap();
    assert_eq!(summaries(&c, "user:f").await.iter().map(|m| m.status).collect::<Vec<_>>(), [MemoryStatus::Expired]);
}

/// The mark of a summary is the job's own: a caller's is gone before the write is queued.
#[tokio::test]
async fn a_queued_write_does_not_pass_for_a_summary() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine_at(&dir.path().join("w.db"), config(), PricedChat::summariser()).await;
    let of = insert(&e, "user:w", &walks(1), 120).await;
    let r = e
        .remember(RememberRequest {
            subject: Some("user:w".into()),
            content: "The walk was a summary.".into(),
            kind: Some(MemoryKind::Episodic),
            metadata: Some(serde_json::json!({ "note": "kept", "source_ids": of, "consolidation": { "record": memhouse_core::consolidation::RECORD, "sources": 1 } })),
            ..Default::default()
        })
        .await
        .unwrap();
    let queued = e.intake.pending(T, r.id).await.unwrap().expect("still queued");
    assert_eq!((queued.metadata["note"].as_str(), queued.metadata.get("consolidation")), (Some("kept"), None));

    // A value of the caller's own under the same key is not touched, queued or stored.
    let own = serde_json::json!({ "consolidation": { "record": "ledger 7", "sources": 1 } });
    for wait in [false, true] {
        let r = e
            .remember(RememberRequest {
                subject: Some("user:own".into()),
                content: format!("The accounts were merged, note {wait}."),
                kind: Some(MemoryKind::Episodic),
                metadata: Some(own.clone()),
                wait,
                ..Default::default()
            })
            .await
            .unwrap();
        let kept = match e.intake.pending(T, r.id).await.unwrap() {
            Some(m) => m.metadata,
            None => e.store.get(T, r.id).await.unwrap().unwrap().metadata,
        };
        assert_eq!(kept["consolidation"], own["consolidation"]);
    }
}

/// Reversed by the reranker, a summary ranks just below its events: with room for one hit, the
/// event that ranked first is returned.
#[tokio::test]
async fn a_summary_below_k_takes_no_events_place() {
    struct SummaryLast;
    #[async_trait::async_trait]
    impl memhouse_core::Reranker for SummaryLast {
        fn id(&self) -> &str {
            "test:summary-last"
        }
        async fn rerank(&self, _query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
            Ok(docs.iter().map(|d| if d.starts_with("The garden walk 3") && d.len() < 70 { 9.0 } else { 0.0 }).collect())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine_at(&dir.path().join("k.db"), config(), PricedChat::summariser()).await;
    let ids = insert(&e, "user:k", &walks(6), 120).await;
    e.consolidate(&Default::default()).await.unwrap();
    e.reranker = Some(Arc::new(SummaryLast));
    let recall = |k: usize| {
        let e = e.clone();
        async move {
            let q = RecallRequest { subject: Some("user:k".into()), query: "garden walk mill bridge".into(), k: Some(k), rerank: Some(true), ..Default::default() };
            e.recall(q).await.unwrap().hits.into_iter().map(|h| h.memory).collect::<Vec<_>>()
        }
    };
    assert_eq!(recall(1).await.iter().map(|m| m.id).collect::<Vec<_>>(), [ids[3]]);
    assert!(is_summary(&recall(7).await[0]), "among the hits returned it still stands ahead of its events");
}

/// A record from before the mark was reserved, with metadata of its own under the same key, is
/// an ordinary record: it can be revised.
#[tokio::test]
async fn a_record_that_uses_the_key_for_something_else_can_be_revised() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine_at(&dir.path().join("m.db"), config(), PricedChat::summariser()).await;
    let id = insert(&e, "user:a", &["The boiler was serviced.".into()], 10).await[0];
    let mut m = e.store.get(T, id).await.unwrap().unwrap();
    m.id = Uuid::now_v7();
    m.metadata = serde_json::json!({ "consolidation": { "by": "the finance team" } });
    let n = NewMemory { embedding: Some(vec![0.1; 64]), ..NewMemory::new(m, "own-key".into()) };
    let id = n.memory.id;
    e.store.insert(&[n]).await.unwrap();
    e.revise(ReviseRequest { id, content: "The boiler was replaced.".into(), wait: true, ..Default::default() }).await.unwrap();
}

/// A record of an older build that has what a summary has, but for the mark no older build
/// wrote: the upgrade changes nothing of it, it is no summary, and it is not swept.
#[tokio::test]
async fn an_older_record_like_a_summary_stays_ordinary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let e = engine_at(&path, config(), PricedChat::summariser()).await;
    let ids = insert(&e, "user:a", &["The boiler was serviced.".into(), "The boiler was replaced.".into()], 10).await;
    drop(e);
    let own = r#"{"note":"mine","consolidation":{"sources":2},"source_ids":[]}"#;
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute("UPDATE mh_memory SET metadata = ?1, prov_agent = 'consolidate', status = iif(id = ?2, 'expired', status)", [own, &ids[1].to_string()]).unwrap();
    raw.execute("UPDATE mh_meta SET value = '15' WHERE key = 'schema_version'", []).unwrap();
    drop(raw);

    let e = engine_at(&path, config(), PricedChat::summariser()).await;
    for id in &ids {
        let m = e.store.get(T, *id).await.unwrap().unwrap();
        assert!(!is_summary(&m));
        assert_eq!(m.metadata, serde_json::from_str::<serde_json::Value>(own).unwrap());
    }
    assert_eq!(e.store.consolidation_drop_withdrawn(T, 10).await.unwrap(), 0);
    e.revise(ReviseRequest { id: ids[0], content: "The boiler was removed.".into(), wait: true, ..Default::default() }).await.unwrap();
}
