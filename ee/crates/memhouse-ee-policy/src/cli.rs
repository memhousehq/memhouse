// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! `memhouse-ee layers …`: policy layers on the command line. Like `memhouse policy`, it holds
//! the database credentials, so it acts as the operator; approvals and rollbacks still name the
//! person who made them, and every change is audited.

use crate::*;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use memhouse_cli::Extra;
use memhouse_core::policy::{violations_error, PolicyTarget, SpecStatus};
use memhouse_core::{Config, Engine};
use std::path::{Path, PathBuf};

/// The command `layers`, for [`memhouse_cli::main_with`].
pub fn command() -> Extra {
    Extra {
        command: Cli::command(),
        run: |args, config| {
            Box::pin(async move {
                let cli = Cli::from_arg_matches(&args)?;
                let engine = memhouse_cli::engine(Config::load(config.as_deref())?).await?;
                run(&engine, cli).await
            })
        },
    }
}

/// Policy layers: a team's or an agent's own policy, over the tenant's
#[derive(Parser)]
#[command(name = "layers")]
struct Cli {
    #[command(flatten)]
    of: Of,
    #[command(subcommand)]
    cmd: LayersCmd,
}

#[derive(Args)]
struct Of {
    /// Tenant (default: the configured one)
    #[arg(long, global = true)]
    tenant: Option<String>,
    /// A team's layer of the tenant's policy instead of the tenant-wide policy
    #[arg(long, global = true)]
    team: Option<String>,
    /// An agent's layer (a principal id, e.g. agent:support-bot)
    #[arg(long, global = true)]
    agent: Option<String>,
}

#[derive(Subcommand)]
enum LayersCmd {
    /// What runs in the layer, its versions and its activations; without a layer, the tenant's policy and every layer under it
    Status,
    /// Compile a spec (TOML or JSON) over the other layers, without storing it
    Validate { file: PathBuf },
    /// Compare two policies of a layer: by default the running one and a spec file
    Diff {
        /// A spec file to compare (not stored)
        file: Option<PathBuf>,
        /// `default` (the layer removed) or a version (default: the running policy)
        #[arg(long)]
        from: Option<String>,
        /// `default` or a version, instead of a file
        #[arg(long)]
        to: Option<String>,
    },
    /// Evaluate a spec against recent traffic and the evaluation suites; nothing changes but one audit event
    DryRun {
        file: PathBuf,
        /// How far back the traffic is read: 7d, 36h, 90m or seconds (default 7d, at most 90d)
        #[arg(long)]
        since: Option<String>,
        /// The most records read, newest first (default 2000, at most 20000)
        #[arg(long)]
        limit: Option<usize>,
        /// A query to ask under both policies, besides the suites' questions and the recorded recalls (repeatable)
        #[arg(long = "query")]
        query: Vec<String>,
        /// A file of such queries, one a line
        #[arg(long)]
        queries: Option<PathBuf>,
        /// A subject to ask them of (repeatable; default: the subjects the window wrote to most)
        #[arg(long = "subject")]
        subject: Vec<String>,
        /// The most recalls asked under each policy (default 50, at most 200)
        #[arg(long)]
        max_probes: Option<usize>,
        /// Seconds the write and recall passes may take (default 120, at most 900)
        #[arg(long)]
        budget_secs: Option<u64>,
        /// Leave the regression gate out: no suite is replayed
        #[arg(long)]
        no_gate: bool,
        /// Show the start of each sampled record and the text of recorded and suite queries
        #[arg(long)]
        show_content: bool,
        /// The whole report as JSON
        #[arg(long)]
        json: bool,
        /// Who runs it, named in the audit event (default: cli:$USER)
        #[arg(long)]
        by: Option<String>,
    },
    /// Store a spec as the next version; it runs only once approved
    Propose {
        file: PathBuf,
        /// Why the change is proposed
        #[arg(long)]
        note: Option<String>,
        /// Who proposes it (default: cli:$USER)
        #[arg(long)]
        by: Option<String>,
    },
    /// Approve a proposed version and activate it in its layer
    Approve {
        /// The version, e.g. 3 or v3
        version: String,
        /// The approver's name, recorded with the version and in the audit log
        #[arg(long)]
        approver: String,
        /// Approve although the version overrides settings of lower layers: its stricter values win
        #[arg(long)]
        accept_conflicts: bool,
    },
    /// Activate an earlier policy of the layer: --to a version or `default`, else the one active before
    Rollback {
        #[arg(long)]
        to: Option<String>,
        /// Who rolls back, recorded in the audit log
        #[arg(long)]
        approver: String,
    },
    /// Print a stored version as TOML, with its conflicts with the layers active now
    Show { version: String },
    /// Where the tenant's active layers set one field differently, and which layer wins
    Conflicts,
    /// The merged policy of a principal (or of --team and --agent), with the layer each setting comes from
    Effective {
        /// A principal id: its team's layer and its own are merged over the tenant's policy
        #[arg(long)]
        principal: Option<String>,
        /// The whole compiled policy as JSON instead of the settings that layers changed
        #[arg(long)]
        json: bool,
    },
}

