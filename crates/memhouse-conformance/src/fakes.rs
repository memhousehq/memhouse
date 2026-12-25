// SPDX-License-Identifier: Apache-2.0
//! Deterministic stand-ins the kits use around the adapter under test, and that an adapter's
//! own tests can use: an embedder and a fact extractor that need no model.

use memhouse_core::types::LlmUsage;
use memhouse_core::{ChatModel, EmbedKind, Embedder};

/// Hashed bag of words: texts that share words are close, and the same text always gives the
/// same unit vector.
pub struct HashEmbedder {
    pub id: String,
    pub dim: usize,
}

impl HashEmbedder {
    pub fn new(dim: usize) -> HashEmbedder {
        HashEmbedder { id: format!("conformance:hash-{dim}"), dim }
    }
}

#[async_trait::async_trait]
impl Embedder for HashEmbedder {
    fn id(&self) -> &str {
        &self.id
    }
    fn dim(&self) -> usize {
        self.dim
    }
    async fn embed(&self, texts: &[String], _kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|t| {
                let mut v = vec![0f32; self.dim];
                for w in t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2) {
                    let h = memhouse_core::engine::content_hash(w);
                    v[usize::from_str_radix(&h[..8], 16).unwrap_or(0) % self.dim] += 1.0;
                }
                let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
                v.iter().map(|x| x / n).collect()
            })
            .collect())
    }
}

/// An extractor that repeats each round of the conversation as one fact citing that round.
pub struct EchoExtractor;

#[async_trait::async_trait]
impl ChatModel for EchoExtractor {
    fn id(&self) -> String {
        "conformance:echo".into()
    }
    async fn chat(&self, _system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        let conversation = user.split("Conversation:\n").nth(1).unwrap_or("");
        let facts: Vec<serde_json::Value> = conversation
            .split("[round ")
            .skip(1)
            .filter_map(|part| {
                let (n, text) = part.split_once("]\n")?;
                let text = text.trim();
                let text = text.split_once(": ").filter(|(role, _)| !role.contains(' ')).map(|(_, t)| t).unwrap_or(text);
                Some(serde_json::json!({ "text": text, "rounds": [n.trim().parse::<u32>().ok()?] }))
            })
            .collect();
        Ok((serde_json::json!({ "facts": facts }).to_string(), LlmUsage::default()))
    }
}

/// What a [`PricedChat`] answers for a prompt.
type Answer = Box<dyn Fn(&str) -> anyhow::Result<String> + Send + Sync>;

/// A chat model with a known price and a known size of every call: the stand-in for a
/// metered workload whose cost is known in advance (ECON-01, ECON-06). Each call reports
/// `prompt_tokens` and `completion_tokens` and a cost worked out from the price, gives the
/// answer `answer` makes from the prompt, and is counted. An engine with it makes no call
/// outside the process.
pub struct PricedChat {
    pub id: String,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// USD per million prompt and completion tokens.
    pub price: (f64, f64),
    /// False for a provider that reports tokens and no cost, and has no configured price.
    pub priced: bool,
    answer: Answer,
    calls: std::sync::atomic::AtomicU64,
}

impl PricedChat {
    pub fn new(
        id: &str,
        prompt_tokens: u32,
        completion_tokens: u32,
        price: (f64, f64),
        answer: impl Fn(&str) -> anyhow::Result<String> + Send + Sync + 'static,
    ) -> std::sync::Arc<PricedChat> {
        std::sync::Arc::new(PricedChat { id: id.into(), prompt_tokens, completion_tokens, price, priced: true, answer: Box::new(answer), calls: Default::default() })
    }

    /// The same model as a provider that reports no cost and has no configured price.
    pub fn unpriced(id: &str, prompt_tokens: u32, completion_tokens: u32, answer: impl Fn(&str) -> anyhow::Result<String> + Send + Sync + 'static) -> std::sync::Arc<PricedChat> {
        std::sync::Arc::new(PricedChat { id: id.into(), prompt_tokens, completion_tokens, price: (0.0, 0.0), priced: false, answer: Box::new(answer), calls: Default::default() })
    }

    /// An extractor: one fact per round of the conversation, as [`EchoExtractor`] gives.
    pub fn extractor(id: &str, prompt_tokens: u32, completion_tokens: u32, price: (f64, f64)) -> std::sync::Arc<PricedChat> {
        PricedChat::new(id, prompt_tokens, completion_tokens, price, echo_facts)
    }

