// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! The program `memhouse-ee` on a Lite file: the commands of `memhouse` are there, a team's layer
//! goes from a file to active and back, and the tenant's policy is held to it.

use std::path::Path;
use std::process::Command;

/// Runs a command; its output, both streams, and whether it succeeded.
fn run(home: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_memhouse-ee"))
        .args(args)
        .env("MEMHOUSE_HOME", home)
        .env("MEMHOUSE_DATABASE_URL", format!("sqlite:{}", home.join("memhouse.db").display()))
        // No model is loaded and none is called: no command here embeds anything.
        .env("MEMHOUSE_EMBEDDING_PROVIDER", "openai")
        .env("OPENAI_API_KEY", "none")
        .env_remove("MEMHOUSE_CONFIG")
        .env_remove("DATABASE_URL")
        .output()
        .expect("run memhouse-ee");
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn a_layer_from_a_file_to_active_and_off_again() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let ok = |args: &[&str], says: &str| {
        let (ok, out) = run(home, args);
        assert!(ok && out.contains(says), "{args:?}: {out}");
        out
    };
    let refused = |args: &[&str], says: &str| {
        let (ok, out) = run(home, args);
        assert!(!ok && out.contains(says), "{args:?}: {out}");
    };
    let file = |name: &str, body: &str| {
        let path = home.join(name);
        std::fs::write(&path, format!("name = \"desk\"\n[scope]\ntenant = \"default\"\n{body}")).unwrap();
        path.to_str().unwrap().to_string()
    };
    assert_eq!(ok(&["--version"], "memhouse-ee").trim(), format!("memhouse-ee {}", env!("CARGO_PKG_VERSION")));
    let help = ok(&["--help"], "layers");
    assert!(["remember", "recall", "serve", "policy"].iter().all(|c| help.contains(c)), "{help}");

    let org = file("org.toml", "[write_gate]\nmax_content_chars = 4000\n");
    let team = file("team.toml", "[write_gate]\nmax_content_chars = 2000\n[ranking]\ndefault_k = 12\n");
    let loose = file("loose.toml", "[write_gate]\nmax_content_chars = 9000\n");
    let kept = file("kept.toml", "[retention]\nepisodic_days = 7\n");
    let both = file("both.toml", "team = \"support\"\nagent = \"agent:bot\"\n");
    let tighter = file("tighter.toml", "[write_gate]\nmax_content_chars = 1500\n");
    ok(&["policy", "propose", &org], "proposed v1");
    ok(&["policy", "approve", "1", "--approver", "Dana"], "v1 approved");

    // Refused from the file, with the reason.
    refused(&["layers", "validate", &loose, "--team", "support"], "would loosen what the org layer sets");
    refused(&["layers", "validate", &kept, "--team", "support"], "retention is set in the tenant's policy");
    refused(&["layers", "validate", &both], "names a team and an agent");
    refused(&["layers", "validate", &both, "--team", "sales"], "not team:sales");
    refused(&["layers", "status", "--team", ""], "is empty");

    ok(&["layers", "validate", &team, "--team", "support"], "team:support wins (strictest): 2000");
    ok(&["layers", "dry-run", &team, "--team", "support", "--since", "36h"], "says nothing about the candidate and is not a pass");
    refused(&["layers", "dry-run", &loose, "--team", "support"], "does not compile");
    refused(&["layers", "dry-run", &team, "--team", "support", "--since", "a week"], "is not a duration");
    let out = ok(&["layers", "propose", &team, "--team", "support"], "proposed v2");
    assert!(out.contains("dry run ") && out.contains(" ago by "), "{out}");
    // The commands it suggests name the tenant: pasted as they are, they are about this one.
    assert!(["`memhouse-ee layers show 2 --tenant default`", "`memhouse-ee layers approve 2 --tenant default --approver <name>`"].iter().all(|c| out.contains(c)), "{out}");
    // The tenant's own command does not take a team's spec for the tenant's.
    refused(&["policy", "approve", "2", "--approver", "Dana"], "is a spec of the team:support layer");
    ok(&["layers", "show", "2"], "# dry run");
    ok(&["layers", "approve", "2", "--approver", "Dana"], "layer team:support");
    ok(&["layers", "status"], "team:support");
    ok(&["layers", "effective", "--team", "support"], "ranking.default_k");
    ok(&["layers", "conflicts"], "write_gate.max_content_chars");
    ok(&["layers", "diff", "--team", "support", "--to", "default"], "write_gate.max_content_chars");

    // A change of the tenant's policy that overrides the team's needs the approver's word.
    ok(&["policy", "propose", &tighter], "proposed v3");
    refused(&["policy", "approve", "3", "--approver", "Dana"], "--accept-conflicts");
    ok(&["layers", "show", "3"], "overridden");
    ok(&["layers", "approve", "3", "--approver", "Dana", "--accept-conflicts"], "v3 approved");

    ok(&["layers", "rollback", "--team", "support", "--to", "default", "--approver", "Dana"], "team:support");
    ok(&["layers", "conflicts"], "no ");
}

/// The way back to the open source build: every layer off, and nothing else touched.
#[test]
fn drop_layers_turns_every_layer_off() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for (n, scope) in [("1", "team = \"support\""), ("2", "agent = \"agent:bot\"")] {
        let path = home.join("layer.toml");
        std::fs::write(&path, format!("name = \"desk\"\n[scope]\ntenant = \"default\"\n{scope}\n[ranking]\ndefault_k = 5\n")).unwrap();
        for args in [vec!["layers", "propose", path.to_str().unwrap()], vec!["layers", "approve", n, "--approver", "Dana"]] {
            let (ok, out) = run(home, &args);
            assert!(ok, "{args:?}: {out}");
        }
    }
    let (ok, out) = run(home, &["policy", "drop-layers", "--approver", "Dana"]);
    assert!(ok && out.contains("team:support") && out.contains("agent:agent:bot"), "{out}");
    let (ok, out) = run(home, &["layers", "status"]);
    assert!(ok && !out.contains("team:support"), "{out}");
}
