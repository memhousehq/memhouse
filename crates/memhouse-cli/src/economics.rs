// SPDX-License-Identifier: Apache-2.0
//! `memhouse usage` and `memhouse budget` (G25; ECON-01, ECON-06): the tenant's usage meter,
//! and the operator's command that sets a tenant's model budget and storage quotas.

use clap::Subcommand;
use memhouse_core::economics::{BudgetState, Limit, UsageQuery, UsageReport};
use memhouse_core::Engine;

#[derive(Subcommand)]
pub enum BudgetCmd {
    /// Show the tenant's model budget and storage quotas, and where it stands in the period
    Show {
        /// The tenant (default: the configured one)
        #[arg(long)]
        tenant: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Set the tenant's model budget or storage quotas; audited with who and why
    Set {
        /// The tenant (default: the configured one)
        #[arg(long)]
        tenant: Option<String>,
        /// Model spend per period in USD, or `default` ([budgets] spend_usd) or `unlimited`
        #[arg(long)]
        spend_usd: Option<String>,
        /// Records the tenant may store, or `default` or `unlimited`
        #[arg(long)]
        max_records: Option<String>,
        /// Bytes of record content the tenant may store, or `default` or `unlimited`
        #[arg(long)]
        max_bytes: Option<String>,
        /// Why (kept in the budget and the audit log)
        #[arg(long)]
        reason: String,
        /// Who makes the change, for the audit log
        #[arg(long, default_value = "cli")]
        by: String,
    },
}

/// What `budget set` was asked, read before anything is opened: a value that is not a limit
/// is refused with nothing changed.
pub struct BudgetArgs {
    pub tenant: Option<String>,
    pub spend: Option<Limit>,
    pub records: Option<Limit>,
    pub bytes: Option<Limit>,
    pub reason: String,
    pub by: String,
}

fn limit_of(flag: &str, value: &str, usd: bool) -> anyhow::Result<Limit> {
    match value.trim() {
        "default" => Ok(Limit::Default),
        "unlimited" => Ok(Limit::Unlimited),
        v if usd => {
            let n: f64 = v.parse().map_err(|_| anyhow::anyhow!("{flag} takes an amount in USD, `default` or `unlimited`, not {v:?}"))?;
            anyhow::ensure!(n.is_finite() && n >= 0.0, "{flag} is not negative");
            Ok(Limit::Capped(memhouse_core::economics::micro_usd(n) as u64))
        }
        v => Ok(Limit::Capped(v.parse().map_err(|_| anyhow::anyhow!("{flag} takes a whole number, `default` or `unlimited`, not {v:?}"))?)),
    }
}

impl BudgetArgs {
    pub fn read(
        tenant: Option<String>,
        spend_usd: Option<String>,
        max_records: Option<String>,
        max_bytes: Option<String>,
        reason: String,
        by: String,
    ) -> anyhow::Result<BudgetArgs> {
        anyhow::ensure!(!reason.trim().is_empty(), "--reason says why the budget is changed: it is kept in the audit log");
        anyhow::ensure!(!by.trim().is_empty(), "--by names who makes the change");
        let spend = spend_usd.as_deref().map(|v| limit_of("--spend-usd", v, true)).transpose()?;
        let records = max_records.as_deref().map(|v| limit_of("--max-records", v, false)).transpose()?;
        let bytes = max_bytes.as_deref().map(|v| limit_of("--max-bytes", v, false)).transpose()?;
        anyhow::ensure!(spend.is_some() || records.is_some() || bytes.is_some(), "name at least one limit: --spend-usd, --max-records or --max-bytes");
        Ok(BudgetArgs { tenant, spend, records, bytes, reason, by })
    }
}

fn limit_text(l: Option<f64>, unit: &str) -> String {
    match l {
        Some(v) if unit == "$" => format!("${v:.4}"),
        Some(v) => format!("{v:.0} {unit}"),
        None => "no limit".into(),
    }
}

fn print_budget(b: &BudgetState) {
    let s = &b.spend;
    println!("period   {} to {} (UTC)", b.period_start.format("%Y-%m-%d %H:%M"), b.period_end.format("%Y-%m-%d %H:%M"));
    println!(
        "spend    ${:.4} spent, ${:.4} reserved of {} ({}){}",
        s.spent_usd,
        s.reserved_usd,
        limit_text(s.limit_usd, "$"),
        s.limit_source,
        s.used_pct.map(|p| format!(": {p:.1}%")).unwrap_or_default()
    );
    println!("         {} calls, {} unpriced, {} failed, {} refused", s.calls, s.unpriced_calls, s.failed_calls, s.refused_calls);
    if s.expired_usd > 0.0 {
        println!("         ${:.4} of the spend is reservations that were never settled, charged in full", s.expired_usd);
    }
    println!("stage    {}", serde_json::to_value(b.stage).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default());
    for (what, since) in [
        ("deferrable work (consolidation) is deferred", b.deferring_since),
        ("the large model is not used", b.lowered_since),
        ("no model is called (governance and writes are not affected)", b.capped_since),
    ] {
        if let Some(t) = since {
            println!("         {what} since {}", t.format("%Y-%m-%d %H:%M UTC"));
        }
    }
    if b.deferred_jobs > 0 {
        println!("         {} extraction job(s) wait for the next period or for room under the quota", b.deferred_jobs);
    }
    let q = &b.quota;
    println!(
        "storage  {} records of {}, {} bytes of {}{}",
        q.records,
        limit_text(q.max_records.map(|v| v as f64), "records"),
        q.bytes,
        limit_text(q.max_bytes.map(|v| v as f64), "bytes"),
        if q.exceeded { ": at the quota, new writes are refused" } else { "" }
    );
}

pub async fn budget_show(eng: &Engine, tenant: Option<String>, json: bool) -> anyhow::Result<()> {
    let tenant = tenant.unwrap_or_else(|| eng.cfg.memory.tenant.clone());
    let state = eng.budget_state(&tenant).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "tenant": tenant, "own": eng.store.budget_get(&tenant).await?, "state": state }))?);
        return Ok(());
    }
    println!("tenant   {tenant}");
    match eng.store.budget_get(&tenant).await? {
        Some(b) => println!("set      {} by {}: {}", b.updated_at.format("%Y-%m-%d %H:%M UTC"), b.updated_by, b.reason),
        None => println!("set      never: the defaults of [budgets] apply"),
    }
    print_budget(&state);
    Ok(())
}

