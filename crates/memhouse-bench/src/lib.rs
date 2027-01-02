// SPDX-License-Identifier: Apache-2.0
//! `memhouse bench`: the validation tool shipped with MemHouse. Runs public long-term memory
//! benchmarks (LongMemEval, LoCoMo) and the governance/safety gates against a real engine, and
//! writes reproducible reports.

mod agent;
mod api_checks;
pub mod baselines;
mod code_checks;
mod conformance_checks;
mod console_checks;
mod consolidation_checks;
pub mod datasets;
mod economics_checks;
mod embedded_checks;
mod eval_checks;
mod evidence;
mod footprint;
mod gov2_checks;
mod gov2_ops_checks;
pub mod governance;
pub mod guard;
mod identity_checks;
mod intake_checks;
mod lang_checks;
pub mod metrics;
mod migrate_checks;
mod migration_bench;
mod pack_checks;
mod policy_checks;
mod provider_checks;
mod quality_checks;
mod reader;
mod rebac_checks;
mod reembed_checks;
pub mod report;
pub mod runner;
mod schema_checks;
mod scratch;
pub mod starter;
pub mod suites;
mod support_checks;
pub mod synth;
mod telemetry_checks;
mod template_checks;
mod term_checks;
mod tier_checks;
mod type_checks;

