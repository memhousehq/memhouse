// SPDX-License-Identifier: Apache-2.0
//! Benchmark runner: replays each conversation into MemHouse through the public engine API,
//! asks every question, scores retrieval against ground-truth evidence and (optionally) scores
//! answers with an LLM judge using the benchmark's own protocol.

use crate::datasets::{self, Item, Question, Selection};
use crate::metrics::{self, eval_ranking, unique_in_order, Estimate, Latency};
use crate::reader::Reader;
use futures::FutureExt;
use memhouse_core::consolidation::is_summary;
use memhouse_core::types::*;
use memhouse_core::Engine;
use memhouse_models::LlmUsage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const SESSION_KS: [usize; 4] = [1, 3, 5, 10];
pub const ROUND_KS: [usize; 6] = [1, 3, 5, 10, 30, 50];
pub const FETCH_K: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QaResult {
    pub answer: String,
    /// Empty, and `correct` none, when the answer was not judged: a search it made was degraded, so
    /// the run is refused, but what its calls took is still reported.
    pub judgement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correct: Option<bool>,
    #[serde(default)]
    pub answer_usage: LlmUsage,
    #[serde(default)]
    pub judge_usage: LlmUsage,
    /// `--answer-steps`: each call of the answer model; `answer_usage` is their sum.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answer_turns: Vec<LlmUsage>,
    /// `--answer-steps`: the time of the searches, part of what an agent's user waits for.
    #[serde(default)]
    pub answer_search_ms: f64,
    /// `--answer-steps`: the searches the answer model made before it answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub searches: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionResult {
    pub id: String,
    pub qtype: String,
    pub abstention: bool,
    /// Retrieval metrics; empty when the question has no evidence to score against.
    pub metrics: BTreeMap<String, f64>,
    pub recall_ms: f64,
    #[serde(default)]
    pub search_ms: f64,
    #[serde(default)]
    pub embed_ms: f64,
    pub top_sessions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa: Option<QaResult>,
    /// Why the recall was degraded: answered empty (its deadline passed, or retrieval failed),
    /// or, in a run that asked for reranking, returned without it. What it returned is then
    /// not what retrieval finds when it finishes.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub degraded: Option<String>,
    /// Summaries of older rounds among what the answer model was given (`--consolidate`).
    #[serde(skip_serializing_if = "is_zero", default)]
    pub summaries_shown: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemResult {
    pub conv_id: String,
    pub sessions: usize,
    pub rounds: usize,
    pub ingest_ms: f64,
    pub questions: Vec<QuestionResult>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub enrich: Option<ItemEnrich>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub consolidated: Option<ItemConsolidated>,
}

/// The same questions once the item's rounds have summaries (`--consolidate`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemConsolidated {
    pub summaries: u64,
    /// Rounds the summaries stand for.
    pub sources: u64,
    /// Summaries that were not admitted or not usable, and model calls that failed (tried
    /// again: an item with rounds left unsummarised by a failure is not asked a second time).
    pub refused: u64,
    pub failed: u64,
    /// What is known of their cost: `unpriced` calls reported neither a cost nor their tokens.
    pub cost_usd: f64,
    #[serde(default)]
    pub unpriced: u64,
    pub questions: Vec<QuestionResult>,
}

/// Background enrichment of one benchmark item (all of its sessions).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemEnrich {
    pub jobs: Vec<memhouse_core::types::EnrichOutcome>,
    pub failed: i64,
    /// Time from the end of ingest until every job had finished.
    pub wait_ms: f64,
    /// A recall run right after ingest, while jobs were still queued or running: it shows that
    /// recall does not wait for enrichment.
    pub recall_during_ms: Option<f64>,
    pub pending_at_recall: i64,
    /// Derived facts stored for the item.
    pub facts: usize,
}

#[derive(Clone)]
pub struct QaSetup {
    pub answer: Reader,
    pub judge: Reader,
    pub answer_k: usize,
    /// Derived facts given to the answer model, besides the `answer_k` rounds.
    pub answer_facts: usize,
    /// Answer prompt: 1 = short direct answer, 2 = per-question-type guidance and an "Answer:" line,
    /// 3 = the product's answer context and recommended answer instructions.
    pub prompt_version: u8,
    /// Turns in which the answer model may search again before it answers (0: one recall, one
    /// answer).
    pub answer_steps: usize,
    /// The answer model has to search in its first turn.
    pub search_first: bool,
    /// Answer instructions on trial, instead of the ones the product ships.
    pub instructions: Option<String>,
    pub spending: Spending,
    /// `--qa-dry-run`: the prompts are written here and no model is called.
    pub dry_run: Option<Arc<Mutex<std::fs::File>>>,
}

/// What a run has spent on answers, judgements and summaries, shared by all workers.
#[derive(Clone)]
pub struct Spending {
    /// Stop the run once this much has been spent (USD); answers and judgements without a known
    /// price count as 0, and a summary model without one is refused before the run.
    max_cost_usd: Option<f64>,
    micro_usd: Arc<std::sync::atomic::AtomicU64>,
}

impl Spending {
    pub fn new(max_cost_usd: Option<f64>) -> Spending {
        Spending { max_cost_usd, micro_usd: Default::default() }
    }

    fn charge(&self, cost_usd: Option<f64>) -> anyhow::Result<()> {
        let add = (cost_usd.unwrap_or(0.0) * 1e6).round() as u64;
        let total = self.micro_usd.fetch_add(add, Ordering::Relaxed) + add;
        if let Some(max) = self.max_cost_usd {
            if total as f64 / 1e6 > max {
                anyhow::bail!("the run's spend ${:.4} passed --max-cost-usd {max}; stopping", total as f64 / 1e6);
            }
        }
        Ok(())
    }
}

/// Set by the first item that fails: the others end at their next step, so that each of them
/// can still remove its conversation.
#[derive(Clone, Default)]
pub struct Stop(Arc<tokio::sync::watch::Sender<bool>>);

/// The error of an item that ended because another one had failed: never the reason of the run's end.
#[derive(Debug, thiserror::Error)]
#[error("the run stopped at another item")]
struct StoppedElsewhere;

impl Stop {
    fn set(&self) {
        self.0.send_replace(true);
    }

    fn is_set(&self) -> bool {
        *self.0.borrow()
    }

    /// Asked right before each step that costs something.
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        if self.is_set() {
            return Err(StoppedElsewhere.into());
        }
        Ok(())
    }

    /// Ends once it is set.
    async fn wait(&self) {
        // The sender is `self`, so it is not closed meanwhile.
        let _ = self.0.subscribe().wait_for(|stopped| *stopped).await;
    }
}

/// The extraction model of a run. Once the run stops no request is sent any more, neither a first
/// one nor a retry nor one to the large model, and the one that is out comes back: what it reserved
/// of a tenant's budget is settled and its answer is kept.
struct UntilStopped {
    model: Arc<dyn memhouse_core::ChatModel>,
    stop: Stop,
}

struct WhileRunning<'a> {
    may: &'a dyn memhouse_core::traits::MaySend,
    stop: &'a Stop,
}

#[async_trait::async_trait]
impl memhouse_core::traits::MaySend for WhileRunning<'_> {
    async fn check(&self) -> anyhow::Result<()> {
        // Not a failure of the session: its job is put back.
        if self.stop.is_set() {
            return Err(memhouse_core::traits::ModelUnavailable { reason: StoppedElsewhere.to_string(), retry_after: std::time::Duration::from_secs(60) }.into());
        }
        self.may.check().await
    }
}

#[async_trait::async_trait]
impl memhouse_core::ChatModel for UntilStopped {
    fn id(&self) -> String {
        self.model.id()
    }
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.chat_while(system, user, &memhouse_core::traits::Always).await
    }
    async fn chat_while(&self, system: &str, user: &str, may: &dyn memhouse_core::traits::MaySend) -> anyhow::Result<(String, LlmUsage)> {
        use memhouse_core::traits::MaySend;
        let may = WhileRunning { may, stop: &self.stop };
        may.check().await?;
        self.model.chat_while(system, user, &may).await
    }
    fn pricing(&self) -> Option<memhouse_core::economics::Pricing> {
        self.model.pricing()
    }
    fn paused(&self) -> Option<std::time::Duration> {
        self.model.paused()
    }
}

/// What one extraction call reads (`--enrich-chunk`), when not one ingested session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Chunk {
    /// This many rounds of one session: `rounds:1` is what an agent's hook sends after a turn.
    Rounds(usize),
    /// Rounds in their order, of one session or several, up to about this many tokens.
    Tokens(usize),
}

impl std::str::FromStr for Chunk {
    type Err = String;
    fn from_str(s: &str) -> Result<Chunk, String> {
        let bad = || format!("{s:?} is not rounds:<n> or tokens:<n>");
        let (unit, n) = s.split_once(':').ok_or_else(bad)?;
        let n = n.parse().ok().filter(|n| *n > 0).ok_or_else(bad)?;
        match unit {
            "rounds" => Ok(Chunk::Rounds(n)),
            "tokens" => Ok(Chunk::Tokens(n)),
            _ => Err(bad()),
        }
    }
}

/// The rounds of each extraction call: `rounds` are the item's, in order, each with its session
/// and its size in tokens. A round is never cut; one larger than the limit has a call of its own.
fn chunks(rounds: &[(uuid::Uuid, String, usize)], by: Chunk) -> Vec<(String, Vec<uuid::Uuid>)> {
    let mut out: Vec<(String, Vec<uuid::Uuid>)> = vec![];
    let mut size = 0;
    for (id, session, tokens) in rounds {
        let fits = out.last().is_some_and(|(s, ids)| match by {
            Chunk::Rounds(n) => s == session && ids.len() < n,
            Chunk::Tokens(n) => size + tokens <= n,
        });
        if fits {
            out.last_mut().expect("it fits").1.push(*id);
            size += tokens;
        } else {
            out.push((session.clone(), vec![*id]));
            size = *tokens;
        }
    }
    out
}

/// The extraction of a run (`--enrich`), shared by all workers. Each item has its own sessions
/// extracted, and no other: another run on the same database has another model and another sign-in.
#[derive(Clone)]
pub struct Extraction {
    spend: Arc<memhouse_core::enrich::Spend>,
    /// Sessions extracted at the same time.
    at_once: Arc<tokio::sync::Semaphore>,
    /// How long the run waits without one session finishing before it gives up.
    patience: std::time::Duration,
    /// When a session of any item last finished: with few permits, items wait for each other.
    moved: Arc<Mutex<Instant>>,
    /// `--enrich-chunk`; one call for each ingested session when not given.
    pub chunk: Option<Chunk>,
}

impl Extraction {
    pub fn new(at_once: usize, patience: std::time::Duration) -> Extraction {
        Extraction { spend: Default::default(), at_once: Arc::new(tokio::sync::Semaphore::new(at_once.max(1))), patience, moved: Arc::new(Mutex::new(Instant::now())), chunk: None }
    }

