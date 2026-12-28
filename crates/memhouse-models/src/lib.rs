// SPDX-License-Identifier: Apache-2.0
//! Model clients: embedders, rerankers and chat models (TR-MS-01, TR-LT-06).
//! `local` runs ONNX models in-process (offline after the first download);
//! `openai` talks to any OpenAI-compatible endpoint (OpenAI, Ollama, vLLM, LM Studio...).

use anyhow::Context;
use async_trait::async_trait;
use memhouse_core::config::{Config, EmbeddingConfig, LlmConfig, RerankConfig};
use memhouse_core::traits::{Always, MaySend};
use memhouse_core::{ChatModel, EmbedKind, Embedder, Reranker};
use serde_json::json;
use std::sync::Arc;

pub mod chatgpt;
pub mod cli;
#[cfg(feature = "local")]
pub mod hub;
mod throttle;

#[cfg(feature = "local")]
pub mod local {
    use super::*;
    use fastembed::{
        EmbeddingModel, InitOptionsUserDefined, RerankInitOptionsUserDefined, TextEmbedding, TextRerank, TokenizerFiles, UserDefinedEmbeddingModel, UserDefinedRerankingModel,
    };
    use std::sync::Mutex;

    fn model_cache_dir(cfg_dir: &Option<std::path::PathBuf>) -> std::path::PathBuf {
        cfg_dir.clone().unwrap_or_else(|| memhouse_core::config::home_dir().join("models"))
    }

    /// The model file, its external data files (name, path) and the tokenizer of a hub model.
    struct ModelFiles {
        onnx: std::path::PathBuf,
        extra: Vec<(String, std::path::PathBuf)>,
        tokenizer: TokenizerFiles,
    }