fn read_spec(file: &Path) -> anyhow::Result<LayerSpec> {
    let text = std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("reading {}: {e}", file.display()))?;
    LayerSpec::parse(&text)
}

/// `7d`, `36h`, `90m`, `45s` or a number of seconds.
fn seconds(s: &str) -> anyhow::Result<u64> {
    let s = s.trim();
    let (n, unit) = match s.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => (&s[..i], c),
        _ => (s, 's'),
    };
    let per = match unit {
        'd' => 86_400,
        'h' => 3_600,
        'm' => 60,
        's' => 1,
        _ => anyhow::bail!("{s:?} is not a duration: write 7d, 36h, 90m or a number of seconds"),
    };
    n.parse::<u64>().ok().and_then(|n| n.checked_mul(per)).ok_or_else(|| anyhow::anyhow!("{s:?} is not a duration: write 7d, 36h, 90m or a number of seconds"))
}

fn age(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s} s"),
        s if s < 7_200 => format!("{} min", s / 60),
        s if s < 172_800 => format!("{} h", s / 3_600),
        s => format!("{} days", s / 86_400),
    }
}

/// What an approver reads about a version's dry run.
/// `unread`: the audit log, where dry runs are kept, could not be read.
fn dry_run_line(d: Option<&PolicyDryRunSummary>, unread: bool) -> String {
    match d {
        _ if unread => "the dry runs of this spec could not be read; the log says why".into(),
        Some(d) => format!("dry run {} ago by {}: {}", age(d.age_secs()), d.by, d.line()),
        None => "no dry run of this spec (`memhouse-ee layers dry-run FILE`)".into(),
    }
}

fn operator(by: Option<String>) -> String {
    by.unwrap_or_else(|| format!("cli:{}", std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "operator".into())))
}

fn version(s: &str) -> anyhow::Result<u32> {
    match PolicyTarget::parse(s)? {
        PolicyTarget::Version(n) => Ok(n),
        PolicyTarget::Default => anyhow::bail!("name a version, e.g. 3"),
    }
}

fn print_conflicts(conflicts: &[PolicyConflict]) {
    for c in conflicts {
        println!("  {}", c.path);
        println!("    {:<24} {}", c.upper, c.upper_value);
        println!("    {:<24} {}", c.lower, c.lower_value);
        if c.potential {
            // The agent is not in the team now: nothing is overridden today.
            println!("    {} would win ({}) if the agent is or becomes a member of the team: {}", c.winner, c.rule.as_str(), c.effective);
        } else {
            println!("    {} wins ({}): {}", c.winner, c.rule.as_str(), c.effective);
        }
        println!("    {}", c.reason);
    }
}

fn of_layer(layer: &Layer) -> String {
    match layer {
        Layer::Org => String::new(),
        l => format!(", layer {}", l.label()),
    }
}

