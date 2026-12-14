// SPDX-License-Identifier: Apache-2.0
//! `memhouse policy …`: behaviour policy specs (G08) and their layers (G24, POL-06). The CLI
//! holds the database credentials, so it acts as the operator; approvals and rollbacks still
//! name the person who made them, and every change is audited.

use clap::Subcommand;
use memhouse_core::policy::{self, Layer, PolicyConflict, PolicyDiffRequest, PolicySpec, PolicyTarget, SpecStatus};
use memhouse_core::{Config, Engine};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum PolicyCmd {
    /// The running policy, every spec version and the activations (with --team or --agent: of that layer)
    Status,
    /// Compile a spec (TOML or JSON) without storing it; the tenant-wide policy needs no database
    Validate { file: PathBuf },
    /// Compare two policies: by default the running one and a spec file
    Diff {
        /// A spec file to compare (not stored)
        file: Option<PathBuf>,
        /// `default` or a version (default: the running policy)
        #[arg(long)]
        from: Option<String>,
        /// `default` or a version, instead of a file
        #[arg(long)]
        to: Option<String>,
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
    /// Approve a proposed version and activate it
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
    /// Activate an earlier policy: --to a version or `default`, else the one active before
    Rollback {
        #[arg(long)]
        to: Option<String>,
        /// Who rolls back, recorded in the audit log
        #[arg(long)]
        approver: String,
    },
    /// Print a stored spec as TOML, or the running compiled policy as JSON
    Show { version: Option<String> },
    /// Where the tenant's active layers set one field differently, and which layer wins (with --team or --agent: that layer's)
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

fn read_spec(file: &Path) -> anyhow::Result<PolicySpec> {
    let text = std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("reading {}: {e}", file.display()))?;
    policy::parse_spec(&text)
}

fn version(s: &str) -> anyhow::Result<u32> {
    match PolicyTarget::parse(s)? {
        PolicyTarget::Version(n) => Ok(n),
        PolicyTarget::Default => anyhow::bail!("name a version, e.g. 3"),
    }
}

/// `validate` without a database: the spec is compiled against the configuration alone, so the
/// tenant-wide policy is checked in CI with nothing running. Returns false for a team's or
/// agent's spec that compiles on its own: it still has to be compared with the layers above it.
pub fn validate(cfg: &Config, tenant: Option<String>, team: &Option<String>, agent: &Option<String>, file: &Path) -> anyhow::Result<bool> {
    let spec = in_layer(read_spec(file)?, &Layer::new(team.as_deref(), agent.as_deref())?)?;
    let org = Layer::of(&spec.scope) == Layer::Org;
    // A layer belongs to the configured tenant unless the command names another, as every
    // command that reads the database takes it.
    let tenant = tenant.unwrap_or_else(|| if org { spec.scope.tenant.clone() } else { cfg.memory.tenant.clone() });
    match policy::compile(&spec, cfg, &tenant, None) {
        Ok(c) if org => {
            println!("✓ {} compiles for tenant {tenant} ({})", file.display(), c.version);
            for ch in policy::diff(&policy::default_policy(cfg, &tenant).policy, &c.policy).iter().filter(|c| !c.path.starts_with("spec")) {
                println!("  {}: {} → {}", ch.path, ch.from, ch.to);
            }
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(v) => Err(policy::violations_error(&v)),
    }
}

/// A spec for the layer the flags name: a file that names no layer takes the flag's, one that
/// names another is not silently moved.
fn in_layer(mut spec: PolicySpec, layer: &Layer) -> anyhow::Result<PolicySpec> {
    let own = Layer::of(&spec.scope);
    match layer {
        Layer::Org => {}
        l if own == Layer::Org => match l {
            Layer::Team(t) => spec.scope.team = Some(t.clone()),
            Layer::Agent(a) => spec.scope.agent = Some(a.clone()),
            Layer::Org => {}
        },
        l => anyhow::ensure!(own == *l, "the spec is for the {} layer (its [scope]), not {}", own.label(), l.label()),
    }
    Ok(spec)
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

pub async fn run(eng: &Engine, tenant: Option<String>, team: Option<String>, agent: Option<String>, cmd: PolicyCmd) -> anyhow::Result<()> {
    let tenant = tenant.unwrap_or_else(|| eng.cfg.memory.tenant.clone());
    // `effective` takes a team and an agent together; every other command is about one layer.
    let layer = match &cmd {
        PolicyCmd::Effective { .. } => Layer::Org,
        _ => Layer::new(team.as_deref(), agent.as_deref())?,
    };
    match cmd {
        PolicyCmd::Validate { file } => {
            let spec = in_layer(read_spec(&file)?, &layer)?;
            let v = eng.policy_check(&tenant, &spec).await?;
            if !v.conflicts.is_empty() {
                println!("conflicts with other layers ({}):", v.conflicts.len());
                print_conflicts(&v.conflicts);
            }
            match v.compiled {
                Some(c) if v.valid => println!("✓ {} compiles for tenant {tenant}{} ({})", file.display(), of_layer(&Layer::of(&spec.scope)), c.version),
                _ => return Err(policy::violations_error(&v.violations)),
            }
        }
        PolicyCmd::Status => {
            let s = eng.policy_status_layer(&tenant, &layer).await?;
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
            if !s.specs.is_empty() {
                println!("\nversions:");
            }
            for r in &s.specs {
                let approved = match (&r.approved_by, r.approved_at) {
                    (Some(b), Some(at)) => format!(", approved by {b} {}", at.format("%Y-%m-%d %H:%M")),
                    _ => String::new(),
                };
                let mark = if s.active == Some(r.version) { "*" } else { " " };
                let conflicts = if r.conflicts.is_empty() { String::new() } else { format!(", {} conflict(s) at proposal", r.conflicts.len()) };
                println!(
                    "{mark} v{:<4} {:<9} {:<24} proposed by {} {}{approved}{conflicts}",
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
            if !s.layers.is_empty() {
                println!("\nlayers (see each with --team or --agent):");
            }
            for l in &s.layers {
                let over = if l.overridden.is_empty() { String::new() } else { format!(", {} setting(s) overridden by a stricter layer", l.overridden.len()) };
                println!("  {:<32} v{:<4} {}{over}", l.layer, l.version, l.name);
                if let Some(w) = &l.warning {
                    println!("  ! {w}");
                }
            }
        }
        PolicyCmd::Diff { file, from, to } => {
            let spec = file.as_deref().map(read_spec).transpose()?.map(|s| in_layer(s, &layer)).transpose()?;
            anyhow::ensure!(spec.is_some() != to.is_some(), "give a spec file or --to, not both");
            let (team, agent) = match &layer {
                Layer::Team(t) => (Some(t.clone()), None),
                Layer::Agent(a) => (None, Some(a.clone())),
                Layer::Org => (None, None),
            };
            let d = eng.policy_diff(&tenant, &PolicyDiffRequest { from, to, spec, team, agent }).await?;
            println!("{} → {}", d.from, d.to);
            if d.changes.is_empty() {
                println!("  no differences");
            }
            for c in d.changes {
                println!("  {}: {} → {}", c.path, c.from, c.to);
            }
        }
        PolicyCmd::Propose { file, note, by } => {
            let spec = in_layer(read_spec(&file)?, &layer)?;
            let by = by.unwrap_or_else(|| format!("cli:{}", std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "operator".into())));
            let r = eng.policy_propose(&tenant, &spec, &by, note.as_deref()).await?;
            println!("proposed v{} ({}) for tenant {tenant}{}", r.version, r.name, of_layer(&Layer::of(&spec.scope)));
            if !r.conflicts.is_empty() {
                println!("conflicts with other layers ({}), kept with the version for its approver:", r.conflicts.len());
                print_conflicts(&r.conflicts);
            }
            println!("Review it with `memhouse policy diff --to v{}`; activate it with `memhouse policy approve {} --approver <name>`", r.version, r.version);
        }
        PolicyCmd::Approve { version: v, approver, accept_conflicts } => {
            let n = version(&v)?;
            // The version names the spec, and the spec its layer; a flag that says otherwise is a mistake.
            let r = eng.policy_source.spec(&tenant, n).await?.ok_or_else(|| anyhow::anyhow!("policy v{n} not found"))?;
            let spec: PolicySpec = serde_json::from_value(r.spec)?;
            let own = Layer::of(&spec.scope);
            anyhow::ensure!(layer == Layer::Org || layer == own, "policy v{n} is not a version of the {} layer", layer.label());
            let c = eng.policy_approve_with(&tenant, n, &approver, accept_conflicts).await?;
            println!("✓ v{n} approved by {approver} and active for tenant {tenant}{}: {}", of_layer(&own), c.version);
        }
        PolicyCmd::Rollback { to, approver } => {
            let to = to.as_deref().map(PolicyTarget::parse).transpose()?;
            let c = eng.policy_rollback_layer(&tenant, &layer, to, &approver).await?;
            let what = match (eng.policy_status_layer(&tenant, &layer).await?.active, &layer) {
                (Some(v), _) => format!("v{v}"),
                (None, Layer::Org) => "the default policy".into(),
                (None, _) => "no policy of its own".into(),
            };
            println!("✓ rolled back to {what} for tenant {tenant}{}: {}", of_layer(&layer), c.version);
        }
        PolicyCmd::Show { version: None } => {
            let s = eng.policy_status_layer(&tenant, &layer).await?;
            println!("{}", serde_json::to_string_pretty(&s.running)?);
        }
        PolicyCmd::Show { version: Some(v) } => {
            let n = version(&v)?;
            let r = eng.policy_source.spec(&tenant, n).await?.ok_or_else(|| anyhow::anyhow!("policy v{n} not found"))?;
            let spec: PolicySpec = serde_json::from_value(r.spec)?;
            let state = if r.status == SpecStatus::Approved { format!("approved by {}", r.approved_by.unwrap_or_default()) } else { "proposed".into() };
            println!("# v{n}, {state}; proposed by {}{}", r.proposed_by, r.note.map(|n| format!(": {n}")).unwrap_or_default());
            for c in &r.conflicts {
                println!("# conflict at proposal: {c}");
            }
            print!("{}", toml::to_string_pretty(&spec)?);
        }
        PolicyCmd::Conflicts => {
            let r = eng.policy_conflicts(&tenant, Some(&layer).filter(|l| **l != Layer::Org)).await?;
            match r.conflicts.len() {
                0 => println!("tenant {tenant}{}: no conflicts between active layers", of_layer(&layer)),
                n => println!("tenant {tenant}{}: {n} conflict(s) between active layers", of_layer(&layer)),
            }
            print_conflicts(&r.conflicts);
            for w in &r.warnings {
                println!("! {w}");
            }
        }
        PolicyCmd::Effective { principal, json } => {
            let e = match &principal {
                Some(_) if team.is_some() || agent.is_some() => anyhow::bail!("give --principal, or --team and --agent, not both"),
                Some(id) => eng.policy_effective_principal(&tenant, id).await?,
                None => eng.policy_effective(&tenant, team.as_deref(), agent.as_deref()).await?,
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&e)?);
                return Ok(());
            }
            let who = [e.team.as_ref().map(|t| format!("team {t}")), e.agent.as_ref().map(|a| format!("agent {a}"))].into_iter().flatten().collect::<Vec<_>>().join(", ");
            println!("tenant {tenant}{}: running {}", if who.is_empty() { String::new() } else { format!(", {who}") }, e.policy.version);
            let merged: Vec<String> = e.policy.policy.layers.iter().map(|l| format!("{} v{}", l.layer, l.version.unwrap_or_default())).collect();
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