    /// Where a model's files come from and what they are checked against.
    struct Source<'a> {
        cache_dir: &'a Option<std::path::PathBuf>,
        /// The configuration's own pin, for a model the binary does not pin (or to move one).
        revision: &'a Option<String>,
        sha256: &'a std::collections::BTreeMap<String, String>,
        show_progress: bool,
    }

    fn model_files(code: &str, model_file: &str, additional: &[String], from: &Source) -> anyhow::Result<ModelFiles> {
        const TOKENIZER: [&str; 4] = ["tokenizer.json", "config.json", "special_tokens_map.json", "tokenizer_config.json"];
        let mut want: Vec<&str> = vec![model_file];
        want.extend(additional.iter().map(String::as_str));
        want.extend(TOKENIZER);
        let paths = hub::Repo::new(code, model_cache_dir(from.cache_dir), from.show_progress).with_pin(from.revision.as_deref(), from.sha256).get(&want)?;
        let read = |i: usize| std::fs::read(&paths[i]).with_context(|| format!("reading {}", paths[i].display()));
        let t = 1 + additional.len();
        Ok(ModelFiles {
            onnx: paths[0].clone(),
            extra: additional.iter().zip(&paths[1..t]).map(|(f, p)| (f.rsplit('/').next().unwrap_or(f).to_string(), p.clone())).collect(),
            tokenizer: TokenizerFiles { tokenizer_file: read(t)?, config_file: read(t + 1)?, special_tokens_map_file: read(t + 2)?, tokenizer_config_file: read(t + 3)? },
        })
    }

    pub fn resolve_embedding(name: &str) -> anyhow::Result<(EmbeddingModel, usize, String)> {
        let want = name.to_ascii_lowercase();
        let models = TextEmbedding::list_supported_models();
        let pick = models
            .iter()
            .find(|m| m.model_code.to_ascii_lowercase().ends_with(&format!("/{want}")))
            .or_else(|| models.iter().find(|m| m.model_code.to_ascii_lowercase() == want))
            .or_else(|| models.iter().find(|m| m.model_code.to_ascii_lowercase().contains(&want)));
        match pick {
            Some(m) => Ok((m.model.clone(), m.dim, m.model_code.clone())),
            None => anyhow::bail!(
                "unknown local embedding model '{name}'. Available: {}",
                models.iter().map(|m| m.model_code.rsplit('/').next().unwrap_or("").to_string()).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    pub fn list_embedding_models() -> Vec<(String, usize, String)> {
        TextEmbedding::list_supported_models().into_iter().map(|m| (m.model_code, m.dim, m.description)).collect()
    }

    /// A fixed set of model sessions. A few sessions with a few threads each use a CPU far better
    /// than one session with every core for the small batches memory workloads produce.
    pub(crate) struct Pool<T> {
        items: Mutex<Vec<T>>,
        ready: std::sync::Condvar,
        pub(crate) size: usize,
    }

    impl<T> Pool<T> {
        pub(crate) fn new(items: Vec<T>) -> Pool<T> {
            let size = items.len();
            Pool { items: Mutex::new(items), ready: std::sync::Condvar::new(), size }
        }

        pub(crate) fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> anyhow::Result<R> {
            let mut item = {
                let mut g = self.items.lock().map_err(|_| anyhow::anyhow!("model pool poisoned"))?;
                loop {
                    if let Some(it) = g.pop() {
                        break it;
                    }
                    g = self.ready.wait(g).map_err(|_| anyhow::anyhow!("model pool poisoned"))?;
                }
            };
            let r = f(&mut item);
            self.items.lock().map_err(|_| anyhow::anyhow!("model pool poisoned"))?.push(item);
            self.ready.notify_one();
            Ok(r)
        }
    }

    /// Sessions and threads per session for this machine (or the configured values).
    pub(crate) fn pool_shape(sessions: usize, threads: usize) -> (usize, usize) {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let s = if sessions > 0 { sessions } else { (cores / 2).clamp(1, 4) };
        let t = if threads > 0 { threads } else { (cores / s).max(1) };
        (s, t)
    }

    pub struct LocalEmbedder {
        id: String,
        dim: usize,
        batch: usize,
        max_len: usize,
        pool: Arc<Pool<TextEmbedding>>,
    }

    /// Plain CPU execution without the growing memory arena. The default provider set on macOS can
    /// route through CoreML, which recompiles for every new input shape (very slow, many GB of RAM).
    pub(crate) fn cpu_provider() -> Vec<fastembed::ExecutionProviderDispatch> {
        vec![ort::ep::CPU::default().with_arena_allocator(false).build()]
    }

    /// Approximate tokens per padded batch. Batches are padded to their longest text, so texts are
    /// sorted by length and grouped until this budget is reached; memory stays flat (~100s of MB).
    const BATCH_TOKEN_BUDGET: usize = 8192;

    pub(crate) fn plan_batches(texts: &[String], max_batch: usize, max_len: usize) -> Vec<Vec<usize>> {
        let mut order: Vec<usize> = (0..texts.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(texts[i].len()));
        let mut batches = vec![];
        let mut cur: Vec<usize> = vec![];
        let mut cur_max = 0usize;
        for i in order {
            let toks = (texts[i].len() / 4 + 2).min(max_len).max(1);
            let new_max = cur_max.max(toks);
            if !cur.is_empty() && (cur.len() >= max_batch || new_max * (cur.len() + 1) > BATCH_TOKEN_BUDGET) {
                batches.push(std::mem::take(&mut cur));
                cur_max = 0;
            }
            cur_max = cur_max.max(toks);
            cur.push(i);
        }
        if !cur.is_empty() {
            batches.push(cur);
        }
        batches
    }

    impl LocalEmbedder {
        pub fn new(cfg: &EmbeddingConfig, show_progress: bool) -> anyhow::Result<LocalEmbedder> {
            let (model, dim, code) = resolve_embedding(&cfg.model)?;
            let info = TextEmbedding::get_model_info(&model)?;
            let files =
                model_files(&code, &info.model_file, &info.additional_files, &Source { cache_dir: &cfg.cache_dir, revision: &cfg.revision, sha256: &cfg.sha256, show_progress })?;
            let mut def = UserDefinedEmbeddingModel::new(std::fs::read(&files.onnx)?, files.tokenizer).with_quantization(TextEmbedding::get_quantization_mode(&model));
            def.pooling = TextEmbedding::get_default_pooling_method(&model);
            def.output_key = info.output_key.clone();
            for (name, path) in &files.extra {
                def = def.with_external_initializer(name.clone(), std::fs::read(path)?);
            }
            let (sessions, threads) = pool_shape(cfg.sessions, cfg.threads);
            let mut items = Vec::with_capacity(sessions);
            for _ in 0..sessions {
                let opts = InitOptionsUserDefined::new().with_max_length(cfg.max_length).with_execution_providers(cpu_provider()).with_intra_threads(threads);
                items.push(TextEmbedding::try_new_from_user_defined(def.clone(), opts).with_context(|| format!("loading local embedding model {code}"))?);
            }
            Ok(LocalEmbedder { id: format!("local:{code}"), dim, batch: cfg.batch_size.max(1), max_len: cfg.max_length, pool: Arc::new(Pool::new(items)) })
        }
    }

    #[async_trait]
    impl Embedder for LocalEmbedder {
        fn id(&self) -> &str {
            &self.id
        }
        fn dim(&self) -> usize {
            self.dim
        }
        async fn embed(&self, texts: &[String], _kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
            if texts.is_empty() {
                return Ok(vec![]);
            }
            let pool = self.pool.clone();
            let texts = texts.to_vec();
            let batches = plan_batches(&texts, self.batch, self.max_len);
            tokio::task::spawn_blocking(move || {
                // Spread the batches of one call over the pool; each worker holds one session at a time.
                let next = std::sync::atomic::AtomicUsize::new(0);
                let workers = pool.size.min(batches.len()).max(1);
                let results: Vec<anyhow::Result<Vec<(usize, Vec<f32>)>>> = std::thread::scope(|s| {
                    let handles: Vec<_> = (0..workers)
                        .map(|_| {
                            s.spawn(|| -> anyhow::Result<Vec<(usize, Vec<f32>)>> {
                                let mut done = vec![];
                                loop {
                                    let j = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    let Some(b) = batches.get(j) else { break };
                                    let chunk: Vec<&str> = b.iter().map(|&i| texts[i].as_str()).collect();
                                    let vecs = pool.with(|m| m.embed(&chunk, Some(chunk.len())))?.map_err(|e| anyhow::anyhow!("embedding failed: {e}"))?;
                                    done.extend(b.iter().copied().zip(vecs));
                                }
                                Ok(done)
                            })
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("embedding thread panicked")))).collect()
                });
                let mut out: Vec<Vec<f32>> = vec![vec![]; texts.len()];
                for r in results {
                    for (i, v) in r? {
                        out[i] = v;
                    }
                }
                Ok(out)
            })
            .await?
        }
    }

    pub struct LocalReranker {
        id: String,
        max_length: usize,
        model: Arc<Mutex<TextRerank>>,
    }

    impl LocalReranker {
        pub fn new(cfg: &RerankConfig, cache_dir: &Option<std::path::PathBuf>, show_progress: bool) -> anyhow::Result<LocalReranker> {
            let want = cfg.model.to_ascii_lowercase();
            let models = TextRerank::list_supported_models();
            let pick = models
                .iter()
                .find(|m| m.model_code.to_ascii_lowercase().ends_with(&format!("/{want}")))
                .or_else(|| models.iter().find(|m| m.model_code.to_ascii_lowercase().contains(&want)))
                .ok_or_else(|| anyhow::anyhow!("unknown reranker '{}'. Available: {}", cfg.model, models.iter().map(|m| m.model_code.clone()).collect::<Vec<_>>().join(", ")))?;
            // Loaded from its file, so external data files (downloaded beside it) are found by ONNX Runtime.
            let files =
                model_files(&pick.model_code, &pick.model_file, &pick.additional_files, &Source { cache_dir, revision: &cfg.revision, sha256: &cfg.sha256, show_progress })?;
            let opts = RerankInitOptionsUserDefined::new()
                .with_max_length(cfg.max_length)
                .with_execution_providers(cpu_provider())
                .with_intra_threads(std::env::var("MEMHOUSE_RERANK_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| pool_shape(0, 0).1.max(2)));
            let rr = TextRerank::try_new_from_user_defined(UserDefinedRerankingModel::new(files.onnx, files.tokenizer), opts)
                .with_context(|| format!("loading reranker {}", pick.model_code))?;
            Ok(LocalReranker { id: format!("local:{}", pick.model_code), max_length: cfg.max_length, model: Arc::new(Mutex::new(rr)) })
        }
    }

    /// Sets its flag when dropped: with the future that owns it, finished or not.
    struct Abandon(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Abandon {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[async_trait]
    impl Reranker for LocalReranker {
        fn id(&self) -> &str {
            &self.id
        }
        async fn rerank(&self, query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
            let model = self.model.clone();
            let q = query.to_string();
            let d = docs.to_vec();
            let n = d.len();
            let max_len = self.max_length;
            // A caller that stops waiting (`[rerank] timeout_ms`) drops this future. The work is
            // on a blocking thread and would go on, holding the model while later recalls wait
            // for it: the flag stops it before its next batch.
            let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _on_drop = Abandon(abandoned.clone());
            tokio::task::spawn_blocking(move || {
                let mut m = model.lock().map_err(|_| anyhow::anyhow!("reranker lock poisoned"))?;
                // Same length-sorted token-budget batching as the embedder: padding a batch to its
                // longest pair is what makes cross-encoders slow on mixed-length memories.
                let mut scores = vec![f32::MIN; n];
                for batch in plan_batches(&d, 8, max_len) {
                    anyhow::ensure!(!abandoned.load(std::sync::atomic::Ordering::Relaxed), "reranking was abandoned by its caller");
                    let refs: Vec<&str> = batch.iter().map(|&i| d[i].as_str()).collect();
                    let res = m.rerank(q.as_str(), refs, false, Some(batch.len())).map_err(|e| anyhow::anyhow!("rerank failed: {e}"))?;
                    for r in res {
                        scores[batch[r.index]] = r.score;
                    }
                }
                Ok(scores)
            })
            .await?
        }
    }
}

fn api_key(env: &Option<String>) -> Option<String> {
    env.as_ref().and_then(|k| std::env::var(k).ok()).filter(|k| !k.is_empty())
}

/// Embeddings over the OpenAI `/embeddings` API shape: OpenAI, Azure-compatible gateways,
/// OpenRouter, Ollama, vLLM, LM Studio. Nothing runs in process, so this is also how a small
/// deployment keeps its memory footprint low (PROF-06, ADR 0002).
pub struct OpenAiEmbedder {
    id: String,
    dim: usize,
    url: String,
    model: String,
    key: Option<String>,
    batch: usize,
    request_dimensions: bool,
    max_retries: u32,
    http: reqwest::Client,
}

impl OpenAiEmbedder {
    pub fn new(cfg: &EmbeddingConfig) -> anyhow::Result<OpenAiEmbedder> {
        let base = cfg.base_url.clone().unwrap_or_else(|| memhouse_core::config::OPENAI_BASE_URL.into());
        let key = api_key(&cfg.api_key_env);
        if let (Some(name), None) = (&cfg.api_key_env, &key) {
            anyhow::bail!("embedding.api_key_env names {name}, but that environment variable is not set");
        }
        // The identity is stored with the database, so a different model (or a shortened one)
        // can't silently mix with existing vectors. The host is left out: the same model behind
        // another URL produces the same vectors.
        let id = if cfg.request_dimensions { format!("openai:{}?dimensions={}", cfg.model, cfg.dim) } else { format!("openai:{}", cfg.model) };
        Ok(OpenAiEmbedder {
            id,
            dim: cfg.dim,
            url: format!("{}/embeddings", base.trim_end_matches('/')),
            model: cfg.model.clone(),
            key,
            batch: cfg.batch_size.max(1),
            request_dimensions: cfg.request_dimensions,
            max_retries: cfg.max_retries,
            // Not redirected: the texts go to the configured address or nowhere, and a request
            // sent on by the client would be one that `may` was not asked about.
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(cfg.timeout_secs.max(1))).redirect(reqwest::redirect::Policy::none()).build()?,
        })
    }

    /// One request, retried after rate limits, server errors and connection failures.
    async fn call(&self, body: &serde_json::Value, may: &dyn MaySend) -> anyhow::Result<serde_json::Value> {
        let mut attempt = 0;
        loop {
            may.check().await?;
            let mut req = self.http.post(&self.url).json(body);
            if let Some(k) = &self.key {
                req = req.bearer_auth(k);
            }
            let (retry_after, err) = match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let wait = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
                    if status.is_success() {
                        return Ok(resp.json().await?);
                    }
                    let err = provider_error("embedding endpoint", status, &resp.text().await.unwrap_or_default());
                    if status.as_u16() != 429 && !status.is_server_error() {
                        return Err(err);
                    }
                    (wait, err)
                }
                Err(e) => (None, anyhow::Error::new(e).context(format!("calling {}", self.url))),
            };
            if attempt >= self.max_retries {
                return Err(err.context(format!("after {} attempts", attempt + 1)));
            }
            let delay = retry_after.map(|s| s.min(30) * 1000).unwrap_or_else(|| (500u64 << attempt).min(8000));
            tracing::warn!("embedding request failed, retrying in {delay} ms: {err:#}");
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            attempt += 1;
        }
    }
}

#[async_trait]
impl Embedder for OpenAiEmbedder {
    fn id(&self) -> &str {
        &self.id
    }
    fn dim(&self) -> usize {
        self.dim
    }
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        self.embed_while(texts, kind, &Always).await
    }
    async fn embed_while(&self, texts: &[String], _kind: EmbedKind, may: &dyn MaySend) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(self.batch) {
            let mut body = json!({ "model": self.model, "input": chunk });
            if self.request_dimensions {
                body["dimensions"] = json!(self.dim);
            }
            let body = self.call(&body, may).await?;
            let mut data: Vec<(usize, Vec<f32>)> = body["data"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("embedding response has no `data` array"))?
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let idx = d["index"].as_u64().map(|x| x as usize).unwrap_or(i);
                    let v = d["embedding"].as_array().map(|a| a.iter().filter_map(|x| x.as_f64()).map(|x| x as f32).collect()).unwrap_or_default();
                    (idx, v)
                })
                .collect();
            if data.len() != chunk.len() {
                anyhow::bail!("embedding endpoint returned {} vectors for {} texts", data.len(), chunk.len());
            }
            data.sort_by_key(|(i, _)| *i);
            for (_, v) in data {
                if v.len() != self.dim {
                    anyhow::bail!("model {} returned {} dimensions, config says {} (embedding.dim)", self.model, v.len(), self.dim);
                }
                out.push(v);
            }
        }
        Ok(out)
    }
}

