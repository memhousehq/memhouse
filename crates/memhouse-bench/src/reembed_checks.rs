// SPDX-License-Identifier: Apache-2.0
//! Governance checks for changing the embedding model of a running service (roadmap G25;
//! INT-08, TR-MS-04). Each runs on a scratch database of the profile under test, with stand-in
//! embedders in this process: nothing is paid.
//!
//! - `reembed_under_load`: two serving processes recall and write without a pause while a third
//!   re-embeds the database and switches it; no recall and no write fails, and none is answered
//!   by comparing vectors of two models.
//! - `reembed_gate`: a model that does worse on a tenant's evaluation suite is refused before
//!   anything is changed.

use crate::eval_checks::controlled;
use crate::gov2_checks::{scratched, verdict, words};
use crate::governance::{check, stub_engine, Check, NO_RECALL_DEADLINE};
use memhouse_core::engine::content_hash;
use memhouse_core::reembed;
use memhouse_core::traits::EmbedKind;
use memhouse_core::types::*;
use memhouse_core::{Embedder, Engine};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Outcome = anyhow::Result<(bool, String, String)>;

pub(crate) async fn run(engine: &Engine) -> Vec<Check> {
    let list: Vec<(&str, &str, &str, Outcome)> = vec![
        (
            "reembed_under_load",
            "INT-08 / TR-MS-04 (G25)",
            "Two processes that recall and write without a pause while the database is re-embedded and switched to another model take over with it by themselves: no recall fails or is degraded, none compares vectors of two models, and every write is stored once, with the new model's vector",
            scratched(engine, "reload", under_load).await,
        ),
        (
            "reembed_gate",
            "TR-MS-04 / QUAL-05 (G25)",
            "Before a re-embedding the tenants' evaluation suites are replayed with both models: a model that does worse than the limits allow is refused, one that does as well is not, and the trial leaves nothing in the database",
            scratched(engine, "regate", gate).await,
        ),
    ];
    list.into_iter()
        .map(|(id, req, title, result)| match result {
            Ok((passed, value, detail)) => check(id, req, title, passed, value, "all", detail),
            Err(e) => crate::governance::errored(id, req, title, "all", e),
        })
        .collect()
}

/// A vector per whole text, unlike that of any other text and unlike the same text's in another
/// model: the similarity of a record to a question that repeats it is 1 only within one model.
/// Both models have one size, so the database cannot tell a mixed comparison by itself. A
/// passage without the model's prefix gets another vector than the question asks for.
struct Exact {
    id: &'static str,
    prefix: &'static str,
}

const DIM: usize = 64;

#[async_trait::async_trait]
impl Embedder for Exact {
    fn id(&self) -> &str {
        self.id
    }
    fn dim(&self) -> usize {
        DIM
    }
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        // A real model takes its time; the switch falls between the steps of a request.
        tokio::time::sleep(Duration::from_millis(2)).await;
        Ok(texts
            .iter()
            .map(|t| {
                let text = match kind {
                    EmbedKind::Query => t.as_str(),
                    EmbedKind::Passage => t.strip_prefix(self.prefix).unwrap_or("no prefix"),
                };
                let h = content_hash(&format!("{}/{text}", self.id));
                let bits = u64::from_str_radix(&h[..16], 16).unwrap_or(0);
                (0..DIM).map(|i| if bits >> i & 1 == 1 { 0.125 } else { -0.125 }).collect()
            })
            .collect())
    }
}

const OLD: Exact = Exact { id: "stub:old", prefix: "" };
const NEW: Exact = Exact { id: "stub:new", prefix: "doc: " };
const SUBJECT: &str = "gov:reload";
const RECORDS: usize = 300;

/// An engine on `which` model; `serve` migrates, as a server does at its start.
async fn on(base: &Engine, url: &str, which: Exact, serve: bool) -> anyhow::Result<Engine> {
    let e = stub_engine(base, url, which.id, DIM, which.prefix, serve).await?;
    let mut cfg = (*e.cfg).clone();
    cfg.memory.recall_timeout_ms = NO_RECALL_DEADLINE;
    Ok(Engine::new(e.store.clone(), Arc::new(which), None, cfg))
}

async fn remember(e: &Engine, content: String, wait: bool) -> anyhow::Result<RememberResult> {
    e.remember(RememberRequest { subject: Some(SUBJECT.into()), content, actor: Some("bench".into()), wait, ..Default::default() }).await
}