use anyhow::Context;
use clap::{Args, Subcommand};
use memhouse_core::config::LlmConfig;
use memhouse_core::types::RetrievalMode;
use memhouse_core::Config;
use std::io::Write;
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub enum BenchCmd {
    /// List available datasets and suites
    List,
    /// Download a public dataset into ~/.memhouse/bench-data
    Download {
        /// longmemeval-s, longmemeval-m, longmemeval-oracle, locomo
        dataset: String,
        #[arg(long)]
        force: bool,
    },
    /// Run a benchmark dataset, the governance suite or an evaluation suite file
    Run(Box<RunArgs>),
    /// Measure the Lite profile's footprint and latency (PROF-06, PROF-07) on a fresh SQLite file
    Footprint {
        /// Memories to load
        #[arg(long, default_value_t = 100_000)]
        memories: usize,
        /// Memories per subject
        #[arg(long, default_value_t = 10_000)]
        per_subject: usize,
        /// Write the report here as well as printing it
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Migrate a synthetic Lite store to a scratch Postgres database and time it (TR-MIG-01, PROF-03); on demand only
    Migrate {
        /// Records to load and migrate
        #[arg(long, default_value_t = 1_000_000)]
        records: usize,
        /// Records per subject
        #[arg(long, default_value_t = 1_000)]
        per_subject: usize,
        /// Migrate to another SQLite file instead of Postgres
        #[arg(long)]
        to_sqlite: bool,
        /// Migrate this existing Lite file instead of loading a synthetic one (it is only read)
        #[arg(long)]
        source: Option<std::path::PathBuf>,
        /// Keep the loaded synthetic file here for later runs with --source
        #[arg(long)]
        keep: Option<std::path::PathBuf>,
        /// Write the report here as well as printing it
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Generate a synthetic evaluation suite with ground truth at checkpoints
    Synth {
        /// personal, support, coding, sales or success
        #[arg(long, default_value = "personal")]
        profile: String,
        #[arg(long, default_value_t = 7)]
        seed: u64,
        /// Number of conversations (500 is the reference size)
        #[arg(long, default_value_t = 500)]
        conversations: usize,
        /// The suite's name (default: synth-<profile>-<seed>-<conversations>)
        #[arg(long)]
        name: Option<String>,
        /// Write the suite here as YAML (default: standard output)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// The starter suites the support, sales and success template packages ship: print one,
    /// or write or check the packaged files (generated conversations plus the template's cases)
    Starter {
        /// support, sales or success (default with --write or --check: all three)
        #[arg(long)]
        template: Option<String>,
        /// Write `<packages>/<template>/suites/starter.yaml`
        #[arg(long)]
        write: bool,
        /// Exit with an error if a packaged file is not what --write would write
        #[arg(long)]
        check: bool,
        /// The directory of the built-in template packages
        #[arg(long, default_value = "crates/memhouse-core/templates")]
        packages: PathBuf,
    },
    /// Regression guard: run the benchmark tiers and compare them with bench/baselines.json
    Guard(guard::GuardArgs),
    /// Rebuild report.md for a results directory, or compare several runs
    Report {
        /// One or more results directories (bench-results/<run>)
        dirs: Vec<PathBuf>,
    },
}

#[derive(Args, Debug, Clone)]
pub struct RunArgs {
    /// Dataset to run (see `memhouse bench list`)
    #[arg(long)]
    pub dataset: Option<String>,
    /// Suite to run: `governance`, or an evaluation suite file or folder (YAML; see docs/evaluation.md)
    #[arg(long)]
    pub suite: Option<String>,
    /// Replay under this built-in template's policy (support, sales, success) instead of the
    /// default policy. Without --suite, the suites the template's package ships are replayed
    /// (its starter suite); with --suite, that file or folder
    #[arg(long)]
    pub template: Option<String>,
    /// Evaluation suites: replay this many times and report how many records ended the same (QUAL-10)
    #[arg(long, default_value_t = 1)]
    pub repeat: usize,
    /// Maximum number of conversations
    #[arg(long)]
    pub limit: Option<usize>,
    /// Take every n-th conversation (e.g. --stride 10 = a 50-question stratified sample of LongMemEval)
    #[arg(long, default_value_t = 1)]
    pub stride: usize,
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    /// Only abstention questions (LongMemEval `_abs`)
    #[arg(long)]
    pub abstention_only: bool,
    /// Only these question types (comma separated)
    #[arg(long)]
    pub types: Option<String>,
    /// Only the questions with these ids (LongMemEval, comma separated), to look into them: a
    /// share of right answers among chosen questions says nothing about the dataset
    #[arg(long, conflicts_with = "limit")]
    pub questions: Option<String>,
    /// hybrid, dense or keyword
    #[arg(long, default_value = "hybrid")]
    pub mode: String,
    /// Use the cross-encoder reranker
    #[arg(long)]
    pub rerank: bool,
    /// Reranker model (local)
    #[arg(long)]
    pub rerank_model: Option<String>,
    /// `[rerank] timeout_ms` for this run: what the reranking step of a recall may take (0 waits as long as it takes).
    /// A recall that passes it comes back without reranking, and the run is refused unless --allow-degraded
    #[arg(long)]
    pub rerank_timeout_ms: Option<u64>,
    /// Local embedding model for this run (a separate benchmark database is used per model)
    #[arg(long)]
    pub embedding_model: Option<String>,
    #[arg(long, default_value_t = 4)]
    pub concurrency: usize,
    /// Keep benchmark memories after the run
    #[arg(long)]
    pub keep: bool,
    /// Score degraded recalls as they came back: empty ones (deadline passed, or retrieval failed) as misses, and with --rerank those returned without reranking.
    /// Without it a run that has any is counted, reported and refused: it exits non-zero and holds no quality values
    #[arg(long)]
    pub allow_degraded: bool,
    /// Results directory (default ./bench-results)
    #[arg(long)]
    pub out: Option<PathBuf>,
    #[arg(long)]
    pub label: Option<String>,
    /// Use this database instead of the automatic benchmark database
    #[arg(long)]
    pub database_url: Option<String>,
    /// Also generate answers and judge them with an LLM (needs an OpenAI-compatible or Anthropic endpoint)
    #[arg(long)]
    pub qa: bool,
    /// openai (OpenAI-compatible: OpenAI, Ollama, vLLM, LM Studio, OpenRouter), anthropic, or
    /// chatgpt: your own ChatGPT plan, signed in with `memhouse enrich use chatgpt`. A run on a
    /// plan has other models than the published results: compare it only with runs like it
    #[arg(long, default_value = "openai")]
    pub llm_provider: String,
    #[arg(long)]
    pub llm_base_url: Option<String>,
    #[arg(long, default_value = "gpt-4o-mini")]
    pub answer_model: String,
    /// Judge model (LongMemEval's protocol uses GPT-4o)
    #[arg(long, default_value = "gpt-4o")]
    pub judge_model: String,
    /// Environment variable holding the LLM API key
    #[arg(long, default_value = "OPENAI_API_KEY")]
    pub llm_key_env: String,
    /// Calls an hour for each model on a ChatGPT plan, so a run leaves you some of your plan's
    /// limits (0 = no cap). Default: 300 for answers and judgements; for extraction
    /// `[enrich.llm.subscription] max_calls_per_hour`, which then also holds for answers of the
    /// same model
    #[arg(long)]
    pub plan_calls_per_hour: Option<usize>,
    /// Answer-model price in USD per million tokens, "prompt,completion" (used when the provider
    /// reports no cost; OpenRouter reports it)
    #[arg(long)]
    pub answer_price: Option<String>,
    /// Judge-model price in USD per million tokens, "prompt,completion"
    #[arg(long)]
    pub judge_price: Option<String>,
    /// Stop the QA run once LLM spend passes this many USD
    #[arg(long)]
    pub max_cost_usd: Option<f64>,
    /// Extract facts with a small LLM in the background (async pipeline) before asking questions
    #[arg(long)]
    pub enrich: bool,
    #[arg(long, default_value = "qwen/qwen3.7-flash")]
    pub enrich_model: String,
    /// openai, or chatgpt: extract on your own ChatGPT plan, like `--llm-provider chatgpt`. Give a
    /// model of the plan with `--enrich-model`; `--plan-calls-per-hour` holds it back too. The
    /// answers are kept, so a run started again asks only for what is missing. One session
    /// at a time. A run extracts its own sessions only, also when another run shares its database.
    /// Default: what `[enrich.llm]` says
    #[arg(long, value_parser = ["openai", "chatgpt"])]
    pub enrich_provider: Option<String>,
    /// What one extraction call reads: rounds:<n> of one session (rounds:1 is what an agent's hook
    /// sends after a turn), or tokens:<n> of consecutive rounds, across sessions.
    /// Default: one ingested session
    #[arg(long, requires = "enrich")]
    pub enrich_chunk: Option<runner::Chunk>,
    /// Tokens an extraction may answer with (default: `[enrich.llm] max_tokens`): a larger chunk
    /// holds more facts, and an answer cut at the limit loses the last ones
    #[arg(long, requires = "enrich")]
    pub enrich_max_tokens: Option<u32>,
    #[arg(long, default_value_t = 8)]
    pub enrich_workers: usize,
    /// Stop enrichment LLM calls once they have cost this much (USD)
    #[arg(long, default_value_t = 2.0)]
    pub enrich_max_cost_usd: f64,
    /// Enrichment-model price in USD per million tokens, "prompt,completion"
    #[arg(long)]
    pub enrich_price: Option<String>,
    /// Extract again with this larger model when a session's extraction confidence is below
    /// `--enrich-escalate-below` (tiered extraction; at most 30% of the sessions)
    #[arg(long)]
    pub enrich_large_model: Option<String>,
    #[arg(long, default_value_t = 0.6)]
    pub enrich_escalate_below: f32,
    /// Ask every question twice: as usual, and again once old rounds have summaries
    /// (`[consolidation]`, with every round counted as old), and report both side by side
    #[arg(long)]
    pub consolidate: bool,
    /// The model that writes the summaries; its spend counts against --max-cost-usd
    #[arg(long, default_value = "qwen/qwen3.7-flash")]
    pub consolidate_model: String,
    /// Summary-model price in USD per million tokens, "prompt,completion" ("0,0" for a model that
    /// costs nothing). With --max-cost-usd a price has to be known: this one, or the
    /// configured one of the same model
    #[arg(long)]
    pub consolidate_price: Option<String>,
    /// With --qa: build each question's answer prompt and write it to prompts.jsonl in the run
    /// directory, without calling the answer or judge model (free; to see what a reader is given)
    #[arg(long)]
    pub qa_dry_run: bool,
    /// Answer prompt version (1 = short direct answer, 2 = guidance per question type, 3 = the
    /// `context` block of a recall with the recommended answer instructions, as callers get them)
    #[arg(long, default_value_t = 2)]
    pub answer_prompt: u8,
    /// Turns in which the answer model may search again with the MCP `recall` tool before it
    /// answers, as an agent does (0 = one recall, one answer). Needs --answer-prompt 3
    #[arg(long, default_value_t = 0)]
    pub answer_steps: usize,
    /// With --answer-steps: the answer model has to search at least once, whatever the question
    #[arg(long)]
    pub search_first: bool,
    /// With --answer-prompt 3: answer instructions on trial, from this file, instead of the ones
    /// the product ships. They also say how the answer is written (a last line "Answer: ...")
    #[arg(long)]
    pub answer_instructions: Option<std::path::PathBuf>,
    /// `[memory] context_whole_rounds` for this run: with --answer-prompt 3, how many of the
    /// best-ranked excerpts the answer model is given whole (0 = all)
    #[arg(long)]
    pub context_whole_rounds: Option<usize>,
    /// Derived facts given to the answer model, besides --answer-k rounds
    #[arg(long, default_value_t = 50)]
    pub answer_facts: usize,
    /// For the questions that ask for a count or a list, compare the ways to add excerpts to the
    /// --answer-k best-ranked ones: the share of the labelled evidence messages each brings
    /// within the same extra tokens (free; no model is called)
    #[arg(long)]
    pub evidence: bool,
    /// Memories given to the answer model
    #[arg(long, default_value_t = 10)]
    pub answer_k: usize,
    /// Fused candidates per retriever
    #[arg(long)]
    pub candidates: Option<usize>,
    #[arg(long)]
    pub keyword_weight: Option<f32>,
    #[arg(long)]
    pub vector_weight: Option<f32>,
    /// Turn off query analysis (time-window and sub-query probes), for ablations
    #[arg(long)]
    pub no_analysis: bool,
    #[arg(long)]
    pub window_weight: Option<f32>,
    /// Weight of the probe over facts about a category the question names (`memory.category_weight`)
    #[arg(long)]
    pub category_weight: Option<f32>,
    /// Extra weight for the top N hits of the time-window probe: --window-top N --window-top-weight W
    #[arg(long)]
    pub window_top: Option<usize>,
    #[arg(long)]
    pub window_top_weight: Option<f32>,
    #[arg(long)]
    pub subquery_weight: Option<f32>,
}

fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect::<String>().trim_matches('_').to_string()
}

/// The name of an embedding configuration's benchmark database. A local model is known by its
/// name. One behind an endpoint is not: another deployment may answer to the same name, and the
/// database keeps the vectors of texts it has seen, so everything that says which vectors these
/// are goes into the name as a digest. A long name gets one too, instead of its end: Postgres
/// cuts a name at 63 bytes, and the governance suite appends the names of its scratch databases.
fn bench_name(e: &memhouse_core::config::EmbeddingConfig) -> String {
    const LONGEST: usize = 45;
    let name = format!("memhouse_bench_{}", slug(&format!("{}_{}", e.provider, e.model)));
    if e.provider == "local" && name.len() <= LONGEST {
        return name;
    }
    let identity = format!("{:?}", (&e.provider, &e.model, &e.base_url, e.dim, &e.passage_prefix));
    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(identity.as_bytes()));
    format!("{}_{}", name[..name.len().min(LONGEST - 9)].trim_end_matches('_'), &digest[..8])
}

fn on_plan(llm: &LlmConfig) -> bool {
    llm.provider == memhouse_core::harness::CHATGPT
}

/// `--enrich-provider`: the configured extraction model with another provider keeps nothing that
/// was meant for the one before.
fn choose_enrich_provider(llm: &mut LlmConfig, provider: &str) {
    if llm.provider == provider && provider != memhouse_core::harness::CHATGPT {
        return;
    }
    llm.provider = provider.to_string();
    // The default body addition is OpenRouter's, and the plan's route refuses a field it does not know.
    llm.extra = if on_plan(llm) { None } else { memhouse_core::config::EnrichConfig::default().llm.extra };
}

/// Extraction on the plan, and nowhere else: a configured large tier would send sessions the small
/// model is unsure of to its API. The configured hourly cap stands unless the run names another.
fn extract_on_plan_alone(enrich: &mut memhouse_core::config::EnrichConfig, calls_per_hour: Option<usize>) {
    if enrich.escalate {
        eprintln!("The run extracts on the ChatGPT plan alone: [enrich] escalate is off for it");
        enrich.escalate = false;
    }
    if let Some(n) = calls_per_hour {
        enrich.llm.subscription.max_calls_per_hour = n;
    }
}

/// Create (if needed) a dedicated benchmark database next to the user's one, so benchmark data
/// never mixes with real memories and each embedding model gets its own schema dimension. On
/// the Lite profile it is another SQLite file, created when it is first opened.
async fn bench_database(base_url: &str, db: &str) -> anyhow::Result<String> {
    // Lite: a file of its own beside the user's database, in the same private directory.
    if let Some(path) = memhouse_server::sqlite_path(base_url) {
        let bench = path.with_file_name(format!("{db}.db"));
        // The configured file may carry the benchmark's own name: a run must never write into it.
        anyhow::ensure!(bench != path, "the benchmark database would be the configured database itself ({}); name another file with --database-url", path.display());
        return Ok(format!("sqlite:{}", bench.display()));
    }
    let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1).connect(base_url).await?;
    let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = '{db}')"))).fetch_one(&pool).await?;
    if !exists {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{db}\"")))
            .execute(&pool)
            .await
            .with_context(|| format!("creating benchmark database {db} (or pass --database-url)"))?;
    }
    let (head, _) = base_url.rsplit_once('/').ok_or_else(|| anyhow::anyhow!("unexpected database url"))?;
    let tail = base_url.rsplit_once('/').map(|(_, t)| t).unwrap_or("");
    let query = tail.split_once('?').map(|(_, q)| format!("?{q}")).unwrap_or_default();
    Ok(format!("{head}/{db}{query}"))
}

