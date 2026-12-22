// SPDX-License-Identifier: Apache-2.0
//! `memhouse eval …`: a tenant's evaluation suites (G13, QUAL-04 and QUAL-05). Suites stored
//! here are replayed before a policy is approved, and on demand; every replay is kept with the
//! policy version it ran under. The CLI holds the database credentials, so it acts as the
//! operator; adding and removing a suite is audited.

use clap::Subcommand;
use memhouse_core::eval::{EvalRun, EvalTrigger};
use memhouse_core::Engine;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum EvalCmd {
    /// Store a suite file (YAML or JSON) for the tenant, replacing one of the same name
    Add {
        file: PathBuf,
        /// Who adds it (default: cli:$USER)
        #[arg(long)]
        by: Option<String>,
    },
    /// The tenant's suites
    List,
    /// Remove a suite; its stored runs stay
    Remove {
        name: String,
        #[arg(long)]
        by: Option<String>,
    },
    /// Replay the tenant's suites (or one) under the running policy and store the results
    Run {
        /// Only this suite
        #[arg(long)]
        suite: Option<String>,
    },
    /// Stored replays, newest first, with the policy version each ran under
    Runs {
        #[arg(long)]
        suite: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print the runs as JSON
        #[arg(long)]
        json: bool,
    },
    /// Build a suite from a sample of the tenant's own memory: each sampled subject is a
    /// conversation, each record a turn that expects what the store did with it, each recorded
    /// recall a question. The file holds the records' text: see docs/evaluation.md
    Sample {
        /// Write the suite here as YAML
        #[arg(long)]
        out: PathBuf,
        /// Only these subjects (repeat the option); default: the most recently written ones
        #[arg(long = "subject")]
        subjects: Vec<String>,
        /// Only subjects that start with this, e.g. `customer:`
        #[arg(long)]
        prefix: Option<String>,
        /// Subjects to take, each one conversation
        #[arg(long, default_value_t = 500)]
        limit: usize,
        /// Records to take of a subject, its newest
        #[arg(long, default_value_t = 40)]
        max_turns: usize,
        /// Take questions from the recalls recorded in the last so many days (0: none)
        #[arg(long, default_value_t = 30)]
        question_days: i64,
        /// The suite's name
        #[arg(long, default_value = "own-sample")]
        name: String,
        /// Who samples (default: cli:$USER)
        #[arg(long)]
        by: Option<String>,
    },
    /// The regression gate for an engine or model change: replay every suite and compare with
    /// its last stored replay; exits with status 1 if quality fell past the limits
    Gate,
}

fn who(by: Option<String>) -> String {
    by.unwrap_or_else(|| format!("cli:{}", std::env::var("USER").unwrap_or_else(|_| "operator".into())))
}

fn pct(v: Option<f64>) -> String {
    v.map(|v| format!("{:5.1}", v * 100.0)).unwrap_or_else(|| "    –".into())
}

fn line(r: &EvalRun) -> String {
    let m = &r.metrics;
    format!(
        "{}  {:<24} {:<26} storage F1 {}  retrieval F1 {}  stale {}  contamination {}  {}",
        r.created_at.format("%Y-%m-%d %H:%M"),
        r.suite,
        r.policy_version,
        pct(m.storage_f1),
        pct(m.retrieval_f1),
        pct(m.stale_rate),
        pct(m.contamination_rate),
        r.trigger.as_str()
    )
}

