// SPDX-License-Identifier: Apache-2.0
//! `memhouse import --format …` at the command line: a dry run starts no engine (so it needs no
//! database and changes none), and the report is never written over the file it reports on.

use std::path::Path;
use std::process::{Command, Output};

const EXPORT: &str = r#"{"results":[{"id":"1","memory":"Likes rooibos tea","user_id":"vic"},{"id":"2","memory":"  ","user_id":"vic"}]}"#;

/// The CLI with a database nobody answers at: a command that opened it would fail.
fn memhouse(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memhouse"))
        .args(args)
        .env("MEMHOUSE_HOME", home)
        .env_remove("MEMHOUSE_CONFIG")
        .env_remove("DATABASE_URL")
        .env("MEMHOUSE_DATABASE_URL", "postgres://127.0.0.1:1/nobody-answers")
        .output()
        .expect("run memhouse")
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn a_dry_run_needs_no_database() {
    let dir = tempfile::tempdir().unwrap();
    let export = dir.path().join("export.json");
    std::fs::write(&export, EXPORT).unwrap();
    let report = dir.path().join("report.json");
    let out = memhouse(dir.path(), &["import", export.to_str().unwrap(), "--format", "mem0", "--dry-run", "--report", report.to_str().unwrap()]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("1 of 2 records mapped"), "{}", text(&out));
    let r: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!((r["dry_run"].as_bool(), r["mapped"].as_u64(), r["unmapped"][0]["id"].as_str()), (Some(true), Some(1), Some("2")));
    // Nothing was made in the home directory either: no database file, no model.
    let made: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(made.len(), 2, "only the export and its report: {made:?}");
}

#[test]
fn the_report_is_not_written_over_the_export() {
    let dir = tempfile::tempdir().unwrap();
    let export = dir.path().join("export.json");
    std::fs::write(&export, EXPORT).unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let mut same = vec![export.clone(), dir.path().join("sub").join("..").join("export.json")];
    #[cfg(unix)]
    {
        let (soft, hard) = (dir.path().join("soft.json"), dir.path().join("hard.json"));
        std::os::unix::fs::symlink(&export, &soft).unwrap();
        std::fs::hard_link(&export, &hard).unwrap();
        same.extend([soft, hard]);
    }
    for report in same {
        let out = memhouse(dir.path(), &["import", export.to_str().unwrap(), "--format", "mem0", "--dry-run", "--report", report.to_str().unwrap()]);
        assert!(!out.status.success(), "--report {} was taken: {}", report.display(), text(&out));
        assert!(text(&out).contains("is the file being imported"), "{}", text(&out));
        assert_eq!(std::fs::read_to_string(&export).unwrap(), EXPORT, "the export is as it was (--report {})", report.display());
    }
}