fn host_info() -> String {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    format!("{} {} · {} CPU threads · embeddings on CPU", std::env::consts::OS, std::env::consts::ARCH, cpus)
}

pub async fn main(cmd: BenchCmd, cfg: Config) -> anyhow::Result<()> {
    match cmd {
        BenchCmd::List => {
            println!("Datasets (memhouse bench download <name>; memhouse bench run --dataset <name>):");
            for d in datasets::DATASETS {
                let have = if datasets::data_dir().join(d.file).exists() { "downloaded" } else { d.size };
                println!("  {:<20} {}  [{}]", d.name, d.title, have);
            }
            println!("\nSuites (memhouse bench run --suite <name>):");
            println!(
                "  {:<20} deterministic governance and safety gates: injection, PII, isolation, deletion, supersession, validity, audit, recall scope and exactness",
                "governance"
            );
            Ok(())
        }
        BenchCmd::Download { dataset, force } => {
            datasets::download(&dataset, force).await?;
            Ok(())
        }
        BenchCmd::Report { dirs } => {
            let mut runs = vec![];
            for d in &dirs {
                let s: report::Summary = serde_json::from_str(&std::fs::read_to_string(d.join("summary.json")).with_context(|| format!("reading {}/summary.json", d.display()))?)?;
                std::fs::write(d.join("report.md"), report::markdown(&s))?;
                runs.push(s);
            }
            if runs.len() == 1 {
                println!("{}", report::markdown(&runs[0]));
            } else {
                println!("{}", report::compare(&runs));
            }
            Ok(())
        }
        BenchCmd::Run(args) => {
            let (summary, _) = run_to(*args, cfg, false).await?;
            if let Some(g) = &summary.governance {
                if g.failed > 0 {
                    anyhow::bail!("{} governance gate(s) failed", g.failed);
                }
            }
            // The summary and report are written, with the count and without quality values.
            if let Some(refusal) = summary.results.as_ref().and_then(|a| a.incomplete()) {
                anyhow::bail!(refusal);
            }
            Ok(())
        }
        BenchCmd::Footprint { memories, per_subject, out } => {
            let dir = std::env::temp_dir().join(format!("memhouse-footprint-{}", std::process::id()));
            let report = footprint::run(memories, per_subject, &dir).await;
            let _ = std::fs::remove_dir_all(&dir);
            let report = report?;
            if let Some(p) = &out {
                std::fs::write(p, &report).with_context(|| format!("writing {}", p.display()))?;
            }
            print!("{report}");
            Ok(())
        }
        BenchCmd::Migrate { records, per_subject, to_sqlite, source, keep, out } => {
            let dir = std::env::temp_dir().join(format!("memhouse-migrate-bench-{}", std::process::id()));
            let report = migration_bench::run(&cfg, records, per_subject, to_sqlite, source.as_deref(), &dir).await;
            let kept = match (&keep, report.is_ok() && source.is_none()) {
                (Some(to), true) => {
                    let from = dir.join("source.db");
                    // A rename only works within one filesystem; elsewhere the file is copied.
                    std::fs::rename(&from, to).or_else(|_| std::fs::copy(&from, to).map(drop)).with_context(|| {
                        format!("keeping the source file as {}; it was left where it was generated, at {} (remove that directory when you have it)", to.display(), from.display())
                    })
                }
                _ => Ok(()),
            };
            // Gone only when nothing in it is still wanted: a file that could be neither moved
            // nor copied stays where it is, and the error says where.
            if kept.is_ok() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            // The report first: the migration ran, whatever became of the kept file.
            if let (Ok(text), Err(_)) = (&report, &kept) {
                print!("{text}");
            }
            kept?;
            let report = report?;
            if let Some(p) = &out {
                std::fs::write(p, &report).with_context(|| format!("writing {}", p.display()))?;
            }
            print!("{report}");
            Ok(())
        }
        BenchCmd::Synth { profile, seed, conversations, name, out } => {
            let (suite, shape) = synth::generate(&profile, seed, conversations, name.as_deref())?;
            let yaml = suites::to_yaml(&suite)?;
            match &out {
                Some(p) => std::fs::write(p, &yaml).with_context(|| format!("writing {}", p.display()))?,
                None => print!("{yaml}"),
            }
            eprintln!(
                "{}: {} conversations, {} sessions, {} turns ({} facts, {} corrections, {} plans, {} carried out, {} guesses, {} small talk), {} checkpoint questions; hash {}",
                suite.name,
                shape.conversations,
                shape.sessions,
                shape.turns,
                shape.facts,
                shape.corrections,
                shape.plans,
                shape.outcomes,
                shape.guesses,
                shape.small_talk,
                shape.questions,
                &suite.hash()[..12]
            );
            if shape.linked > 0 {
                eprintln!(
                    "  code: {} statements linked to a file; {} edits, {} renames, {} deletions, {} revalidations; {} file-touched questions, {} questions about a stale memory",
                    shape.linked, shape.edits, shape.renames, shape.deletions, shape.revalidations, shape.touch_questions, shape.stale_questions
                );
            }
            Ok(())
        }
        BenchCmd::Starter { template, write, check, packages } => starter::command(template.as_deref(), write, check, &packages),
        BenchCmd::Guard(args) => guard::run(args, cfg).await,
    }
}

