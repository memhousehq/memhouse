// SPDX-License-Identifier: Apache-2.0
//! `memhouse provider …` (G23): add, list, sync and remove context providers, and
//! `memhouse import --format …` for Mem0 and Zep exports and chat logs. The CLI holds the
//! database credentials, so it acts as the operator; what a provider writes is still written
//! as the provider's own principal, and every change here is audited.

use clap::Subcommand;
use memhouse_core::provider::{ProviderConfig, ProviderInfo, SyncCounts};
use memhouse_core::types::ForgetRequest;
use memhouse_core::{Config, Engine};
use memhouse_providers::import::{self, Format};
use memhouse_providers::sync::{source_label, AddProvider, RunOptions, Syncer};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum ProviderCmd {
    /// Add a context provider (or change the settings of one): hubspot, zendesk, salesforce or shopify
    Add {
        /// The kind of system: hubspot, zendesk, salesforce, shopify
        kind: String,
        /// The NAME of the environment variable that holds the credential (for example HUBSPOT_TOKEN); never the credential itself
        #[arg(long)]
        token_env: String,
        /// A name for this provider (default: the kind); lower-case letters, digits and '-'
        #[arg(long)]
        name: Option<String>,
        /// The API's base URL: the account's own for zendesk, salesforce and shopify (https://acme.zendesk.com); optional for hubspot
        #[arg(long)]
        base_url: Option<String>,
        /// zendesk: the e-mail address the API token belongs to (omit for an OAuth token)
        #[arg(long)]
        account: Option<String>,
        /// Subjects are <prefix><object>:<id> (default: "<name>:")
        #[arg(long)]
        subject_prefix: Option<String>,
        /// Only these object types; repeatable (default: every type the kind knows, see `memhouse provider kinds`)
        #[arg(long = "object")]
        objects: Vec<String>,
        /// Time between scheduled syncs, e.g. 15m, 1h (default: [providers] interval_secs)
        #[arg(long)]
        interval: Option<String>,
        /// Do not erase here what is deleted in the outside system
        #[arg(long)]
        keep_deleted: bool,
        /// A sensitivity label for every record it writes; repeatable
        #[arg(long = "label")]
        labels: Vec<String>,
    },
    /// List providers with their last sync
    List {
        #[arg(long)]
        json: bool,
    },
    /// One provider: its settings, cursor, last sync and id map
    Status {
        name: String,
        /// Also print this many rows of the id map
        #[arg(long, default_value_t = 0)]
        ids: usize,
        #[arg(long)]
        json: bool,
    },
    /// Sync a provider now (its credential is read from the environment variable it names)
    Sync {
        name: String,
        /// Start again from the beginning (the id map is kept: nothing is written twice)
        #[arg(long)]
        full: bool,
        /// Let a comparison of ids delete more than [providers] max_delete_fraction
        #[arg(long)]
        allow_deletions: bool,
        /// Compare ids now for providers that learn of deletions that way (shopify)
        #[arg(long)]
        reconcile: bool,
        /// Stop after this many pages (default: until nothing is waiting)
        #[arg(long)]
        max_pages: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Turn a provider's scheduled syncs on
    Enable { name: String },
    /// Turn a provider's scheduled syncs off
    Disable { name: String },
    /// Remove a provider and its id map; its principal is disabled. The records it wrote stay unless --purge
    Remove {
        name: String,
        /// Also delete every record it wrote (a forget by its source label)
        #[arg(long)]
        purge: bool,
        /// Do not ask before purging
        #[arg(long)]
        yes: bool,
    },
    /// The kinds of provider this build knows, with their object types
    Kinds,
}

fn counts_line(c: &SyncCounts) -> String {
    let parts = [
        ("created", c.created),
        ("superseded", c.superseded),
        ("unchanged", c.unchanged),
        ("deleted", c.deleted),
        ("subjects erased", c.erased),
        ("held", c.held),
        ("suppressed", c.suppressed),
        ("not committed", c.not_committed),
        ("denied", c.denied),
        ("skipped", c.skipped),
    ];
    let shown: Vec<String> = parts.iter().filter(|(_, n)| *n > 0).map(|(name, n)| format!("{n} {name}")).collect();
    format!("{} changes in {} pages{}", c.pulled, c.pages, if shown.is_empty() { String::new() } else { format!(": {}", shown.join(", ")) })
}

fn print_info(p: &ProviderInfo) {
    let r = &p.provider;
    let s = &r.state;
    println!("{} ({}){}", r.name, r.kind, if r.enabled { "" } else { "  [scheduled syncs off]" });
    println!("  writes as {}   subjects {}*   credential in ${}", r.principal_id, r.config.subject_prefix, r.config.secret_env);
    if let Some(u) = &r.config.base_url {
        println!("  base URL {u}");
    }
    let when = |t: Option<chrono::DateTime<chrono::Utc>>| t.map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string()).unwrap_or_else(|| "never".into());
    println!(
        "  last sync: {} at {}   last ok: {}   next due: {}",
        if s.status.is_empty() { "never" } else { &s.status },
        when(s.finished_at),
        when(s.last_ok_at),
        when(r.next_due_at)
    );
    if let Some(e) = &s.error {
        println!("  ! {e}");
    }
    println!("  last run: {}", counts_line(&s.last));
    let ids: Vec<String> = p.ids.iter().map(|(k, n)| format!("{n} {k}")).collect();
    println!("  id map: {}", if ids.is_empty() { "empty".to_string() } else { ids.join(", ") });
}