/// Ask for a record by its own text, by vectors alone, and say what is wrong with the answer.
async fn ask(e: &Engine, text: &str) -> Result<(), String> {
    let req = RecallRequest { subject: Some(SUBJECT.into()), query: text.into(), k: Some(3), mode: Some(RetrievalMode::Dense), ..Default::default() };
    match e.recall(req).await {
        Err(err) => Err(format!("a recall failed: {err:#}")),
        Ok(r) if r.degraded.is_some() => Err("a recall was degraded".into()),
        Ok(r) => match r.hits.first() {
            Some(h) if h.memory.content == text && h.similarity.is_some_and(|s| s > 0.99) => Ok(()),
            Some(h) => Err(format!("a recall's first answer had similarity {:?} and was {}the record asked for", h.similarity, if h.memory.content == text { "" } else { "not " })),
            None => Err("a recall found nothing".into()),
        },
    }
}

#[derive(Default)]
struct Load {
    stop: AtomicBool,
    switched: AtomicBool,
    before: AtomicUsize,
    after: AtomicUsize,
    problems: Mutex<Vec<String>>,
    /// The text of every write that was acknowledged.
    written: Mutex<Vec<String>>,
    slowest: Mutex<Duration>,
}

impl Load {
    fn problem(&self, p: String) {
        self.problems.lock().expect("problems").push(p);
    }
}

