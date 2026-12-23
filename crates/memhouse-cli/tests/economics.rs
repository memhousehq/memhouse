// SPDX-License-Identifier: Apache-2.0
//! `memhouse usage` and `memhouse budget` on the command line: what needs no database (G25;
//! ECON-01, ECON-06). A change that cannot be read is refused before anything is opened; the
//! commands themselves are tested through the engine (`memhouse-store-sqlite/tests/economics.rs`)
//! and over HTTP.

use std::process::Command;

fn memhouse(args: &[&str]) -> (bool, String, String) {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_memhouse")).args(args).env("MEMHOUSE_HOME", home.path()).env_remove("MEMHOUSE_CONFIG").output().expect("run memhouse");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn the_commands_say_what_they_take() {
    let (ok, stdout, _) = memhouse(&["usage", "--help"]);
    assert!(ok && stdout.contains("--from") && stdout.contains("--to") && stdout.contains("--by-agent") && stdout.contains("--json"), "{stdout}");
    let (ok, stdout, _) = memhouse(&["budget", "set", "--help"]);
    for flag in ["--spend-usd", "--max-records", "--max-bytes", "--reason", "--by", "--tenant", "unlimited"] {
        assert!(ok && stdout.contains(flag), "{flag} is missing:\n{stdout}");
    }
    let (ok, stdout, _) = memhouse(&["budget", "show", "--help"]);
    assert!(ok && stdout.contains("--json"), "{stdout}");
}

#[test]
fn a_budget_change_that_cannot_be_read_is_refused_before_anything_is_opened() {
    // No database is configured here: each refusal comes from reading the arguments.
    let refused = |args: &[&str], why: &str| {
        let (ok, stdout, stderr) = memhouse(args);
        assert!(!ok && stdout.is_empty() && stderr.contains(why), "{args:?}: {stdout}\n{stderr}");
    };
    // A change says why.
    refused(&["budget", "set", "--spend-usd", "5"], "--reason");
    refused(&["budget", "set", "--spend-usd", "5", "--reason", "  "], "--reason says why");
    // It names a limit, and each limit is an amount, `default` or `unlimited`.
    refused(&["budget", "set", "--reason", "trial"], "name at least one limit");
    refused(&["budget", "set", "--spend-usd", "lots", "--reason", "trial"], "--spend-usd takes an amount in USD");
    refused(&["budget", "set", "--spend-usd=-1", "--reason", "trial"], "--spend-usd is not negative");
    refused(&["budget", "set", "--max-records", "1.5", "--reason", "trial"], "--max-records takes a whole number");
    refused(&["budget", "set", "--max-bytes", "many", "--reason", "trial"], "--max-bytes takes a whole number");
    refused(&["budget", "set", "--spend-usd", "5", "--reason", "trial", "--by", " "], "--by names who");
    // A window that cannot be read.
    refused(&["usage", "--from", "yesterday"], "--from takes a time");
    refused(&["usage", "--from", "2026-12-02T00:00:00Z", "--to", "2026-12-01T00:00:00Z"], "--to is after --from");
}
