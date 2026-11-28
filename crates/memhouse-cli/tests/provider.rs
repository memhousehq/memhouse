// SPDX-License-Identifier: Apache-2.0
//! `memhouse provider` on the command line: what needs no database (G23). The sync itself is
//! tested in `memhouse-providers` (against mock accounts) and in the governance suite.

use std::process::Command;

fn memhouse(args: &[&str]) -> (bool, String, String) {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_memhouse")).args(args).env("MEMHOUSE_HOME", home.path()).env_remove("MEMHOUSE_CONFIG").output().expect("run memhouse");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn the_kinds_and_their_objects_are_listed_without_a_database() {
    let (ok, stdout, stderr) = memhouse(&["provider", "kinds"]);
    assert!(ok, "{stderr}");
    for expected in ["hubspot", "zendesk", "salesforce", "shopify", "contact (a subject)", "ticket", "customer (a subject)", "https://api.hubapi.com"] {
        assert!(stdout.contains(expected), "{expected:?} is missing:\n{stdout}");
    }
}

#[test]
fn the_credential_is_asked_for_by_the_name_of_its_variable() {
    let (ok, stdout, _) = memhouse(&["provider", "add", "--help"]);
    assert!(ok && stdout.contains("--token-env") && stdout.contains("never the credential itself"), "{stdout}");
    // There is no option that takes the credential.
    assert!(!stdout.contains("--token ") && !stdout.contains("--api-key") && !stdout.contains("--password"), "{stdout}");
    let (ok, _, stderr) = memhouse(&["provider", "add", "hubspot"]);
    assert!(!ok && stderr.contains("--token-env"), "{stderr}");
    let (ok, stdout, _) = memhouse(&["import", "--help"]);
    assert!(ok && stdout.contains("--format") && stdout.contains("chatlog") && stdout.contains("--report"), "{stdout}");
}
