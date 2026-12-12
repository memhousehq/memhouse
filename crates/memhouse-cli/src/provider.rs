// SPDX-License-Identifier: Apache-2.0
//! `memhouse import --format …` (G23) for Mem0 and Zep exports and chat logs. The CLI holds
//! the database credentials, so it acts as the operator; what it imports is written through
//! the write gate, and every write is audited.

use memhouse_core::Engine;
use memhouse_providers::import::{self, Format};
use std::path::{Path, PathBuf};

/// `memhouse import --format mem0|zep|chatlog`: map, write through the pipeline, report.
pub async fn import_foreign(eng: &Engine, format: &str, file: &Path, subject: Option<String>, dry_run: bool, json: bool, report_to: Option<PathBuf>) -> anyhow::Result<()> {
    let format = Format::parse(format).ok_or_else(|| anyhow::anyhow!("unknown format {format:?} (known: memhouse, mem0, zep, chatlog)"))?;
    let text = std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("reading {}: {e}", file.display()))?;
    let r = import::run(eng, format, &text, &import::Options { default_subject: subject, dry_run }, "cli").await?;
    if let Some(path) = &report_to {
        std::fs::write(path, serde_json::to_string_pretty(&r)?).map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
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