/// How the files of a local model (`local:<repository>`, an embedder's or reranker's id) are
/// pinned, for `memhouse doctor`: `Ok` with the revision when every file the model has loaded
/// in this process has a checksum, `Err` when nothing pins them or some are unchecked. `None`
/// for a model that is not local.
pub fn pin_status(model_id: &str, revision: &Option<String>, sha256: &std::collections::BTreeMap<String, String>) -> Option<Result<String, String>> {
    let repo = model_id.strip_prefix("local:")?;
    #[cfg(feature = "local")]
    {
        Some(hub::Expect::of(repo, revision.as_deref(), sha256).describe_loaded(repo, &hub::loaded(repo)))
    }
    #[cfg(not(feature = "local"))]
    {
        let _ = (repo, revision, sha256);
        None
    }
}

pub fn build_embedder(cfg: &Config, show_progress: bool) -> anyhow::Result<Arc<dyn Embedder>> {
    match cfg.embedding.provider.as_str() {
        #[cfg(feature = "local")]
        "local" => Ok(Arc::new(local::LocalEmbedder::new(&cfg.embedding, show_progress)?)),
        "openai" | "ollama" | "openai-compatible" => Ok(Arc::new(OpenAiEmbedder::new(&cfg.embedding)?)),
        other => anyhow::bail!("unknown embedding provider '{other}' (use local or openai)"),
    }
}

