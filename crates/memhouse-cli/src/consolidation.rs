// SPDX-License-Identifier: Apache-2.0
//! `memhouse consolidate` (G25; MEM-06, ECON-05): the operator's side of consolidation.

use clap::Subcommand;
use memhouse_core::consolidation::ConsolidationLimits;
use memhouse_core::Engine;
use uuid::Uuid;

#[derive(Subcommand)]
pub enum ConsolidateCmd {
    /// Run one pass now, whatever the schedule's window says ([consolidation] must be enabled)
    Run {
        /// Stop after this many batches (one model call each)
        #[arg(long)]
        max_batches: Option<usize>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// The summaries there are, and the events that are due for one
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Remove a summary: its sources are recalled as before it was written
    Rollback {
        id: Uuid,
        /// Why (kept in the audit log)
        #[arg(long)]
        reason: String,
        /// Who rolls it back, for the audit log
        #[arg(long, default_value = "cli")]
        by: String,
    },
    /// Let events that were kept out (rolled back, refused) be summarised again
    Allow {
        /// Only this subject's (default: all of the tenant's)
        #[arg(long)]
        subject: Option<String>,
        #[arg(long, default_value = "cli")]
        by: String,
    },
}

pub async fn run(eng: &Engine, cmd: ConsolidateCmd) -> anyhow::Result<()> {
    let tenant = eng.cfg.memory.tenant.clone();
    match cmd {
        ConsolidateCmd::Run { max_batches, json } => {
            memhouse_models::consolidation_key(&eng.cfg)?;
            let r = eng.consolidate(&ConsolidationLimits { max_batches, ..Default::default() }).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
                return Ok(());
            }
            if r.busy {
                println!("another pass is running; nothing was done");
                return Ok(());
            }
            println!("✓ {} summaries of {} events in {} batches (${:.4})", r.summaries, r.sources, r.batches, r.cost_usd);
            if r.withdrawn + r.refused + r.outrun + r.failed > 0 {
                println!("  {} withdrawn summaries removed, {} batches refused, {} outrun by a change, {} failed", r.withdrawn, r.refused, r.outrun, r.failed);
            }
            if let Some(why) = &r.stopped {
                println!("  stopped early: {why}");
            }
            println!("  {} events still due", r.backlog.records);
        }
        ConsolidateCmd::Status { json } => {
            let (counts, backlog) = (eng.store.consolidation_counts(&tenant).await?, eng.consolidation_backlog(&tenant).await?);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "tenant": tenant, "enabled": eng.cfg.consolidation.enabled, "counts": counts, "backlog": backlog }))?
                );
                return Ok(());
            }
            println!("enabled    {}", eng.cfg.consolidation.enabled);
            println!("summaries  {} of {} events", counts.summaries, counts.sources);
            println!("kept out   {} events (rolled back, forgotten or refused)", counts.kept_out);
            println!("backlog    {} events{}", backlog.records, backlog.oldest.map(|t| format!(", the oldest stored {}", t.format("%Y-%m-%d %H:%M UTC"))).unwrap_or_default());
        }
        ConsolidateCmd::Rollback { id, reason, by } => {
            let n = eng.consolidation_rollback(&tenant, id, &by, &reason).await?;
            println!("✓ summary {id} removed; its {n} sources are recalled as before and are not summarised again (memhouse consolidate allow)");
        }
        ConsolidateCmd::Allow { subject, by } => {
            let n = eng.consolidation_allow(&tenant, subject.as_deref(), &by).await?;
            println!("✓ {n} events may be summarised again");
        }
    }
    Ok(())
}