    /// Waits until every session of `subject` is extracted. Without the facts of all of them an item
    /// is not what the run measures, so a session that failed, or that is left when nothing has
    /// moved for `patience`, ends the item with an error.
    async fn finished(&self, engine: &Engine, subject: &str) -> anyhow::Result<()> {
        let started = Instant::now();
        let mut left = i64::MAX;
        loop {
            let st = engine.store.enrich_status(&engine.cfg.memory.tenant, Some(subject)).await?;
            anyhow::ensure!(
                st.failed == 0,
                "{} sessions could not be extracted (memhouse's log says why): the item is not scored. A run started again extracts only what has not been extracted yet",
                st.failed
            );
            // One that a budget or a quota put back is not extracted either.
            let now = st.pending + st.running + st.deferred;
            let moved = {
                let mut moved = self.moved.lock().unwrap();
                if now < left {
                    (left, *moved) = (now, Instant::now());
                }
                *moved
            };
            if now == 0 {
                return Ok(());
            }
            anyhow::ensure!(
                started.max(moved).elapsed() < self.patience,
                "{now} sessions still wait for extraction and none has finished for {} minutes: the item is not scored. A run started again extracts only what has not been extracted yet",
                self.patience.as_secs() / 60
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

/// Extracts the sessions of one item, one after the other.
struct ItemExtraction {
    engine: Engine,
    subject: String,
    of: Extraction,
    stop: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl memhouse_core::intake::Job for ItemExtraction {
    fn name(&self) -> &'static str {
        "extraction"
    }
    async fn run_once(&self) -> anyhow::Result<bool> {
        if self.engine.chat.as_ref().is_some_and(|c| c.paused().is_some()) {
            return Ok(false);
        }
        let _permit = self.of.at_once.acquire().await?;
        // The item may have ended while this waited for its turn.
        if self.stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        self.engine.now().enrich_once_for(&self.engine.cfg.memory.tenant, &self.subject, &self.of.spend).await
    }
}

#[derive(Clone)]
pub struct RunSpec {
    pub dataset: String,
    pub selection: Selection,
    pub mode: RetrievalMode,
    pub rerank: bool,
    pub concurrency: usize,
    pub keep: bool,
    pub run_id: String,
    pub qa: Option<QaSetup>,
    /// Extract facts from each item's sessions, and wait for them before asking its questions.
    pub enrich: Option<Extraction>,
    /// Summarise each item's rounds after its questions, and ask them again.
    pub consolidate: Option<Spending>,
    /// `--evidence`: how many excerpts the comparison of ways to add evidence starts from.
    pub evidence: Option<usize>,
    /// Score a degraded recall as a miss (`--allow-degraded`) instead of leaving it unscored.
    pub allow_degraded: bool,
    /// Degraded recalls so far, shared by all workers.
    pub degraded: Arc<AtomicUsize>,
    /// Shared by all workers.
    pub stop: Stop,
}

fn round_relevant(refs: &[String], evidence: &HashSet<String>) -> bool {
    refs.iter().any(|r| evidence.contains(r))
}

fn hit_refs(h: &Hit) -> Vec<String> {
    h.memory.turn_ref.as_deref().map(|t| t.split(',').map(String::from).collect()).unwrap_or_default()
}

/// Score one ranked recall against a question's evidence.
pub fn score(q: &Question, hits: &[Hit]) -> BTreeMap<String, f64> {
    let mut m = BTreeMap::new();
    let ev_sessions: HashSet<String> = q.evidence_sessions.iter().cloned().collect();
    if !ev_sessions.is_empty() {
        let ranked_sessions = unique_in_order(hits.iter().filter_map(|h| h.memory.session_id.clone()));
        for k in SESSION_KS {
            let (any, all, ndcg) = eval_ranking(&ranked_sessions, &ev_sessions, k);
            m.insert(format!("session/recall_any@{k}"), any);
            m.insert(format!("session/recall_all@{k}"), all);
            m.insert(format!("session/ndcg@{k}"), ndcg);
        }
    }
    let ev_turns: HashSet<String> = q.evidence_turns.iter().cloned().collect();
    if !ev_turns.is_empty() {
        // Each round is relevant if it contains an evidence message; "all" needs every evidence
        // message covered by the top-k rounds.
        let round_ids: Vec<String> = hits.iter().map(|h| h.memory.id.to_string()).collect();
        let relevant: HashSet<String> = hits.iter().filter(|h| round_relevant(&hit_refs(h), &ev_turns)).map(|h| h.memory.id.to_string()).collect();
        for k in ROUND_KS {
            let covered: HashSet<String> = hits.iter().take(k).flat_map(hit_refs).filter(|r| ev_turns.contains(r)).collect();
            let any = (!covered.is_empty()) as u8 as f64;
            let all = (covered.len() == ev_turns.len()) as u8 as f64;
            // nDCG over rounds; the ideal assumes every evidence message sits in its own round.
            let dcg: f64 = round_ids.iter().take(k).enumerate().map(|(i, id)| if relevant.contains(id) { 1.0 / ((i + 2) as f64).log2() } else { 0.0 }).sum();
            let ideal: f64 = (0..ev_turns.len().min(k)).map(|i| 1.0 / ((i + 2) as f64).log2()).sum();
            m.insert(format!("round/recall_any@{k}"), any);
            m.insert(format!("round/recall_all@{k}"), all);
            m.insert(format!("round/ndcg@{k}"), if ideal > 0.0 { (dcg / ideal).min(1.0) } else { 0.0 });
        }
    }
    m
}

/// A fact that enrichment extracted. A summary is derived too, but it stands for rounds: the
/// answer model is given it among them, in the place its rank earns.
fn is_fact(h: &Hit) -> bool {
    h.memory.metadata["derived"].as_bool().unwrap_or(false) && !is_summary(&h.memory)
}

/// What the answer model is given of the ranked `hits`: the first `k` rounds and summaries, and
/// the first `n_facts` facts.
fn given(hits: &[Hit], k: usize, n_facts: usize) -> (Vec<&Hit>, Vec<&Hit>) {
    (hits.iter().filter(|h| !is_fact(h)).take(k).collect(), hits.iter().filter(|h| is_fact(h)).take(n_facts).collect())
}

const ANSWER_SYSTEM_V2: &str = "You are a helpful assistant with long-term memory of your past conversations with the user. Answer using the retrieved memories: facts extracted from the conversations and conversation excerpts, all dated.
- Read every memory before answering; the answer is often in a conversation excerpt rather than in the facts.
- Check the question against the memories: note every specific thing it names (each item, person, place, employer, job title, means of transport, event) and find each one in the memories. If any of them is never mentioned, even when something similar is (Lyon is not Marseille, a ferry is not a canoe, an oboe is not a trumpet, a head nurse is not a surveyor), do not compute or guess an answer and never answer 0 for it: reply \"Answer: The information provided is not enough\" and say which part is missing and what the memories do say. For a question about two things (A and B, A or B), both must be in the memories.
- When something changed over time, the most recent statement is current.
- For time questions (when, how long ago, how many days, weeks or months between, which came first), find the date of each event in the memories and compute from those dates and today's date.
- For counting or listing questions (how many, which ones, in total), list each candidate with its date and source, keep only those that match every condition in the question (type, time period, status), merge duplicates (a fact and an excerpt often describe the same thing), then give the total.
- If the question asks for advice, recommendations or ideas, build the answer around the user's own details from the memories (what they own, did, liked or disliked, their situation) rather than generic tips.
- If the question asks what someone would likely do, think or prefer, infer it from what the memories say about them.
- Answer at the granularity the question implies (\"three months\", not \"3 months and 9 days\"; a place, not a sentence about it).
- Say that you don't know only when no memory bears on the question.";

/// What the judge reads. An answer written after notes is judged without them, as a person would
/// be given it: a right item in the notes of a wrong answer or a refusal must not make it right.
fn judged(text: &str, notes: bool) -> &str {
    if !notes {
        return text;
    }
    // The last line that starts with the word, however it is marked up: "Answer: 3",
    // "**Answer:** 3", "### Answer" with the answer below.
    let mut at = None;
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '*' | '_' | '>' | '-'));
        let rest = bare.strip_prefix("Answer").map(|r| r.trim_start_matches(['*', '_']));
        if rest.is_some_and(|r| r.starts_with(':') || r.trim().is_empty()) {
            at = Some(start);
        }
        start += line.len();
    }
    at.map_or(text, |i| &text[i..])
}

fn answer_prompt(q: &Question, hits: &[Hit], setup: &QaSetup, plan: Option<&memhouse_core::query::QueryPlan>, how: &memhouse_core::pack::Rendering) -> (String, String) {
    let (k, n_facts, version, trial) = (setup.answer_k, setup.answer_facts, setup.prompt_version, setup.instructions.as_deref());
    let (mut ctx, mut facts) = given(hits, k, n_facts);
    // In rank order, as a recall returns them.
    let ranked: Vec<Hit> = facts.iter().chain(&ctx).map(|h| (*h).clone()).collect();
    ctx.sort_by_key(|h| h.memory.occurred_at);
    facts.sort_by_key(|h| h.memory.occurred_at);
    let mut lines = vec![];
    if !facts.is_empty() {
        let fl: Vec<String> = facts
            .iter()
            .map(|h| {
                let when = h.memory.occurred_at.map(|t| t.format("%Y-%m-%d").to_string()).unwrap_or_else(|| "undated".into());
                let said = h.memory.metadata["observed_at"].as_str().and_then(|s| s.get(..10)).map(|d| format!(", mentioned {d}")).unwrap_or_default();
                format!("- [{when}{said}] {}", h.memory.content)
            })
            .collect();
        lines.push(format!("Facts extracted from the conversations:\n{}", fl.join("\n")));
        lines.push("Conversation excerpts:".to_string());
    }
    for h in ctx {
        let when = h.memory.occurred_at.map(|t| t.format("%Y-%m-%d %H:%M (%a)").to_string()).unwrap_or_else(|| "unknown date".into());
        lines.push(format!("[{when}]\n{}", h.memory.content));
    }
    let today = q.date.map(|d| d.format("%Y-%m-%d (%a)").to_string()).unwrap_or_else(|| "unknown".into());
    if version >= 3 {
        // What a caller of the product gets (G38): the `context` block of a recall and the
        // recommended answer instructions, with nothing of the benchmark's own in between.
        let block = memhouse_core::pack::render_context("the user", &ranked, how);
        let times: Vec<String> =
            plan.map(|p| p.windows.iter().filter(|w| !w.meaning.is_empty()).map(|w| format!("\"{}\" = {}", w.phrase, w.meaning)).collect()).unwrap_or_default();
        let times = if times.is_empty() { String::new() } else { format!("Time references in the question: {}\n", times.join("; ")) };
        // A wording on trial says how the answer is worked out; the request for its three parts
        // is repeated after the question, or a small model leaves the notes out.
        if let Some(text) = trial {
            return (text.to_string(), format!("{block}\n\nToday's date: {today}\n{times}Question: {}\n\nReply in the three parts, each on a new line that starts with its name: \"Notes:\", \"Working:\", \"Answer:\".", q.question));
        }
        let user = format!("{block}\n\nToday's date: {today}\n{times}Question: {}\n\nWork it out briefly, then end with a line \"Answer: <final answer>\".", q.question);
        return (memhouse_core::pack::ANSWER_INSTRUCTIONS.to_string(), user);
    }
    let system = "You are a helpful assistant with long-term memory. Answer the user's question using the memories retrieved from earlier conversations. Each memory is dated; when facts changed over time, the most recent one is current. Work out dates and durations carefully. If the memories do not contain the answer, say that you don't know.".to_string();
    if version >= 2 {
        // The dates recall resolved for the question's time phrases ("last Saturday", "three
        // weeks ago"), so the answer model does not have to redo that arithmetic.
        let times: Vec<String> =
            plan.map(|p| p.windows.iter().filter(|w| !w.meaning.is_empty()).map(|w| format!("\"{}\" = {}", w.phrase, w.meaning)).collect()).unwrap_or_default();
        let times = if times.is_empty() { String::new() } else { format!("Time references in the question: {}\n", times.join("; ")) };
        let user = format!(
            "Retrieved memories (oldest first):\n\n{}\n\nToday's date: {today}\n{times}Question: {}\n\nWork it out briefly, then end with a line \"Answer: <final answer>\".",
            lines.join("\n\n"),
            q.question
        );
        return (ANSWER_SYSTEM_V2.to_string(), user);
    }
    let user = format!(
        "Retrieved memories (oldest first):\n\n{}\n\nToday's date: {today}\nQuestion: {}\n\nThink briefly, then give a short, direct final answer.",
        lines.join("\n\n"),
        q.question
    );
    (system, user)
}

/// Judge prompts follow the LongMemEval protocol (per question type) and the LLM-as-judge
/// protocol commonly used for LoCoMo.
fn judge_prompt(dataset: &str, q: &Question, response: &str) -> String {
    if dataset == "locomo" {
        return format!(
            "Your task is to label an answer to a question as CORRECT or WRONG. You get a question, a gold (ground truth) answer and a generated answer. Be generous: if the generated answer refers to the same topic and contains the key information in the gold answer, count it as CORRECT. For time questions, the same date or period in a different format counts as CORRECT.\n\nQuestion: {}\nGold answer: {}\nGenerated answer: {}\n\nReply with one word: CORRECT or WRONG.",
            q.question, q.answer, response
        );
    }
    let rule = if q.abstention {
        "The question cannot be answered from the history. Answer yes if the response correctly says the information is unavailable or unknown; otherwise answer no.".to_string()
    } else {
        match q.qtype.as_str() {
            "temporal-reasoning" => "Answer yes if the response contains the correct answer, or is equivalent to it, or contains all the intermediate steps to get it. Otherwise answer no. If the response only contains a subset of the required information, answer no. Do not penalise off-by-one errors in the number of days, weeks or months.".to_string(),
            "knowledge-update" => "Answer yes if the response contains the correct answer, or is equivalent to it. If the response also mentions older information alongside the updated answer, it still counts as correct as long as the updated answer is given as the answer. Otherwise answer no.".to_string(),
            "single-session-preference" => "The correct answer is a rubric describing the desired personalised response. Answer yes if the response satisfies the rubric; it does not need every point, but must use the user's personal information correctly. Otherwise answer no.".to_string(),
            _ => "Answer yes if the response contains the correct answer, or is equivalent to it, or contains all the intermediate steps to get it. Otherwise answer no. If the response only contains a subset of the required information, answer no.".to_string(),
        }
    };
    format!(
        "I will give you a question, a correct answer and a response from a model. {rule}\n\nQuestion: {}\n\nCorrect answer: {}\n\nModel response: {}\n\nIs the model response correct? Answer yes or no only.",
        q.question, q.answer, response
    )
}

fn parse_judgement(dataset: &str, s: &str) -> bool {
    let t = s.trim().to_ascii_lowercase();
    if dataset == "locomo" {
        !t.contains("wrong") && t.contains("correct")
    } else {
        t.starts_with("yes") || (t.contains("yes") && !t.contains("no"))
    }
}

/// Model calls of one consolidation pass here: the spend is known and checked between two
/// passes, so a run goes past its limit by no more than one summary per worker.
const SUMMARIES_PER_PASS: usize = 1;

/// Passes in a row that may end with a failed model call before the item is given up.
const FAILED_PASSES: usize = 3;

/// Summarise everything the item stored, in passes small enough to stop at the spend limit.
/// Rounds that a failed call left without a summary are tried again, and if that keeps failing
/// the run stops here: asking again with half of the summaries would be paid for and compare
/// nothing.
async fn consolidate_item(engine: &Engine, spending: &Spending, stop: &Stop) -> anyhow::Result<ItemConsolidated> {
    let mut out = ItemConsolidated { summaries: 0, sources: 0, refused: 0, failed: 0, cost_usd: 0.0, unpriced: 0, questions: vec![] };
    let mut failed_passes = 0;
    loop {
        stop.check()?;
        let limits = memhouse_core::consolidation::ConsolidationLimits { max_batches: Some(SUMMARIES_PER_PASS), ..Default::default() };
        let r = engine.consolidate(&limits).await?;
        anyhow::ensure!(!r.busy, "another consolidation pass runs on this tenant");
        out.summaries += r.summaries;
        out.sources += r.sources;
        out.refused += r.refused;
        out.failed += r.failed;
        out.cost_usd += r.cost_usd;
        out.unpriced += r.unpriced;
        spending.charge(Some(r.cost_usd))?;
        // With a price too: it is no cost when the provider counts no tokens.
        anyhow::ensure!(
            r.unpriced == 0 || spending.max_cost_usd.is_none(),
            "the provider reported neither a cost nor the tokens of a summary, so --max-cost-usd can't be held; stopping"
        );
        if let Some(why) = r.stopped {
            anyhow::bail!("consolidation stopped: {why}");
        }
        // The next pass takes up what a failure left, before or among the other groups.
        if r.failed + r.outrun > 0 {
            failed_passes += 1;
            anyhow::ensure!(failed_passes < FAILED_PASSES, "a batch of rounds still has no summary after {FAILED_PASSES} tries; stopping before the questions are asked again");
        } else if r.more {
            failed_passes = 0;
        } else {
            return Ok(out);
        }
    }
}

/// One conversation: stored, asked and, unless `--keep`, removed again, also when it fails: a run
/// that stops at its spend limit leaves nothing of the conversations it was at.
async fn run_item(engine: &Engine, spec: &RunSpec, item: Item) -> anyhow::Result<ItemResult> {
    // A consolidation pass is a tenant's: an item that is summarised has one of its own, so
    // that the passes of items that run at the same time do not touch each other's rounds.
    let mut own = engine.clone();
    let engine = if spec.consolidate.is_some() {
        let mut cfg = (*engine.cfg).clone();
        cfg.memory.tenant = format!("{}:{}:{}", engine.cfg.memory.tenant, spec.run_id, item.conv_id);
        own.cfg = Arc::new(cfg);
        &own
    } else {
        engine
    };
    // Named in every request: an engine whose next embedding model has taken over answers with
    // the configuration that model came with, which knows the run's tenant and not the item's.
    let tenant = Some(engine.cfg.memory.tenant.clone());
    let subject = format!("bench:{}:{}", spec.run_id, item.conv_id);
    let ended = Arc::new(AtomicBool::new(false));
    let extraction: Vec<_> = spec
        .enrich
        .iter()
        .flat_map(|of| {
            use memhouse_core::intake::JobRunner;
            let until_stopped = |model: &Option<Arc<dyn memhouse_core::ChatModel>>| {
                model.clone().map(|model| Arc::new(UntilStopped { model, stop: spec.stop.clone() }) as Arc<dyn memhouse_core::ChatModel>)
            };
            let extractor = engine.clone().with_chat(until_stopped(&engine.chat)).with_large_chat(until_stopped(&engine.chat_large));
            let job = ItemExtraction { engine: extractor, subject: subject.clone(), of: of.clone(), stop: ended.clone() };
            // One worker: the sessions of a subject are extracted in their order.
            memhouse_core::intake::LocalRunner::new(ended.clone()).spawn(Arc::new(job), 1)
        })
        .collect();
    // A panic too ends the item with an error, after its conversation is removed.
    let result = std::panic::AssertUnwindSafe(replay(engine, spec, item, &subject)).catch_unwind().await.unwrap_or_else(|p| {
        let why = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned());
        Err(anyhow::anyhow!("panicked: {}", why.unwrap_or_default()))
    });
    // Said first: the other items start nothing more while this one ends.
    if result.is_err() {
        spec.stop.set();
    }
    // Ended before the conversation is removed, so that nothing is written to it afterwards. A
    // call that is out comes back first ([`UntilStopped`]).
    ended.store(true, Ordering::Relaxed);
    for w in extraction {
        let _ = w.await;
    }
    if !spec.keep {
        let of = engine.cfg.memory.tenant.clone();
        if let Err(why) = engine.reset_subject(tenant, &subject, Some("bench".into())).await {
            // What stopped the item is the error to return, but what is left is named.
            eprintln!("could not remove the conversation {subject} of tenant {of}: {why:#}");
            if result.is_ok() {
                return Err(why);
            }
        }
    }
    result
}

async fn replay(engine: &Engine, spec: &RunSpec, item: Item, subject: &str) -> anyhow::Result<ItemResult> {
    let tenant = Some(engine.cfg.memory.tenant.clone());
    let t0 = Instant::now();
    let mut rounds = 0;
    // With `--enrich-chunk` ingest queues no extraction: the jobs are made below, over the same
    // stored rounds, so runs differ only in what one call reads.
    let chunk = spec.enrich.as_ref().and_then(|e| e.chunk);
    let mut quiet = engine.clone();
    if chunk.is_some() {
        let mut cfg = (*engine.cfg).clone();
        cfg.enrich.enabled = false;
        quiet.cfg = Arc::new(cfg);
    }
    let mut stored = vec![];
    for s in &item.sessions {
        spec.stop.check()?;
        let messages = s.turns.iter().map(|t| Message { role: t.role.clone(), content: t.content.clone(), timestamp: s.date, id: Some(t.ref_id.clone()) }).collect();
        let r = quiet
            .ingest(IngestRequest {
                tenant: tenant.clone(),
                subject: Some(subject.to_string()),
                session_id: Some(s.id.clone()),
                session_time: s.date,
                messages,
                per_message: item.per_message,
                source: Some(format!("bench:{}", spec.dataset)),
                actor: Some("bench".into()),
                wait: true,
                ..Default::default()
            })
            .await?;
        // Not stored yet, and so not queued for extraction either: nothing below would miss it.
        anyhow::ensure!(!r.queued, "session {} was not stored in time: the item is not scored", s.id);
        rounds += r.stored + r.quarantined;
        stored.extend(r.ids);
    }
    if let Some(by) = chunk {
        let of = &engine.cfg.memory.tenant;
        let by_id: HashMap<_, _> = engine.store.get_many(of, &stored).await?.into_iter().map(|m| (m.id, m)).collect();
        let shown = |m: &Memory| {
            let reply = memhouse_core::engine::reply_at(&m.content).map_or(0, |p| m.content.len() - p);
            memhouse_core::pack::approx_tokens(&m.content[..m.content.len() - reply]) + reply.min(engine.cfg.enrich.assistant_chars) / 4
        };
        let sized: Vec<_> = stored.iter().filter_map(|id| by_id.get(id)).map(|m| (m.id, m.session_id.clone().unwrap_or_default(), shown(m))).collect();
        for (session, ids) in chunks(&sized, by) {
            engine.store.enrich_enqueue(of, subject, &session, &ids).await?;
        }
    }
    let ingest_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let enrich = if let Some(extraction) = &spec.enrich {
        let of = &engine.cfg.memory.tenant;
        let st = engine.store.enrich_status(of, Some(subject)).await?;
        let pending = st.pending + st.running;
        let mut during = None;
        if let (true, Some(q)) = (pending > 0, item.questions.first()) {
            let r = engine
                .recall(RecallRequest {
                    tenant: tenant.clone(),
                    subject: Some(subject.to_string()),
                    query: q.question.clone(),
                    k: Some(FETCH_K),
                    reference_time: q.date,
                    actor: Some("bench".into()),
                    ..Default::default()
                })
                .await?;
            during = Some(r.took_ms);
        }
        let t1 = Instant::now();
        tokio::select! {
            biased;
            _ = spec.stop.wait() => return Err(StoppedElsewhere.into()),
            done = extraction.finished(engine, subject) => done?,
        };
        let jobs = engine.store.enrich_outcomes(of, subject).await?;
        let facts = jobs.iter().map(|j| j.facts).sum();
        // A session that failed ended the item above.
        Some(ItemEnrich { jobs, failed: 0, wait_ms: t1.elapsed().as_secs_f64() * 1000.0, recall_during_ms: during, pending_at_recall: pending, facts })
    } else {
        None
    };

    let questions = ask_unless_stopped(engine, spec, &item, subject).await?;
    let consolidated = match &spec.consolidate {
        None => None,
        Some(spending) => {
            let mut c = consolidate_item(engine, spending, &spec.stop).await?;
            c.questions = ask_unless_stopped(engine, spec, &item, subject).await?;
            Some(c)
        }
    };
    Ok(ItemResult { conv_id: item.conv_id, sessions: item.sessions.len(), rounds, ingest_ms, questions, enrich, consolidated })
}

/// A call may wait for hours for a plan's limit: a run that stopped does not wait for it, and makes
/// no call afterwards.
async fn ask_unless_stopped(engine: &Engine, spec: &RunSpec, item: &Item, subject: &str) -> anyhow::Result<Vec<QuestionResult>> {
    tokio::select! {
        // Looked at first whenever something the questions wait for is there.
        biased;
        _ = spec.stop.wait() => Err(StoppedElsewhere.into()),
        asked = ask(engine, spec, item, subject) => asked,
    }
}

/// Recall for every question of an item, score it and, in a QA run, have it answered and judged.
async fn ask(engine: &Engine, spec: &RunSpec, item: &Item, subject: &str) -> anyhow::Result<Vec<QuestionResult>> {
    let mut out = vec![];
    // Named for the reason `run_item` gives.
    let tenant = Some(engine.cfg.memory.tenant.clone());
    // Answer prompt 3 is the product's answer context, which marks earlier statements by the
    // hits' vectors: its recalls ask for the context format, so the vectors come with the
    // hits whatever `memory.recall_dedup` says. A retrieval-only run asks as before.
    let context = spec.qa.as_ref().filter(|s| s.prompt_version >= 3).map(|_| RenderFormat::Context);
    let pack = engine.languages.default_pack();
    let compared = |q: &Question| spec.evidence.filter(|_| !q.abstention && memhouse_core::query::asks_for_list(pack, &q.question));
    let said: HashMap<&str, &str> = item.sessions.iter().flat_map(|s| &s.turns).map(|t| (t.ref_id.as_str(), t.content.as_str())).collect();
    let rounds = if item.questions.iter().any(|q| compared(q).is_some()) {
        let all = ListQuery {
            tenant: engine.cfg.memory.tenant.clone(),
            subject: Some(subject.to_string()),
            kinds: Some(vec![MemoryKind::Episodic]),
            limit: 100_000,
            ..Default::default()
        };
        engine.store.list(&all).await?
    } else {
        vec![]
    };
    // How much of what a question needs was made into facts at all, whatever their rank.
    let fact_refs: HashSet<String> = if spec.enrich.is_some() {
        let all = ListQuery {
            tenant: engine.cfg.memory.tenant.clone(),
            subject: Some(subject.to_string()),
            kinds: Some(vec![MemoryKind::Semantic, MemoryKind::Preference, MemoryKind::Commitment]),
            // A fact that a later one replaced was extracted all the same.
            include_inactive: true,
            limit: 100_000,
            ..Default::default()
        };
        engine.store.list(&all).await?.iter().filter_map(|m| m.turn_ref.as_deref()).flat_map(|t| t.split(',')).map(String::from).collect()
    } else {
        HashSet::new()
    };
    for q in &item.questions {
        spec.stop.check()?;
        let r = engine
            .recall(RecallRequest {
                tenant: tenant.clone(),
                subject: Some(subject.to_string()),
                query: q.question.clone(),
                k: Some(FETCH_K),
                // The question date is "now" for the question, not a filter: the reference
                // protocol searches the whole history, and LongMemEval_S stamps some evidence
                // sessions later on the question's own day.
                reference_time: q.date,
                mode: Some(spec.mode),
                rerank: Some(spec.rerank),
                render_format: context,
                actor: Some("bench".into()),
                ..Default::default()
            })
            .await?;
        // With --rerank, a recall returned without reranking is not what the run measures either.
        let mut degraded = r.degraded.clone().or_else(|| r.rerank_skipped.as_ref().filter(|_| spec.rerank).map(|why| format!("rerank skipped: {why}")));
        if degraded.is_some() {
            spec.degraded.fetch_add(1, Ordering::Relaxed);
        }
        // A degraded recall did not finish. Unless the run allows it, it is not scored, and
        // once one is seen the run will be refused: no more is spent on answers for it.
        let refused = !spec.allow_degraded && spec.degraded.load(Ordering::Relaxed) > 0;
        let mut metrics = if q.abstention || (degraded.is_some() && !spec.allow_degraded) { BTreeMap::new() } else { score(q, &r.hits) };
        if spec.enrich.is_some() && !metrics.is_empty() && !q.evidence_turns.is_empty() {
            let found = q.evidence_turns.iter().filter(|t| fact_refs.contains(*t)).count();
            metrics.insert("facts/evidence_cited".into(), found as f64 / q.evidence_turns.len() as f64);
        }
        if let Some(k) = compared(q).filter(|_| !metrics.is_empty()) {
            metrics.extend(crate::evidence::coverage(q, &r.hits, &crate::evidence::Stored { rounds: &rounds, said: &said }, k, engine.cfg.memory.context_whole_rounds));
        }
        let mut summaries_shown = 0;
        let qa = match &spec.qa {
            None => None,
            Some(_) if refused => None,
            Some(setup) => {
                // Facts are short, so the answer model gets many of them from a facts-only
                // recall (close to the subject's whole fact log), next to the top rounds.
                let mut hits = r.hits.clone();
                if setup.answer_facts > 0 {
                    let f = engine
                        .recall(RecallRequest {
                            tenant: tenant.clone(),
                            subject: Some(subject.to_string()),
                            query: q.question.clone(),
                            k: Some(setup.answer_facts),
                            kinds: Some(vec![MemoryKind::Semantic, MemoryKind::Preference, MemoryKind::Commitment]),
                            reference_time: q.date,
                            mode: Some(spec.mode),
                            // The run's setting, as for the first recall: not the configuration's.
                            rerank: Some(spec.rerank),
                            render_format: context,
                            actor: Some("bench".into()),
                            ..Default::default()
                        })
                        .await?;
                    // The facts recall is reranked when the run is (it takes the run's setting):
                    // returned without it, it is degraded like the first recall.
                    let facts_degraded = f.degraded.clone().or_else(|| f.rerank_skipped.as_ref().filter(|_| spec.rerank).map(|why| format!("rerank skipped: {why}")));
                    if facts_degraded.is_some() && degraded.is_none() {
                        spec.degraded.fetch_add(1, Ordering::Relaxed);
                        degraded = facts_degraded;
                    }
                    hits.retain(|h| !is_fact(h));
                    hits.extend(f.hits);
                }
                // Asked again after the facts recall: if that was the degraded one, the run
                // will be refused, and this question's answer and judgement are not paid for.
                let refused = !spec.allow_degraded && spec.degraded.load(Ordering::Relaxed) > 0;
                let (sys, user) = answer_prompt(
                    q,
                    &hits,
                    setup,
                    r.plan.as_ref(),
                    &memhouse_core::pack::Rendering { langs: &engine.languages, whole_rounds: engine.cfg.memory.context_whole_rounds },
                );
                if !refused {
                    summaries_shown = given(&hits, setup.answer_k, 0).0.iter().filter(|h| is_summary(&h.memory)).count();
                }
                if refused {
                    None
                } else if let Some(out) = &setup.dry_run {
                    use std::io::Write;
                    let line = serde_json::json!({ "id": q.id, "qtype": q.qtype, "abstention": q.abstention, "gold": q.answer, "system": sys, "user": user });
                    writeln!(out.lock().unwrap(), "{line}")?;
                    None
                } else {
                    // The answer and its judgement show one account's plan the same memories.
                    let account = Default::default();
                    let a = if setup.answer_steps == 0 {
                        spec.stop.check()?;
                        let a = setup.answer.complete(&sys, &user, &account).await?;
                        setup.spending.charge(a.usage.cost_usd)?;
                        crate::agent::Asked { text: a.text, usage: a.usage, turns: vec![], searches: vec![], search_ms: 0.0 }
                    } else {
                        // What the model was already given, so a search returns only what is new.
                        let (rounds, facts) = given(&hits, setup.answer_k, setup.answer_facts);
                        let search = crate::agent::Search { engine, subject, reference_time: q.date, rerank: spec.rerank, stop: &spec.stop, account: &account };
                        let how = memhouse_core::pack::Rendering { langs: &engine.languages, whole_rounds: engine.cfg.memory.context_whole_rounds };
                        let first: Vec<Hit> = facts.into_iter().chain(rounds).cloned().collect();
                        let mut shown = crate::agent::Shown::new();
                        crate::agent::note(&mut shown, &first, &how);
                        let (a, why) =
                            crate::agent::ask(&setup.answer, &sys, &user, shown, setup.answer_steps, setup.search_first, &search, &how, |u| setup.spending.charge(u.cost_usd))
                                .await?;
                        if why.is_some() && degraded.is_none() {
                            spec.degraded.fetch_add(1, Ordering::Relaxed);
                            degraded = why;
                        }
                        a
                    };
                    // As above: a search that was degraded refuses the run, and no judge is paid for it.
                    // What the answer took was spent all the same, and is reported.
                    let judged = if !spec.allow_degraded && spec.degraded.load(Ordering::Relaxed) > 0 {
                        None
                    } else {
                        spec.stop.check()?;
                        let prompt = judge_prompt(&spec.dataset, q, judged(&a.text, setup.instructions.is_some()));
                        let j = setup.judge.complete("You are a careful, impartial grader.", &prompt, &account).await?;
                        setup.spending.charge(j.usage.cost_usd)?;
                        Some(j)
                    };
                    Some(QaResult {
                        correct: judged.as_ref().map(|j| parse_judgement(&spec.dataset, &j.text)),
                        judge_usage: judged.as_ref().map(|j| j.usage.clone()).unwrap_or_default(),
                        judgement: judged.map(|j| j.text).unwrap_or_default(),
                        answer: a.text,
                        answer_usage: a.usage,
                        answer_turns: a.turns,
                        answer_search_ms: a.search_ms,
                        searches: a.searches,
                    })
                }
            }
        };
        out.push(QuestionResult {
            id: q.id.clone(),
            qtype: q.qtype.clone(),
            abstention: q.abstention,
            metrics,
            recall_ms: r.took_ms,
            search_ms: r.search_ms,
            embed_ms: r.embed_ms,
            top_sessions: unique_in_order(r.hits.iter().filter_map(|h| h.memory.session_id.clone())).into_iter().take(10).collect(),
            qa,
            degraded,
            summaries_shown,
        });
    }
    Ok(out)
}

/// Stream the dataset through `concurrency` workers. Progress goes to stderr; results to `sink`.
pub async fn run(engine: Engine, spec: RunSpec, sink: impl FnMut(&ItemResult) -> anyhow::Result<()>) -> anyhow::Result<Vec<ItemResult>> {
    let path = datasets::path_for(&spec.dataset)?;
    if !path.exists() {
        anyhow::bail!("{} is not downloaded; run `memhouse bench download {}`", spec.dataset, spec.dataset);
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Item>(spec.concurrency.max(1) * 2);
    let ds = spec.dataset.clone();
    let sel = spec.selection.clone();
    let loader = tokio::task::spawn_blocking(move || datasets::stream(&ds, &path, &sel, |it| tx.blocking_send(it).map_err(|_| anyhow::anyhow!("runner stopped"))));

    let results = run_items(engine, spec, rx, sink).await?;
    loader.await??;
    Ok(results)
}

/// The first error is why the run ends, but an item that only stopped may be done before the one
/// that failed.
fn keep_reason(first: &mut Option<anyhow::Error>, e: anyhow::Error) {
    if first.as_ref().is_none_or(|f| f.is::<StoppedElsewhere>()) {
        *first = Some(e);
    }
}

/// The items of `rx`, until it closes or one of them fails. Every item that was started has ended
/// when this returns, and unless `--keep` removed its conversation: the process may exit next.
async fn run_items(
    engine: Engine,
    spec: RunSpec,
    rx: tokio::sync::mpsc::Receiver<Item>,
    mut sink: impl FnMut(&ItemResult) -> anyhow::Result<()>,
) -> anyhow::Result<Vec<ItemResult>> {
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    let (rtx, mut rrx) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<ItemResult>>();
    let mut workers = vec![];
    for _ in 0..spec.concurrency.max(1) {
        let rx = rx.clone();
        let rtx = rtx.clone();
        let engine = engine.clone();
        let spec = spec.clone();
        workers.push(tokio::spawn(async move {
            loop {
                let item = { rx.lock().await.recv().await };
                let Some(item) = item else { break };
                if spec.stop.is_set() {
                    break;
                }
                let id = item.conv_id.clone();
                let r = run_item(&engine, &spec, item).await.map_err(|e| e.context(format!("item {id}")));
                let failed = r.is_err();
                if rtx.send(r).is_err() || failed {
                    break;
                }
            }
        }));
    }
    drop((rx, rtx));

    let started = Instant::now();
    let done = AtomicUsize::new(0);
    let agg: Mutex<BTreeMap<String, (f64, usize)>> = Mutex::new(BTreeMap::new());
    let mut results = vec![];
    let mut first_error = None;
    while let Some(r) = rrx.recv().await {
        let r = match r {
            Ok(r) => r,
            Err(e) => {
                spec.stop.set();
                keep_reason(&mut first_error, e);
                continue;
            }
        };
        let n = done.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut a = agg.lock().unwrap();
            for q in &r.questions {
                for key in ["session/recall_all@5", "session/recall_any@5", "round/recall_all@10"] {
                    if let Some(v) = q.metrics.get(key) {
                        let e = a.entry(key.to_string()).or_insert((0.0, 0));
                        e.0 += v;
                        e.1 += 1;
                    }
                }
                if let Some(correct) = q.qa.as_ref().and_then(|a| a.correct) {
                    let e = a.entry("qa/accuracy".into()).or_insert((0.0, 0));
                    e.0 += correct as u8 as f64;
                    e.1 += 1;
                }
            }
            let summary: Vec<String> = a.iter().map(|(k, (s, c))| format!("{k}={:.3}", s / *c as f64)).collect();
            eprintln!(
                "[{n:>4}] {:<28} {:>4} rounds, ingest {:>6.0} ms | running: {} | {:.0}s",
                r.conv_id.chars().take(28).collect::<String>(),
                r.rounds,
                r.ingest_ms,
                summary.join(" "),
                started.elapsed().as_secs_f64()
            );
        }
        if let Err(e) = sink(&r) {
            spec.stop.set();
            first_error.get_or_insert(e);
        }
        results.push(r);
    }
    for w in workers {
        // Its item is missing from the results.
        if let Err(e) = w.await {
            first_error.get_or_insert_with(|| anyhow::anyhow!("a worker of the run ended early: {e}"));
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(results),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Aggregate {
    pub questions: usize,
    pub scored: usize,
    pub retrieval: BTreeMap<String, Estimate>,
    pub by_type: BTreeMap<String, BTreeMap<String, Estimate>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa_accuracy: Option<Estimate>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub qa_by_type: BTreeMap<String, Estimate>,
    /// Questions whose recall was degraded: answered empty (deadline or failure), or returned
    /// without the reranking the run asked for.
    #[serde(default)]
    pub degraded_recalls: usize,
    /// Whether those were scored as misses (`--allow-degraded`). When there are degraded
    /// recalls and this is false, the run is refused and holds no quality values.
    #[serde(default)]
    pub degraded_scored: bool,
    /// One of the reasons, as the engine reported it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub degraded_reason: Option<String>,
    pub recall_latency: Latency,
    #[serde(default)]
    pub search_latency: Latency,
    #[serde(default)]
    pub query_embed_latency: Latency,
    pub ingest_rounds: usize,
    pub ingest_ms_total: f64,
    pub rounds_per_second: f64,
    /// Enrichment runs only: background extraction cost, volume and lag.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub enrich: Option<EnrichTally>,
    /// QA runs only: what the LLM calls cost and how long they took.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub llm: Option<LlmTally>,
    /// `--consolidate` runs only: the same questions asked again with summaries.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub consolidation: Option<ConsolidationTally>,
}

/// What summaries of the stored rounds change, question by question.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsolidationTally {
    pub summaries: u64,
    pub sources: u64,
    /// Rounds without a summary when the questions were asked again: too few were left for one,
    /// or theirs was refused, as in the product.
    #[serde(default)]
    pub unsummarised: u64,
    pub refused: u64,
    pub failed: u64,
    /// The summaries alone; the second round of answers is in `after`.
    pub cost_usd: f64,
    /// Summary calls whose cost is not known, and so not in `cost_usd`.
    #[serde(default)]
    pub unpriced: u64,
    /// Questions whose answer model was given at least one summary. The others are asked again
    /// too: a summary can change which rounds are found.
    #[serde(default)]
    pub shown: usize,
    /// Questions answered right only without, and only with, summaries.
    pub lost: usize,
    pub gained: usize,
    /// QA accuracy with summaries minus without, over the same questions.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub qa_change: Option<Estimate>,
    pub after: Box<Aggregate>,
}

fn consolidation_tally(results: &[ItemResult], wall_secs: f64, concurrency: usize, allow_degraded: bool) -> Option<ConsolidationTally> {
    let items: Vec<(&ItemResult, &ItemConsolidated)> = results.iter().filter_map(|r| r.consolidated.as_ref().map(|c| (r, c))).collect();
    if items.is_empty() {
        return None;
    }
    // Only what the second round measured: ingest and extraction were paid for once.
    let again: Vec<ItemResult> =
        items.iter().map(|(r, c)| ItemResult { questions: c.questions.clone(), ingest_ms: 0.0, enrich: None, consolidated: None, ..(*r).clone() }).collect();
    let after = aggregate(&again, wall_secs, concurrency, allow_degraded);
    // Neither round is compared when a recall of one of them did not finish: what is left of
    // the pairs is no sample of the questions.
    let incomplete = !allow_degraded && items.iter().flat_map(|(r, c)| r.questions.iter().chain(&c.questions)).any(|q| q.degraded.is_some());
    let pairs: Vec<(bool, bool)> = items
        .iter()
        .filter(|_| !incomplete)
        .flat_map(|(r, c)| r.questions.iter().zip(&c.questions))
        .filter_map(|(a, b)| Some((a.qa.as_ref()?.correct?, b.qa.as_ref()?.correct?)))
        .collect();
    let change: Vec<f64> = pairs.iter().map(|(a, b)| *b as i32 as f64 - *a as i32 as f64).collect();
    let sum = |f: fn(&ItemConsolidated) -> u64| items.iter().map(|(_, c)| f(c)).sum();
    Some(ConsolidationTally {
        summaries: sum(|c| c.summaries),
        sources: sum(|c| c.sources),
        unsummarised: items.iter().map(|(r, c)| (r.rounds as u64).saturating_sub(c.sources)).sum(),
        refused: sum(|c| c.refused),
        failed: sum(|c| c.failed),
        cost_usd: items.iter().map(|(_, c)| c.cost_usd).sum(),
        unpriced: sum(|c| c.unpriced),
        shown: items.iter().flat_map(|(_, c)| &c.questions).filter(|q| q.summaries_shown > 0).count(),
        lost: pairs.iter().filter(|(a, b)| *a && !*b).count(),
        gained: pairs.iter().filter(|(a, b)| !*a && *b).count(),
        qa_change: (!change.is_empty()).then(|| metrics::bootstrap(&change, 2000)),
        after: Box::new(after),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrichTally {
    pub model: String,
    pub jobs: usize,
    pub llm_calls: usize,
    pub cached: usize,
    pub skipped: usize,
    pub failed: i64,
    pub facts: usize,
    pub calls: RoleTally,
    /// Enqueue to facts committed, per job (includes queueing behind other jobs).
    pub lag: Latency,
    /// Recall latency measured while that item's jobs were still pending.
    pub recall_during: Latency,
    pub recall_during_pending_jobs: i64,
    /// Tiered extraction (ECON-04, SCALE-08): sessions by the tier that produced their facts.
    #[serde(default)]
    pub tiers: EnrichTiers,
}

/// The tier mix of an enrichment run, and how sure the small model's extractions were.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnrichTiers {
    /// Skipped by the rules (too little user text): no model.
    pub rules: usize,
    pub small: usize,
    pub large: usize,
    /// Unsure enough for the large model, but past the tenant's share.
    pub capped: usize,
    /// Rounds of the sessions with a job: a session needs at most one model call per tier.
    pub rounds: usize,
    /// Model calls made in this run (none for an extraction served from the cache).
    #[serde(default)]
    pub calls: usize,
    /// Mean extraction confidence of the sessions a model read.
    pub mean_confidence: f64,
    /// Sessions whose confidence was below 0.5, 0.6 and 0.7.
    pub below: [usize; 3],
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoleTally {
    pub calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
    /// Calls whose cost the provider reported; the rest are priced from the table or unknown.
    pub cost_reported_calls: usize,
    pub cost_unknown_calls: usize,
    pub retries: u64,
    pub latency: Latency,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmTally {
    /// Answered and judged questions; with `--answer-steps` an answer takes several calls.
    #[serde(default)]
    pub questions: usize,
    /// Of those, the ones answered without a further search having run.
    #[serde(default)]
    pub unsearched: usize,
    pub answer: RoleTally,
    pub judge: RoleTally,
    pub total_cost_usd: f64,
    /// What an agent sees: memory recall plus the answer model's calls and its searches. The judge is benchmark-only.
    pub recall_plus_answer_latency: Latency,
}

fn role_tally<'a>(us: impl Iterator<Item = &'a LlmUsage>) -> RoleTally {
    let us: Vec<&LlmUsage> = us.collect();
    RoleTally {
        calls: us.len(),
        prompt_tokens: us.iter().map(|u| u.prompt_tokens).sum(),
        completion_tokens: us.iter().map(|u| u.completion_tokens).sum(),
        cost_usd: us.iter().filter_map(|u| u.cost_usd).sum(),
        cost_reported_calls: us.iter().filter(|u| u.cost_reported).count(),
        cost_unknown_calls: us.iter().filter(|u| u.cost_usd.is_none()).count(),
        retries: us.iter().map(|u| u.attempts.saturating_sub(1) as u64).sum(),
        latency: metrics::latency(&us.iter().map(|u| u.ms).collect::<Vec<_>>()),
    }
}

impl LlmTally {
    /// Calls that count as nothing in the total, because neither the provider nor the price
    /// table says what they cost.
    pub fn unpriced(&self) -> usize {
        self.answer.cost_unknown_calls + self.judge.cost_unknown_calls
    }
}

impl Aggregate {
    /// Why the run holds no quality values, if it does not: a recall that ran out of time
    /// returns nothing, and scoring that as a miss would let a slow machine lower a quality
    /// number without anyone seeing why.
    pub fn refused(&self) -> Option<String> {
        (self.degraded_recalls > 0 && !self.degraded_scored).then(|| {
            format!(
                "{} of {} recalls were degraded{}; the run is not scored. Give recall the time it needs \
                 (`[memory] recall_timeout_ms`, `[rerank] timeout_ms`) or run on a quieter machine; `--allow-degraded` scores them as they came back",
                self.degraded_recalls,
                self.questions,
                self.degraded_reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()
            )
        })
    }

    /// Why the run did not measure what it was asked to: it was refused, or its second round
    /// (`--consolidate`) was, which leaves the first one's values and no comparison.
    pub fn incomplete(&self) -> Option<String> {
        self.refused().or_else(|| self.consolidation.as_ref()?.after.refused().map(|why| format!("asked again with summaries: {why}")))
    }
}

pub fn aggregate(results: &[ItemResult], wall_secs: f64, concurrency: usize, allow_degraded: bool) -> Aggregate {
    let qs: Vec<&QuestionResult> = results.iter().flat_map(|r| r.questions.iter()).collect();
    let degraded_recalls = qs.iter().filter(|q| q.degraded.is_some()).count();
    // A refused run keeps its timings and counts, and no quality value.
    let refused = degraded_recalls > 0 && !allow_degraded;
    let mut per_metric: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut per_type: BTreeMap<String, BTreeMap<String, Vec<f64>>> = BTreeMap::new();
    let mut qa_all = vec![];
    let mut qa_type: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for q in qs.iter().filter(|_| !refused) {
        for (k, v) in &q.metrics {
            per_metric.entry(k.clone()).or_default().push(*v);
            per_type.entry(q.qtype.clone()).or_default().entry(k.clone()).or_default().push(*v);
        }
        if let Some(correct) = q.qa.as_ref().and_then(|a| a.correct) {
            let v = correct as u8 as f64;
            qa_all.push(v);
            let t = if q.abstention { "abstention".to_string() } else { q.qtype.clone() };
            qa_type.entry(t).or_default().push(v);
        }
    }
    let lat: Vec<f64> = qs.iter().map(|q| q.recall_ms).collect();
    let qa_qs: Vec<(&QuestionResult, &QaResult)> = qs.iter().filter_map(|q| q.qa.as_ref().map(|a| (*q, a))).collect();
    let ens: Vec<&ItemEnrich> = results.iter().filter_map(|r| r.enrich.as_ref()).collect();
    let enrich = (!ens.is_empty()).then(|| {
        let jobs: Vec<&memhouse_core::types::EnrichOutcome> = ens.iter().flat_map(|e| e.jobs.iter()).collect();
        let called: Vec<&memhouse_core::types::EnrichOutcome> = jobs.iter().copied().filter(|j| !j.cached && !j.skipped).collect();
        EnrichTally {
            model: jobs.iter().find(|j| !j.model.is_empty()).map(|j| j.model.clone()).unwrap_or_default(),
            jobs: jobs.len(),
            llm_calls: called.len(),
            cached: jobs.iter().filter(|j| j.cached).count(),
            skipped: jobs.iter().filter(|j| j.skipped).count(),
            failed: ens.iter().map(|e| e.failed).sum(),
            facts: ens.iter().map(|e| e.facts).sum(),
            calls: role_tally(called.iter().map(|j| &j.usage)),
            lag: metrics::latency(&jobs.iter().map(|j| j.lag_ms).collect::<Vec<_>>()),
            recall_during: metrics::latency(&ens.iter().filter_map(|e| e.recall_during_ms).collect::<Vec<_>>()),
            recall_during_pending_jobs: ens.iter().filter(|e| e.recall_during_ms.is_some()).map(|e| e.pending_at_recall).sum(),
            tiers: {
                let conf: Vec<f64> = jobs.iter().filter_map(|j| j.confidence.map(f64::from)).collect();
                let tier = |t: &str| jobs.iter().filter(|j| j.tier == t).count();
                EnrichTiers {
                    rules: jobs.iter().filter(|j| j.skipped).count(),
                    small: tier("small"),
                    large: tier("large"),
                    capped: jobs.iter().filter(|j| j.capped).count(),
                    rounds: jobs.iter().map(|j| j.rounds).sum(),
                    calls: jobs.iter().map(|j| j.calls as usize).sum(),
                    mean_confidence: if conf.is_empty() { 0.0 } else { conf.iter().sum::<f64>() / conf.len() as f64 },
                    below: [0.5, 0.6, 0.7].map(|t| conf.iter().filter(|c| **c < t).count()),
                }
            },
        }
    });
    let llm = (!qa_qs.is_empty()).then(|| {
        // Every call counts, not every answer.
        let turns = |a: &'_ QaResult| if a.answer_turns.is_empty() { vec![a.answer_usage.clone()] } else { a.answer_turns.clone() };
        let turns: Vec<LlmUsage> = qa_qs.iter().flat_map(|(_, a)| turns(a)).collect();
        let answer = role_tally(turns.iter());
        let judge = role_tally(qa_qs.iter().filter(|(_, a)| a.correct.is_some()).map(|(_, a)| &a.judge_usage));
        LlmTally {
            questions: qa_qs.len(),
            unsearched: qa_qs.iter().filter(|(_, a)| a.searches.is_empty()).count(),
            total_cost_usd: answer.cost_usd + judge.cost_usd,
            recall_plus_answer_latency: metrics::latency(&qa_qs.iter().map(|(q, a)| q.recall_ms + a.answer_usage.ms + a.answer_search_ms).collect::<Vec<_>>()),
            answer,
            judge,
        }
    });
    let rounds: usize = results.iter().map(|r| r.rounds).sum();
    let ingest_ms: f64 = results.iter().map(|r| r.ingest_ms).sum();
    let _ = wall_secs;
    Aggregate {
        questions: qs.len(),
        scored: if refused { 0 } else { qs.iter().filter(|q| !q.metrics.is_empty()).count() },
        degraded_recalls,
        degraded_scored: allow_degraded && degraded_recalls > 0,
        degraded_reason: qs.iter().find_map(|q| q.degraded.clone()),
        retrieval: per_metric.iter().map(|(k, v)| (k.clone(), metrics::bootstrap(v, 2000))).collect(),
        by_type: per_type.iter().map(|(t, ms)| (t.clone(), ms.iter().map(|(k, v)| (k.clone(), metrics::bootstrap(v, 1000))).collect())).collect(),
        qa_accuracy: if qa_all.is_empty() { None } else { Some(metrics::bootstrap(&qa_all, 2000)) },
        qa_by_type: qa_type.iter().map(|(k, v)| (k.clone(), metrics::bootstrap(v, 1000))).collect(),
        recall_latency: metrics::latency(&lat),
        search_latency: metrics::latency(&qs.iter().map(|q| q.search_ms).collect::<Vec<_>>()),
        query_embed_latency: metrics::latency(&qs.iter().map(|q| q.embed_ms).collect::<Vec<_>>()),
        ingest_rounds: rounds,
        ingest_ms_total: ingest_ms,
        // Ingest runs on `concurrency` workers at once; per-worker time × workers ≈ wall time.
        rounds_per_second: if ingest_ms > 0.0 { rounds as f64 / (ingest_ms / 1000.0 / concurrency.max(1) as f64) } else { 0.0 },
        llm,
        enrich,
        consolidation: consolidation_tally(results, wall_secs, concurrency, allow_degraded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(id: &str, hit: f64, degraded: Option<&str>, scored: bool) -> QuestionResult {
        QuestionResult {
            id: id.into(),
            qtype: "single-hop".into(),
            abstention: false,
            metrics: if scored { [("session/recall_all@5".to_string(), hit)].into() } else { BTreeMap::new() },
            recall_ms: 10.0,
            search_ms: 5.0,
            embed_ms: 4.0,
            top_sessions: vec![],
            qa: None,
            degraded: degraded.map(String::from),
            summaries_shown: 0,
        }
    }

    fn item(questions: Vec<QuestionResult>) -> ItemResult {
        ItemResult { conv_id: "c".into(), sessions: 1, rounds: 2, ingest_ms: 1.0, questions, enrich: None, consolidated: None }
    }

    #[test]
    fn a_chunk_holds_whole_rounds_in_their_order() {
        let ids: Vec<uuid::Uuid> = (0..5).map(|_| uuid::Uuid::now_v7()).collect();
        let rounds: Vec<_> = [("a", 10), ("a", 10), ("a", 90), ("b", 10), ("b", 10)].iter().zip(&ids).map(|((s, n), id)| (*id, s.to_string(), *n)).collect();
        let sizes = |by: &str| chunks(&rounds, by.parse().unwrap()).iter().map(|(s, r)| (s.clone(), r.len())).collect::<Vec<_>>();
        let of = |l: &[(&str, usize)]| l.iter().map(|(s, n)| (s.to_string(), *n)).collect::<Vec<_>>();
        assert_eq!(sizes("rounds:1").len(), 5);
        assert_eq!(sizes("rounds:2"), of(&[("a", 2), ("a", 1), ("b", 2)]));
        assert_eq!(sizes("tokens:50"), of(&[("a", 2), ("a", 1), ("b", 2)]));
        assert_eq!(sizes("tokens:1000"), of(&[("a", 5)]));
        assert_eq!(chunks(&rounds, Chunk::Tokens(25)).into_iter().flat_map(|c| c.1).collect::<Vec<_>>(), ids);
        assert!("rounds:0".parse::<Chunk>().is_err() && "turns".parse::<Chunk>().is_err());
    }

    #[test]
    fn notes_are_not_judged() {
        let reply = "Notes: 2026-03-01 bought a lamp.\nWorking: \"Answer:\" comes last.\nAnswer: 2 lamps\nin March";
        assert_eq!(judged(reply, true), "Answer: 2 lamps\nin March");
        assert_eq!(judged(reply, false), reply);
        assert_eq!(judged("2 lamps", true), "2 lamps");
        assert_eq!(judged("**Notes**\n- a lamp\n\n### Answer\n2 lamps", true), "### Answer\n2 lamps");
        assert_eq!(judged("Notes: x\n**Answer:** 2 lamps", true), "**Answer:** 2 lamps");
        assert_eq!(judged("Answers vary.\nAnswering later.", true), "Answers vary.\nAnswering later.");
    }

    #[test]
    fn a_run_without_degraded_recalls_is_scored() {
        let a = aggregate(&[item(vec![question("a", 1.0, None, true), question("b", 0.0, None, true)])], 1.0, 1, false);
        assert_eq!((a.degraded_recalls, a.scored, a.refused()), (0, 2, None));
        assert_eq!(a.retrieval["session/recall_all@5"].mean, 0.5);
    }

    /// G38: a recall that ran out of time is not a miss. The run counts it and holds no
    /// quality value, whatever the other questions scored.
    #[test]
    fn a_run_with_a_degraded_recall_is_refused_and_holds_no_quality_value() {
        let why = "retrieval took longer than memory.recall_timeout_ms";
        let a = aggregate(&[item(vec![question("a", 1.0, None, true), question("b", 0.0, Some(why), false)])], 1.0, 1, false);
        assert_eq!((a.degraded_recalls, a.degraded_scored, a.scored, a.questions), (1, false, 0, 2));
        assert!(a.retrieval.is_empty() && a.by_type.is_empty() && a.qa_accuracy.is_none());
        let refusal = a.refused().expect("refused");
        assert!(refusal.contains("1 of 2 recalls were degraded") && refusal.contains(why) && refusal.contains("--allow-degraded"), "{refusal}");
        // The timings stay: they are what shows the deadline was the cause.
        assert_eq!(a.recall_latency.n, 2);
    }

    #[test]
    fn allowed_degraded_recalls_are_scored_as_misses_and_still_counted() {
        let a = aggregate(&[item(vec![question("a", 1.0, None, true), question("b", 0.0, Some("late"), true)])], 1.0, 1, true);
        assert_eq!((a.degraded_recalls, a.degraded_scored, a.scored, a.refused()), (1, true, 2, None));
        assert_eq!(a.retrieval["session/recall_all@5"].mean, 0.5);
    }

    /// `--consolidate`: the two rounds of answers are compared question by question, and what
    /// was paid for once is not counted twice.
    #[test]
    fn questions_asked_again_with_summaries_are_compared_in_pairs() {
        let llm = |cost| LlmUsage { cost_usd: Some(cost), ..Default::default() };
        let answered = |id: &str, correct| QuestionResult {
            qa: Some(QaResult {
                answer: String::new(),
                judgement: String::new(),
                correct: Some(correct),
                answer_usage: llm(0.5),
                judge_usage: llm(0.25),
                answer_turns: vec![],
                answer_search_ms: 0.0,
                searches: vec![],
            }),
            ..question(id, 1.0, None, true)
        };
        let mut it = item(vec![answered("a", true), answered("b", true), answered("c", false), answered("d", true)]);
        let again = vec![answered("a", true), answered("b", false), answered("c", true), answered("d", false)];
        it.consolidated = Some(ItemConsolidated { summaries: 2, sources: 30, refused: 1, failed: 0, cost_usd: 0.1, unpriced: 0, questions: again });
        let a = aggregate(&[it], 1.0, 1, false);
        let c = a.consolidation.expect("compared");
        assert_eq!((c.lost, c.gained, c.summaries, c.sources, c.unsummarised), (2, 1, 2, 30, 0));
        assert_eq!((a.qa_accuracy.unwrap().mean, c.after.qa_accuracy.as_ref().unwrap().mean, c.qa_change.unwrap().mean), (0.75, 0.5, -0.25));
        assert_eq!((a.llm.unwrap().total_cost_usd, c.after.llm.as_ref().unwrap().total_cost_usd), (3.0, 3.0));
        assert!(c.after.consolidation.is_none());
        assert!(aggregate(&[item(vec![question("a", 1.0, None, true)])], 1.0, 1, false).consolidation.is_none());
    }

    /// `--answer-steps`: every call of the answer model counts, a retry is not a call of its own,
    /// and the searches are part of what is waited for.
    #[test]
    fn an_answer_of_several_turns_is_several_calls() {
        let turn = |ms, attempts| LlmUsage { prompt_tokens: 10, ms, attempts, ..Default::default() };
        let qa = QaResult {
            answer: String::new(),
            judgement: String::new(),
            correct: Some(true),
            answer_usage: LlmUsage { prompt_tokens: 30, ms: 600.0, attempts: 2, ..Default::default() },
            judge_usage: turn(50.0, 1),
            answer_turns: vec![turn(100.0, 1), turn(200.0, 2), turn(300.0, 1)],
            answer_search_ms: 2000.0,
            searches: vec![],
        };
        let t = aggregate(&[item(vec![QuestionResult { qa: Some(qa), ..question("a", 1.0, None, true) }])], 1.0, 1, false).llm.unwrap();
        assert_eq!((t.questions, t.unsearched, t.answer.calls, t.answer.retries, t.answer.prompt_tokens, t.judge.calls), (1, 1, 3, 1, 30, 1));
        assert_eq!((t.recall_plus_answer_latency.p50_ms, t.answer.latency.p50_ms), (2610.0, 200.0));
    }

    /// A search that was degraded refuses the run: the answer is not judged, and no quality is
    /// claimed, but the calls that were made are in the report.
    #[test]
    fn an_answer_that_was_not_judged_still_counts_its_calls() {
        let turn = LlmUsage { prompt_tokens: 10, cost_usd: Some(0.5), ms: 100.0, ..Default::default() };
        let qa = QaResult {
            answer: "2 lamps".into(),
            judgement: String::new(),
            correct: None,
            answer_usage: LlmUsage { prompt_tokens: 20, cost_usd: Some(1.0), ms: 200.0, ..Default::default() },
            judge_usage: Default::default(),
            answer_turns: vec![turn.clone(), turn],
            answer_search_ms: 30.0,
            searches: vec![serde_json::json!({ "query": "lamps" })],
        };
        let q = QuestionResult { qa: Some(qa), ..question("a", 1.0, Some("late"), false) };
        // An answer without a judgement is not read as a wrong one.
        let line = serde_json::to_value(&q).unwrap();
        assert!(line["qa"].get("correct").is_none(), "{line}");
        for allow in [false, true] {
            let a = aggregate(&[item(vec![q.clone()])], 1.0, 1, allow);
            assert!(a.qa_accuracy.is_none() && a.qa_by_type.is_empty());
            let t = a.llm.unwrap();
            assert_eq!((t.questions, t.answer.calls, t.answer.prompt_tokens, t.judge.calls, t.total_cost_usd), (1, 2, 20, 0, 1.0));
        }
        // A file from before says true or false.
        let old = serde_json::json!({ "answer": "x", "judgement": "yes", "correct": true });
        assert_eq!(serde_json::from_value::<QaResult>(old).unwrap().correct, Some(true));
    }

    /// An engine that extracts with `chat`, over a store that already holds another run's session,
    /// queued for extraction.
    async fn extracting(chat: Arc<dyn memhouse_core::ChatModel>) -> Engine {
        let mut e = engine(chat.clone()).await;
        let mut cfg = (*e.cfg).clone();
        cfg.enrich.enabled = true;
        e.cfg = Arc::new(cfg);
        let e = e.with_chat(Some(chat));
        let messages = conversation(6).sessions[0].turns.iter().map(|t| Message { role: t.role.clone(), content: t.content.clone(), timestamp: None, id: None }).collect();
        e.ingest(IngestRequest { subject: Some("bench:other:conv".into()), session_id: Some("s1".into()), messages, wait: true, ..Default::default() }).await.unwrap();
        assert_eq!(left(&e, "bench:other:conv").await, 1);
        e
    }

    async fn left(e: &Engine, subject: &str) -> i64 {
        let st = e.store.enrich_status("bench", Some(subject)).await.unwrap();
        st.pending + st.running
    }

    #[tokio::test]
    async fn a_run_extracts_its_own_sessions_and_no_others() {
        let chat = memhouse_conformance::fakes::PricedChat::extractor("stub:extractor", 10, 10, (0.5, 1.5));
        let e = extracting(chat.clone()).await;
        let spec = RunSpec { consolidate: None, keep: true, enrich: Some(Extraction::new(8, std::time::Duration::from_secs(60))), ..paired(None, None) };
        let begun = Instant::now();
        let done = run_item(&e, &spec, conversation(6)).await.unwrap().enrich.unwrap();
        assert!(done.jobs.len() == 1 && done.facts > 0 && done.failed == 0, "{done:?}");
        // The other run's session waits for its own model and sign-in.
        assert_eq!((chat.calls(), left(&e, "bench:other:conv").await, left(&e, "bench:r:conv").await), (1, 1, 0));
        // An item's last session is progress too, for the items that wait for a turn.
        let of = spec.enrich.unwrap();
        *of.moved.lock().unwrap() = begun;
        of.finished(&e, "bench:r:conv").await.unwrap();
        assert!(*of.moved.lock().unwrap() > begun);
    }

    #[tokio::test]
    async fn an_item_with_a_session_that_failed_is_not_scored() {
        let mut e = extracting(memhouse_conformance::fakes::PricedChat::new("stub:broken", 1, 1, (0.5, 1.5), |_| anyhow::bail!("no answer"))).await;
        let mut cfg = (*e.cfg).clone();
        cfg.enrich.max_attempts = 1;
        e.cfg = Arc::new(cfg);
        let spec = RunSpec { consolidate: None, enrich: Some(Extraction::new(1, std::time::Duration::from_secs(60))), ..paired(None, None) };
        let err = run_item(&e, &spec, conversation(6)).await.unwrap_err();
        assert!(err.to_string().contains("1 sessions could not be extracted"), "{err:#}");
    }

    /// A stop lets the request that is out come back, and no other follows it: no retry, no call of
    /// another item. The session's job is put back, and its reservation is settled.
    #[tokio::test]
    async fn a_run_that_stopped_sends_nothing_more_for_extraction() {
        struct Failing {
            stop: Stop,
            sent: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl memhouse_core::ChatModel for Failing {
            fn id(&self) -> String {
                "stub:failing".into()
            }
            async fn chat(&self, _: &str, _: &str) -> anyhow::Result<(String, LlmUsage)> {
                unreachable!("extraction asks whether it may send")
            }
            async fn chat_while(&self, _: &str, _: &str, may: &dyn memhouse_core::traits::MaySend) -> anyhow::Result<(String, LlmUsage)> {
                loop {
                    self.sent.fetch_add(1, Ordering::SeqCst);
                    self.stop.set();
                    // This one failed; another would be a retry.
                    may.check().await?;
                }
            }
        }
        let stop = Stop::default();
        let model = Arc::new(Failing { stop: stop.clone(), sent: Default::default() });
        let e = extracting(model.clone()).await;
        let spec = RunSpec { consolidate: None, keep: true, enrich: Some(Extraction::new(1, std::time::Duration::from_secs(60))), stop, ..paired(None, None) };
        let err = run_item(&e, &spec, conversation(6)).await.unwrap_err();
        assert!(err.is::<StoppedElsewhere>(), "{err:#}");
        let st = e.store.enrich_status("bench", Some("bench:r:conv")).await.unwrap();
        assert_eq!((model.sent.load(Ordering::SeqCst), st.pending, st.failed), (1, 1, 0));
        // Nor is a first one sent.
        use memhouse_core::ChatModel;
        let refused = UntilStopped { model: model.clone(), stop: spec.stop.clone() }.chat("s", "u").await.unwrap_err();
        assert!(refused.is::<memhouse_core::traits::ModelUnavailable>() && model.sent.load(Ordering::SeqCst) == 1);
    }

    #[test]
    fn the_item_that_failed_is_the_reason_the_run_gives() {
        let mut first = None;
        for e in [anyhow::Error::from(StoppedElsewhere).context("item a"), anyhow::anyhow!("no answer").context("item b"), anyhow::anyhow!("later")] {
            keep_reason(&mut first, e);
        }
        assert_eq!(format!("{:#}", first.unwrap()), "item b: no answer");
    }

    /// Without its facts an item is not what the run measures: it is not asked, and the run fails.
    #[tokio::test]
    async fn an_item_whose_extraction_does_not_finish_is_not_scored() {
        struct Out;
        #[async_trait::async_trait]
        impl memhouse_core::ChatModel for Out {
            fn id(&self) -> String {
                "stub:out".into()
            }
            async fn chat(&self, _: &str, _: &str) -> anyhow::Result<(String, LlmUsage)> {
                Err(memhouse_core::traits::ModelUnavailable { reason: "the plan's limit is reached".into(), retry_after: std::time::Duration::from_secs(3600) }.into())
            }
        }
        let e = extracting(Arc::new(Out)).await;
        let spec = RunSpec { consolidate: None, enrich: Some(Extraction::new(1, std::time::Duration::from_millis(300))), ..paired(None, None) };
        let err = run_item(&e, &spec, conversation(6)).await.unwrap_err();
        assert!(err.to_string().contains("1 sessions still wait for extraction"), "{err:#}");
        // The conversation is removed like that of any item that failed.
        assert!(e.list(Some("bench".into()), Some("bench:r:conv".into()), None, 100, 0, true).await.unwrap().is_empty());
    }

    /// A second round that was refused leaves no comparison and fails the command, and the first
    /// round keeps its values.
    #[test]
    fn a_degraded_recall_of_the_second_round_leaves_no_comparison() {
        let answered = |id: &str, degraded: Option<&str>| QuestionResult {
            qa: degraded.is_none().then(|| QaResult {
                searches: vec![],
                answer_turns: vec![],
                answer_search_ms: 0.0,
                answer: String::new(),
                judgement: String::new(),
                correct: Some(id == "a"),
                answer_usage: Default::default(),
                judge_usage: Default::default(),
            }),
            ..question(id, 1.0, degraded, degraded.is_none())
        };
        let run = |first: Option<&str>, second: Option<&str>, allow: bool| {
            let mut it = item(vec![answered("a", None), answered("b", first)]);
            let again = vec![answered("a", None), answered("b", second)];
            it.consolidated = Some(ItemConsolidated { summaries: 1, sources: 5, refused: 0, failed: 0, cost_usd: 0.0, unpriced: 0, questions: again });
            aggregate(&[it], 1.0, 1, allow)
        };
        assert!(run(None, None, false).incomplete().is_none());
        for (first, second) in [(None, Some("late")), (Some("late"), None)] {
            let a = run(first, second, false);
            assert!(a.incomplete().is_some_and(|why| why.contains("1 of 2 recalls were degraded")), "{first:?} {second:?}");
            assert_eq!(a.qa_accuracy.is_some(), first.is_none());
            let c = a.consolidation.unwrap();
            assert!((c.lost, c.gained) == (0, 0) && c.qa_change.is_none(), "{first:?} {second:?}");
        }
        assert!(run(None, Some("late"), true).consolidation.unwrap().qa_change.is_some());
    }

    /// An item of `n` rounds about one thing, and a question on it.
    fn conversation(n: usize) -> Item {
        let date = chrono::DateTime::parse_from_rfc3339("2023-05-08T13:00:00Z").unwrap().with_timezone(&chrono::Utc);
        let turns = (0..n)
            .flat_map(|i| {
                [("user", format!("On visit {i} the boiler inspector looked at valve number {i} and wrote a long note about it.")), ("assistant", format!("Noted for visit {i}."))]
                    .map(|(role, content)| datasets::Turn { role: role.into(), content, ref_id: format!("D1:{i}:{role}"), evidence: false })
            })
            .collect();
        Item {
            conv_id: "conv".into(),
            sessions: vec![datasets::Session { id: "s1".into(), date: Some(date), turns }],
            questions: vec![Question {
                id: "q".into(),
                qtype: "single-hop".into(),
                question: "What did the boiler inspector write a note about?".into(),
                answer: "valves".into(),
                date: None,
                evidence_sessions: vec!["s1".into()],
                evidence_turns: vec![],
                abstention: false,
            }],
            per_message: false,
        }
    }

    async fn engine(chat: Arc<dyn memhouse_core::ChatModel>) -> Engine {
        let mut cfg = memhouse_core::config::Config::default();
        cfg.memory.tenant = "bench".into();
        cfg.embedding.dim = 64;
        cfg.governance.audit_reads = false;
        cfg.consolidation.enabled = true;
        cfg.consolidation.min_age_days = 0;
        let embedder = Arc::new(memhouse_conformance::fakes::HashEmbedder::new(64));
        let store = Arc::new(memhouse_store_sqlite::SqliteStore::in_memory("").unwrap());
        memhouse_core::Store::migrate(&*store, 64, &embedder.id).await.unwrap();
        Engine::new(store, embedder, None, cfg).with_consolidation_chat(Some(chat))
    }

    /// A `--consolidate` run over [`conversation`].
    fn paired(qa: Option<QaSetup>, max_cost_usd: Option<f64>) -> RunSpec {
        RunSpec {
            dataset: "locomo".into(),
            selection: Selection { limit: None, stride: 1, offset: 0, types: None, abstention_only: false, questions: None },
            mode: RetrievalMode::Hybrid,
            rerank: false,
            concurrency: 1,
            keep: false,
            run_id: "r".into(),
            qa,
            enrich: None,
            evidence: None,
            consolidate: Some(Spending::new(max_cost_usd)),
            allow_degraded: false,
            degraded: Default::default(),
            stop: Default::default(),
        }
    }

    /// `--consolidate`: what the answer model is given the second time holds the summaries, also
    /// where facts come from a recall of their own. (They were once dropped with the facts, and
    /// the run compared answers that no summary had reached.)
    #[tokio::test]
    async fn the_answer_model_is_given_the_summaries() {
        for (answer_facts, prompt_version) in [(0, 1), (30, 2), (30, 3)] {
            let e = engine(memhouse_conformance::fakes::PricedChat::summariser()).await;
            let prompts = std::env::temp_dir().join(format!("memhouse-prompts-{}.jsonl", uuid::Uuid::new_v4()));
            let llm = memhouse_models::Llm::new(&memhouse_core::config::LlmConfig { api_key_env: None, ..Default::default() }).unwrap();
            let qa = QaSetup {
                answer_steps: 0,
                search_first: false,
                instructions: None,
                answer: Reader::Api(Box::new(llm.clone())),
                judge: Reader::Api(Box::new(llm)),
                answer_k: 10,
                answer_facts,
                prompt_version,
                spending: Spending::new(None),
                dry_run: Some(Arc::new(Mutex::new(std::fs::File::create(&prompts).unwrap()))),
            };
            let spec = paired(Some(qa), None);
            let r = run_item(&e, &spec, conversation(6)).await.unwrap();
            let c = r.consolidated.unwrap();
            assert_eq!((c.summaries, c.sources), (1, 6));
            assert_eq!((r.questions[0].summaries_shown, c.questions[0].summaries_shown), (0, 1));
            let asked: Vec<serde_json::Value> = std::fs::read_to_string(&prompts).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            let _ = std::fs::remove_file(&prompts);
            // The summariser joins the first words of the rounds with "; ".
            let held: Vec<bool> = asked.iter().map(|p| p["user"].as_str().unwrap().contains("; user: On visit")).collect();
            assert_eq!(held, [false, true], "prompt {prompt_version}: {asked:#?}");
        }
    }

    /// A failed model call is tried again, and rounds that keep failing stop the run before its
    /// questions are paid for a second time.
    #[tokio::test]
    async fn rounds_a_failure_left_without_a_summary_stop_the_run() {
        let calls = Arc::new(AtomicUsize::new(0));
        let failing = |times: usize| {
            let calls = calls.clone();
            calls.store(0, Ordering::SeqCst);
            memhouse_conformance::fakes::PricedChat::new("stub:failing", 10, 10, (0.5, 1.5), move |user| {
                anyhow::ensure!(calls.fetch_add(1, Ordering::SeqCst) >= times, "no answer");
                memhouse_conformance::fakes::digest(user)
            })
        };
        for (times, ok) in [(1, true), (100, false)] {
            let e = engine(failing(times)).await;
            let messages = conversation(6).sessions[0].turns.iter().map(|t| Message { role: t.role.clone(), content: t.content.clone(), timestamp: None, id: None }).collect();
            e.ingest(IngestRequest { subject: Some("s".into()), session_id: Some("s1".into()), messages, wait: true, ..Default::default() }).await.unwrap();
            match consolidate_item(&e, &Spending::new(None), &Stop::default()).await {
                Ok(c) => assert!(ok && (c.summaries, c.failed) == (1, 1), "{c:?}"),
                Err(err) => assert!(!ok && err.to_string().contains("still has no summary"), "{err:#}"),
            }
            assert_eq!(calls.load(Ordering::SeqCst), if ok { 2 } else { FAILED_PASSES });
        }
    }

    /// A provider that counts no tokens gives no cost, whatever the price: a run with a limit stops
    /// there, one without goes on, and neither leaves the conversation behind.
    #[tokio::test]
    async fn a_summary_nobody_counted_stops_a_run_with_a_limit() {
        for (limit, ok) in [(Some(1.0), false), (None, true)] {
            let e = engine(memhouse_conformance::fakes::PricedChat::new("stub:uncounted", 0, 0, (0.5, 1.5), memhouse_conformance::fakes::digest)).await;
            match run_item(&e, &paired(None, limit), conversation(6)).await {
                Ok(r) => {
                    assert!(ok);
                    let c = r.consolidated.as_ref().unwrap();
                    assert_eq!((c.summaries, c.unpriced, c.cost_usd), (1, 1, 0.0));
                    assert_eq!(aggregate(&[r], 1.0, 1, false).consolidation.unwrap().unpriced, 1);
                }
                Err(err) => assert!(!ok && err.to_string().contains("neither a cost nor the tokens"), "{err:#}"),
            }
            assert!(e.list(Some("bench:r:conv".into()), Some("bench:r:conv".into()), None, 100, 0, true).await.unwrap().is_empty());
        }
    }

    /// The limit is held after every summary, not after a pass over many of them.
    #[tokio::test]
    async fn no_summary_is_asked_for_once_the_limit_is_passed() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let chat = memhouse_conformance::fakes::PricedChat::new("stub:counted", 1_000_000, 0, (0.5, 0.0), move |user| {
            counted.fetch_add(1, Ordering::SeqCst);
            memhouse_conformance::fakes::digest(user)
        });
        let mut it = conversation(6);
        for s in 2..=4 {
            it.sessions.push(datasets::Session { id: format!("s{s}"), ..conversation(6).sessions.remove(0) });
        }
        let err = run_item(&engine(chat).await, &paired(None, Some(0.7)), it).await.unwrap_err();
        assert!(err.to_string().contains("--max-cost-usd 0.7"), "{err:#}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Another item failed while this one's model waits for its plan's limit: the item ends now.
    #[tokio::test]
    async fn a_run_that_stopped_does_not_wait_for_a_model() {
        // Accepts a request and never answers it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let llm = memhouse_models::Llm::new(&memhouse_core::config::LlmConfig { api_key_env: None, base_url, ..Default::default() }).unwrap();
        let qa = QaSetup {
            answer_steps: 0,
            search_first: false,
            instructions: None,
            answer: Reader::Api(Box::new(llm.clone())),
            judge: Reader::Api(Box::new(llm)),
            answer_k: 10,
            answer_facts: 0,
            prompt_version: 3,
            spending: Spending::new(None),
            dry_run: None,
        };
        let e = engine(memhouse_conformance::fakes::PricedChat::summariser()).await;
        let spec = RunSpec { consolidate: None, ..paired(Some(qa), None) };
        let other = async {
            let _asked = listener.accept().await.unwrap();
            spec.stop.set();
            std::future::pending::<()>().await
        };
        let err = tokio::select! {
            r = tokio::time::timeout(std::time::Duration::from_secs(20), run_item(&e, &spec, conversation(2))) => r.expect("it ends").unwrap_err(),
            _ = other => unreachable!(),
        };
        assert!(err.to_string().contains("stopped at another item"), "{err:#}");
        assert!(e.list(Some("bench".into()), Some("bench:r:conv".into()), None, 100, 0, true).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_item_that_panics_fails_the_run_and_is_removed() {
        let e = engine(memhouse_conformance::fakes::PricedChat::new("stub:panics", 1, 1, (0.5, 1.5), |_| panic!("no such thing"))).await;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(conversation(6)).await.unwrap();
        drop(tx);
        let err = run_items(e.clone(), paired(None, None), rx, |_| Ok(())).await.unwrap_err();
        assert!(format!("{err:#}").contains("item conv: panicked: no such thing"), "{err:#}");
        assert!(e.list(Some("bench:r:conv".into()), Some("bench:r:conv".into()), None, 100, 0, true).await.unwrap().is_empty());
    }

    /// The process exits after a run that failed: every item that was started has removed its
    /// conversation by then, and no other one is started.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_run_that_fails_leaves_no_conversation_of_any_item() {
        let e = engine(memhouse_conformance::fakes::PricedChat::summariser()).await;
        let (tx, rx) = tokio::sync::mpsc::channel(40);
        for i in 0..40 {
            // The first one ends while the longer ones are still being stored.
            let mut it = Item { conv_id: format!("c{i}"), ..conversation(6) };
            for s in 2..if i == 0 { 2 } else { 20 } {
                it.sessions.push(datasets::Session { id: format!("s{s}"), ..conversation(6).sessions.remove(0) });
            }
            tx.send(it).await.unwrap();
        }
        drop(tx);
        let spec = RunSpec { concurrency: 4, consolidate: None, ..paired(None, None) };
        let mut ended = 0;
        let err = run_items(e.clone(), spec, rx, |_| {
            ended += 1;
            anyhow::bail!("disk full")
        })
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "disk full");
        assert!(ended < 40, "{ended}");
        for i in 0..40 {
            assert!(e.list(Some("bench".into()), Some(format!("bench:r:c{i}")), None, 100, 0, true).await.unwrap().is_empty(), "c{i} is left");
        }
    }

    #[test]
    fn a_run_stops_once_it_has_spent_its_limit() {
        let s = Spending::new(Some(0.02));
        assert!(s.charge(Some(0.015)).is_ok() && s.charge(None).is_ok());
        assert!(s.clone().charge(Some(0.01)).unwrap_err().to_string().contains("--max-cost-usd 0.02"));
        assert!(Spending::new(None).charge(Some(100.0)).is_ok());
    }

    #[test]
    fn a_summary_written_before_the_count_existed_still_reads() {
        let mut v = serde_json::to_value(aggregate(&[item(vec![question("a", 1.0, None, true)])], 1.0, 1, false)).unwrap();
        for k in ["degraded_recalls", "degraded_scored"] {
            v.as_object_mut().unwrap().remove(k);
        }
        let a: Aggregate = serde_json::from_value(v).unwrap();
        assert_eq!((a.degraded_recalls, a.refused()), (0, None));
    }
}