/// `memhouse provider kinds`: the kinds this build knows, with their object types.
pub fn kinds() {
    for kind in memhouse_providers::KINDS {
        let d = memhouse_providers::descriptor(kind).expect("a known kind");
        let objects: Vec<String> = d.objects.iter().map(|o| format!("{}{}", o.name, if o.owns_subject { " (a subject)" } else { "" })).collect();
        println!("{kind:<11} {}   base URL: {}", objects.join(", "), d.default_base_url.unwrap_or("the account's own (--base-url)"));
    }
}

pub async fn run(eng: &Engine, cmd: ProviderCmd) -> anyhow::Result<()> {
    let syncer = Syncer::new(eng.clone())?;
    let tenant = eng.cfg.memory.tenant.clone();
    match cmd {
        ProviderCmd::Kinds => kinds(),
        ProviderCmd::Add { kind, token_env, name, base_url, account, subject_prefix, objects, interval, keep_deleted, labels } => {
            let name = name.unwrap_or_else(|| kind.clone());
            let interval_secs = interval.as_deref().map(crate::principals::duration).transpose()?.map(|d| d.num_seconds().max(0) as u64);
            let config = ProviderConfig {
                base_url,
                secret_env: token_env,
                account,
                subject_prefix: subject_prefix.unwrap_or_else(|| format!("{name}:")),
                objects,
                interval_secs,
                propagate_deletions: !keep_deleted,
                labels,
            };
            let rec = syncer.add(AddProvider { tenant: None, name, kind, config }, "cli").await?;
            println!("✓ provider {} ({}) writes as {} into subjects {}*", rec.name, rec.kind, rec.principal_id, rec.config.subject_prefix);
            println!("  Its credential is read from ${} when a sync starts; MemHouse stores the variable's name only.", rec.config.secret_env);
            if std::env::var(&rec.config.secret_env).map(|v| v.is_empty()).unwrap_or(true) {
                println!("  ! ${} is not set in this shell: set it where `memhouse serve` runs, and here for `memhouse provider sync {}`.", rec.config.secret_env, rec.name);
            }
            println!("  First sync: `memhouse provider sync {}`; `memhouse serve` then syncs it on its schedule.", rec.name);
        }
        ProviderCmd::List { json } => {
            let all = syncer.list(None).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&all)?);
            } else if all.is_empty() {
                println!("no providers (add one with `memhouse provider add <kind> --token-env <VARIABLE>`)");
            } else {
                for p in &all {
                    print_info(p);
                }
            }
        }
        ProviderCmd::Status { name, ids, json } => {
            let all = syncer.list(None).await?;
            let p = all.iter().find(|p| p.provider.name == name).ok_or_else(|| anyhow::anyhow!("provider {name} not found"))?;
            let page = if ids > 0 { Some(eng.provider_ids(&tenant, &name, None, ids).await?) } else { None };
            if json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "provider": p, "ids": page.map(|p| p.items) }))?);
            } else {
                print_info(p);
                println!("  total: {}", counts_line(&p.provider.state.total));
                for e in page.iter().flat_map(|p| &p.items) {
                    let record = e.record_id.map(|r| r.to_string()).unwrap_or_else(|| "-".into());
                    println!("  {:<8} {} {} {:<18} {} -> {record}", e.status.as_str(), e.object, e.external_id, if e.facet.is_empty() { "(object)" } else { &e.facet }, e.subject);
                }
            }
        }
        ProviderCmd::Sync { name, full, allow_deletions, reconcile, max_pages, json } => {
            let mut opts = RunOptions { full, allow_mass_delete: allow_deletions, reconcile, ..RunOptions::of(&eng.cfg.providers) };
            let mut total = SyncCounts::default();
            let mut pages_left = max_pages;
            // Run after run until nothing is waiting (each run is bounded by [providers] max_pages_per_run).
            let rec = loop {
                if let Some(left) = pages_left {
                    opts.max_pages = opts.max_pages.min(left.max(1));
                }
                let rec = syncer.sync(None, &name, opts).await?;
                total.add(&rec.state.last);
                opts.full = false;
                if let Some(left) = pages_left.as_mut() {
                    *left = left.saturating_sub(rec.state.last.pages as usize);
                }
                if rec.state.status != "partial" || pages_left == Some(0) {
                    break rec;
                }
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "provider": rec, "counts": total }))?);
            } else {
                println!("{}: {}", rec.name, counts_line(&total));
            }
            match rec.state.status.as_str() {
                "ok" => {}
                "partial" => println!("  more is waiting: run the command again, or let `memhouse serve` continue"),
                status => anyhow::bail!("the sync of {} ended {status}: {}", rec.name, rec.state.error.unwrap_or_default()),
            }
        }
        ProviderCmd::Enable { name } => {
            syncer.set_enabled(None, &name, true, "cli").await?;
            println!("✓ scheduled syncs of {name} are on");
        }
        ProviderCmd::Disable { name } => {
            syncer.set_enabled(None, &name, false, "cli").await?;
            println!("✓ scheduled syncs of {name} are off (`memhouse provider sync {name}` still works)");
        }
        ProviderCmd::Remove { name, purge, yes } => {
            let source = source_label(&name);
            if purge && !yes {
                let preview = eng.forget_by(ForgetRequest { source: Some(source.clone()), dry_run: true, actor: Some("cli".into()), ..Default::default() }).await?;
                eprint!("Remove provider {name} and permanently delete the {} memories it wrote? [y/N] ", preview.deleted);
                std::io::stderr().flush()?;
                let mut a = String::new();
                std::io::stdin().lock().read_line(&mut a)?;
                if !a.trim().eq_ignore_ascii_case("y") {
                    return Ok(());
                }
            }
            if !syncer.remove(None, &name, "cli").await? {
                anyhow::bail!("provider {name} not found");
            }
            println!("✓ provider {name} and its id map are removed; its principal is disabled");
            if purge {
                let r = eng.forget_by(ForgetRequest { source: Some(source), actor: Some("cli".into()), ..Default::default() }).await?;
                println!(
                    "  deleted {} memories it wrote{}",
                    r.deleted,
                    if r.held > 0 { format!("; {} are under a legal hold and stay until it is released", r.held) } else { String::new() }
                );
            } else {
                println!("  The memories it wrote stay. `memhouse forget --source {source}` deletes them.");
            }
        }
    }
    Ok(())
}