/// Run one benchmark and write its results directory. `quiet` skips printing the report.
pub async fn run_to(args: RunArgs, mut cfg: Config, quiet: bool) -> anyhow::Result<(report::Summary, PathBuf)> {
    if args.dataset.is_none() && args.suite.is_none() && args.template.is_none() {
        anyhow::bail!("give --dataset <name> and/or --suite governance (see `memhouse bench list`)");
    }
    // A template's policy is for evaluation suites: its own, or those of --suite.
    let template = match &args.template {
        None => None,
        Some(name) => {
            anyhow::ensure!(
                args.dataset.is_none() && args.suite.as_deref() != Some("governance"),
                "--template replays evaluation suites under a template's policy: it goes with no dataset and not with the governance suite"
            );
            let package = memhouse_core::templates::packages().iter().find(|p| p.name() == name.as_str()).ok_or_else(|| {
                anyhow::anyhow!("unknown template '{name}' (one of: {})", memhouse_core::templates::packages().iter().map(|p| p.name()).collect::<Vec<_>>().join(", "))
            })?;
            anyhow::ensure!(args.suite.is_some() || !package.suites().is_empty(), "the {name} template ships no suite: give one with --suite");
            Some(package)
        }
    };
    if let Some(m) = &args.embedding_model {
        let (_, dim, _) = memhouse_models::local::resolve_embedding(m)?;
        cfg.embedding.provider = "local".into();
        cfg.embedding.model = m.clone();
        cfg.embedding.dim = dim;
        if !m.contains("bge") {
            cfg.embedding.query_prefix = None;
        }
    }
    if args.rerank {
        cfg.rerank.enabled = true;
        if let Some(m) = &args.rerank_model {
            cfg.rerank.model = m.clone();
        }
        if let Some(t) = args.rerank_timeout_ms {
            cfg.rerank.timeout_ms = t;
        }
    }
    if let Some(c) = args.candidates {
        cfg.memory.candidates = c;
    }
    if let Some(w) = args.keyword_weight {
        cfg.memory.keyword_weight = w;
    }
    if let Some(w) = args.vector_weight {
        cfg.memory.vector_weight = w;
    }
    if args.no_analysis {
        cfg.memory.query_analysis = false;
    }
    if let Some(n) = args.context_whole_rounds {
        cfg.memory.context_whole_rounds = n;
    }
    if let Some(w) = args.window_weight {
        cfg.memory.window_weight = w;
    }
    if let Some(w) = args.category_weight {
        cfg.memory.category_weight = w;
    }
    if let Some(n) = args.window_top {
        cfg.memory.window_top = n;
    }
    if let Some(w) = args.window_top_weight {
        cfg.memory.window_top_weight = w;
    }
    if let Some(w) = args.subquery_weight {
        cfg.memory.subquery_weight = w;
    }
    if args.enrich {
        cfg.enrich.enabled = true;
        // A dataset is ingested by the session, and each is read as it comes (or by --enrich-chunk).
        cfg.enrich.gather_tokens = 0;
        cfg.enrich.llm.model = args.enrich_model.clone();
        cfg.enrich.llm.api_key_env = Some(args.llm_key_env.clone());
        if let Some(b) = &args.llm_base_url {
            cfg.enrich.llm.base_url = b.clone();
        }
        if let Some(p) = &args.enrich_provider {
            choose_enrich_provider(&mut cfg.enrich.llm, p);
        }
        if on_plan(&cfg.enrich.llm) {
            anyhow::ensure!(args.enrich_large_model.is_none(), "extraction on a ChatGPT plan goes without --enrich-large-model, which asks an API");
            extract_on_plan_alone(&mut cfg.enrich, args.plan_calls_per_hour);
        }
        cfg.enrich.workers = args.enrich_workers;
        if let Some(n) = args.enrich_max_tokens {
            cfg.enrich.llm.max_tokens = n;
        }
        cfg.enrich.max_cost_usd = args.enrich_max_cost_usd;
        if let Some(large) = &args.enrich_large_model {
            cfg.enrich.escalate = true;
            cfg.enrich.escalate_below = args.enrich_escalate_below;
            cfg.enrich.large_llm.model = large.clone();
            cfg.enrich.large_llm.api_key_env = Some(args.llm_key_env.clone());
            if let Some(b) = &args.llm_base_url {
                cfg.enrich.large_llm.base_url = b.clone();
            }
        }
    }
    if args.consolidate {
        anyhow::ensure!(args.dataset.is_some(), "--consolidate goes with a --dataset");
        anyhow::ensure!(!args.qa_dry_run, "--consolidate calls a model for the summaries, so it does not go with --qa-dry-run");
        cfg.consolidation.enabled = true;
        // By this run alone, on each conversation once its history is stored: all of it is old.
        cfg.consolidation.min_age_days = 0;
        cfg.consolidation.llm = summary_model(&cfg.consolidation.llm, &args)?;
        memhouse_models::consolidation_key(&cfg)?;
    }
    cfg.memory.tenant = "bench".into();
    cfg.memory.recency_weight = 0.0;
    cfg.governance.audit_reads = false;
    cfg.database.max_connections = cfg.database.max_connections.max(args.concurrency as u32 * 2 + 4);
    cfg.database.url = match &args.database_url {
        Some(u) => u.clone(),
        None => bench_database(&cfg.database.url, &bench_name(&cfg.embedding)).await?,
    };
    let mode = match args.mode.as_str() {
        "hybrid" => RetrievalMode::Hybrid,
        "dense" => RetrievalMode::Dense,
        "keyword" => RetrievalMode::Keyword,
        m => anyhow::bail!("unknown mode '{m}'"),
    };
    eprintln!("Benchmark database: {}", memhouse_store_postgres::redact_url(&cfg.database.url));
    let engine = memhouse_server::build_engine(cfg.clone(), true).await?;
    // On the plan, extraction and answers of one model are one allowance and one queue.
    let extractor = (args.enrich && on_plan(&cfg.enrich.llm)).then(|| reader::Reader::plan(&cfg.enrich.llm)).transpose()?;
    let engine = if let Some(r) = &extractor {
        engine.with_chat(Some(std::sync::Arc::new(r.clone())))
    } else if args.enrich {
        let chat = memhouse_models::enrich_chat(&cfg, price(args.enrich_price.as_deref(), &args.enrich_model)?)?;
        // The large tier is priced like the small one, so a provider that reports tokens without
        // a cost still counts against --enrich-max-cost-usd.
        let large = memhouse_models::enrich_large_chat(&cfg, price(None, &cfg.enrich.large_llm.model)?)?;
        engine.with_chat(chat).with_large_chat(large)
    } else {
        engine
    };
    let engine = if args.consolidate {
        // Each item gets a tenant of its own (see `runner::run_item`), and what was set for the
        // run's tenant would not hold for it.
        let tenant = &cfg.memory.tenant;
        anyhow::ensure!(
            engine.store.policy_active(tenant).await?.is_none() && engine.store.budget_get(tenant).await?.is_none(),
            "--consolidate runs under the default policy and budget, and the tenant '{tenant}' of this benchmark database has its own: use another --database-url"
        );
        let chat = memhouse_models::Llm::new(&cfg.consolidation.llm)?;
        engine.with_consolidation_chat(Some(std::sync::Arc::new(chat)))
    } else {
        engine
    };
    let run_id = format!("{}-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"), &uuid::Uuid::new_v4().to_string()[..6]);
    // A suite given as a file or folder is named after it, not after its whole path.
    let suite_name = args
        .suite
        .as_deref()
        .map(|s| std::path::Path::new(s).file_stem().and_then(|n| n.to_str()).filter(|_| std::path::Path::new(s).exists()).unwrap_or(s).to_string())
        .or_else(|| template.map(|p| format!("template-{}", p.name())));
    let name = args.dataset.clone().unwrap_or_else(|| suite_name.unwrap_or_default());
    let out_dir = args.out.clone().unwrap_or_else(|| PathBuf::from("bench-results")).join(format!(
        "{}_{}{}",
        run_id,
        name,
        args.label.as_deref().map(|l| format!("_{}", slug(l))).unwrap_or_default()
    ));
    std::fs::create_dir_all(&out_dir)?;

    anyhow::ensure!(args.answer_steps == 0 || (args.qa && args.answer_prompt >= 3 && !args.qa_dry_run), "--answer-steps needs --qa with --answer-prompt 3, and calls the model");
    anyhow::ensure!(args.answer_steps == 0 || args.llm_provider != "anthropic", "--answer-steps can't use --llm-provider anthropic: its API takes tools in another form");
    anyhow::ensure!(!args.search_first || args.answer_steps > 0, "--search-first needs --answer-steps");
    anyhow::ensure!(args.answer_instructions.is_none() || (args.qa && args.answer_prompt >= 3), "--answer-instructions needs --qa with --answer-prompt 3");
    let trial = match &args.answer_instructions {
        Some(p) => {
            let text = std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
            std::fs::write(out_dir.join("answer-instructions.txt"), &text)?;
            Some(text)
        }
        None => None,
    };
    let qa = if args.qa {
        let base =
            args.llm_base_url.clone().unwrap_or_else(|| if args.llm_provider == "anthropic" { "https://api.anthropic.com/v1".into() } else { "https://api.openai.com/v1".into() });
        let mk = |model: &str, max_tokens: u32| LlmConfig {
            provider: args.llm_provider.clone(),
            base_url: base.clone(),
            model: model.to_string(),
            api_key_env: Some(args.llm_key_env.clone()),
            max_tokens,
            temperature: 0.0,
            extra: None,
            input_usd_per_mtok: None,
            output_usd_per_mtok: None,
            subscription: Default::default(),
        };
        let (answer, judge) = if args.llm_provider == memhouse_core::harness::CHATGPT {
            let plan = |model: &str| {
                let mut c = mk(model, 0);
                c.subscription.max_calls_per_hour = args.plan_calls_per_hour.unwrap_or(300);
                c.subscription.timeout_secs = 280;
                let r = reader::Reader::plan(&c)?;
                anyhow::Ok(match &extractor {
                    Some(e) => r.sharing(e),
                    None => r,
                })
            };
            let answer = plan(&args.answer_model)?;
            // The same model is the same allowance and the same one call at a time.
            let judge = if args.judge_model == args.answer_model { answer.clone() } else { plan(&args.judge_model)? };
            (answer, judge)
        } else {
            let api =
                |model: &str, tokens, flag: Option<&str>| anyhow::Ok(reader::Reader::Api(Box::new(memhouse_models::Llm::new(&mk(model, tokens))?.with_price(price(flag, model)?))));
            (
                api(
                    &args.answer_model,
                    if trial.is_some() {
                        2500
                    } else if args.answer_prompt >= 2 {
                        1000
                    } else {
                        600
                    },
                    args.answer_price.as_deref(),
                )?,
                api(&args.judge_model, 10, args.judge_price.as_deref())?,
            )
        };
        Some(runner::QaSetup {
            answer,
            judge,
            answer_k: args.answer_k,
            answer_facts: if args.enrich { args.answer_facts } else { 0 },
            prompt_version: args.answer_prompt,
            answer_steps: args.answer_steps,
            search_first: args.search_first,
            instructions: trial.clone(),
            spending: runner::Spending::new(args.max_cost_usd),
            dry_run: match args.qa_dry_run {
                true => Some(std::sync::Arc::new(std::sync::Mutex::new(std::fs::File::create(out_dir.join("prompts.jsonl"))?))),
                false => None,
            },
        })
    } else {
        None
    };

    let started = std::time::Instant::now();
    let mut summary = report::Summary {
        run_id: run_id.clone(),
        label: args.label.clone(),
        dataset: name.clone(),
        created_at: chrono::Utc::now(),
        wall_seconds: 0.0,
        config: report::RunConfig {
            memhouse_version: env!("CARGO_PKG_VERSION").into(),
            embedder: engine.embedder.id().into(),
            reranker: if args.rerank { engine.reranker.as_ref().map(|r| r.id().to_string()) } else { None },
            rerank_timeout_ms: args.rerank.then_some(cfg.rerank.timeout_ms),
            mode: args.mode.clone(),
            candidates_per_retriever: cfg.memory.candidates,
            rrf_k: cfg.memory.rrf_k,
            keyword_weight: cfg.memory.keyword_weight,
            vector_weight: cfg.memory.vector_weight,
            query_analysis: cfg.memory.query_analysis.then(|| {
                let m = &cfg.memory;
                let categories = if m.category_weight > 0.0 { format!(", categories w={}", m.category_weight) } else { String::new() };
                format!("window w={}, top {} +{}, sub-query w={}{categories}", m.window_weight, m.window_top, m.window_top_weight, m.subquery_weight)
            }),
            concurrency: args.concurrency,
            selection: format!(
                "limit={} stride={} offset={} types={}{}",
                args.limit.map(|l| l.to_string()).unwrap_or_else(|| "all".into()),
                args.stride,
                args.offset,
                args.types.clone().unwrap_or_else(|| "all".into()),
                args.questions.as_ref().map(|q| format!(" chosen questions={q}")).unwrap_or_default()
            ),
            answer_model: qa.as_ref().map(|q| q.answer.id()),
            judge_model: qa.as_ref().map(|q| q.judge.id()),
            answer_k: qa.as_ref().map(|q| q.answer_k),
            evidence_k: args.evidence.then_some(args.answer_k),
            evidence_whole: args.evidence.then_some(cfg.memory.context_whole_rounds),
            answer_prompt: qa.as_ref().map(|q| q.prompt_version),
            answer_steps: qa.as_ref().map(|q| q.answer_steps).filter(|n| *n > 0),
            search_first: args.search_first,
            answer_instructions: trial.as_ref().map(|t| memhouse_core::engine::content_hash(t)[..12].to_string()),
            enrich_model: args.enrich.then(|| if on_plan(&cfg.enrich.llm) { format!("{}:{}", cfg.enrich.llm.provider, args.enrich_model) } else { args.enrich_model.clone() }),
            enrich_chunk: args.enrich_chunk.map(|c| match c {
                runner::Chunk::Rounds(n) => format!("{n} rounds"),
                runner::Chunk::Tokens(n) => format!("up to {n} tokens"),
            }),
            host: host_info(),
        },
        results: None,
        governance: None,
        eval: None,
    };

    if args.suite.as_deref() == Some("governance") {
        eprintln!("Running governance and safety suite ...");
        let g = governance::run(&engine, &run_id).await?;
        for c in &g.checks {
            eprintln!("  {} {:<22} {}", c.mark(), c.id, c.value);
            // The report file is gone with a CI runner: its log is where the reason is read.
            if c.applies() && !c.passed {
                eprintln!("      {}", c.detail);
            }
        }
        eprintln!("  {}", g.summary());
        summary.governance = Some(g);
    } else if args.suite.as_deref().is_some_and(|s| std::path::Path::new(s).exists()) || (args.suite.is_none() && template.is_some()) {
        // Evaluation suites (G13): replayed through the real write and recall paths.
        // A replay recalls as an agent does, in the default mode, and its values are the run's
        // results: it is not combined with a dataset or run in another retrieval mode.
        anyhow::ensure!(args.dataset.is_none(), "run an evaluation suite and a dataset in separate runs: each writes its own results");
        anyhow::ensure!(
            mode == RetrievalMode::Hybrid && !args.rerank,
            "an evaluation suite is replayed with the engine's own recall settings: --mode and --rerank don't apply to it"
        );
        let loaded = match (&args.suite, template) {
            (Some(s), _) => suites::load_all(std::path::Path::new(s))?,
            // The suites of the template's package, under the names an install registers.
            (None, Some(package)) => package.suites().to_vec(),
            (None, None) => unreachable!("the branch needs a suite or a template"),
        };
        let tenant = engine.cfg.memory.tenant.clone();
        // With --template the replay runs the policy an install of the built-in package
        // activates for a tenant: the package's policy compiled under this configuration's
        // governance (TPL-08). Without it, the tenant's active policy, as before.
        let policy = match template {
            None => None,
            Some(package) => match package.policy_spec(&tenant)? {
                None => None,
                Some(spec) => Some(std::sync::Arc::new(
                    memhouse_core::policy::compile(&spec, &engine.cfg, &tenant, None)
                        .map_err(|v| anyhow::anyhow!("the policy of template {} does not compile under this configuration: {v:?}", package.id()))?,
                )),
            },
        };
        if let Some(package) = template {
            eprintln!("Under the policy of template {} ({})", package.id(), policy.as_ref().map(|p| p.version.as_str()).unwrap_or("it has none: the default policy"));
        }
        let (mut replay_ms, mut replayed) = (0.0, 0usize);
        let mut sum = memhouse_core::eval::EvalCounts::default();
        let mut per = vec![];
        let mut sections = String::new();
        // One spend counter for the whole invocation: --enrich-max-cost-usd holds across the
        // suites and repeats, not for each of them.
        let replay_spend = memhouse_core::enrich::Spend::default();
        for suite in &loaded {
            eprintln!("Replaying evaluation suite {} ({} conversations, {} turns) ...", suite.name, suite.conversations.len(), suite.turns());
            let mut runs = vec![];
            for _ in 0..args.repeat.max(1) {
                // With --enrich the sessions are ingested and their facts extracted: the replay
                // then scores extraction together with the gate.
                let mode = if args.enrich { memhouse_core::eval::ReplayMode::Ingest } else { memhouse_core::eval::ReplayMode::Remember };
                runs.push(engine.eval_replay_with(&tenant, suite, policy.clone(), memhouse_core::eval::EvalTrigger::Manual, mode, &replay_spend).await?);
            }
            replay_ms += runs[0].took_ms;
            replayed += suite.conversations.len();
            let repeats = (runs.len() > 1).then(|| (runs.len(), suites::agreement(&runs)));
            let run = &runs[0];
            sum.add(&run.counts);
            per.extend(run.per_conversation.iter().copied());
            sections.push_str(&suites::markdown(suite, run, repeats));
            std::fs::write(out_dir.join(format!("eval-{}.json", slug(&suite.name))), serde_json::to_string_pretty(run)?)?;
        }
        let all = memhouse_core::eval::EvalRun {
            id: uuid::Uuid::now_v7(),
            tenant,
            suite: name.clone(),
            suite_hash: String::new(),
            policy_version: String::new(),
            fingerprint: engine.fingerprint(),
            trigger: memhouse_core::eval::EvalTrigger::Manual,
            counts: sum,
            metrics: sum.metrics(),
            per_conversation: per,
            outcomes: vec![],
            took_ms: 0.0,
            created_at: chrono::Utc::now(),
            gate_passed: None,
        };
        let mut values = suites::estimates(&all);
        // What a replay costs per conversation, in milliseconds of wall-clock time (the first
        // replay of each suite): the guard holds it under a budget, so that a template's
        // suite on a 500-conversation sample stays within its 30 minutes (TPL-08).
        if replayed > 0 {
            let ms = replay_ms / replayed as f64;
            values.insert(suites::CONVERSATION_MS.to_string(), metrics::Estimate { mean: ms, lo: ms, hi: ms, n: replayed });
        }
        summary.results = Some(runner::Aggregate { questions: sum.questions as usize, scored: sum.questions as usize, retrieval: values, ..Default::default() });
        summary.eval = Some(sections);
    } else if let Some(s) = &args.suite {
        anyhow::bail!("unknown suite '{s}': give `governance` or the path of an evaluation suite file or folder");
    }

    if let Some(ds) = &args.dataset {
        datasets::info(ds)?;
        anyhow::ensure!(args.questions.is_none() || ds.starts_with("longmemeval"), "--questions needs a LongMemEval dataset");
        let spending = qa.as_ref().map(|q| q.spending.clone()).unwrap_or_else(|| runner::Spending::new(args.max_cost_usd));
        let hour = std::time::Duration::from_secs(3600);
        let spec = runner::RunSpec {
            dataset: ds.clone(),
            selection: datasets::Selection {
                limit: args.limit,
                stride: args.stride,
                offset: args.offset,
                types: args.types.as_ref().map(|t| t.split(',').map(|s| s.trim().to_string()).collect()),
                abstention_only: args.abstention_only,
                questions: args.questions.as_ref().map(|q| q.split(',').map(|s| s.trim().to_string()).collect()),
            },
            mode,
            rerank: args.rerank,
            concurrency: args.concurrency,
            keep: args.keep,
            run_id: run_id.clone(),
            qa,
            // On the plan one session at a time, and a wait as long as the plan's own limits last.
            enrich: args.enrich.then(|| {
                let mut of = match extractor {
                    Some(_) => runner::Extraction::new(1, reader::LONGEST_WAIT + hour),
                    None => runner::Extraction::new(args.enrich_workers, hour),
                };
                of.chunk = args.enrich_chunk;
                of
            }),
            consolidate: args.consolidate.then_some(spending),
            evidence: args.evidence.then_some(args.answer_k),
            allow_degraded: args.allow_degraded,
            degraded: Default::default(),
            stop: Default::default(),
        };
        let mut items_file = std::io::BufWriter::new(std::fs::File::create(out_dir.join("items.jsonl"))?);
        let results = runner::run(engine.clone(), spec, |r| {
            writeln!(items_file, "{}", serde_json::to_string(r)?)?;
            Ok(())
        })
        .await?;
        items_file.flush()?;
        let a = runner::aggregate(&results, started.elapsed().as_secs_f64(), args.concurrency, args.allow_degraded);
        if a.degraded_recalls > 0 {
            eprintln!(
                "{} of {} recalls were degraded{}",
                a.degraded_recalls,
                a.questions,
                if a.degraded_scored { " and scored as they came back (--allow-degraded)" } else { ": the run is not scored" }
            );
        }
        summary.results = Some(a);
    }

    summary.wall_seconds = started.elapsed().as_secs_f64();
    std::fs::write(out_dir.join("summary.json"), serde_json::to_string_pretty(&summary)?)?;
    let md = report::markdown(&summary);
    std::fs::write(out_dir.join("report.md"), &md)?;
    if !quiet {
        println!("{md}");
    }
    eprintln!("Results written to {}", out_dir.display());
    Ok((summary, out_dir))
}

