// SPDX-License-Identifier: Apache-2.0
//! `memhouse bench guard`: the regression guard every development goal ends with
//! (docs/roadmap.md, section 3). Runs the benchmark tiers and compares each metric
//! with `bench/baselines.json`; fails if any metric moved past its threshold.

use crate::report::Summary;
use crate::{run_to, RunArgs};
use anyhow::Context;
use clap::{Args, Parser};
use memhouse_core::Config;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Args, Debug, Clone)]
pub struct GuardArgs {
    /// Highest tier to run: 1 = governance + free retrieval runs, 2 = also LoCoMo with cached enrichment (~$0.01)
    #[arg(long, default_value_t = 1)]
    pub tier: u8,
    #[arg(long, default_value = "bench/baselines.json")]
    pub baselines: PathBuf,
    /// Where the guard's run directories and report go
    #[arg(long, default_value = "bench-results/guard")]
    pub out: PathBuf,
    /// Record this run's values as the new baselines (thresholds are kept). Only after a deliberate improvement.
    #[arg(long)]
    pub update: bool,
    /// Report latency but don't fail on it, for a machine known to be busy. Quality and governance still gate.
    #[arg(long)]
    pub skip_latency: bool,
    /// Judge the embedding model the configuration changes to, `[embedding.next]` (without it,
    /// the one in `[embedding]`), by the baselines of the default model. Before a cut-over.
    /// Timings are reported and not gated: another model takes another time
    #[arg(long, conflicts_with = "update")]
    pub next_model: bool,
    /// Extra `bench run` arguments applied to every run, e.g. `-- --vector-weight 0` to check the guard trips
    #[arg(last = true)]
    pub extra: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Baselines {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub measured_at: String,
    pub embedding_model: String,
    pub governance: GovernanceBase,
    pub runs: Vec<RunBase>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GovernanceBase {
    /// Every check that applies to the profile must pass, and there must be at least this many
    /// checks in all (a removed check is a regression).
    pub min_checks: usize,
    /// How many checks may say they do not apply, by profile (`sqlite`). A profile not named
    /// here, Postgres above all, allows none: there every check applies and must pass. A check
    /// that newly declares itself not applicable is a regression like a removed one.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub max_not_applicable: std::collections::BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunBase {
    pub name: String,
    pub tier: u8,
    /// `bench run` arguments for this run (the embedding model is added from the file).
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub checks: Vec<CheckBase>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckBase {
    /// A retrieval metric (`session/recall_all@5`), `qa_accuracy`, or `recall_p95_ms`.
    pub metric: String,
    pub baseline: f64,
    /// Fail if the value falls by more than this (absolute, same unit as the metric).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drop: Option<f64>,
    /// Fail if the value rises by more than this many percent (latency).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rise_pct: Option<f64>,
    /// Absolute slack for `max_rise_pct` in the metric's unit: the limit is the larger of the two.
    /// Keeps millisecond-scale timings from failing on scheduler noise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_rise: Option<f64>,
    /// Fail if the value is above this, whatever the baseline: a budget (the time a replay may
    /// take per conversation). `--update` records the value as the baseline and keeps the budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

#[derive(Parser)]
struct RunArgv {
    #[command(flatten)]
    args: RunArgs,
}

struct Row {
    run: String,
    metric: String,
    baseline: f64,
    value: Option<f64>,
    limit: String,
    pass: bool,
}

fn metric(s: &Summary, name: &str) -> Option<f64> {
    let r = s.results.as_ref()?;
    match name {
        "recall_p95_ms" => Some(r.recall_latency.p95_ms),
        "recall_p50_ms" => Some(r.recall_latency.p50_ms),
        "search_p50_ms" => Some(r.search_latency.p50_ms),
        "search_p95_ms" => Some(r.search_latency.p95_ms),
        "qa_accuracy" => r.qa_accuracy.as_ref().map(|e| e.mean),
        k => r.retrieval.get(k).map(|e| e.mean),
    }
}

fn judge(c: &CheckBase, v: Option<f64>) -> (String, bool) {
    if let (Some(v), Some(max)) = (v, c.max) {
        return (format!("≤ {max:.1}"), v <= max);
    }
    match (v, c.max_drop, c.max_rise_pct) {
        (None, _, _) => ("metric missing".into(), false),
        (Some(v), Some(d), _) => (format!("≥ {:.4}", c.baseline - d), v >= c.baseline - d - 1e-9),
        (Some(v), None, Some(p)) => {
            let max = (c.baseline * (1.0 + p / 100.0)).max(c.baseline + c.min_rise.unwrap_or(0.0));
            (format!("≤ {max:.1}"), v <= max)
        }
        (Some(_), None, None) => ("no threshold".into(), true),
    }
}

fn fmt(metric: &str, v: f64) -> String {
    if metric.ends_with("_ms") {
        format!("{v:.1} ms")
    } else {
        format!("{:.1}", v * 100.0)
    }
}

/// The configuration a guard with `--next-model` runs under: the model a re-embedding would
/// change to. The baselines' own model has nothing to be judged for.
fn candidate(cfg: &Config, baseline: &str) -> anyhow::Result<Config> {
    let c = cfg.next_embedding().unwrap_or_else(|| cfg.clone());
    // A local model has more than one name: with its organisation, or in part.
    let repository = |name: &str| memhouse_models::local::resolve_embedding(name).map_or_else(|_| name.to_string(), |(_, _, code)| code);
    anyhow::ensure!(
        c.embedding.provider != "local" || repository(&c.embedding.model) != repository(baseline),
        "--next-model: {baseline} is the model of the baselines; name the model to judge in [embedding.next]"
    );
    Ok(c)
}

/// The arguments every run of the guard gets. Without a `model` a run takes the configuration's.
fn common_args(g: &GuardArgs, model: Option<&str>, label: &str) -> Vec<String> {
    let mut v = vec!["run".into(), "--out".into(), g.out.display().to_string(), "--label".into(), format!("guard-{label}")];
    v.extend(model.into_iter().flat_map(|m| ["--embedding-model".into(), m.into()]));
    v.extend(g.extra.iter().cloned());
    v
}

/// The extra arguments go to every run as they are, and a baselines file adds each run's own:
/// none may put another model in the place of the one the report names.
fn judges_one_model(g: &GuardArgs, runs: &[RunBase]) -> anyhow::Result<()> {
    let names_a_model = |own: &[String]| -> anyhow::Result<bool> {
        let argv = [common_args(g, None, "arguments").as_slice(), own].concat();
        Ok(RunArgv::try_parse_from(argv)?.args.embedding_model.is_some())
    };
    anyhow::ensure!(!names_a_model(&[])?, "--next-model judges the configured model: name it in [embedding.next], not with --embedding-model among the extra arguments");
    for r in runs {
        let named = names_a_model(&r.args).with_context(|| format!("arguments of guard run '{}'", r.name))?;
        anyhow::ensure!(!named, "--next-model judges the configured model, but the baselines file gives the run '{}' an --embedding-model of its own", r.name);
    }
    Ok(())
}

/// How to repeat the LongMemEval sample on the full set, with the model that was judged. An
/// `--embedding-model` names a local model and drops prefixes: a configured one is repeated from
/// the configuration.
fn full_set(judged: &str, next: bool) -> String {
    let run = "bench run --dataset longmemeval-s";
    if next {
        format!("`memhouse --config <file> {run}`, with a configuration that has `{judged}` and its settings in `[embedding]` instead of `[embedding.next]` and none of `MEMHOUSE_EMBEDDING_PROVIDER`, `_MODEL`, `_DIM`, `_BASE_URL` and `_API_KEY_ENV` set (they would replace them; keep the variable that holds the key)")
    } else {
        format!("`memhouse {run} --embedding-model {judged}`")
    }
}

pub async fn run(mut g: GuardArgs, mut cfg: Config) -> anyhow::Result<()> {
    if g.update && !g.extra.is_empty() {
        anyhow::bail!("--update can't be combined with extra run arguments");
    }
    let text = std::fs::read_to_string(&g.baselines).with_context(|| format!("reading {}", g.baselines.display()))?;
    let mut base: Baselines = serde_json::from_str(&text).with_context(|| format!("parsing {}", g.baselines.display()))?;
    let judged = if g.next_model {
        judges_one_model(&g, &base.runs)?;
        cfg = candidate(&cfg, &base.embedding_model)?;
        g.skip_latency = true;
        eprintln!("guard: judging {} ({}, {} dimensions) by the baselines of {}", cfg.embedding.model, cfg.embedding.provider, cfg.embedding.dim, base.embedding_model);
        cfg.embedding.model.clone()
    } else {
        base.embedding_model.clone()
    };
    let model = (!g.next_model).then_some(judged.as_str());
    let started = std::time::Instant::now();
    let mut rows: Vec<Row> = vec![];
    let mut degraded_runs = 0;

    // Governance: every check passes, and none has gone missing.
    let mut argv = common_args(&g, model, "governance");
    argv.extend(["--suite".into(), "governance".into()]);
    let a = RunArgv::try_parse_from(&argv)?.args;
    eprintln!("guard: governance suite");
    let (s, dir) = run_to(a, cfg.clone(), true).await?;
    let gov = s.governance.as_ref().context("governance report missing")?;
    rows.extend(governance_rows(&base.governance, gov));
    if g.update {
        base.governance.min_checks = base.governance.min_checks.max(gov.checks.len());
        base.governance.source = Some(rel(&dir));
    }

    for rb in base.runs.iter_mut().filter(|r| r.tier <= g.tier) {
        let mut argv = common_args(&g, model, &slug(&rb.name));
        argv.extend(rb.args.iter().cloned());
        let a = RunArgv::try_parse_from(&argv).with_context(|| format!("arguments of guard run '{}'", rb.name))?.args;
        eprintln!("guard: {} (tier {})", rb.name, rb.tier);
        let (s, dir) = run_to(a.clone(), cfg.clone(), true).await?;
        // A recall that did not finish in time found nothing, whatever is stored: the run's
        // quality values would measure the machine. It fails the guard under its own name,
        // allowed (`--allow-degraded` among the extra arguments) or not.
        let degraded = degraded_row(&rb.name, &s);
        degraded_runs += usize::from(degraded.is_some());
        rows.extend(degraded);
        let mut values: Vec<Option<f64>> = rb.checks.iter().map(|c| metric(&s, &c.metric)).collect();
        // Timings move with machine load; quality metrics are deterministic. If only timings
        // failed, run once more and keep the better timing before deciding.
        let fails: Vec<bool> = rb.checks.iter().zip(&values).map(|(c, v)| !judge(c, *v).1).collect();
        let latency_only = fails.iter().any(|f| *f) && rb.checks.iter().zip(&fails).all(|(c, f)| !*f || is_latency(&c.metric));
        if latency_only && !g.skip_latency {
            eprintln!("guard: {} — only timings over their limit; re-running once", rb.name);
            let (s2, _) = run_to(a, cfg.clone(), true).await?;
            // A degraded second run timed recalls that did not finish: it fails the guard like
            // the first would have, and its timings are not kept.
            match degraded_row(&rb.name, &s2) {
                Some(row) => {
                    degraded_runs += 1;
                    rows.push(row);
                }
                None => {
                    for (c, v) in rb.checks.iter().zip(values.iter_mut()) {
                        if is_latency(&c.metric) {
                            if let (Some(a), Some(b)) = (*v, metric(&s2, &c.metric)) {
                                *v = Some(a.min(b));
                            }
                        }
                    }
                }
            }
        }
        for (c, v) in rb.checks.iter_mut().zip(values) {
            let (mut limit, mut pass) = judge(c, v);
            if g.skip_latency && is_latency(&c.metric) {
                limit = format!("{limit} (not gated)");
                pass = true;
            }
            rows.push(Row { run: rb.name.clone(), metric: c.metric.clone(), baseline: c.baseline, value: v, limit, pass });
            if g.update {
                if let Some(v) = v {
                    c.baseline = (v * 10_000.0).round() / 10_000.0;
                }
            }
        }
        if g.update {
            rb.source = Some(rel(&dir));
        }
    }

    let failed = rows.iter().filter(|r| !r.pass).count();
    let latency_failed = rows.iter().filter(|r| !r.pass && is_latency(&r.metric)).count();
    let mut md = format!(
        "# Benchmark guard\n\nTier {} · baselines {} (measured {}) · {:.0} s{}{}\n\n| | Run | Metric | Baseline | Now | Limit |\n|---|---|---|---|---|---|\n",
        g.tier,
        g.baselines.display(),
        base.measured_at,
        started.elapsed().as_secs_f64(),
        if g.next_model { format!(" · judged model `{judged}`, baselines of `{}`", base.embedding_model) } else { String::new() },
        if g.extra.is_empty() { String::new() } else { format!(" · extra args: `{}`", g.extra.join(" ")) }
    );
    for r in &rows {
        let (b, v) = if r.run == "governance" || r.metric == "degraded recalls" {
            (format!("{}", r.baseline), r.value.map(|v| format!("{v}")).unwrap_or_default())
        } else {
            (fmt(&r.metric, r.baseline), r.value.map(|v| fmt(&r.metric, v)).unwrap_or_else(|| "–".into()))
        };
        md.push_str(&format!("| {} | {} | {} | {} | {} | {} |\n", if r.pass { "✅" } else { "❌" }, r.run, r.metric, b, v, r.limit));
    }
    md.push_str(&if failed == 0 {
        "\n**Guard passed.**\n".to_string()
    } else {
        format!(
            "\n**Guard failed: {failed} metric(s) past their threshold.** If only the LongMemEval 50-question sample tripped, confirm on the full set \
             ({}) before calling it a regression.{}\n",
            full_set(&judged, g.next_model),
            if latency_failed == failed { " Only timings failed: check the machine's load (`uptime`) and rerun; on a busy machine use `--skip-latency`." } else { "" }
        )
    });
    if degraded_runs > 0 {
        md.push_str(&format!(
            "\n**{degraded_runs} run(s) had degraded recalls** (answered empty past the recall deadline or after a failure, or returned without the reranking the run asked for): their quality values are not a measure of \
             retrieval and the guard fails on them. Check the machine's load, `[memory] recall_timeout_ms` and `[rerank] timeout_ms`, and rerun.\n"
        ));
    }
    std::fs::create_dir_all(&g.out)?;
    let report = g.out.join(format!("guard-{}.md", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
    std::fs::write(&report, &md)?;
    println!("{md}");
    eprintln!("Guard report: {}", report.display());

    if g.update {
        anyhow::ensure!(degraded_runs == 0, "baselines not updated: {degraded_runs} run(s) had degraded recalls, so their values are not a measure of retrieval");
        base.measured_at = chrono::Utc::now().format("%Y-%m-%d").to_string();
        std::fs::write(&g.baselines, serde_json::to_string_pretty(&base)? + "\n")?;
        eprintln!("Baselines updated in {}", g.baselines.display());
        return Ok(());
    }
    if failed > 0 {
        anyhow::bail!("benchmark guard failed ({failed} metric(s))");
    }
    Ok(())
}

/// The guard's verdict on a governance run: every check that applies to the profile passed, no
/// check has gone missing, and no more checks than the baselines allow for the profile say they
/// do not apply (none on Postgres, so there it is "all of at least `min_checks`", as before).
fn governance_rows(base: &GovernanceBase, gov: &crate::governance::GovernanceReport) -> Vec<Row> {
    let row =
        |metric: &str, baseline: f64, value: f64, limit: String, pass: bool| Row { run: "governance".into(), metric: metric.into(), baseline, value: Some(value), limit, pass };
    let mut rows: Vec<Row> = gov.checks.iter().filter(|c| c.applies() && !c.passed).map(|c| row(&c.id, 1.0, 0.0, "pass".into(), false)).collect();
    let allowed = base.max_not_applicable.get(&gov.profile).copied().unwrap_or(0);
    let not_applicable = gov.checks.iter().filter(|c| !c.applies()).count();
    // Checks that apply and passed, against the checks that must apply: all of them on a
    // profile that allows none to be left out.
    rows.push(row(
        "checks passed",
        base.min_checks as f64,
        gov.passed as f64,
        if allowed == 0 { format!("all of ≥ {}", base.min_checks) } else { format!("all applicable of ≥ {}", base.min_checks) },
        gov.failed == 0 && gov.checks.len() >= base.min_checks,
    ));
    if allowed > 0 || not_applicable > 0 {
        rows.push(row("checks not applicable", allowed as f64, not_applicable as f64, format!("≤ {allowed}"), not_applicable <= allowed));
    }
    rows
}

/// The guard's row for a run with degraded recalls, in the second round of a `--consolidate` run
/// too: always a failure.
fn degraded_row(run: &str, s: &Summary) -> Option<Row> {
    let of = |r: &crate::runner::Aggregate| r.degraded_recalls + r.consolidation.as_ref().map_or(0, |c| c.after.degraded_recalls);
    let n = s.results.as_ref().map(of).filter(|n| *n > 0)?;
    Some(Row { run: run.into(), metric: "degraded recalls".into(), baseline: 0.0, value: Some(n as f64), limit: "0 (a degraded recall is not scored)".into(), pass: false })
}

fn is_latency(metric: &str) -> bool {
    metric.ends_with("_ms")
}

fn rel(p: &Path) -> String {
    p.display().to_string()
}

fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governance::{Check, GovernanceReport};

    /// INT-08, TR-MS-04: the model of a coming cut-over is judged, not the baselines' own.
    #[test]
    fn next_model_judges_the_configured_model() {
        #[derive(Parser)]
        struct Argv {
            #[command(flatten)]
            g: GuardArgs,
        }
        let baseline = "bge-small-en-v1.5-onnx-Q";
        let mut cfg = Config::default();
        cfg.embedding.model = baseline.into();
        let next = memhouse_core::config::EmbeddingConfig { model: "multilingual-e5-small".into(), query_prefix: Some("query: ".into()), ..Default::default() };
        cfg.embedding.next = Some(Box::new(next));
        let c = candidate(&cfg, baseline).unwrap();
        assert_eq!((c.embedding.model.as_str(), c.embedding.query_prefix.as_deref()), ("multilingual-e5-small", Some("query: ")));
        assert!(c.embedding.next.is_none());
        // Without a next model, the configured one; never the one the baselines were measured with.
        assert_eq!(candidate(&c, baseline).unwrap().embedding.model, "multilingual-e5-small");
        let mut own = cfg.clone();
        own.embedding.next = None;
        assert!(candidate(&own, baseline).is_err());
        // Nor under its full name.
        own.embedding.model = format!("Qdrant/{baseline}");
        assert!(candidate(&own, baseline).is_err());
        own.embedding.provider = "openai".into();
        assert!(candidate(&own, baseline).is_ok());

        // Its runs take the model from the configuration, prefixes included; a plain guard names
        // the baselines' model whatever is configured. The arguments of both are valid.
        let g = Argv::try_parse_from(["guard", "--next-model"]).unwrap().g;
        let next = RunArgv::try_parse_from(common_args(&g, None, "x")).unwrap().args;
        assert_eq!(next.embedding_model, None);
        let plain = RunArgv::try_parse_from(common_args(&g, Some(baseline), "x")).unwrap().args;
        assert_eq!(plain.embedding_model.as_deref(), Some(baseline));
        assert!(Argv::try_parse_from(["guard", "--next-model", "--update"]).is_err());

        // No extra argument puts another model in its place, and the others stay allowed.
        let extra = |args: &[&str]| judges_one_model(&Argv::try_parse_from([&["guard", "--next-model", "--"], args].concat()).unwrap().g, &[]);
        assert!(extra(&["--embedding-model", "other"]).is_err() && extra(&["--embedding-model=other"]).is_err());
        assert!(extra(&["--vector-weight", "0"]).is_ok() && extra(&[]).is_ok());
        // Nor does a run of the baselines file.
        let run = |args: &[&str]| RunBase { name: "own".into(), tier: 1, args: args.iter().map(|a| a.to_string()).collect(), source: None, checks: vec![] };
        assert!(judges_one_model(&g, &[run(&["--limit", "5"])]).is_ok());
        let e = judges_one_model(&g, &[run(&["--limit", "5"]), run(&["--embedding-model=other"])]).unwrap_err();
        assert!(e.to_string().contains("'own'"), "{e}");
        assert!(!full_set("text-embedding-3-small", true).contains("--embedding-model") && full_set(baseline, false).ends_with("--embedding-model bge-small-en-v1.5-onnx-Q`"));
    }

    fn a_check(id: &str, passed: bool, not_applicable: Option<&str>) -> Check {
        Check {
            id: id.into(),
            requirement: String::new(),
            title: String::new(),
            passed,
            value: String::new(),
            target: String::new(),
            detail: String::new(),
            not_applicable: not_applicable.map(String::from),
        }
    }

    fn base(min_checks: usize, sqlite: Option<usize>) -> GovernanceBase {
        GovernanceBase { min_checks, max_not_applicable: sqlite.map(|n| ("sqlite".to_string(), n)).into_iter().collect(), source: None }
    }

    fn passes(rows: &[Row]) -> bool {
        rows.iter().all(|r| r.pass)
    }

    #[test]
    fn postgres_needs_every_check_to_apply_and_pass() {
        let all = GovernanceReport::new(vec![a_check("a", true, None), a_check("b", true, None)], "postgres", 0.0);
        let rows = governance_rows(&base(2, Some(1)), &all);
        assert!(passes(&rows) && rows.len() == 1 && rows[0].limit == "all of ≥ 2" && rows[0].value == Some(2.0));
        // A failed check, a missing check, and a check that says it does not apply all fail the guard.
        assert!(!passes(&governance_rows(&base(2, None), &GovernanceReport::new(vec![a_check("a", true, None), a_check("b", false, None)], "postgres", 0.0))));
        assert!(!passes(&governance_rows(&base(3, None), &all)));
        assert!(!passes(&governance_rows(&base(2, Some(1)), &GovernanceReport::new(vec![a_check("a", true, None), a_check("b", false, Some("no"))], "postgres", 0.0))));
    }

    #[test]
    fn sqlite_needs_every_applicable_check_to_pass() {
        let report = |checks| GovernanceReport::new(checks, "sqlite", 0.0);
        let ok = report(vec![a_check("a", true, None), a_check("b", false, Some("Postgres only")), a_check("c", true, None)]);
        assert_eq!(ok.summary(), "2 of 2 applicable checks passed; 1 not applicable to this profile");
        assert!(passes(&governance_rows(&base(3, Some(1)), &ok)));
        // More checks left out than the baselines allow, an applicable check failing, a check missing.
        assert!(!passes(&governance_rows(&base(3, Some(0)), &ok)));
        assert!(!passes(&governance_rows(&base(3, Some(1)), &report(vec![a_check("a", false, None), a_check("b", false, Some("Postgres only")), a_check("c", true, None)]))));
        assert!(!passes(&governance_rows(&base(4, Some(1)), &ok)));
        // A report written before the field existed has no profile: nothing may be left out.
        assert!(!passes(&governance_rows(&base(3, Some(1)), &GovernanceReport { profile: String::new(), ..ok })));
    }

    fn a_run(degraded: usize, allowed: bool) -> Summary {
        let question = |d: bool| crate::runner::QuestionResult {
            id: "q".into(),
            qtype: "t".into(),
            abstention: false,
            metrics: if d && !allowed { Default::default() } else { [("session/recall_all@5".to_string(), if d { 0.0 } else { 1.0 })].into() },
            recall_ms: 1.0,
            search_ms: 1.0,
            embed_ms: 1.0,
            top_sessions: vec![],
            qa: None,
            degraded: d.then(|| "retrieval took longer than memory.recall_timeout_ms".to_string()),
            summaries_shown: 0,
        };
        let questions = (0..4).map(|i| question(i < degraded)).collect();
        let item = crate::runner::ItemResult { conv_id: "c".into(), sessions: 1, rounds: 1, ingest_ms: 1.0, questions, enrich: None, consolidated: None };
        let mut s: Summary = serde_json::from_value(serde_json::json!({
            "run_id": "r", "label": null, "dataset": "d", "created_at": "2026-11-28T00:00:00Z", "wall_seconds": 1.0,
            "config": { "memhouse_version": "0", "embedder": "e", "reranker": null, "mode": "hybrid", "candidates_per_retriever": 100, "rrf_k": 60.0,
                        "keyword_weight": 1.0, "vector_weight": 1.0, "concurrency": 1, "selection": "all", "answer_model": null, "judge_model": null,
                        "answer_k": null, "host": "h" }
        }))
        .unwrap();
        s.results = Some(crate::runner::aggregate(&[item], 1.0, 1, allowed));
        s
    }

    /// G38: a run with degraded recalls fails the guard, with a row that says why. Refused, its
    /// quality metrics are missing (and fail too); allowed, they are scored and the row still fails.
    #[test]
    fn a_run_with_degraded_recalls_fails_the_guard() {
        let quality = CheckBase { metric: "session/recall_all@5".into(), baseline: 0.2, max_drop: Some(0.1), max_rise_pct: None, min_rise: None, max: None };
        let clean = a_run(0, false);
        assert!(degraded_row("locomo", &clean).is_none() && judge(&quality, metric(&clean, &quality.metric)).1);

        let refused = a_run(2, false);
        let row = degraded_row("locomo", &refused).expect("a row");
        assert!(!row.pass && row.value == Some(2.0) && row.metric == "degraded recalls" && row.limit.starts_with('0'));
        assert_eq!(metric(&refused, &quality.metric), None);
        assert!(!judge(&quality, metric(&refused, &quality.metric)).1);
        // The report of the refused run says so and shows no quality table.
        let md = crate::report::markdown(&refused);
        assert!(
            md.contains("## Not scored") && md.contains("2 of 4 recalls were degraded") && !md.contains("## Retrieval quality") && md.contains("## Latency and throughput"),
            "{md}"
        );

        // Only the questions asked again with summaries.
        let mut second = a_run(0, false);
        let after = Box::new(a_run(1, false).results.unwrap());
        second.results.as_mut().unwrap().consolidation = Some(crate::runner::ConsolidationTally {
            summaries: 1,
            sources: 5,
            unsummarised: 0,
            refused: 0,
            failed: 0,
            cost_usd: 0.0,
            unpriced: 3,
            shown: 0,
            lost: 0,
            gained: 0,
            qa_change: None,
            after,
        });
        assert!(degraded_row("locomo", &second).is_some_and(|r| !r.pass && r.value == Some(1.0)));
        assert!(crate::report::markdown(&second).contains("$0.0000 without 3 calls whose cost is not known"));

        let allowed = a_run(2, true);
        assert!(judge(&quality, metric(&allowed, &quality.metric)).1, "scored as misses: 0.5 is above the limit");
        assert!(degraded_row("locomo", &allowed).is_some_and(|r| !r.pass));
        let md = crate::report::markdown(&allowed);
        assert!(md.contains("scored as they came back (`--allow-degraded`)") && md.contains("## Retrieval quality"), "{md}");
    }

    /// G24 (TPL-08): a budget is an absolute limit, whatever the baseline says, and a missing
    /// value fails it like any other check.
    #[test]
    fn a_budget_fails_above_its_limit_whatever_the_baseline() {
        let budget = |baseline: f64| CheckBase { metric: crate::suites::CONVERSATION_MS.into(), baseline, max_drop: None, max_rise_pct: None, min_rise: None, max: Some(1200.0) };
        assert_eq!(judge(&budget(170.0), Some(1199.0)), ("≤ 1200.0".to_string(), true));
        assert!(!judge(&budget(170.0), Some(1201.0)).1 && !judge(&budget(5000.0), Some(1201.0)).1);
        assert!(!judge(&budget(170.0), None).1);
        assert!(is_latency(crate::suites::CONVERSATION_MS), "a timing: rerun once when it alone fails, and not gated under --skip-latency");
    }

    #[test]
    fn baselines_file_still_parses() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/baselines.json")).unwrap();
        let b: Baselines = serde_json::from_str(&text).unwrap();
        assert!(b.governance.min_checks > 0 && !b.governance.max_not_applicable.contains_key("postgres"));
    }
}