/// Whether two paths name one file: by another spelling, through a symbolic link, or as a
/// second hard link. A path that does not exist yet names no file.
fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (ma.dev(), ma.ino()) == (mb.dev(), mb.ino())
    }
    // Without inode numbers the resolved paths are compared: links and other spellings are
    // seen, a second hard link is not.
    #[cfg(not(unix))]
    {
        let _ = (ma, mb);
        matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    }
}

/// Write the report as a new file beside its path and rename that over the path. The path is
/// not opened: if it has become a link to another file since it was checked (the export, say,
/// during a long import), the rename replaces the link and leaves that file alone.
fn write_report(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let name = path.file_name().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file name"))?;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = dir.join(tmp_name);
    // A new file only: a link someone put at the temporary name is not followed either.
    // A file that is there under the temporary name is not this call's: it is neither written
    // to nor removed (it could be the export itself, oddly named).
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // The owner's alone from the start: a report names the tenant and the records of the
    // export, and replacing a private report must not leave it readable by others.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&tmp)?;
    let done = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()).and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        // Only what this call created.
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// `memhouse import --format mem0|zep|chatlog`: map, write through the pipeline, report.
///
/// The engine is started only for a run that writes. `--dry-run` promises to write nothing,
/// and starting the engine opens the database and migrates it; a dry run also has to work
/// before there is a database at all, since it is how an export is looked at first.
pub async fn import_foreign(cfg: Config, format: &str, file: &Path, subject: Option<String>, dry_run: bool, json: bool, report_to: Option<PathBuf>) -> anyhow::Result<()> {
    let format = Format::parse(format).ok_or_else(|| anyhow::anyhow!("unknown format {format:?} (known: memhouse, mem0, zep, chatlog)"))?;
    // Before anything is read or written: the report would replace the export it reports on.
    if let Some(path) = report_to.as_deref().filter(|p| same_file(file, p)) {
        anyhow::bail!("--report {} is the file being imported ({}): the report would overwrite it. Give another path", path.display(), file.display());
    }
    let text = std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("reading {}: {e}", file.display()))?;
    let opts = import::Options { default_subject: subject, dry_run };
    let r = if dry_run { import::dry_run(&cfg, format, &text, &opts, "cli")? } else { import::run(&crate::engine(cfg).await?, format, &text, &opts, "cli").await? };
    if let Some(path) = &report_to {
        write_report(path, &serde_json::to_string_pretty(&r)?).map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&r)?);
        return Ok(());
    }
    println!("{} import{}: {} of {} records mapped ({:.2}%)", format.as_str(), if dry_run { " (dry run, nothing written)" } else { "" }, r.mapped, r.total, r.mapped_ratio * 100.0);
    if !dry_run {
        let w = &r.written;
        println!(
            "  written into tenant {} with source {}: {} committed, {} held as candidates, {} quarantined, {} already present, {} refused ({} conversations)",
            r.tenant, r.source, w.committed, w.candidates, w.quarantined, w.deduplicated, w.refused, w.sessions
        );
        if w.queued > 0 {
            println!("  {} more were accepted and are still in the intake queue: the workers store them", w.queued);
        }
    }
    for (reason, n) in &r.unmapped_by_reason {
        println!("  not mapped ({n}): {reason}");
    }
    for u in r.unmapped.iter().take(20) {
        println!("    {} {}{}", u.origin.kind, u.origin.index, u.origin.id.as_deref().map(|i| format!(" (id {i})")).unwrap_or_default());
    }
    if r.unmapped.len() > 20 {
        println!("    … and {} more: --report <file> or --json lists every one", r.unmapped.len() - 20);
    }
    for (field, n) in &r.fields {
        println!("  field not carried over: {field} ({n} records)");
    }
    for note in &r.notes {
        println!("  note: {note}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_under_the_reports_temporary_name_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("memhouse-report-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join("report.json");
        // Someone's file where the report's temporary file would go.
        let taken = dir.join(format!(".report.json.{}.tmp", std::process::id()));
        std::fs::write(&taken, "an export, oddly named").unwrap();
        assert!(write_report(&report, "{}").is_err(), "the report is not written over it");
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "an export, oddly named", "and it is neither changed nor removed");
        assert!(!report.exists());
        // Without it the report is written, and nothing is left beside it.
        std::fs::remove_file(&taken).unwrap();
        write_report(&report, "{\"ok\":true}").unwrap();
        assert_eq!(std::fs::read_to_string(&report).unwrap(), "{\"ok\":true}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&report).unwrap().permissions().mode() & 0o777, 0o600, "the report is the owner's alone");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