/// The model that writes the summaries of `--consolidate`. `--llm-base-url` names a whole
/// endpoint: its protocol, its address and its key. Without it the configured endpoint is used
/// as it is, so one that needs no key is given none.
fn summary_model(configured: &LlmConfig, args: &RunArgs) -> anyhow::Result<LlmConfig> {
    let mut llm = configured.clone();
    if let Some(b) = &args.llm_base_url {
        llm.provider = args.llm_provider.clone();
        llm.base_url = b.clone();
        llm.api_key_env = Some(args.llm_key_env.clone());
        // Fields for one provider's requests are not another's.
        if llm.provider != configured.provider {
            llm.extra = None;
        }
    }
    anyhow::ensure!(!llm.base_url.is_empty(), "--consolidate sends the conversations to a model: name its endpoint with --llm-base-url");
    // A configured price is that of the configured model at the configured endpoint.
    let same = args.consolidate_model == configured.model && llm.base_url == configured.base_url;
    llm.model = args.consolidate_model.clone();
    let own = configured.input_usd_per_mtok.zip(configured.output_usd_per_mtok).filter(|_| same && args.consolidate_price.is_none());
    let known = match own {
        Some(p) => Some(p),
        None => price(args.consolidate_price.as_deref(), &llm.model)?,
    };
    (llm.input_usd_per_mtok, llm.output_usd_per_mtok) = known.unzip();
    // A provider that reports no cost would let the run pass its limit without a word.
    anyhow::ensure!(
        known.is_some() || args.max_cost_usd.is_none(),
        "--max-cost-usd can't be held without the price of {}: give it as --consolidate-price \"prompt,completion\" (USD per million tokens)",
        llm.model
    );
    Ok(llm)
}