pub fn build_reranker(cfg: &Config, show_progress: bool) -> anyhow::Result<Option<Arc<dyn Reranker>>> {
    if !cfg.rerank.enabled {
        return Ok(None);
    }
    #[cfg(feature = "local")]
    {
        Ok(Some(Arc::new(local::LocalReranker::new(&cfg.rerank, &cfg.embedding.cache_dir, show_progress)?)))
    }
    #[cfg(not(feature = "local"))]
    {
        let _ = show_progress;
        anyhow::bail!("reranking needs the `local` feature")
    }
}

pub use memhouse_core::types::LlmUsage;

pub struct Completion {
    pub text: String,
    pub usage: LlmUsage,
}

/// Whether the model may call a tool in a turn, or has to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCalls {
    No,
    May,
    Must,
}

impl ToolCalls {
    /// The `tool_choice` of both OpenAI APIs.
    fn as_str(self) -> &'static str {
        match self {
            ToolCalls::No => "none",
            ToolCalls::May => "auto",
            ToolCalls::Must => "required",
        }
    }
}

/// One turn of a conversation with tools: the assistant's message as the provider sent it (it goes
/// back unchanged in the next request), and what it cost.
pub struct Turn {
    pub message: serde_json::Value,
    pub usage: LlmUsage,
}

/// Minimal chat client (OpenAI-compatible chat completions or Anthropic messages).
#[derive(Clone)]
pub struct Llm {
    cfg: LlmConfig,
    key: Option<String>,
    http: reqwest::Client,
    /// USD per million (prompt, completion) tokens, used when the provider reports no cost.
    price: Option<(f64, f64)>,
    /// Holds the calls back while the account has no credit left.
    throttle: Arc<throttle::Throttle>,
}