pub async fn run(eng: &Engine, tenant: Option<String>, cmd: EvalCmd) -> anyhow::Result<()> {
    let tenant = tenant.unwrap_or_else(|| eng.cfg.memory.tenant.clone());
    match cmd {
        EvalCmd::Add { file, by } => {
            let suite = memhouse_bench::suites::load(&file)?;
            let s = eng.eval_suite_put(&tenant, &suite, &who(by)).await?;
            println!("✓ suite {} stored for tenant {tenant}: {} conversations, {} turns (hash {})", s.name, suite.conversations.len(), suite.turns(), &s.hash[..12]);
            println!("  it is replayed before every policy approval ([eval] gate) and by `memhouse eval run`");
        }
        EvalCmd::List => {
            let suites = eng.store.eval_suites(&tenant).await?;
            if suites.is_empty() {
                println!("tenant {tenant} has no evaluation suite (add one with `memhouse eval add <file>`)");
            }
            for s in suites {
                println!(
                    "{:<24} {:>5} conversations {:>6} turns  hash {}  added by {} {}",
                    s.name,
                    s.suite.conversations.len(),
                    s.suite.turns(),
                    &s.hash[..12],
                    s.created_by,
                    s.created_at.format("%Y-%m-%d")
                );
            }
        }
        EvalCmd::Remove { name, by } => {
            if eng.eval_suite_delete(&tenant, &name, &who(by)).await? {
                println!("✓ suite {name} removed");
            } else {
                anyhow::bail!("tenant {tenant} has no suite named {name}");
            }
        }
        EvalCmd::Run { suite } => {
            let suites: Vec<_> = eng.store.eval_suites(&tenant).await?.into_iter().filter(|s| suite.as_ref().is_none_or(|n| *n == s.name)).collect();
            anyhow::ensure!(!suites.is_empty(), "no suite to run for tenant {tenant}");
            for s in suites {
                let r = eng.eval_record(&tenant, &s.suite, None, EvalTrigger::Manual).await?;
                println!("{}", line(&r));
            }
        }
        EvalCmd::Runs { suite, limit, json } => {
            let runs = eng.store.eval_runs(&tenant, suite.as_deref(), limit.clamp(1, 1000)).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&runs)?);
            } else {
                for r in &runs {
                    println!("{}", line(r));
                }
            }
        }
        EvalCmd::Sample { out, subjects, prefix, limit, max_turns, question_days, name, by } => {
            // Refused before anything is read: a sample is never written over a file.
            anyhow::ensure!(!out.exists(), "{} exists: a sample is not written over a file", out.display());
            let opts = memhouse_core::eval::SampleOptions { name, subjects, prefix, limit, max_turns, question_days };
            let s = eng.eval_sample(&tenant, &opts, &who(by)).await?;
            let yaml = memhouse_bench::suites::to_yaml(&s.suite)?;
            write_private(&out, &yaml)?;
            println!(
                "✓ suite {} written to {}: {} subjects, {} records, {} questions from recorded recalls (hash {})",
                s.suite.name,
                out.display(),
                s.subjects,
                s.records,
                s.questions,
                &s.hash[..12]
            );
            if !s.skipped.is_empty() {
                println!("  left out: {}", s.skipped.iter().map(|(why, n)| format!("{n} {why}")).collect::<Vec<_>>().join(", "));
            }
            println!("  the file holds the text of those records and the recorded questions: keep it where the tenant's data may be");
            println!(
                "  `memhouse eval add {}` registers it; a registered suite is a copy that deleting a record or a subject does not reach (`memhouse eval remove {}`)",
                out.display(),
                s.suite.name
            );
        }
        EvalCmd::Gate => match eng.eval_gate_now(&tenant).await? {
            None => println!("nothing to compare with yet: the replays were stored as the reference"),
            Some(report) => {
                println!("{}", report.text(true));
                if !report.passed {
                    std::process::exit(1);
                }
            }
        },
    }
    Ok(())
}

/// Write a sampled suite for its owner only: it holds memory content.
fn write_private(path: &std::path::Path, text: &str) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
    fill(path, file, text)
}

/// Write `text` to the file this call created at `path`. If that fails, the file goes: part of
/// a suite is of no use, holds memory content, and would refuse the next attempt.
fn fill(path: &std::path::Path, mut file: impl std::io::Write, text: &str) -> anyhow::Result<()> {
    let written = file.write_all(text.as_bytes()).and_then(|()| file.flush());
    drop(file);
    written.map_err(|e| match std::fs::remove_file(path) {
        Ok(()) => anyhow::anyhow!("writing {}: {e}", path.display()),
        Err(left) => anyhow::anyhow!("writing {}: {e}; the incomplete file is still there: {left}", path.display()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk that takes a few bytes and is full then.
    struct Full(std::fs::File);
    impl std::io::Write for Full {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.0.metadata()?.len() > 0 {
                return Err(std::io::Error::other("no space left"));
            }
            self.0.write(&buf[..buf.len().min(4)])
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    #[test]
    fn a_sample_that_cannot_be_written_whole_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("own.yaml");
        let err = fill(&path, Full(std::fs::File::create_new(&path).unwrap()), "format: 1").unwrap_err();
        assert!(err.to_string().contains("no space left"), "{err}");
        assert!(!path.exists());
        // The next attempt is not refused by it, and a file that is there stays as it is.
        write_private(&path, "format: 1").unwrap();
        assert!(write_private(&path, "other").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "format: 1");
    }
}
