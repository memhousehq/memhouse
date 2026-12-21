// SPDX-License-Identifier: Apache-2.0
//! `memhouse provider …` (G23): add, list, sync and remove context providers, and
//! `memhouse import --format …` for Mem0 and Zep exports and chat logs. The CLI holds the
//! database credentials, so it acts as the operator; what a provider writes is still written
//! as the provider's own principal, and every change here is audited.

use clap::Subcommand;
use memhouse_core::provider::{ProviderConfig, ProviderInfo, ProviderRecord, SyncCounts};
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
        /// Only these object types; repeatable (default: the types the kind pulls unless asked otherwise, see `memhouse provider kinds`; zendesk pulls `article` only when it is named here)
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
        /// Stop after this many pages, at least 1 (default: until nothing is waiting)
        #[arg(long, value_parser = page_budget)]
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

/// `--max-pages`: a number of pages from 1. Refused when the arguments are read, before a
/// database is opened: a sync has no way to run for no pages, and a budget of 0 that ran one
/// page would write and delete what the operator asked it not to.
fn page_budget(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(0) => Err("expected at least 1 page: a sync of 0 pages does nothing (leave --max-pages out to sync until nothing is waiting)".into()),
        Ok(n) => Ok(n),
        Err(e) => Err(e.to_string()),
    }
}

/// What `provider sync` prints on standard output.
/// With `--json` that is the JSON document and nothing after it (its `provider.state.status`
/// says `partial`): a line of text behind it would make the output unreadable for a parser.
fn sync_output(rec: &ProviderRecord, total: &SyncCounts, json: bool) -> anyhow::Result<String> {
    if json {
        return Ok(serde_json::to_string_pretty(&serde_json::json!({ "provider": rec, "counts": total }))?);
    }
    let mut out = format!("{}: {}", rec.name, counts_line(total));
    if rec.state.status == "partial" {
        out.push_str("\n  more is waiting: run the command again, or let `memhouse serve` continue");
    }
    Ok(out)
}

