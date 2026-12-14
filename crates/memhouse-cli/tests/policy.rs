// SPDX-License-Identifier: Apache-2.0
//! `memhouse policy` on the command line: what needs no database (G08; layers, G24). The
//! tenant-wide policy validates against the configuration alone; the layer commands exist and
//! take `--team` and `--agent`. Layers themselves are tested through the engine
//! (`memhouse-store-sqlite/tests/policy_layers.rs`), over HTTP and in the governance suite.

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
