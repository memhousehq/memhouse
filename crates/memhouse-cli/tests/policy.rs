// SPDX-License-Identifier: Apache-2.0
//! `memhouse policy` on the command line: what needs no database (G08; layers and the dry run,
//! G24). The tenant-wide policy validates against the configuration alone; the layer commands
//! exist and take `--team` and `--agent`; `dry-run` fails before it opens a database when its
//! spec does not compile. Layers and dry runs themselves are tested through the engine
//! (`memhouse-store-sqlite/tests/policy_layers.rs` and `policy_dry_run.rs`), over HTTP and in
//! the governance suite.

use std::path::Path;
use std::process::Command;

fn memhouse(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_memhouse")).args(args).env("MEMHOUSE_HOME", home).env_remove("MEMHOUSE_CONFIG").output().expect("run memhouse");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn the_tenant_wide_policy_validates_without_a_database() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let file = tmp.path().join("org.toml");
    std::fs::write(&file, "name = \"desk\"\n[scope]\ntenant = \"default\"\n[ranking]\nrecency_weight = 0.3\n").unwrap();
    let (ok, stdout, stderr) = memhouse(&home, &["policy", "validate", file.to_str().unwrap()]);
    assert!(ok && stdout.contains("compiles for tenant default") && stdout.contains("ranking.recency_weight"), "{stdout}{stderr}");
    // A spec for two layers is refused from the file alone, with the reason.
    let both = tmp.path().join("both.toml");
    std::fs::write(&both, "name = \"desk\"\n[scope]\ntenant = \"default\"\nteam = \"support\"\nagent = \"agent:bot\"\n").unwrap();
    let (ok, _, stderr) = memhouse(&home, &["policy", "validate", both.to_str().unwrap()]);
    assert!(!ok && stderr.contains("names a team and an agent"), "{stderr}");
    // So is what a team's layer may not set, also when the flag names the layer.
    let kept = tmp.path().join("kept.toml");
    std::fs::write(&kept, "name = \"desk\"\n[scope]\ntenant = \"default\"\n[retention]\nepisodic_days = 7\n").unwrap();
    let (ok, _, stderr) = memhouse(&home, &["policy", "validate", kept.to_str().unwrap(), "--team", "support"]);
    assert!(!ok && stderr.contains("retention is set in the tenant's policy"), "{stderr}");
    let (ok, _, stderr) = memhouse(&home, &["policy", "validate", both.to_str().unwrap(), "--team", "sales"]);
    assert!(!ok && stderr.contains("not team:sales"), "{stderr}");
    // An unknown field is still an error.
    let typo = tmp.path().join("typo.toml");
    std::fs::write(&typo, "name = \"desk\"\n[scope]\ntenant = \"default\"\nteem = \"support\"\n").unwrap();
    let (ok, _, stderr) = memhouse(&home, &["policy", "validate", typo.to_str().unwrap()]);
    assert!(!ok && stderr.contains("unknown field"), "{stderr}");
}

#[test]
fn the_layer_commands_and_flags_are_there() {
    let tmp = tempfile::tempdir().unwrap();
    let (ok, help, _) = memhouse(tmp.path(), &["policy", "--help"]);
    assert!(ok, "{help}");
    for word in ["conflicts", "effective", "--team", "--agent", "validate", "rollback"] {
        assert!(help.contains(word), "{word} is missing from:\n{help}");
    }
    let (ok, help, _) = memhouse(tmp.path(), &["policy", "approve", "--help"]);
    assert!(ok && help.contains("--accept-conflicts"), "{help}");
    let (ok, help, _) = memhouse(tmp.path(), &["policy", "effective", "--help"]);
    assert!(ok && help.contains("--principal"), "{help}");
}

/// `memhouse policy dry-run` (POL-05): the command and its bounds are there, and a candidate
/// that does not compile is a failure with the compiler's reasons, before any database is
/// opened. A candidate that compiles goes on to the database (differences are not a failure:
/// that part runs through the engine in `memhouse-store-sqlite/tests/policy_dry_run.rs`).
#[test]
fn a_dry_run_of_a_spec_that_does_not_compile_fails_without_a_database() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let (ok, help, _) = memhouse(&home, &["policy", "dry-run", "--help"]);
    assert!(ok, "{help}");
    for word in ["--since", "--limit", "--query", "--queries", "--subject", "--max-probes", "--budget-secs", "--no-gate", "--show-content", "--json", "--team", "--agent"] {
        assert!(help.contains(word), "{word} is missing from:\n{help}");
    }
    let (ok, help, _) = memhouse(&home, &["policy", "propose", "--help"]);
    assert!(ok && help.contains("--dry-run"), "{help}");
    // Nobody answers at this address: a command that gets as far as the database fails there.
    // The embedder is one that is reached over HTTP at the same address and is asked nothing
    // before the database is open, so starting the engine fetches no model: this test
    // leaves the machine for nothing.
    let nowhere = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_memhouse"))
            .args(args)
            .env("MEMHOUSE_HOME", &home)
            .env_remove("MEMHOUSE_CONFIG")
            .env("MEMHOUSE_DATABASE_URL", "postgres://127.0.0.1:1/nobody-answers")
            .env("MEMHOUSE_EMBEDDING_PROVIDER", "openai")
            .env("MEMHOUSE_EMBEDDING_BASE_URL", "http://127.0.0.1:1/v1")
            .env_remove("MEMHOUSE_EMBEDDING_API_KEY_ENV")
            .env("MEMHOUSE_RERANK", "0")
            .env("MEMHOUSE_ENRICH", "0")
            // Where a local model would be fetched to, if one were.
            .env("HF_HOME", home.join("hub"))
            .output()
            .expect("run memhouse");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let loose = tmp.path().join("loose.toml");
    std::fs::write(&loose, "name = \"loose\"\n[scope]\ntenant = \"default\"\n[write_gate]\nquarantine_injection = false\n").unwrap();
    for args in [vec!["policy", "dry-run", loose.to_str().unwrap()], vec!["policy", "propose", loose.to_str().unwrap(), "--dry-run"]] {
        let (ok, stderr) = nowhere(&args);
        assert!(!ok && stderr.contains("the policy does not compile") && stderr.contains("write_gate.quarantine_injection"), "{args:?}: {stderr}");
        assert!(!stderr.contains("starting the memory engine"), "it opened the database first: {stderr}");
    }
    // A team's candidate with retention does not compile either, whichever way the layer is named.
    let kept = tmp.path().join("kept.toml");
    std::fs::write(&kept, "name = \"desk\"\n[scope]\ntenant = \"default\"\n[retention]\nepisodic_days = 7\n").unwrap();
    let (ok, stderr) = nowhere(&["policy", "dry-run", kept.to_str().unwrap(), "--team", "support"]);
    assert!(!ok && stderr.contains("retention is set in the tenant's policy"), "{stderr}");
    // One that compiles is taken to the database.
    let fine = tmp.path().join("fine.toml");
    std::fs::write(&fine, "name = \"desk\"\n[scope]\ntenant = \"default\"\n[ranking]\nrecency_weight = 0.3\n").unwrap();
    let (ok, stderr) = nowhere(&["policy", "dry-run", fine.to_str().unwrap(), "--since", "36h", "--no-gate"]);
    assert!(!ok && stderr.contains("starting the memory engine") && stderr.contains("cannot connect to Postgres"), "{stderr}");
    // No model was fetched for it: the home holds no model cache.
    assert!(!home.join("hub").exists() && !stderr.to_lowercase().contains("download"), "{stderr}");
}
