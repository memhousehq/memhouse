// SPDX-License-Identifier: Apache-2.0
//! `memhouse import --format …` (G23) for Mem0 and Zep exports and chat logs. The CLI holds
//! the database credentials, so it acts as the operator; what it imports is written through
//! the write gate, and every write is audited.

use memhouse_core::Config;
use memhouse_providers::import::{self, Format};
use std::path::{Path, PathBuf};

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
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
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
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
