// SPDX-License-Identifier: Apache-2.0
//! Categories of extracted facts (G26): the extractor names them, they are kept as tags, and a
//! question that names one gets a probe over its facts. Switched off, neither the prompt nor a
//! recall changes.

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::enrich::Spend;
use memhouse_core::traits::ChatModel;
use memhouse_core::types::*;
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const T: &str = "default";
const S: &str = "user:ada";
const QUESTION: &str = "Which cities has the user been to?";

/// Reads one fact in each session: the user's words, with the categories the test names.
struct Extractor {
    prompts: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ChatModel for Extractor {
    fn id(&self) -> String {
        "test:categories".into()
    }
    async fn chat(&self, _: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.prompts.lock().unwrap().push(user.into());
        let conversation = user.rsplit("Conversation:").next().unwrap_or_default();
        let categories = if conversation.contains("Porto") { serde_json::json!(["place", "Ada's secret"]) } else { serde_json::json!(["hobby"]) };
        let said = conversation.lines().find_map(|l| l.strip_prefix("user: ")).unwrap_or_default();
        Ok((serde_json::json!({ "facts": [{ "text": said, "kind": "fact", "categories": categories, "rounds": [1] }] }).to_string(), LlmUsage::default()))
    }
}

async fn engine(path: &std::path::Path, categories: bool, weight: f32) -> (Engine, Arc<Extractor>) {
    let store = SqliteStore::open(path, "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 8;
    cfg.memory.tenant = T.into();
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 5;
    cfg.enrich.categories = categories;
    cfg.memory.category_weight = weight;
    let mut e = Engine::new(Arc::new(store), embedder, None, cfg);
    let chat = Arc::new(Extractor { prompts: Mutex::default() });
    e.chat = Some(chat.clone());
    e.explain_recalls = true;
    (e, chat)
}

async fn fill(e: &Engine) {
    let said = ["I flew over to see Porto and its bridges.", "I started to paint lakes in the evening.", "I sing with the neighbours after work.", "I knit scarves when it rains."];
    for (i, text) in said.iter().enumerate() {
        let message = Message { role: "user".into(), content: text.to_string(), timestamp: None, id: None };
        e.ingest(IngestRequest { subject: Some(S.into()), session_id: Some(format!("s{i}")), messages: vec![message], wait: true, ..Default::default() }).await.unwrap();
        assert!(e.enrich_once_for(T, S, &Spend::default()).await.unwrap());
    }
}

async fn facts(e: &Engine) -> Vec<Memory> {
    e.list(None, Some(S.into()), None, 100, 0, true).await.unwrap().into_iter().filter(|m| m.metadata["derived"] == true).collect()
}

/// The ids found, and how many probes the recall ran.
async fn recall(e: &Engine, query: &str, change: impl FnOnce(&mut RecallRequest)) -> (Vec<Uuid>, usize) {
    let mut req = RecallRequest { subject: Some(S.into()), query: query.into(), actor: Some("test".into()), ..Default::default() };
    change(&mut req);
    let r = e.recall(req).await.unwrap();
    // The explanation is written off the request path, so it is waited for.
    for _ in 0..500 {
        if let Some(record) = e.store.recall_get(T, r.recall_id.unwrap()).await.unwrap() {
            return (r.hits.iter().map(|h| h.memory.id).collect(), record.stages.probes);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the explanation was not stored");
}

#[tokio::test]
async fn a_question_that_names_a_category_finds_its_facts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memhouse.db");
    let (on, chat) = engine(&path, true, 5.0).await;
    fill(&on).await;
    assert!(chat.prompts.lock().unwrap().iter().all(|p| p.contains("\n- place: ")));
    let facts = facts(&on).await;
    let of = |word: &str| facts.iter().find(|m| m.content.contains(word)).unwrap();
    // The name that is not in the list is not kept: it may be anything said in the session.
    assert_eq!((facts.len(), &of("Porto").tags, &of("scarves").tags), (4, &vec!["about:place".to_string()], &vec!["about:hobby".to_string()]));

    let (off, _) = engine(&path, true, 0.0).await;
    let (with, without) = (recall(&on, QUESTION, |_| {}).await, recall(&off, QUESTION, |_| {}).await);
    assert_eq!(with.0[0], of("Porto").id);
    assert_eq!(with.1, without.1 + 1);

    // No other question gets the probe, nor one whose caller filters by tags or turns the analysis off.
    type Change = fn(&mut RecallRequest);
    let same: [(&str, Change); 3] = [("When did the user see Porto?", |_| {}), (QUESTION, |r| r.tags = Some(vec!["about:hobby".into()])), (QUESTION, |r| r.analyze = Some(false))];
    for (q, change) in same {
        assert_eq!(recall(&on, q, change).await, recall(&off, q, change).await, "{q}");
    }
}

/// A stored replay stands for this engine only with the same settings: they are not in the policy.
#[tokio::test]
async fn the_settings_are_in_the_evaluation_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memhouse.db");
    let mut seen = vec![];
    for (categories, weight) in [(false, 0.0), (true, 0.0), (true, 0.5), (true, 1.0), (false, 1.0)] {
        seen.push(engine(&path, categories, weight).await.0.fingerprint());
    }
    // Off, it is what an engine without the feature stored.
    assert_eq!(seen[0].categories, "");
    assert!((0..seen.len()).all(|i| !seen[i + 1..].contains(&seen[i])), "{seen:?}");
}

#[tokio::test]
async fn switched_off_the_prompt_has_no_categories_and_a_fact_no_tags() {
    let dir = tempfile::tempdir().unwrap();
    let (e, chat) = engine(&dir.path().join("memhouse.db"), false, 0.0).await;
    fill(&e).await;
    assert!(chat.prompts.lock().unwrap().iter().all(|p| !p.contains("categories")));
    let facts = facts(&e).await;
    assert!(facts.len() == 4 && facts.iter().all(|m| m.tags.is_empty()));
}