pub async fn budget_set(eng: &Engine, a: BudgetArgs) -> anyhow::Result<()> {
    let tenant = a.tenant.unwrap_or_else(|| eng.cfg.memory.tenant.clone());
    eng.budget_set(&tenant, a.spend, a.records, a.bytes, &a.by, &a.reason).await?;
    println!("✓ budget of {tenant} changed (audited as budget.set)");
    print_budget(&eng.budget_state(&tenant).await?);
    Ok(())
}

/// What `memhouse usage` was asked, read before anything is opened.
pub fn usage_query(from: Option<String>, to: Option<String>, by_agent: bool) -> anyhow::Result<UsageQuery> {
    let time = |flag: &str, v: Option<String>| {
        v.map(|v| {
            chrono::DateTime::parse_from_rfc3339(&v)
                .map(|t| t.with_timezone(&chrono::Utc))
                .map_err(|_| anyhow::anyhow!("{flag} takes a time such as 2026-12-01T00:00:00Z, not {v:?}"))
        })
        .transpose()
    };
    let q = UsageQuery { from: time("--from", from)?, to: time("--to", to)?, group_by: by_agent.then(|| "agent".to_string()) };
    if let (Some(f), Some(t)) = (q.from, q.to) {
        anyhow::ensure!(t > f, "--to is after --from");
    }
    Ok(q)
}

fn print_totals(indent: &str, t: &memhouse_core::economics::UsageTotals) {
    for o in &t.operations {
        println!("{indent}{:<10} {:<16} {}", o.op, o.outcome, o.count);
    }
    for m in &t.model {
        println!(
            "{indent}model {:<14} {:<5} {} calls, {} in / {} out tokens, ${:.6}{}{}{}",
            m.purpose,
            m.tier,
            m.calls,
            m.input_tokens,
            m.output_tokens,
            m.cost_usd,
            if m.unpriced_calls > 0 { format!(", {} unpriced (not in the cost)", m.unpriced_calls) } else { String::new() },
            if m.failed_calls > 0 { format!(", {} failed", m.failed_calls) } else { String::new() },
            if m.refused_calls > 0 { format!(", {} refused by the budget", m.refused_calls) } else { String::new() },
        );
    }
    println!("{indent}recalls {}, tokens injected {}", t.recalls, t.tokens_injected);
    println!(
        "{indent}estimates: about {} tokens and {} turns avoided (from {} source tokens; {} recalls cut at {} tokens)",
        t.estimates.tokens_avoided, t.estimates.turns_avoided, t.estimates.inputs.source_tokens, t.estimates.inputs.capped_recalls, t.estimates.inputs.avoided_tokens_cap
    );
}

pub async fn usage(eng: &Engine, tenant: Option<String>, q: UsageQuery, json: bool) -> anyhow::Result<()> {
    let tenant = tenant.unwrap_or_else(|| eng.cfg.memory.tenant.clone());
    let r: UsageReport = eng.usage_report(&tenant, &q).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&r)?);
        return Ok(());
    }
    println!("usage of {} from {} to {} (UTC)", r.tenant, r.coverage.from.format("%Y-%m-%d %H:%M"), r.coverage.to.format("%Y-%m-%d %H:%M"));
    print_totals("  ", &r.totals);
    println!("  model cost ${:.6}{}", r.totals.model_cost_usd, if r.totals.unpriced_calls > 0 { " (calls without a cost are not in it)" } else { "" });
    if let Some(s) = &r.storage {
        println!("  storage: {} records, {} bytes of content ({})", s.records, s.bytes, s.source);
    }
    for a in r.by_agent.iter().flatten() {
        println!("\n  {}", a.principal);
        print_totals("    ", &a.totals);
    }
    println!();
    print_budget(&r.budget);
    println!();
    for n in &r.coverage.notes {
        println!("note: {n}");
    }
    Ok(())
}