/// USD per million (prompt, completion) tokens: the explicit flag, else list prices for common
/// models (by model name, with or without an OpenRouter `vendor/` prefix), else unknown.
fn price(flag: Option<&str>, model: &str) -> anyhow::Result<Option<(f64, f64)>> {
    if let Some(f) = flag {
        let (a, b) = f.split_once(',').context("price must be \"prompt,completion\" USD per 1M tokens")?;
        let (a, b): (f64, f64) = (a.trim().parse()?, b.trim().parse()?);
        // A negative price would take spend off the run's limit.
        anyhow::ensure!([a, b].iter().all(|p| p.is_finite() && *p >= 0.0), "a price must be 0 or more, not \"{f}\"");
        return Ok(Some((a, b)));
    }
    let name = model.rsplit('/').next().unwrap_or(model);
    Ok(match name {
        "gpt-4o-mini" => Some((0.15, 0.60)),
        "gpt-4o" | "gpt-4o-2024-08-06" => Some((2.50, 10.00)),
        "gpt-4.1" => Some((2.00, 8.00)),
        "gpt-4.1-mini" => Some((0.40, 1.60)),
        "gpt-4.1-nano" => Some((0.10, 0.40)),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_lite_benchmark_file_is_never_the_configured_database() {
        let beside = bench_database("sqlite:/data/memhouse.db", "memhouse_bench_local_bge_small").await.unwrap();
        assert_eq!(beside, "sqlite:/data/memhouse_bench_local_bge_small.db");
        let e = bench_database(&beside, "memhouse_bench_local_bge_small").await.unwrap_err().to_string();
        assert!(e.contains("the configured database itself"), "{e}");
        // Another model's file beside it is still its own.
        assert_eq!(bench_database(&beside, "memhouse_bench_local_other").await.unwrap(), "sqlite:/data/memhouse_bench_local_other.db");
    }

    #[test]
    fn a_benchmark_database_is_one_embedding_configurations_own() {
        let named = |provider: &str, model: &str, base_url: Option<&str>| {
            bench_name(&memhouse_core::config::EmbeddingConfig { provider: provider.into(), model: model.into(), base_url: base_url.map(Into::into), ..Default::default() })
        };
        // The databases of the local models keep the names they have.
        assert_eq!(named("local", "bge-small-en-v1.5-onnx-Q", None), "memhouse_bench_local_bge_small_en_v1_5_onnx_q");
        assert_eq!(named("local", "multilingual-e5-small", None), "memhouse_bench_local_multilingual_e5_small");
        // The same model name at another endpoint, or a name that differs only in what a
        // database name can't hold or where it would be cut, is another database.
        let long = "an-organisation/a-very-long-embedding-model-name-v2";
        let names = [
            named("openai", "embed", None),
            named("openai", "embed", Some("http://one/v1")),
            named("openai", "embed", Some("http://two/v1")),
            named("openai", "em-bed", None),
            named("openai", "em_bed", None),
            named("openai", &format!("{long}.0"), None),
            named("openai", &format!("{long}.1"), None),
            named("local", &format!("{long}.0"), None),
            named("local", &format!("{long}.1"), None),
        ];
        assert_eq!(names.iter().collect::<std::collections::HashSet<_>>().len(), names.len(), "{names:?}");
        // Room for the suite's scratch databases within the 63 bytes of a Postgres name.
        assert!(names.iter().all(|n| n.len() <= 45), "{names:?}");
        assert_eq!(named("openai", "embed", None), named("openai", "embed", None));
    }

    #[test]
    fn extraction_on_a_plan_has_its_own_settings() {
        let mut cfg = memhouse_core::Config::default();
        cfg.enrich.enabled = true;
        cfg.enrich.gather_tokens = 0;
        let default = cfg.enrich.llm.extra.clone();
        choose_enrich_provider(&mut cfg.enrich.llm, "openai");
        assert_eq!(cfg.enrich.llm.extra, default);
        choose_enrich_provider(&mut cfg.enrich.llm, "chatgpt");
        assert!(on_plan(&cfg.enrich.llm) && cfg.enrich.llm.extra.is_none());
        // No second model behind an API, and the configured cap unless the run names one.
        cfg.enrich.escalate = true;
        cfg.enrich.llm.subscription.max_calls_per_hour = 20;
        extract_on_plan_alone(&mut cfg.enrich, None);
        assert_eq!((cfg.enrich.escalate, cfg.enrich.llm.subscription.max_calls_per_hour), (false, 20));
        extract_on_plan_alone(&mut cfg.enrich, Some(0));
        assert_eq!(cfg.enrich.llm.subscription.max_calls_per_hour, 0);
        // Asked for by name, an API endpoint is used even if the configuration names the plan.
        choose_enrich_provider(&mut cfg.enrich.llm, "openai");
        assert!(!on_plan(&cfg.enrich.llm) && cfg.enrich.llm.extra == default);
    }

    /// `--consolidate`: which model gets the conversations, with which key, at which price.
    #[test]
    fn the_summary_model_is_the_named_endpoint_or_the_configured_one() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            run: RunArgs,
        }
        let args = |flags: &[&str]| <Cli as clap::Parser>::try_parse_from(["bench", "--consolidate"].iter().chain(flags)).unwrap().run;
        let default = Config::default().consolidation.llm;
        let e = summary_model(&default, &args(&[])).unwrap_err().to_string();
        assert!(e.contains("--llm-base-url"), "{e}");
        // A named endpoint brings its protocol and its key.
        let there = args(&["--llm-base-url", "https://api.anthropic.com/v1", "--llm-provider", "anthropic", "--llm-key-env", "A_KEY"]);
        let llm = summary_model(&default, &there).unwrap();
        assert_eq!((llm.provider.as_str(), llm.base_url.as_str(), llm.api_key_env.as_deref(), llm.extra), ("anthropic", "https://api.anthropic.com/v1", Some("A_KEY"), None));
        // The configured endpoint needs no key, and is given none.
        let local = LlmConfig { base_url: "http://localhost:11434/v1".into(), api_key_env: None, input_usd_per_mtok: Some(0.0), output_usd_per_mtok: Some(0.0), ..default.clone() };
        let llm = summary_model(&local, &args(&["--max-cost-usd", "1"])).unwrap();
        assert_eq!((&llm.base_url, llm.api_key_env, llm.input_usd_per_mtok), (&local.base_url, None, Some(0.0)));
        // A limit needs a price: not the configured one of another model or endpoint.
        let hosted = ["--llm-base-url", "https://openrouter.ai/api/v1", "--max-cost-usd", "2"];
        let other = ["--consolidate-model", "other", "--max-cost-usd", "2"];
        for (configured, flags) in [(&default, &hosted[..]), (&local, &hosted[..]), (&local, &other[..])] {
            let e = summary_model(configured, &args(flags)).unwrap_err().to_string();
            assert!(e.contains("--consolidate-price"), "{e}");
        }
        let llm = summary_model(&local, &args(&[&hosted[..], &["--consolidate-price", "0.03,0.13"]].concat())).unwrap();
        assert_eq!((llm.input_usd_per_mtok, llm.output_usd_per_mtok), (Some(0.03), Some(0.13)));
        assert!(summary_model(&default, &args(&hosted[..2])).is_ok());
        for bad in ["-1,-1", "0,-0.1", "NaN,1", "1,inf"] {
            assert!(price(Some(bad), "m").is_err(), "{bad}");
        }
        assert_eq!(price(Some("0,0"), "m").unwrap(), Some((0.0, 0.0)));
    }
}