async fn under_load(base: &Engine, url: String) -> Outcome {
    let first = on(base, &url, OLD, true).await?;
    let texts: Vec<String> = (0..RECORDS).map(|i| words("reload", i)).collect();
    for t in &texts {
        remember(&first, t.clone(), true).await?;
    }
    let mut servers = vec![];
    for _ in 0..2 {
        let (now, next) = (on(base, &url, OLD, true).await?, on(base, &url, NEW, false).await?);
        servers.push(now.with_next(next.store.clone(), next.embedder.clone(), (*next.cfg).clone())?);
    }
    let load = Arc::new(Load::default());
    let mut tasks = vec![];
    for (s, e) in servers.iter().enumerate() {
        for w in 0..3 {
            let (e, load, texts) = (e.clone(), load.clone(), texts.clone());
            tasks.push(tokio::spawn(async move {
                let mut i = s * 97 + w * 31;
                while !load.stop.load(SeqCst) {
                    let start = Instant::now();
                    if let Err(p) = ask(&e, &texts[i % texts.len()]).await {
                        load.problem(p);
                    }
                    let took = start.elapsed();
                    let mut slowest = load.slowest.lock().expect("slowest");
                    *slowest = (*slowest).max(took);
                    if load.switched.load(SeqCst) { &load.after } else { &load.before }.fetch_add(1, SeqCst);
                    i += 1;
                }
            }));
        }
        // Writes, answered after the gate and before it by turns.
        let (e, load) = (e.clone(), load.clone());
        tasks.push(tokio::spawn(async move {
            let mut i = 0;
            while !load.stop.load(SeqCst) {
                let text = words(&format!("written {s}"), i);
                match remember(&e, text.clone(), i % 2 == 0).await {
                    Ok(r) if r.deduplicated || matches!(r.status, MemoryStatus::Rejected | MemoryStatus::Quarantined) => {
                        load.problem(format!("a write became {} (duplicate: {})", r.status.as_str(), r.deduplicated))
                    }
                    Ok(_) => load.written.lock().expect("written").push(text),
                    Err(err) => load.problem(format!("a write failed: {err:#}")),
                }
                i += 1;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }));
    }
    let reached = |n: &'static str, count: usize| {
        let load = load.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(60);
            while if n == "before" { &load.before } else { &load.after }.load(SeqCst) < count && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    reached("before", 60).await;
    // The process that re-embeds; small batches, so that writes arrive during the passes.
    let changer = on(base, &url, NEW, false).await?;
    let moved = reembed::run(&changer, "bench", 32, |_, _| {}).await;
    load.switched.store(true, SeqCst);
    if moved.is_ok() {
        reached("after", 120).await;
    }
    load.stop.store(true, SeqCst);
    for t in tasks {
        t.await?;
    }
    let report = match moved? {
        reembed::Outcome::Done(r) => r,
        reembed::Outcome::Current(_) => anyhow::bail!("re-embedding did nothing"),
    };

    let mut problems = std::mem::take(&mut *load.problems.lock().expect("problems"));
    let failed = problems.len();
    problems.sort();
    problems.dedup();
    problems.truncate(5);
    if !servers[0].settle_subject(None, SUBJECT, Duration::from_secs(60)).await? {
        problems.push("writes were left in the queue".into());
    }
    if servers.iter().any(|e| e.now().embedder.id() != NEW.id) {
        problems.push("a server did not take over with the new model".into());
    }
    // Every acknowledged write is there, once, and is found by the new model's vector.
    let written = std::mem::take(&mut *load.written.lock().expect("written"));
    let stored = changer.list(None, Some(SUBJECT.into()), None, 100_000, 0, true).await?;
    let reader = on(base, &url, NEW, true).await?;
    let mut lost = vec![];
    for t in &written {
        let n = stored.iter().filter(|m| m.content == *t && m.status == MemoryStatus::Committed).count();
        if n != 1 {
            lost.push(format!("a write is stored {n} times"));
        } else if let Err(p) = ask(&reader, t).await {
            lost.push(format!("after the switch, for a record written during it, {p}"));
        }
    }
    problems.extend(lost.into_iter().take(3));
    let (before, after) = (load.before.load(SeqCst), load.after.load(SeqCst));
    if before == 0 || after == 0 || written.is_empty() {
        problems.push(format!("the load did not run: {before} recalls before the switch, {after} after, {} writes", written.len()));
    }
    verdict(
        problems,
        format!("{failed} failed of {} recalls and {} writes, {} records moved in {} passes", before + after, written.len(), report.records, report.passes),
        &format!("the slowest recall took {} ms ({after} of them after the switch)", load.slowest.lock().expect("slowest").as_millis()),
    )
}

/// A model that puts every text in one place: whatever is written next is a near-duplicate.
struct Blind;

#[async_trait::async_trait]
impl Embedder for Blind {
    fn id(&self) -> &str {
        "stub:blind"
    }
    fn dim(&self) -> usize {
        8
    }
    async fn embed(&self, texts: &[String], _: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(vec![vec![0.35355338; 8]; texts.len()])
    }
}

async fn gate(base: &Engine, url: String) -> Outcome {
    let live = stub_engine(base, &url, "stub:e", 256, "", true).await?;
    for tenant in ["default", "other"] {
        live.eval_suite_put(tenant, &controlled(6), "bench").await?;
        // Kept with the first use of a tenant, whoever asks.
        live.policy_for(tenant).await?;
    }
    remember(&live, words("gate", 0), true).await?;
    // Without the size on disk: vacuuming changes that at a time of its own.
    let left = || async {
        let summary = memhouse_core::migrate::Summary { size_bytes: None, ..live.store.migration_summary().await? };
        anyhow::Ok((summary, live.store.embedding_identity().await?, live.store.eval_runs("default", None, 10).await?.len()))
    };
    let was = left().await?;
    let empty = |embedder: Arc<dyn Embedder>| {
        let cfg = (*live.cfg).clone();
        async move {
            let store = Arc::new(memhouse_store_sqlite::SqliteStore::in_memory("")?);
            memhouse_core::Store::migrate(&*store, embedder.dim(), embedder.id()).await?;
            anyhow::Ok(Engine::new(store, embedder, None, cfg))
        }
    };
    let same = reembed::trial(&live, &empty(live.embedder.clone()).await?, &empty(Arc::new(crate::governance::StubEmbedder { id: "stub:f".into(), dim: 256 })).await?).await?;
    let worse = reembed::trial(&live, &empty(live.embedder.clone()).await?, &empty(Arc::new(Blind)).await?).await?;
    let mut problems = vec![];
    if (same.tenants, same.suites) != (2, 2) || same.findings.is_empty() {
        problems.push(format!("{} suites of {} tenants were compared, not 2 of 2", same.suites, same.tenants));
    }
    if let Err(e) = same.allow(false) {
        problems.push(format!("a model that does as well was refused: {e:#}"));
    }
    if worse.allow(false).is_ok() {
        problems.push("a model that keeps nothing apart was let through".into());
    }
    if worse.allow(true).is_err() {
        problems.push("an operator could not go on anyway".into());
    }
    if left().await? != was {
        problems.push(format!("the trial changed the database: {was:?}, then {:?}", left().await?));
    }
    verdict(
        problems,
        format!("{} of {} comparisons past the limit refused", worse.failed().count(), worse.findings.len()),
        "two tenants' suites, replayed on empty stores in memory",
    )
}
