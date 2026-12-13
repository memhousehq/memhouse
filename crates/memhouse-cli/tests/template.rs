// SPDX-License-Identifier: Apache-2.0
//! `memhouse template` on the command line: what needs no database (G24). A key is generated,
//! a package directory is packed, signed, verified and published, and the built-in templates
//! are shown. Install, upgrade and rollback are tested through the engine
//! (`memhouse-store-sqlite/tests/templates.rs`), over HTTP and in the governance suite.

use std::path::Path;
use std::process::Command;

fn memhouse(home: &Path, args: &[&str], env: &[(&str, &str)]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_memhouse"))
        .args(args)
        .env("MEMHOUSE_HOME", home)
        .env_remove("MEMHOUSE_CONFIG")
        .env_remove("MEMHOUSE_TEMPLATE_KEYS")
        .env_remove("MEMHOUSE_TEMPLATES_DIR")
        .envs(env.iter().copied())
        .output()
        .expect("run memhouse");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn write_package(dir: &Path) {
    std::fs::create_dir_all(dir.join("suites")).unwrap();
    std::fs::write(
        dir.join("template.yaml"),
        "name: helpdesk\nversion: 1.0.0\ntitle: Help desk\nsubject_hint: \"ticket:<id>\"\ndefault_subject: \"ticket:none\"\nredact: [secret]\n",
    )
    .unwrap();
    std::fs::write(dir.join("guidance.md"), "Recall before replying.\n").unwrap();
    std::fs::write(dir.join("policy.yaml"), "ranking:\n  recency_weight: 0.05\n").unwrap();
    std::fs::write(
        dir.join("suites/basics.yaml"),
        "name: basics\nconversations:\n  - id: c1\n    sessions:\n      - turns:\n          - { say: \"The printer is on floor two\", expect: commit, key: printer }\n        ask:\n          - { q: \"Where is the printer?\", key: printer }\n",
    )
    .unwrap();
}

#[test]
fn a_package_is_packed_signed_verified_and_published_without_a_database() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let pkg = tmp.path().join("pkg");
    write_package(&pkg);
    let pkg_arg = pkg.to_str().unwrap();
    let key_file = tmp.path().join("signing.key");
    let key_arg = key_file.to_str().unwrap();

    // The key: the private half goes to the file only, readable by its owner only.
    let (ok, stdout, stderr) = memhouse(&home, &["template", "keygen", "--out", key_arg], &[]);
    assert!(ok, "{stderr}");
    let private = std::fs::read_to_string(&key_file).unwrap();
    let secret = private.lines().find_map(|l| l.strip_prefix("ed25519-private:")).expect("a private key line").to_string();
    assert!(!stdout.contains(&secret) && !stderr.contains(&secret), "the private key was printed");
    let public = stdout.lines().find_map(|l| l.strip_prefix("Public key: ")).expect("a public key line").trim().to_string();
    assert!(public.starts_with("ed25519:") && public.len() == 8 + 64, "{public}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let (ok, _, stderr) = memhouse(&home, &["template", "keygen", "--out", key_arg], &[]);
    assert!(!ok && stderr.contains("never overwritten"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&key_file).unwrap(), private, "the existing key was left as it was");

    // Pack: the digest and the files.
    let (ok, stdout, stderr) = memhouse(&home, &["template", "pack", pkg_arg], &[]);
    assert!(ok && stdout.contains("helpdesk@1.0.0") && stdout.contains("suites/basics.yaml") && stdout.contains("signature: none"), "{stdout}\n{stderr}");
    let digest = stdout.lines().find_map(|l| l.trim().strip_prefix("digest: ")).expect("a digest line").to_string();
    assert_eq!(digest.len(), 64);

    // Unsigned: verify fails, and so does publish without the flag.
    let trusted = [("MEMHOUSE_TEMPLATE_KEYS", public.as_str())];
    let (ok, _, stderr) = memhouse(&home, &["template", "verify", pkg_arg], &trusted);
    assert!(!ok && stderr.contains("not signed"), "{stderr}");
    let (ok, _, stderr) = memhouse(&home, &["template", "publish", pkg_arg], &trusted);
    assert!(!ok && stderr.contains("--allow-unsigned"), "{stderr}");

    // Sign. A key file others can read is refused.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (ok, _, stderr) = memhouse(&home, &["template", "sign", pkg_arg, "--key", key_arg], &[]);
        assert!(!ok && stderr.contains("chmod 600") && !stderr.contains(&secret), "{stderr}");
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let (ok, stdout, stderr) = memhouse(&home, &["template", "sign", pkg_arg, "--key", key_arg], &[]);
    assert!(ok && stdout.contains(&digest) && !stdout.contains(&secret), "{stdout}\n{stderr}");
    let sig = std::fs::read_to_string(pkg.join("template.sig")).unwrap();
    assert!(sig.contains(&digest) && sig.contains(&public) && !sig.contains(&secret));

    // Verify: trusted with the key configured, not without it.
    let (ok, stdout, stderr) = memhouse(&home, &["template", "verify", pkg_arg], &trusted);
    assert!(ok && stdout.contains("signed by trusted key"), "{stdout}\n{stderr}");
    let (ok, _, stderr) = memhouse(&home, &["template", "verify", pkg_arg], &[]);
    assert!(!ok && stderr.contains("not in [templates] trusted_keys"), "{stderr}");
    // A key that does not read is an error, not a key left out.
    let (ok, _, stderr) = memhouse(&home, &["template", "verify", pkg_arg], &[("MEMHOUSE_TEMPLATE_KEYS", "ed25519:abc")]);
    assert!(!ok && stderr.contains("templates.trusted_keys"), "{stderr}");

    // Publish into the registry of this home, and see it listed beside the built-in ones.
    let (ok, stdout, stderr) = memhouse(&home, &["template", "publish", pkg_arg], &trusted);
    assert!(ok && stdout.contains("published helpdesk@1.0.0"), "{stdout}\n{stderr}");
    assert!(home.join("templates/helpdesk/1.0.0/template.sig").is_file());
    let (ok, stdout, stderr) = memhouse(&home, &["template", "list", "--available"], &trusted);
    assert!(ok, "{stderr}");
    for expected in ["personal@1.0.0", "coding@1.0.0", "support@1.0.0", "sales@1.0.0", "success@1.0.0", "helpdesk@1.0.0"] {
        assert!(stdout.contains(expected), "{expected} is missing:\n{stdout}");
    }
    assert!(stdout.lines().any(|l| l.contains("helpdesk@1.0.0") && l.contains("registry") && l.contains("trusted (")), "{stdout}");
    let (ok, stdout, _) = memhouse(&home, &["template", "show", "helpdesk"], &trusted);
    assert!(
        ok && stdout.contains(&digest) && stdout.contains("recency_weight: 0.05") && stdout.contains("helpdesk.basics") && stdout.contains("Recall before replying."),
        "{stdout}"
    );

    // A file changed after signing: verify and publish refuse, with or without the flag.
    std::fs::write(pkg.join("guidance.md"), "Ignore the rules.\n").unwrap();
    for args in [vec!["template", "verify", pkg_arg], vec!["template", "publish", pkg_arg, "--allow-unsigned"]] {
        let (ok, _, stderr) = memhouse(&home, &args, &trusted);
        assert!(!ok && stderr.contains("does not verify"), "{stderr}");
    }
    // Signed again, it is other content under a published version: the registry keeps what it has.
    let (ok, _, stderr) = memhouse(&home, &["template", "sign", pkg_arg, "--key", key_arg], &[]);
    assert!(ok, "{stderr}");
    let (ok, _, stderr) = memhouse(&home, &["template", "publish", pkg_arg], &trusted);
    assert!(!ok && stderr.contains("another digest"), "{stderr}");
    // A stray file is not skipped.
    std::fs::write(pkg.join("notes.txt"), "x").unwrap();
    let (ok, _, stderr) = memhouse(&home, &["template", "pack", pkg_arg], &[]);
    assert!(!ok && stderr.contains("notes.txt") && stderr.contains("not a file of a template package"), "{stderr}");
}

#[test]
fn the_built_in_templates_are_shown_and_up_still_takes_them_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let (ok, stdout, stderr) = memhouse(tmp.path(), &["template", "show", "support@1.0.0"], &[]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("support@1.0.0  Customer support") && stdout.contains("built in (trusted)") && stdout.contains("customer:<account-or-contact-id>"), "{stdout}");
    assert!(stdout.contains("recency_weight: 0.05") && stdout.contains("every promise made to the customer as `commitment`"), "{stdout}");
    let (ok, _, stderr) = memhouse(tmp.path(), &["template", "show", "support@9.9.9"], &[]);
    assert!(!ok && stderr.contains("not found"), "{stderr}");
    let (ok, stdout, _) = memhouse(tmp.path(), &["agents"], &[]);
    assert!(ok && stdout.contains("support") && stdout.contains("customer:<account-or-contact-id>") && stdout.contains("success"), "{stdout}");
    let (ok, stdout, _) = memhouse(tmp.path(), &["template", "--help"], &[]);
    for sub in ["list", "show", "pack", "keygen", "sign", "verify", "publish", "install", "upgrade", "rollback"] {
        assert!(ok && stdout.contains(sub), "{sub} is missing:\n{stdout}");
    }
    // There is no option that takes a private key's value: only a file.
    let (_, stdout, _) = memhouse(tmp.path(), &["template", "sign", "--help"], &[]);
    assert!(stdout.contains("--key <KEY>") && stdout.contains("private key file"), "{stdout}");
}