impl Llm {
    pub fn new(cfg: &LlmConfig) -> anyhow::Result<Llm> {
        anyhow::ensure!(!cfg.is_subscription(), "provider {:?} is a personal subscription: only [enrich.llm] and [enrich.large_llm] can use one", cfg.provider);
        // Again here: a configuration built in code was not read from a file and checked there.
        cfg.check_priced()?;
        // The operator's own price for the model, when the configuration gives both parts.
        let price = cfg.input_usd_per_mtok.zip(cfg.output_usd_per_mtok);
        Ok(Llm {
            cfg: cfg.clone(),
            key: api_key(&cfg.api_key_env),
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(300)).redirect(reqwest::redirect::Policy::none()).build()?,
            price,
            throttle: Arc::new(throttle::Throttle::new(0)),
        })
    }

    /// A price from a table (the benchmark's): used where the configuration gives none.
    pub fn with_price(mut self, price: Option<(f64, f64)>) -> Llm {
        self.price = self.price.or(price);
        self
    }

    pub fn id(&self) -> String {
        format!("{}:{}", self.cfg.provider, self.cfg.model)
    }

    pub async fn complete(&self, system: &str, user: &str) -> anyhow::Result<String> {
        Ok(self.complete_with_usage(system, user).await?.text)
    }

    /// Like `complete`, plus token counts, cost and wall time. Tokens and cost cover every
    /// attempt that returned a response.
    pub async fn complete_with_usage(&self, system: &str, user: &str) -> anyhow::Result<Completion> {
        self.complete_while(system, user, &memhouse_core::traits::Always).await
    }

    async fn complete_while(&self, system: &str, user: &str, may: &dyn MaySend) -> anyhow::Result<Completion> {
        let start = std::time::Instant::now();
        let mut attempt = 0;
        loop {
            if attempt > 0 {
                may.check().await?;
            }
            attempt += 1;
            match self.complete_once(system, user).await {
                Ok(mut c) => {
                    c.usage.ms = start.elapsed().as_secs_f64() * 1000.0;
                    c.usage.attempts = attempt;
                    return Ok(c);
                }
                Err(e) if attempt < 5 && !e.is::<memhouse_core::traits::ModelUnavailable>() => {
                    tracing::warn!("llm call failed (attempt {attempt}): {e:#}");
                    tokio::time::sleep(std::time::Duration::from_millis(500 * 2u64.pow(attempt))).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One turn of a conversation in which the model may call `tools` (OpenAI-compatible
    /// endpoints only). With [`ToolCalls::No`] the tools stay declared, so the messages that used
    /// them are still valid, but the model has to answer. Retried like `complete_with_usage`.
    pub async fn converse(&self, messages: &[serde_json::Value], tools: &serde_json::Value, calls: ToolCalls) -> anyhow::Result<Turn> {
        anyhow::ensure!(self.cfg.provider != "anthropic", "tool calls need an OpenAI-compatible endpoint");
        let start = std::time::Instant::now();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let body = json!({
                "model": self.cfg.model, "max_tokens": self.cfg.max_tokens, "temperature": self.cfg.temperature,
                "messages": messages, "tools": tools, "tool_choice": calls.as_str(),
            });
            match self.send(body).await {
                Ok((v, mut usage)) => {
                    let message = v["choices"][0]["message"].clone();
                    anyhow::ensure!(message.is_object(), "the endpoint returned no message");
                    usage.ms = start.elapsed().as_secs_f64() * 1000.0;
                    usage.attempts = attempt;
                    return Ok(Turn { message, usage });
                }
                Err(e) if attempt < 5 && !e.is::<memhouse_core::traits::ModelUnavailable>() => {
                    tracing::warn!("llm call failed (attempt {attempt}): {e:#}");
                    tokio::time::sleep(std::time::Duration::from_millis(500 * 2u64.pow(attempt))).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn complete_once(&self, system: &str, user: &str) -> anyhow::Result<Completion> {
        let body = if self.cfg.provider == "anthropic" {
            json!({
                // No `temperature`: current Claude models refuse every value but their default.
                // An older one can still be given it in `extra`.
                "model": self.cfg.model, "max_tokens": self.cfg.max_tokens,
                "system": system, "messages": [{"role": "user", "content": user}]
            })
        } else {
            json!({
                "model": self.cfg.model, "max_tokens": self.cfg.max_tokens, "temperature": self.cfg.temperature,
                "messages": [{"role": "system", "content": system}, {"role": "user", "content": user}]
            })
        };
        let (v, usage) = self.send(body).await?;
        let text = if self.cfg.provider == "anthropic" {
            v["content"].as_array().map(|a| a.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("")).unwrap_or_default()
        } else {
            v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string()
        };
        Ok(Completion { text, usage })
    }

    /// One request: the provider's answer as JSON, and what it used.
    async fn send(&self, mut body: serde_json::Value) -> anyhow::Result<(serde_json::Value, LlmUsage)> {
        let base = self.cfg.base_url.trim_end_matches('/');
        let url = if self.cfg.provider == "anthropic" { format!("{base}/messages") } else { format!("{base}/chat/completions") };
        if let (Some(extra), Some(obj)) = (self.cfg.extra.as_ref().and_then(|e| e.as_object()), body.as_object_mut()) {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        if base.contains("openrouter.ai") {
            // Ask OpenRouter to report the exact charged cost in `usage.cost`.
            body["usage"] = json!({"include": true});
        }
        let mut req = self.http.post(&url).json(&body);
        if let Some(k) = &self.key {
            req = if self.cfg.provider == "anthropic" { req.header("x-api-key", k).header("anthropic-version", "2023-06-01") } else { req.bearer_auth(k) };
        }
        let resp = req.send().await.with_context(|| format!("calling {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            if self.cfg.provider == "anthropic" && out_of_credit(&body) {
                // Not the job's fault: the credits of a plan come back with its next month.
                return Err(self.throttle.pause("the Claude API account has no credit left (see Billing in the Claude Console)".into(), throttle::PAUSE));
            }
            return Err(provider_error(&url, status, &body));
        }
        let v: serde_json::Value = resp.json().await?;
        let u = &v["usage"];
        let tok = |a: &str, b: &str| u[a].as_u64().or_else(|| u[b].as_u64()).unwrap_or(0);
        let (prompt_tokens, completion_tokens) = (tok("prompt_tokens", "input_tokens"), tok("completion_tokens", "output_tokens"));
        let reported = u["cost"].as_f64();
        let cost_usd = reported.or_else(|| self.price.map(|(pi, po)| (prompt_tokens as f64 * pi + completion_tokens as f64 * po) / 1e6));
        let usage = LlmUsage { prompt_tokens, completion_tokens, cost_usd, cost_reported: reported.is_some(), ms: 0.0, attempts: 1 };
        Ok((v, usage))
    }
}

#[async_trait]
impl ChatModel for Llm {
    /// Provider, model and endpoint host: the endpoint is part of the extraction-cache key, so
    /// answers from a local mock or another provider never stand in for the real model.
    fn id(&self) -> String {
        let host = self.cfg.base_url.split("://").nth(1).unwrap_or(&self.cfg.base_url).split('/').next().unwrap_or("");
        format!("{}@{host}", Llm::id(self))
    }
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.chat_while(system, user, &memhouse_core::traits::Always).await
    }
    async fn chat_while(&self, system: &str, user: &str, may: &dyn MaySend) -> anyhow::Result<(String, LlmUsage)> {
        let c = self.complete_while(system, user, may).await?;
        Ok((c.text, c.usage))
    }
    /// The configured price and the token limit of the request as it is sent: what a tenant's
    /// budget reserves before a call (ECON-06). Without a limit there is no largest cost, and
    /// the call is reserved like one without a price.
    fn pricing(&self) -> Option<memhouse_core::economics::Pricing> {
        let ((input, output), max_output_tokens) = self.price.zip(self.cfg.answer_limit())?;
        let added_input_bytes = self.cfg.added_input_bytes().ok()?;
        Some(memhouse_core::economics::Pricing { input_usd_per_mtok: input, output_usd_per_mtok: output, max_output_tokens, added_input_bytes })
    }
    fn paused(&self) -> Option<std::time::Duration> {
        self.throttle.paused()
    }
}

/// Anthropic's answer when the credits are used up: a `billing_error`, or an
/// `invalid_request_error` that only its message tells apart.
fn out_of_credit(body: &str) -> bool {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    v["error"]["type"] == "billing_error" || v["error"]["message"].as_str().is_some_and(|m| m.to_lowercase().starts_with("your credit balance is too low"))
}

/// The enrichment LLM from config, priced from `price` when the provider reports no cost.
/// The write gate's chat model when `intake.classifier = "llm"` (TR-MS-01).
pub fn classifier_chat(cfg: &Config) -> anyhow::Result<Option<Arc<dyn ChatModel>>> {
    if cfg.intake.classifier != memhouse_core::config::ClassifierKind::Llm {
        return Ok(None);
    }
    Ok(Some(Arc::new(Llm::new(&cfg.intake.llm)?)))
}

/// The write gate's classifier from the configuration: `None` for the rules (the engine's
/// default), the model classifier for `llm`, the tiers for `tiered` (ECON-04).
pub fn build_classifier(cfg: &Config) -> anyhow::Result<Option<Arc<dyn memhouse_core::traits::Classifier>>> {
    use memhouse_core::config::ClassifierKind;
    Ok(match cfg.intake.classifier {
        ClassifierKind::Rules => None,
        ClassifierKind::Llm => Some(Arc::new(memhouse_core::classify::ChatClassifier { chat: Arc::new(Llm::new(&cfg.intake.llm)?) })),
        ClassifierKind::Tiered => {
            let small: Arc<dyn ChatModel> = Arc::new(Llm::new(&cfg.intake.llm)?);
            let large: Arc<dyn ChatModel> = Arc::new(Llm::new(&cfg.intake.large_llm)?);
            Some(Arc::new(memhouse_core::classify::TieredClassifier::new(&cfg.intake, Some(small), Some(large))))
        }
    })
}

fn enrich_model(all: &Config, cfg: &LlmConfig, key: &str, price: Option<(f64, f64)>) -> anyhow::Result<Arc<dyn ChatModel>> {
    if cfg.provider == memhouse_core::harness::CHATGPT {
        return Ok(Arc::new(chatgpt::ChatGpt::new(cfg).with_context(|| format!("[{key}]"))?));
    }
    if cfg.is_subscription() {
        return Ok(Arc::new(cli::CliChat::new(cfg).with_context(|| format!("[{key}]"))?.hiding(all.credential_env())));
    }
    Ok(Arc::new(Llm::new(cfg)?.with_price(price)))
}

pub fn enrich_chat(cfg: &Config, price: Option<(f64, f64)>) -> anyhow::Result<Option<Arc<dyn ChatModel>>> {
    if !cfg.enrich.enabled {
        return Ok(None);
    }
    Ok(Some(enrich_model(cfg, &cfg.enrich.llm, "enrich.llm", price)?))
}

/// The model that writes summaries of old episodic memory (`[consolidation] llm`). Built only
/// when consolidation is enabled: `enrich.enabled` decides about extraction alone.
pub fn consolidation_chat(cfg: &Config) -> anyhow::Result<Option<Arc<dyn ChatModel>>> {
    if !cfg.consolidation.enabled {
        return Ok(None);
    }
    anyhow::ensure!(
        !cfg.consolidation.llm.base_url.trim().is_empty(),
        "[consolidation] is enabled, and [consolidation.llm] does not say where the events are sent: set base_url, and api_key_env if the endpoint needs a key"
    );
    Ok(Some(Arc::new(Llm::new(&cfg.consolidation.llm)?)))
}

/// That the key named for the summaries' model is there. Asked where the job starts, not in
/// [`consolidation_chat`]: that runs for every command, and most of them never call the model.
pub fn consolidation_key(cfg: &Config) -> anyhow::Result<()> {
    let (on, env) = (cfg.consolidation.enabled, &cfg.consolidation.llm.api_key_env);
    if let Some(name) = env.as_deref().filter(|_| on && api_key(env).is_none()) {
        anyhow::bail!("[consolidation.llm] api_key_env names {name}, which is not set: set it, or remove api_key_env if the endpoint needs no key");
    }
    Ok(())
}

/// The large model of the last extraction tier, when `enrich.escalate` is on.
pub fn enrich_large_chat(cfg: &Config, price: Option<(f64, f64)>) -> anyhow::Result<Option<Arc<dyn ChatModel>>> {
    if !cfg.enrich.enabled || !cfg.enrich.escalate {
        return Ok(None);
    }
    Ok(Some(enrich_model(cfg, &cfg.enrich.large_llm, "enrich.large_llm", price)?))
}

#[cfg(all(test, feature = "local"))]
mod tests {
    use super::local::plan_batches;

    #[test]
    fn batches_respect_token_budget_and_cover_all() {
        let texts: Vec<String> = (0..100).map(|i| "x".repeat(40 * (i % 50) + 4)).collect();
        let b = plan_batches(&texts, 32, 512);
        let mut seen: Vec<usize> = b.iter().flatten().copied().collect();
        seen.sort();
        assert_eq!(seen, (0..100).collect::<Vec<_>>());
        for batch in &b {
            let max = batch.iter().map(|&i| (texts[i].len() / 4 + 2).min(512)).max().unwrap();
            assert!(batch.len() == 1 || max * batch.len() <= 8192);
            assert!(batch.len() <= 32);
        }
    }

    /// Every model MemHouse names resolves to a repository pinned in the binary, with a
    /// checksum for each file the loader asks for (threat T19).
    #[test]
    fn named_models_are_pinned_with_every_file_they_load() {
        use fastembed::{TextEmbedding, TextRerank};
        use memhouse_core::config::{EmbeddingConfig, RerankConfig};
        let pinned = |code: &str, model_file: &str, additional: &[String]| {
            let pin = super::hub::pin_for(code).unwrap_or_else(|| panic!("{code} is not pinned"));
            for f in std::iter::once(model_file).chain(additional.iter().map(String::as_str)) {
                assert!(pin.files.iter().any(|(name, _)| *name == f), "{code}: no checksum for {f}");
            }
        };
        let default = EmbeddingConfig::default().model;
        for name in [default.as_str(), "bge-small-en-v1.5-onnx-Q", "all-MiniLM-L6-v2-onnx", "multilingual-e5-small"] {
            let (model, _, code) = super::local::resolve_embedding(name).unwrap();
            let info = TextEmbedding::get_model_info(&model).unwrap();
            pinned(&code, &info.model_file, &info.additional_files);
        }
        let rerankers = TextRerank::list_supported_models();
        let default = RerankConfig::default().model;
        for name in [default.as_str(), "bge-reranker-base"] {
            let m =
                rerankers.iter().find(|m| m.model_code.to_ascii_lowercase().ends_with(&format!("/{}", name.to_ascii_lowercase()))).unwrap_or_else(|| panic!("no reranker {name}"));
            pinned(&m.model_code, &m.model_file, &m.additional_files);
        }
        assert_eq!(super::hub::PINS.len(), 6, "a pin was added or removed: name its model above");
        assert!(super::pin_status("local:Xenova/bge-small-en-v1.5", &None, &Default::default()).unwrap().is_ok());
        assert!(super::pin_status("local:org/unknown", &None, &Default::default()).unwrap().is_err());
        assert!(super::pin_status("openai:text-embedding-3-small", &None, &Default::default()).is_none());
    }

    /// Downloads the default embedder and reranker into an empty cache (network, ~180 MB), and
    /// checks the vectors equal those from the cache under `MEMHOUSE_HOME`. Run with `--ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn fresh_download_matches_the_existing_cache() {
        use memhouse_core::config::{EmbeddingConfig, RerankConfig};
        use memhouse_core::{EmbedKind, Embedder, Reranker};
        let fresh = std::env::temp_dir().join(format!("mh-fresh-models-{}", std::process::id()));
        let texts = vec!["Alice moved to Lisbon in 2021.".to_string(), "The invoice is due on Friday.".to_string()];
        let cfg = EmbeddingConfig { cache_dir: Some(fresh.clone()), sessions: 1, ..Default::default() };
        let new = super::local::LocalEmbedder::new(&cfg, true).unwrap().embed(&texts, EmbedKind::Passage).await.unwrap();
        assert_eq!(new[0].len(), 384);
        let rr = RerankConfig { enabled: true, ..Default::default() };
        let scores = super::local::LocalReranker::new(&rr, &Some(fresh.clone()), true).unwrap().rerank("where does Alice live", &texts).await.unwrap();
        assert!(scores[0] > scores[1], "{scores:?}");
        let old_cfg = EmbeddingConfig { sessions: 1, ..Default::default() };
        if memhouse_core::config::home_dir().join("models").exists() {
            let old = super::local::LocalEmbedder::new(&old_cfg, false).unwrap().embed(&texts, EmbedKind::Passage).await.unwrap();
            assert_eq!(old, new);
        }
        let _ = std::fs::remove_dir_all(fresh);
    }
}

/// A provider's error response, reduced to its status and its machine-readable `type` and `code`.
/// The free-text message is left out: providers quote the request in it (memory content, a query)
/// or part of the API key, and errors reach the logs (threat model T13).
fn provider_error(what: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let e = if v["error"].is_object() { &v["error"] } else { &v };
    let tags: Vec<String> = ["type", "code"]
        .iter()
        .filter_map(|k| match &e[k] {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c)))
        .collect();
    if tags.is_empty() {
        anyhow::anyhow!("{what} returned {status}")
    } else {
        anyhow::anyhow!("{what} returned {status} ({})", tags.join(", "))
    }
}

#[cfg(test)]
mod api_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn a_key_named_for_the_summaries_model_must_be_set() {
        let mut c = Config::default();
        c.consolidation.llm.api_key_env = Some("MEMHOUSE_TEST_NEVER_SET".into());
        consolidation_key(&c).expect("the job is off");
        c.consolidation.enabled = true;
        let e = consolidation_key(&c).unwrap_err().to_string();
        assert!(e.contains("MEMHOUSE_TEST_NEVER_SET"), "{e}");
        c.consolidation.llm.api_key_env = None;
        consolidation_key(&c).expect("an endpoint without a key");
    }

    /// A local HTTP endpoint that answers each request with the next scripted (status, body)
    /// and records the requests it saw.
    async fn scripted(replies: Vec<(u16, String)>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for (status, body) in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let len =
                            text[..head_end].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                        if buf.len() >= head_end + 4 + len {
                            log.lock().unwrap().push(text);
                            break;
                        }
                    }
                }
                // A redirect leads back here, so that following it would be seen.
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nlocation: /v1/moved\r\nretry-after: 0\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    fn cfg(url: &str, dim: usize) -> EmbeddingConfig {
        EmbeddingConfig { provider: "openai".into(), model: "test-embed".into(), dim, base_url: Some(url.into()), ..Default::default() }
    }

    fn texts(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("text {i}")).collect()
    }

    #[tokio::test]
    async fn orders_by_index_sends_dimensions_and_key() {
        let body = json!({"data": [{"index": 1, "embedding": [0.0, 1.0]}, {"index": 0, "embedding": [1.0, 0.0]}]}).to_string();
        let (url, seen) = scripted(vec![(200, body)]).await;
        let mut c = cfg(&url, 2);
        c.request_dimensions = true;
        c.batch_size = 8;
        let mut e = OpenAiEmbedder::new(&c).unwrap();
        e.key = Some("sk-test".into());
        assert_eq!(e.id(), "openai:test-embed?dimensions=2");
        let v = e.embed(&texts(2), EmbedKind::Passage).await.unwrap();
        assert_eq!(v, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        let req = seen.lock().unwrap()[0].clone();
        assert!(req.starts_with("POST /v1/embeddings"));
        assert!(req.to_ascii_lowercase().contains("authorization: bearer sk-test"));
        assert!(req.contains("\"dimensions\":2"));
    }

    #[tokio::test]
    async fn retries_rate_limits_and_server_errors() {
        let ok = json!({"data": [{"index": 0, "embedding": [0.5, 0.5]}]}).to_string();
        let (url, seen) = scripted(vec![(429, "{}".into()), (503, "{}".into()), (200, ok)]).await;
        let e = OpenAiEmbedder::new(&cfg(&url, 2)).unwrap();
        assert_eq!(e.id(), "openai:test-embed");
        let v = e.embed(&texts(1), EmbedKind::Query).await.unwrap();
        assert_eq!(v, vec![vec![0.5, 0.5]]);
        assert_eq!(seen.lock().unwrap().len(), 3);
        assert!(!seen.lock().unwrap()[0].contains("dimensions"));
    }

    /// Says yes so many times, then no: what the texts were taken from is erased meanwhile.
    struct Erased(std::sync::atomic::AtomicI32);

    #[async_trait]
    impl MaySend for Erased {
        async fn check(&self) -> anyhow::Result<()> {
            anyhow::ensure!(self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) > 0, "erased");
            Ok(())
        }
    }

    /// Neither the next batch nor a request sent again leaves once the texts are erased.
    #[tokio::test]
    async fn asks_before_every_request() {
        let ok = || (200, json!({"data": [{"index": 0, "embedding": [0.5, 0.5]}]}).to_string());
        for (first, batches) in [(ok(), 2), ((503, "{}".into()), 1)] {
            let (url, seen) = scripted(vec![first, ok()]).await;
            let mut c = cfg(&url, 2);
            c.batch_size = 1;
            let e = OpenAiEmbedder::new(&c).unwrap();
            let err = e.embed_while(&texts(batches), EmbedKind::Passage, &Erased(1.into())).await.unwrap_err();
            assert_eq!((err.to_string().as_str(), seen.lock().unwrap().len()), ("erased", 1));
        }
        // The same for a chat model that is asked again after a failure.
        let (url, seen) = scripted(vec![(503, "{}".into()), ok()]).await;
        let c = LlmConfig { provider: "anthropic".into(), base_url: url, model: "claude-haiku-5-5".into(), ..Default::default() };
        let err = Llm::new(&c).unwrap().chat_while("s", "u", &Erased(0.into())).await.unwrap_err();
        assert_eq!((err.to_string().as_str(), seen.lock().unwrap().len()), ("erased", 1));
    }

    /// The texts are not sent on to where a redirect points.
    #[tokio::test]
    async fn follows_no_redirect() {
        let ok = json!({"data": [{"index": 0, "embedding": [0.5, 0.5]}]}).to_string();
        let (url, seen) = scripted(vec![(307, "{}".into()), (200, ok)]).await;
        let err = OpenAiEmbedder::new(&cfg(&url, 2)).unwrap().embed(&texts(1), EmbedKind::Passage).await.unwrap_err();
        assert!(format!("{err:#}").contains("307"), "{err:#}");
        assert_eq!(seen.lock().unwrap().len(), 1);

        let ok = json!({"content": [{"type": "text", "text": "{}"}]}).to_string();
        let (url, seen) = scripted(vec![(307, "{}".into()), (200, ok)]).await;
        let c = LlmConfig { provider: "anthropic".into(), base_url: url, model: "claude-haiku-5-5".into(), ..Default::default() };
        // Tried again, as after any failure, and only at the configured address.
        Llm::new(&c).unwrap().chat("s", "u").await.unwrap();
        assert!(seen.lock().unwrap().iter().all(|r| r.starts_with("POST /v1/messages")));
    }

    #[tokio::test]
    async fn gives_up_on_client_errors_and_wrong_shapes() {
        let (url, seen) = scripted(vec![(401, r#"{"error":"bad key"}"#.into())]).await;
        let err = OpenAiEmbedder::new(&cfg(&url, 2)).unwrap().embed(&texts(1), EmbedKind::Query).await.unwrap_err();
        assert!(format!("{err:#}").contains("401"), "{err:#}");
        assert_eq!(seen.lock().unwrap().len(), 1, "a 401 is not retried");

        let wrong_dim = json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}).to_string();
        let (url, _) = scripted(vec![(200, wrong_dim)]).await;
        let err = OpenAiEmbedder::new(&cfg(&url, 2)).unwrap().embed(&texts(1), EmbedKind::Query).await.unwrap_err();
        assert!(err.to_string().contains("3 dimensions"), "{err}");

        let short = json!({"data": [{"index": 0, "embedding": [1.0, 0.0]}]}).to_string();
        let (url, _) = scripted(vec![(200, short)]).await;
        let mut c = cfg(&url, 2);
        c.batch_size = 8;
        let err = OpenAiEmbedder::new(&c).unwrap().embed(&texts(2), EmbedKind::Query).await.unwrap_err();
        assert!(err.to_string().contains("1 vectors for 2 texts"), "{err}");
    }

    #[tokio::test]
    async fn provider_errors_keep_the_status_and_code_not_the_message() {
        // OpenAI-style errors quote the input and part of the key in `message`.
        let echo = json!({"error": {"message": "Invalid input 'secret memory text' for key sk-abc...xyz", "type": "invalid_request_error", "code": "context_length_exceeded"}})
            .to_string();
        let (url, _) = scripted(vec![(400, echo)]).await;
        let err = format!("{:#}", OpenAiEmbedder::new(&cfg(&url, 2)).unwrap().embed(&texts(1), EmbedKind::Query).await.unwrap_err());
        assert!(err.contains("400") && err.contains("invalid_request_error, context_length_exceeded"), "{err}");
        assert!(!err.contains("secret memory text") && !err.contains("sk-abc"), "{err}");
        // Anthropic's shape, a plain-text body, and a code that is itself free text.
        let s = reqwest::StatusCode::BAD_REQUEST;
        let anthropic = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt: secret"}}).to_string();
        assert_eq!(provider_error("x", s, &anthropic).to_string(), "x returned 400 Bad Request (invalid_request_error)");
        assert_eq!(provider_error("x", s, "upstream said: secret").to_string(), "x returned 400 Bad Request");
        assert_eq!(provider_error("x", s, r#"{"error": {"code": "bad input: secret"}}"#).to_string(), "x returned 400 Bad Request");
    }

    /// Claude: no `temperature`, which current models refuse; and a plan's used-up API credits
    /// pause the queue instead of failing its jobs.
    #[tokio::test]
    async fn claude_is_called_as_its_api_takes_it_and_waits_for_credit() {
        let ok = json!({"content": [{"type": "text", "text": "{}"}], "usage": {"input_tokens": 5, "output_tokens": 2}}).to_string();
        let broke = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing"}});
        let (url, seen) = scripted(vec![(200, ok), (400, broke.to_string())]).await;
        let c = LlmConfig {
            provider: "anthropic".into(),
            base_url: url,
            model: "claude-haiku-5-5".into(),
            extra: Some(json!({"thinking": {"type": "disabled"}})),
            ..Default::default()
        };
        let llm = Llm::new(&c).unwrap();
        let (text, usage) = llm.chat("s", "u").await.unwrap();
        assert_eq!((text.as_str(), usage.prompt_tokens), ("{}", 5));
        assert!(!seen.lock().unwrap()[0].contains("temperature") && seen.lock().unwrap()[0].contains("\"thinking\""));
        assert!(llm.paused().is_none());
        assert!(llm.chat("s", "u").await.unwrap_err().is::<memhouse_core::traits::ModelUnavailable>());
        assert!(llm.paused().is_some());
        assert_eq!(seen.lock().unwrap().len(), 2, "it is not retried");
    }

    #[test]
    fn a_reservation_uses_the_limit_of_the_request_as_it_is_sent() {
        let limit = |extra: serde_json::Value| LlmConfig { max_tokens: 60, extra: Some(extra), ..Default::default() }.answer_limit();
        assert_eq!(LlmConfig { max_tokens: 60, ..Default::default() }.answer_limit(), Some(60));
        assert_eq!(limit(json!({ "reasoning": { "enabled": false } })), Some(60));
        assert_eq!(limit(json!({ "max_tokens": 3000 })), Some(3000));
        assert_eq!(limit(json!({ "max_completion_tokens": 3000 })), Some(3000));
        assert_eq!(limit(json!({ "max_tokens": null, "max_completion_tokens": 40 })), Some(40));
        assert_eq!(limit(json!({ "max_tokens": 100, "n": 3 })), Some(300));
        // No limit in the request: no largest cost. With prices of the operator's own that is
        // refused; with one from a table the call is reserved like an unpriced one.
        assert_eq!(limit(json!({ "max_tokens": null })), None);
        let cfg = LlmConfig { extra: Some(json!({ "max_tokens": null })), ..Default::default() };
        assert!(ChatModel::pricing(&Llm::new(&cfg).unwrap().with_price(Some((1.0, 2.0)))).is_none());
        let cfg = LlmConfig { input_usd_per_mtok: Some(1.0), output_usd_per_mtok: Some(2.0), ..cfg };
        assert!(Llm::new(&cfg).err().unwrap().to_string().contains("token limit"));
        // What `extra` adds to the request is part of its input; a prompt it replaces is unknown.
        let priced = LlmConfig { input_usd_per_mtok: Some(1.0), output_usd_per_mtok: Some(2.0), ..Default::default() };
        let with = |extra: serde_json::Value| ChatModel::pricing(&Llm::new(&LlmConfig { extra: Some(extra), ..priced.clone() }).unwrap());
        let schema = json!({ "response_format": { "type": "json_schema", "json_schema": { "name": "facts", "schema": { "type": "object" } } } });
        assert_eq!(with(schema.clone()).unwrap().added_input_bytes as usize, schema.to_string().len());
        assert!(Llm::new(&LlmConfig { extra: Some(json!({ "messages": [] })), ..priced }).is_err());
    }

    #[test]
    fn a_named_but_unset_key_variable_fails_early() {
        let mut c = cfg("http://127.0.0.1:9/v1", 2);
        c.api_key_env = Some("MEMHOUSE_TEST_UNSET_EMBEDDING_KEY".into());
        let err = OpenAiEmbedder::new(&c).err().unwrap();
        assert!(err.to_string().contains("MEMHOUSE_TEST_UNSET_EMBEDDING_KEY"), "{err}");
    }
}