/// `provider remove`: the lines to print. With `purge`, also delete what the provider wrote.
///
/// A purge removes the provider only while no sync of it runs ([`Syncer::remove_idle`]): a
/// write a sync had begun could otherwise be stored after the deletion and be left behind,
/// uncounted. And a purge can be run again: when the provider is already gone (an earlier
/// run removed it and its deletion then failed), what is stored or queued under its source
/// label is still deleted.
async fn remove(eng: &Engine, syncer: &Syncer, name: &str, purge: bool) -> anyhow::Result<Vec<String>> {
    let source = source_label(name);
    let removed = if purge {
        syncer.remove_idle(None, name, "cli").await.map_err(|e| match memhouse_core::error::coded(&e) {
            Some(memhouse_core::error::ErrorCode::Conflict) => e.context(format!(
                "nothing was removed or deleted: a write the sync has begun could be stored after the purge. Run this again when the sync has ended (a sync that crashed holds the provider for up to {} minutes); `memhouse provider remove {name}` without --purge stops a sync at its next write",
                memhouse_providers::sync::LEASE_SECS / 60
            )),
            _ => e,
        })?
    } else {
        syncer.remove(None, name, "cli").await?
    };
    if !removed && !purge {
        anyhow::bail!("provider {name} not found");
    }
    let mut lines = vec![];
    if removed {
        lines.push(format!("✓ provider {name} and its id map are removed; its principal is disabled"));
    }
    if !purge {
        lines.push(format!("  The memories it wrote stay. `memhouse forget --source {source}` deletes them."));
        return Ok(lines);
    }
    let r = eng.forget_by(ForgetRequest { source: Some(source.clone()), actor: Some("cli".into()), ..Default::default() }).await.map_err(|e| {
        e.context(format!("provider {name} is removed, but the memories it wrote were not deleted: run the same command again, or `memhouse forget --source {source}`"))
    })?;
    if !removed {
        // Not a provider that was removed before, as far as anything stored says: the name
        // is refused as it was before a purge could be run again.
        if r.deleted == 0 && r.held == 0 {
            anyhow::bail!("provider {name} not found, and nothing with the source {source} is stored");
        }
        lines.push(format!("provider {name} is not there (it was removed before); what it wrote was still stored"));
    }
    lines.push(format!(
        "  deleted {} memories it wrote{}",
        r.deleted,
        if r.held > 0 { format!("; {} are under a legal hold and stay until it is released", r.held) } else { String::new() }
    ));
    Ok(lines)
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
        let objects: Vec<String> =
            d.objects.iter().map(|o| format!("{}{}{}", o.name, if o.owns_subject { " (a subject)" } else { "" }, if o.settles { " (settles commitments)" } else { "" })).collect();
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
                    opts.max_pages = opts.max_pages.min(left);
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
            println!("{}", sync_output(&rec, &total, json)?);
            if !matches!(rec.state.status.as_str(), "ok" | "partial") {
                anyhow::bail!("the sync of {} ended {}: {}", rec.name, rec.state.status, rec.state.error.unwrap_or_default());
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
            if purge && !yes {
                let preview = eng.forget_by(ForgetRequest { source: Some(source_label(&name)), dry_run: true, actor: Some("cli".into()), ..Default::default() }).await?;
                eprint!("Remove provider {name} and permanently delete the {} memories it wrote? [y/N] ", preview.deleted);
                std::io::stderr().flush()?;
                let mut a = String::new();
                std::io::stdin().lock().read_line(&mut a)?;
                if !a.trim().eq_ignore_ascii_case("y") {
                    return Ok(());
                }
            }
            for line in remove(eng, &syncer, &name, purge).await? {
                println!("{line}");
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
    use memhouse_conformance::fakes::HashEmbedder;
    use memhouse_core::Store;
    use memhouse_providers::testing::MockAccount;
    use memhouse_store_sqlite::SqliteStore;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn a_page_budget_is_at_least_one_page() {
        assert_eq!((page_budget("1"), page_budget("40")), (Ok(1), Ok(40)));
        assert!(page_budget("0").unwrap_err().contains("at least 1 page"));
        assert!(page_budget("-1").is_err() && page_budget("two").is_err());
    }

    #[test]
    fn a_partial_sync_prints_json_alone_with_json() {
        let now = chrono::Utc::now();
        let mut rec = ProviderRecord {
            tenant: "default".into(),
            name: "hubspot".into(),
            kind: "hubspot".into(),
            principal_id: "agent:provider-hubspot".into(),
            config: ProviderConfig { secret_env: "HUBSPOT_TOKEN".into(), subject_prefix: "hubspot:".into(), ..Default::default() },
            enabled: true,
            state: Default::default(),
            next_due_at: None,
            lease_until: None,
            created_at: now,
            created_by: "cli".into(),
            updated_at: now,
        };
        rec.state.status = "partial".into();
        let total = SyncCounts { pulled: 3, pages: 1, created: 3, ..Default::default() };
        // The whole of standard output is one JSON document, and it says the run was partial.
        let v: serde_json::Value = serde_json::from_str(&sync_output(&rec, &total, true).unwrap()).expect("JSON and nothing else");
        assert_eq!((v["provider"]["state"]["status"].as_str(), v["counts"]["created"].as_u64()), (Some("partial"), Some(3)));
        // Without --json the operator is told to go on.
        let text = sync_output(&rec, &total, false).unwrap();
        assert!(text.starts_with("hubspot: 3 changes in 1 pages") && text.ends_with("let `memhouse serve` continue"), "{text}");
        rec.state.status = "ok".into();
        assert!(!sync_output(&rec, &total, false).unwrap().contains("more is waiting"));
    }

    /// An engine on a throwaway Lite file with a provider that has synced two contacts of a
    /// mock account.
    async fn synced() -> (Engine, Syncer, MockAccount, tempfile::TempDir) {
        const TOKEN: &str = "cli-test-credential-93ab"; // secret-scan: allow (fake fixture)
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        memhouse_server::lite_defaults(&mut cfg, &dir.path().join("memhouse.db"));
        cfg.embedding.dim = 64;
        let embedder = Arc::new(HashEmbedder::new(64));
        let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
        store.migrate(64, &embedder.id).await.unwrap();
        let eng = Engine::new(store, embedder, None, cfg);
        let account = MockAccount::start(TOKEN).await;
        for name in ["Ada", "Grace"] {
            account.create("contact", serde_json::json!({ "firstname": name, "lastname": "Quill", "lifecyclestage": "lead" }));
        }
        let syncer = Syncer::new(eng.clone()).unwrap().with_env(HashMap::from([("HUBSPOT_TOKEN".to_string(), TOKEN.to_string())]));
        let config = ProviderConfig { base_url: Some(account.url.clone()), secret_env: "HUBSPOT_TOKEN".into(), subject_prefix: "hubspot:".into(), ..Default::default() };
        syncer.add(AddProvider { tenant: None, name: "hubspot".into(), kind: "hubspot".into(), config }, "cli").await.unwrap();
        let rec = syncer.sync(None, "hubspot", RunOptions::of(&eng.cfg.providers)).await.unwrap();
        assert_eq!(rec.state.status, "ok");
        (eng, syncer, account, dir)
    }

    /// How many memories with the provider's source label a forget would delete.
    async fn stored(eng: &Engine) -> u64 {
        eng.forget_by(ForgetRequest { source: Some(source_label("hubspot")), dry_run: true, actor: Some("test".into()), ..Default::default() }).await.unwrap().deleted
    }

    #[tokio::test]
    async fn a_purge_whose_deletion_failed_can_be_run_again() {
        let (eng, syncer, _account, _dir) = synced().await;
        let written = stored(&eng).await;
        assert!(written > 0);
        // As an earlier `provider remove --purge` left it when its deletion failed: the
        // provider is gone, what it wrote is still stored.
        assert!(syncer.remove(None, "hubspot", "cli").await.unwrap());
        assert_eq!(stored(&eng).await, written);
        let lines = remove(&eng, &syncer, "hubspot", true).await.expect("the same command again deletes by the source").join("\n");
        assert!(lines.contains("it was removed before") && lines.contains(&format!("deleted {written} memories")), "{lines}");
        assert_eq!(stored(&eng).await, 0);
        // A name that is no provider and has written nothing is still refused, with or
        // without --purge (a third run of the purge is that too).
        for (name, purge) in [("hubspot", true), ("hubspot", false), ("hubsopt", true)] {
            let e = remove(&eng, &syncer, name, purge).await.unwrap_err().to_string();
            assert!(e.contains(&format!("provider {name} not found")), "{e}");
        }
    }

    #[tokio::test]
    async fn a_purge_waits_for_a_sync_under_way_and_a_plain_removal_does_not() {
        let (eng, syncer, _account, _dir) = synced().await;
        let written = stored(&eng).await;
        // A sync is under way: it holds the provider's lease.
        let lease = eng.store.provider_lease(&eng.cfg.memory.tenant, "hubspot", chrono::Utc::now(), memhouse_providers::sync::LEASE_SECS).await.unwrap().unwrap();
        let e = format!("{:#}", remove(&eng, &syncer, "hubspot", true).await.unwrap_err());
        assert!(e.contains("nothing was removed or deleted") && e.contains("a sync of provider hubspot is under way"), "{e}");
        let rec = eng.store.provider_get(&eng.cfg.memory.tenant, "hubspot").await.unwrap().expect("the provider is still there");
        assert_eq!((rec.lease_until, stored(&eng).await), (Some(lease), written), "and so are its lease and what it wrote");
        // The sync has ended: the purge removes the provider and deletes what it wrote.
        eng.store.provider_progress(&rec.tenant, "hubspot", &rec.state, rec.next_due_at, lease, true, memhouse_providers::sync::LEASE_SECS).await.unwrap();
        let lines = remove(&eng, &syncer, "hubspot", true).await.unwrap().join("\n");
        assert!(lines.contains("✓ provider hubspot and its id map are removed") && lines.contains(&format!("deleted {written} memories")), "{lines}");
        assert_eq!(stored(&eng).await, 0);

        // Without --purge a removal is how a sync under way is stopped: it is not refused.
        let (eng, syncer, _account, _dir) = synced().await;
        eng.store.provider_lease(&eng.cfg.memory.tenant, "hubspot", chrono::Utc::now(), memhouse_providers::sync::LEASE_SECS).await.unwrap().unwrap();
        let lines = remove(&eng, &syncer, "hubspot", false).await.unwrap().join("\n");
        assert!(lines.contains("removed") && lines.contains("memhouse forget --source provider:hubspot"), "{lines}");
        assert!(stored(&eng).await > 0);
    }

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