    pub fn calls(&self) -> u64 {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// What one call costs, in USD.
    pub fn call_cost_usd(&self) -> f64 {
        (self.prompt_tokens as f64 * self.price.0 + self.completion_tokens as f64 * self.price.1) / 1e6
    }
}

/// [`EchoExtractor`]'s answer for a prompt.
pub fn echo_facts(user: &str) -> anyhow::Result<String> {
    let conversation = user.split("Conversation:\n").nth(1).unwrap_or("");
    let facts: Vec<serde_json::Value> = conversation
        .split("[round ")
        .skip(1)
        .filter_map(|part| {
            let (n, text) = part.split_once("]\n")?;
            let text = text.trim();
            let text = text.split_once(": ").filter(|(role, _)| !role.contains(' ')).map(|(_, t)| t).unwrap_or(text);
            Some(serde_json::json!({ "text": text, "rounds": [n.trim().parse::<u32>().ok()?] }))
        })
        .collect();
    Ok(serde_json::json!({ "facts": facts }).to_string())
}

#[async_trait::async_trait]
impl ChatModel for PricedChat {
    fn id(&self) -> String {
        self.id.clone()
    }
    async fn chat(&self, _system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer = (self.answer)(user)?;
        let cost_usd = self.priced.then(|| self.call_cost_usd());
        Ok((answer, LlmUsage { prompt_tokens: self.prompt_tokens as u64, completion_tokens: self.completion_tokens as u64, cost_usd, cost_reported: false, ms: 0.0, attempts: 1 }))
    }
    /// The price, with the answer's size as its token limit: a reservation is then at least
    /// the call's cost.
    fn pricing(&self) -> Option<memhouse_core::economics::Pricing> {
        self.priced.then_some(memhouse_core::economics::Pricing {
            input_usd_per_mtok: self.price.0,
            output_usd_per_mtok: self.price.1,
            added_input_bytes: 0,
            max_output_tokens: self.completion_tokens,
        })
    }
}

/// A stand-in summariser for consolidation (MEM-06): the first words of every record of the
/// prompt, so what it writes is found in its sources and is shorter than they are. It reads the
/// prompt as a model would and calls nothing.
pub fn digest(user: &str) -> anyhow::Result<String> {
    let records = user.split("Records:\n").nth(1).unwrap_or("");
    let first_words = |text: &str| {
        let words: Vec<&str> = text.split_whitespace().collect();
        words[..(words.len() * 2 / 3).min(10)].join(" ")
    };
    let parts: Vec<String> = records.split("[record ").skip(1).filter_map(|r| Some(first_words(r.split_once("]\n")?.1))).collect();
    Ok(format!("{}.", parts.join("; ")))
}

impl PricedChat {
    /// [`digest`] as a model: 1,000 prompt tokens at $0.50 and 200 completion tokens at $1.50
    /// per million, $0.0008 a call.
    pub fn summariser() -> std::sync::Arc<PricedChat> {
        PricedChat::new("stub:digest", 1000, 200, (0.5, 1.5), digest)
    }
}

/// A chat model that gives the answers it was scripted with, in order, and keeps what it was
/// asked: the stand-in for a model whose answer a test decides, a hostile one included. An
/// engine with it makes no call outside the process.
pub struct ScriptedChat {
    answers: std::sync::Mutex<std::collections::VecDeque<String>>,
    asked: std::sync::Mutex<Vec<(String, String)>>,
}

impl ScriptedChat {
    pub fn new<S: Into<String>>(answers: impl IntoIterator<Item = S>) -> std::sync::Arc<ScriptedChat> {
        std::sync::Arc::new(ScriptedChat { answers: std::sync::Mutex::new(answers.into_iter().map(Into::into).collect()), asked: Default::default() })
    }

    /// The (system, user) prompts of the calls made so far.
    pub fn asked(&self) -> Vec<(String, String)> {
        self.asked.lock().expect("asked").clone()
    }

    pub fn calls(&self) -> usize {
        self.asked.lock().expect("asked").len()
    }
}

#[async_trait::async_trait]
impl ChatModel for ScriptedChat {
    fn id(&self) -> String {
        "conformance:scripted".into()
    }
    /// Each call reports 100 prompt tokens, 20 completion tokens and a cost of $0.001.
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.asked.lock().expect("asked").push((system.to_string(), user.to_string()));
        let answer = self.answers.lock().expect("answers").pop_front().ok_or_else(|| anyhow::anyhow!("the scripted model has no answer left"))?;
        Ok((answer, LlmUsage { prompt_tokens: 100, completion_tokens: 20, cost_usd: Some(0.001), cost_reported: true, ms: 0.0, attempts: 1 }))
    }
}
