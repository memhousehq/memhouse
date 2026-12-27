// SPDX-License-Identifier: Apache-2.0
//! The open source `memhouse` and policy layers (POL-06), on a Lite file: a team's spec is no spec of
//! the tenant's, and `policy drop-layers` runs without a layer to turn off.

use std::path::Path;
use std::process::Command;

fn run(home: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_memhouse"))
        .args(args)
        .env("MEMHOUSE_HOME", home)
        .env("MEMHOUSE_DATABASE_URL", format!("sqlite:{}", home.join("memhouse.db").display()))
        // No model is loaded and none is called: no command here embeds anything.
        .env("MEMHOUSE_EMBEDDING_PROVIDER", "openai")
        .env("OPENAI_API_KEY", "none")
        .env_remove("MEMHOUSE_CONFIG")
        .env_remove("DATABASE_URL")
        .output()
        .expect("run memhouse");
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn a_team_spec_is_refused_and_drop_layers_needs_an_approver() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let team = home.join("team.toml");
    std::fs::write(&team, "name = \"desk\"\n[scope]\ntenant = \"default\"\nteam = \"support\"\n").unwrap();
    // Taken as the tenant's, it would run for everyone.
    let (ok, out) = run(home, &["policy", "propose", team.to_str().unwrap()]);
    assert!(!ok && out.contains("team"), "{out}");
    let (ok, out) = run(home, &["policy", "drop-layers"]);
    assert!(!ok && out.contains("--approver"), "{out}");
    let (ok, out) = run(home, &["policy", "drop-layers", "--approver", "Dana"]);
    assert!(ok && out.contains("no "), "{out}");
    let (ok, out) = run(home, &["--help"]);
    assert!(ok && !out.contains("layers  "), "the open source build offers no layers command: {out}");
}
