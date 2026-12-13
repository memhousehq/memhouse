// SPDX-License-Identifier: Apache-2.0
//! `memhouse policy` on the command line: what needs no database (G08; layers, the dry run
//! and the draft from plain language, G24). The tenant-wide policy validates against the configuration alone; the layer commands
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

/// `memhouse policy draft` and `propose --from-draft` (POL-02): the commands and their flags
/// are there, and what can be refused from the arguments and the files alone is refused before
/// any database is opened. A text within bounds goes on to the database. The drafts themselves
/// are tested through the engine (`memhouse-store-sqlite/tests/policy_author.rs`), over HTTP
/// and in the governance suite.
#[test]
fn a_draft_is_checked_from_its_arguments_before_a_database_is_opened() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let (ok, help, _) = memhouse(&home, &["policy", "draft", "--help"]);
    assert!(ok, "{help}");
    for word in ["--text", "--file", "--out", "--save", "--json", "--no-llm", "--name", "--team", "--agent"] {
        assert!(help.contains(word), "{word} is missing from:\n{help}");
    }
    let (ok, help, _) = memhouse(&home, &["policy", "propose", "--help"]);
    assert!(ok && help.contains("--from-draft") && help.contains("--accept-gaps"), "{help}");
    // Nobody answers at the database's address, and the embedder is an HTTP one at the same
    // address that is asked nothing before the database is open: the two commands below that
    // go on to the engine fetch no model, and this test leaves the machine for nothing.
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
            .env("HF_HOME", home.join("hub"))
            .output()
            .expect("run memhouse");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let opened = |stderr: &str| stderr.contains("starting the memory engine");
    // It got as far as the database, and no further; no model was fetched on the way.
    let at_the_database =
        |stderr: &str| opened(stderr) && stderr.contains("cannot connect to Postgres") && !stderr.to_lowercase().contains("download") && !home.join("hub").exists();
    // A text is needed, from one place, within the limit.
    let (ok, stderr) = nowhere(&["policy", "draft"]);
    assert!(!ok && stderr.contains("--text") && !opened(&stderr), "{stderr}");
    let words = tmp.path().join("policy.txt");
    std::fs::write(&words, "Keep chat episodes 90 days.\n").unwrap();
    let (ok, stderr) = nowhere(&["policy", "draft", "--text", "x", "--file", words.to_str().unwrap()]);
    assert!(!ok && stderr.contains("cannot be used with") && !opened(&stderr), "{stderr}");
    let (ok, stderr) = nowhere(&["policy", "draft", "--text", "   "]);
    assert!(!ok && stderr.contains("a policy text is 1 to 4000 characters") && !opened(&stderr), "{stderr}");
    let long = "Keep chat episodes 90 days. ".repeat(200);
    let (ok, stderr) = nowhere(&["policy", "draft", "--text", &long, "--no-llm"]);
    assert!(!ok && stderr.contains("draft_max_text_chars") && stderr.contains("this one has 5599") && !opened(&stderr), "{stderr}");
    let (ok, stderr) = nowhere(&["policy", "draft", "--file", tmp.path().join("missing.txt").to_str().unwrap()]);
    assert!(!ok && stderr.contains("reading") && !opened(&stderr), "{stderr}");
    let (ok, stderr) = nowhere(&["policy", "draft", "--text", "Keep chat episodes 90 days.", "--team", "a", "--agent", "b"]);
    assert!(!ok && stderr.contains("name a team or an agent, not both") && !opened(&stderr), "{stderr}");
    // A text within bounds is taken on to the engine.
    let (ok, stderr) = nowhere(&["policy", "draft", "--file", words.to_str().unwrap(), "--no-llm", "--team", "support"]);
    assert!(!ok && at_the_database(&stderr), "{stderr}");

    // `propose` takes a spec file or a saved draft, not both and not neither; the
    // acknowledgement belongs to a draft.
    let spec = tmp.path().join("fine.toml");
    std::fs::write(&spec, "name = \"desk\"\n[scope]\ntenant = \"default\"\n").unwrap();
    let (ok, stderr) = nowhere(&["policy", "propose"]);
    assert!(!ok && stderr.contains("required") && !opened(&stderr), "{stderr}");
    let (ok, stderr) = nowhere(&["policy", "propose", spec.to_str().unwrap(), "--accept-gaps"]);
    assert!(!ok && stderr.contains("--accept-gaps goes with --from-draft") && !opened(&stderr), "{stderr}");
    let (ok, stderr) = nowhere(&["policy", "propose", spec.to_str().unwrap(), "--from-draft", spec.to_str().unwrap()]);
    assert!(!ok && stderr.contains("cannot be used with") && !opened(&stderr), "{stderr}");
    // A file that is not a draft, and a failed draft, are refused from the file.
    let (ok, stderr) = nowhere(&["policy", "propose", "--from-draft", spec.to_str().unwrap()]);
    assert!(!ok && stderr.contains("is not a draft saved by") && !opened(&stderr), "{stderr}");
    let draft = |outcome: &str, spec: serde_json::Value| {
        let mut d = serde_json::json!({
            "tenant": "default", "layer": "org", "outcome": outcome, "text_hash": "0".repeat(64), "text_chars": 27, "reader": "rules",
            "usage": {"calls": 0, "prompt_tokens": 0, "completion_tokens": 0}, "current": "gov-0", "changes": [], "side_by_side": [],
            "unaddressed": [], "unexplained": [], "not_expressible": [], "at": "2026-12-14T09:00:00Z",
        });
        if !spec.is_null() {
            d["spec"] = spec;
            d["spec_hash"] = serde_json::json!("0".repeat(64));
        }
        d.to_string()
    };
    let failed = tmp.path().join("failed.json");
    std::fs::write(&failed, draft("failed", serde_json::Value::Null)).unwrap();
    let (ok, stderr) = nowhere(&["policy", "propose", "--from-draft", failed.to_str().unwrap(), "--accept-gaps"]);
    assert!(!ok && stderr.contains("has no compiling spec to propose") && !opened(&stderr), "{stderr}");
    // A draft with a spec is taken on to the engine, which checks it.
    let saved = tmp.path().join("draft.json");
    std::fs::write(&saved, draft("drafted", serde_json::json!({"name": "drafted", "scope": {"tenant": "default"}, "retention": {"episodic_days": 90}}))).unwrap();
    let (ok, stderr) = nowhere(&["policy", "propose", "--from-draft", saved.to_str().unwrap()]);
    assert!(!ok && at_the_database(&stderr), "{stderr}");
}