async fn run(eng: &Engine, cli: Cli) -> anyhow::Result<()> {
    let Cli { of: Of { tenant, team, agent }, cmd } = cli;
    let layers = Layers::of(eng);
    let tenant = tenant.unwrap_or_else(|| eng.cfg.memory.tenant.clone());
    // `effective` takes a team and an agent together; every other command is about one layer.
    let layer = match &cmd {
        LayersCmd::Effective { .. } => Layer::Org,
        _ => Layer::new(team.as_deref(), agent.as_deref())?,
    };
    match cmd {
        LayersCmd::Validate { file } => {
            let spec = read_spec(&file)?.in_layer(&layer)?;
            let v = layers.validate(&tenant, &spec).await?;
            if !v.conflicts.is_empty() {
                println!("conflicts with other layers ({}):", v.conflicts.len());
                print_conflicts(&v.conflicts);
            }
            match v.compiled {
                Some(c) if v.valid => println!("✓ {} compiles for tenant {tenant}{} ({})", file.display(), of_layer(&spec.layer()), c.version),
                _ => return Err(violations_error(&v.violations)),
            }
        }
        LayersCmd::Status => {
            let LayeredStatus { status: s, layers: under, dry_runs, dry_runs_unread, .. } = layers.status(&tenant, &layer).await?;
            let what = match &layer {
                Layer::Org => format!("tenant {tenant}"),
                l => format!("tenant {tenant}, layer {}", l.label()),
            };
            match (s.active, &layer) {
                (Some(n), _) => println!("{what}: v{n} active, running {}", s.running.version),
                (None, Layer::Org) => println!("{what}: default policy (configuration), running {}", s.running.version),
                (None, _) => println!("{what}: no policy of its own, running {}", s.running.version),
            }
            if let Some(w) = &s.warning {
                println!("! {w}");
            }
            if dry_runs_unread {
                println!("! {}", dry_run_line(None, true));
            }
            if !s.specs.is_empty() {
                println!("\nversions:");
            }
            for r in &s.specs {
                let approved = match (&r.approved_by, r.approved_at) {
                    (Some(b), Some(at)) => format!(", approved by {b} {}", at.format("%Y-%m-%d %H:%M")),
                    _ => String::new(),
                };
                let dry_run = dry_runs.get(&r.version).map(|d| format!(", dry run {} ago (gate {})", age(d.age_secs()), d.gate.replace('_', " "))).unwrap_or_default();
                let mark = if s.active == Some(r.version) { "*" } else { " " };
                println!(
                    "{mark} v{:<4} {:<9} {:<24} proposed by {} {}{approved}{dry_run}",
                    r.version,
                    r.status.as_str(),
                    r.name,
                    r.proposed_by,
                    r.proposed_at.format("%Y-%m-%d %H:%M")
                );
            }
            if !s.history.is_empty() {
                println!("\nactivations (newest first):");
            }
            for a in &s.history {
                let what = a.version.map(|v| format!("v{v}")).unwrap_or_else(|| "default".into());
                println!("  {} {:<8} {:<8} by {:<20} {}", a.at.format("%Y-%m-%d %H:%M:%S"), a.action, what, a.by, a.compiled);
            }
            if !under.is_empty() {
                println!("\nlayers (see each with --team or --agent):");
            }
            for l in &under {
                let over = if l.overridden.is_empty() { String::new() } else { format!(", {} setting(s) overridden by a stricter layer", l.overridden.len()) };
                println!("  {:<32} v{:<4} {}{over}", l.layer, l.version, l.name);
                if let Some(w) = &l.warning {
                    println!("  ! {w}");
                }
            }
        }
        LayersCmd::Diff { file, from, to } => {
            let spec = file.as_deref().map(read_spec).transpose()?.map(|s| s.in_layer(&layer)).transpose()?;
            anyhow::ensure!(spec.is_some() != to.is_some(), "give a spec file or --to, not both");
            let (team, agent) = match &layer {
                Layer::Team(t) => (Some(t.clone()), None),
                Layer::Agent(a) => (None, Some(a.clone())),
                Layer::Org => (None, None),
            };
            let d = layers.diff(&tenant, &LayerDiffRequest { from, to, spec, team, agent }).await?;
            println!("{} → {}", d.from, d.to);
            if d.changes.is_empty() {
                println!("  no differences");
            }
            for c in d.changes {
                println!("  {}: {} → {}", c.path, c.from, c.to);
            }
        }
        LayersCmd::DryRun { file, since, limit, query, queries, subject, max_probes, budget_secs, no_gate, show_content, json, by } => {
            let spec = read_spec(&file)?.in_layer(&layer)?;
            let mut all = query;
            if let Some(f) = queries {
                let text = std::fs::read_to_string(&f).map_err(|e| anyhow::anyhow!("reading {}: {e}", f.display()))?;
                all.extend(text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from));
            }
            let req = PolicyDryRunRequest {
                since_secs: since.as_deref().map(seconds).transpose()?,
                limit,
                queries: all,
                subjects: subject,
                max_probes,
                budget_secs,
                gate: no_gate.then_some(false),
                show_content,
                ..PolicyDryRunRequest::new(spec)
            };
            // Differences are the report, not a failure: the command fails only when the
            // candidate does not compile or the dry run could not be made.
            let r = layers.dry_run(&tenant, &req, &operator(by)).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                println!("{}", r.text());
                println!("\nNothing was changed; one audit event (policy.dry_run) records this run. Propose the spec with `memhouse-ee layers propose {}`.", file.display());
            }
        }
        LayersCmd::Propose { file, note, by } => {
            let spec = read_spec(&file)?.in_layer(&layer)?;
            let by = operator(by);
            let r = layers.propose(&tenant, &spec, &by, note.as_deref()).await?;
            println!("proposed v{} ({}) for tenant {tenant}{}", r.record.version, r.record.name, of_layer(&spec.layer()));
            if !r.conflicts.is_empty() {
                println!("conflicts with other layers ({}):", r.conflicts.len());
                print_conflicts(&r.conflicts);
            }
            println!("{}", dry_run_line(r.dry_run.as_ref(), r.dry_runs_unread));
            println!(
                "Review it with `memhouse-ee layers show {0} --tenant {tenant}`; activate it with `memhouse-ee layers approve {0} --tenant {tenant} --approver <name>`",
                r.record.version
            );
        }
        LayersCmd::Approve { version: v, approver, accept_conflicts } => {
            let n = version(&v)?;
            // The version names its layer; a flag that says otherwise is a mistake.
            let r = eng.policy_source.spec(&tenant, n).await?.ok_or_else(|| anyhow::anyhow!("policy v{n} not found"))?;
            let own = Layer::of_stored(&r.spec);
            anyhow::ensure!(layer == Layer::Org || layer == own, "policy v{n} is not a version of the {} layer", layer.label());
            // What the approver is approving on: said before the approval, whatever it answers.
            let (dry_runs, unread) = layers.dry_runs_shown(&tenant, std::slice::from_ref(&r)).await;
            println!("{}", dry_run_line(dry_runs.get(&r.spec_hash), unread));
            let c = layers.approve(&tenant, n, &approver, accept_conflicts).await?;
            println!("✓ v{n} approved by {approver} and active for tenant {tenant}{}: {}", of_layer(&own), c.version);
        }
        LayersCmd::Rollback { to, approver } => {
            let to = to.as_deref().map(PolicyTarget::parse).transpose()?;
            let c = layers.rollback(&tenant, &layer, to, &approver).await?;
            // The rollback is done: a failure to read what it went back to is not one of it.
            let what = match (layers.status(&tenant, &layer).await.map(|s| s.status.active), &layer) {
                (Ok(Some(v)), _) => format!("v{v}"),
                (Ok(None), Layer::Org) => "the default policy".into(),
                (Ok(None), _) => "no policy of its own".into(),
                (Err(e), _) => {
                    eprintln!("warning: the rollback is done, but the layer's status could not be read: {e:#}");
                    "an earlier policy".into()
                }
            };
            println!("✓ rolled back to {what} for tenant {tenant}{}: {}", of_layer(&layer), c.version);
        }
        LayersCmd::Show { version: v } => {
            let LayerVersion { record: r, conflicts, dry_run, dry_runs_unread, .. } = layers.version(&tenant, version(&v)?).await?;
            let spec: LayerSpec = serde_json::from_value(r.spec)?;
            let state = if r.status == SpecStatus::Approved { format!("approved by {}", r.approved_by.unwrap_or_default()) } else { "proposed".into() };
            println!("# v{}, {state}; proposed by {}{}", r.version, r.proposed_by, r.note.map(|n| format!(": {n}")).unwrap_or_default());
            println!("# {}", dry_run_line(dry_run.as_ref(), dry_runs_unread));
            for c in &conflicts {
                println!("# conflict now: {c}");
            }
            print!("{}", toml::to_string_pretty(&spec)?);
        }
        LayersCmd::Conflicts => {
            let r = layers.conflicts(&tenant, Some(&layer).filter(|l| **l != Layer::Org)).await?;
            match r.conflicts.len() {
                0 => println!("tenant {tenant}{}: no conflicts between active layers", of_layer(&layer)),
                n => println!("tenant {tenant}{}: {n} conflict(s) between active layers", of_layer(&layer)),
            }
            print_conflicts(&r.conflicts);
            for w in &r.warnings {
                println!("! {w}");
            }
        }
        LayersCmd::Effective { principal, json } => {
            let e = match &principal {
                Some(_) if team.is_some() || agent.is_some() => anyhow::bail!("give --principal, or --team and --agent, not both"),
                Some(id) => layers.effective_principal(&tenant, id).await?,
                None => layers.effective(&tenant, team.as_deref(), agent.as_deref()).await?,
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&e)?);
                return Ok(());
            }
            let who = [e.team.as_ref().map(|t| format!("team {t}")), e.agent.as_ref().map(|a| format!("agent {a}"))].into_iter().flatten().collect::<Vec<_>>().join(", ");
            println!("tenant {tenant}{}: running {}", if who.is_empty() { String::new() } else { format!(", {who}") }, e.policy.version);
            let merged: Vec<String> = e
                .policy
                .policy
                .layers
                .iter()
                .filter_map(|l| serde_json::from_value::<LayerRef>(l.clone()).ok())
                .map(|l| format!("{} v{}", l.layer, l.version.unwrap_or_default()))
                .collect();
            let org = e.policy.policy.spec.as_ref().and_then(|s| s.version).map(|v| format!("org v{v}")).unwrap_or_else(|| "org (the default policy)".into());
            println!("layers: {}", std::iter::once(org).chain(merged).collect::<Vec<_>>().join(", then "));
            for w in &e.warnings {
                println!("! {w}");
            }
            println!("\nsettings a policy layer decides (the rest is the configuration's; --json prints all):");
            for f in e.fields.iter().filter(|f| f.layer != "config") {
                println!("  {:<44} {:<28} {}", f.path, f.value.to_string(), f.layer);
            }
            if !e.conflicts.is_empty() {
                println!("\nconflicts between these layers ({}):", e.conflicts.len());
                print_conflicts(&e.conflicts);
            }
        }
    }
    Ok(())
}
