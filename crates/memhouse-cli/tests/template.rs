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
    for expected in ["personal@1.0.0", "coding@1.0.0", "support@2.1.0", "sales@2.0.0", "success@2.0.0", "helpdesk@1.0.0"] {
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
    let (ok, stdout, stderr) = memhouse(tmp.path(), &["template", "show", "support@2.1.0"], &[]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("support@2.1.0  Customer support") && stdout.contains("built in (trusted)") && stdout.contains("customer:<account-or-contact-id>"), "{stdout}");
    assert!(stdout.contains("recency_weight: 0.05") && stdout.contains("every promise made to the customer as `commitment`"), "{stdout}");
    // Version 2 (TPL-02): what it sets is in the policy it shows.
    assert!(stdout.contains("hold_until_fulfilled: true") && stdout.contains("episodic_days: 365") && stdout.contains("org_subjects"), "{stdout}");
    // Version 1 is no longer built in: a tenant that runs it keeps it in its install row.
    let (ok, _, stderr) = memhouse(tmp.path(), &["template", "show", "support@1.0.0"], &[]);
    assert!(!ok && stderr.contains("not found"), "{stderr}");
    let (ok, _, stderr) = memhouse(tmp.path(), &["template", "show", "support@9.9.9"], &[]);
    assert!(!ok && stderr.contains("not found"), "{stderr}");
    let (ok, stdout, _) = memhouse(tmp.path(), &["agents"], &[]);
    assert!(ok && stdout.contains("support") && stdout.contains("customer:<account-or-contact-id>") && stdout.contains("success"), "{stdout}");
    // G24 part 6 (TPL-08): the three customer-facing templates show their starter suite, and
    // the sales and success templates what their version 2 sets; `up --template` takes the
    // wider redaction list from the manifest.
    for (name, version) in [("support", "2.1.0"), ("sales", "2.0.0"), ("success", "2.0.0")] {
        let (ok, stdout, stderr) = memhouse(tmp.path(), &["template", "show", name], &[]);
        assert!(ok && stdout.contains(&format!("{name}@{version}")) && stdout.contains(&format!("{name}.starter")), "{stdout}\n{stderr}");
        assert!(stdout.contains("redact:   secret, card, ssn, iban, email, phone") && stdout.contains("suites/starter.yaml"), "{stdout}");
        if name != "support" {
            assert!(stdout.contains("episodic_days: 730") && !stdout.contains("hold_until_fulfilled: true") && stdout.contains("nothing confirms it for you"), "{stdout}");
        }
    }
    let (ok, stdout, _) = memhouse(tmp.path(), &["template", "show", "personal"], &[]);
    assert!(ok && stdout.contains("suites:   none"), "{stdout}");
    // The packaged starter suites are what `memhouse bench starter --write` writes.
    let packages = Path::new(env!("CARGO_MANIFEST_DIR")).join("../memhouse-core/templates");
    let (ok, _, stderr) = memhouse(tmp.path(), &["bench", "starter", "--check", "--packages", packages.to_str().unwrap()], &[]);
    assert!(ok, "{stderr}");
    let (ok, stdout, _) = memhouse(tmp.path(), &["bench", "starter", "--template", "sales"], &[]);
    assert!(
        ok && stdout.starts_with("# SPDX-License-Identifier: Apache-2.0") && stdout.contains("name: starter") && stdout.contains("case-deal-stage-and-next-step"),
        "{}",
        &stdout[..stdout.len().min(400)]
    );
    let (ok, _, stderr) = memhouse(tmp.path(), &["bench", "starter", "--template", "coding"], &[]);
    assert!(!ok && stderr.contains("ships no starter suite"), "{stderr}");
    let (ok, stdout, _) = memhouse(tmp.path(), &["template", "--help"], &[]);
    for sub in ["list", "show", "pack", "keygen", "sign", "verify", "publish", "install", "upgrade", "rollback"] {
        assert!(ok && stdout.contains(sub), "{sub} is missing:\n{stdout}");
    }
    // There is no option that takes a private key's value: only a file.
    let (_, stdout, _) = memhouse(tmp.path(), &["template", "sign", "--help"], &[]);
    assert!(stdout.contains("--key <KEY>") && stdout.contains("private key file"), "{stdout}");
}

/// Review findings on the commands that need no database: a private key given where a public
/// key belongs is not printed, a linked package directory is refused, `sign` does not write
/// a signature that takes the package over its limits, and publishing a signature for
/// content the registry has unsigned updates the registry's copy.
#[test]
fn keys_are_not_echoed_links_are_refused_and_a_signature_is_published_for_content_that_is_there() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let pkg = tmp.path().join("pkg");
    write_package(&pkg);
    let pkg_arg = pkg.to_str().unwrap();
    let key_file = tmp.path().join("signing.key");
    let key_arg = key_file.to_str().unwrap();
    let (ok, stdout, stderr) = memhouse(&home, &["template", "keygen", "--out", key_arg], &[]);
    assert!(ok, "{stderr}");
    let public = stdout.lines().find_map(|l| l.strip_prefix("Public key: ")).unwrap().trim().to_string();
    let private_line = std::fs::read_to_string(&key_file).unwrap().lines().find(|l| l.starts_with("ed25519-private:")).unwrap().to_string();
    let secret = private_line.strip_prefix("ed25519-private:").unwrap();

    // The private key line pasted into the trusted keys, after a good one: the error names
    // the entry by its place and says what it is, and prints none of it.
    let pasted = format!("{public},{private_line}");
    for args in [vec!["template", "verify", pkg_arg], vec!["template", "list", "--available"], vec!["template", "show", "support"]] {
        let (ok, stdout, stderr) = memhouse(&home, &args, &[("MEMHOUSE_TEMPLATE_KEYS", pasted.as_str())]);
        assert!(!ok && stderr.contains("templates.trusted_keys[1]") && stderr.contains("private signing key"), "{args:?}: {stderr}");
        assert!(!stderr.contains(&secret[..12]) && !stdout.contains(&secret[..12]) && !stderr.contains(&secret[secret.len() - 12..]), "{args:?} printed the key: {stderr}");
    }
    // The same from the configuration file.
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), format!("[templates]\ntrusted_keys = [\"{private_line}\"]\n")).unwrap();
    let (ok, stdout, stderr) = memhouse(&home, &["template", "verify", pkg_arg], &[]);
    assert!(!ok && stderr.contains("templates.trusted_keys[0]"), "{stderr}");
    assert!(!stderr.contains(&secret[..12]) && !stdout.contains(&secret[..12]), "the key was printed: {stderr}");
    std::fs::remove_file(home.join("config.toml")).unwrap();
    // Any other value that is not a key is not repeated either.
    let (ok, _, stderr) = memhouse(&home, &["template", "verify", pkg_arg], &[("MEMHOUSE_TEMPLATE_KEYS", "hunter2-not-a-key")]);
    assert!(!ok && stderr.contains("templates.trusted_keys[0]") && !stderr.contains("hunter2"), "{stderr}");

    // A package directory that is a symbolic link is not read through.
    #[cfg(unix)]
    {
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&pkg, &link).unwrap();
        for cmd in ["pack", "verify"] {
            // Named as it is, and in the forms the system would follow to the directory.
            for form in ["", "/", "/."] {
                let arg = format!("{}{form}", link.to_str().unwrap());
                let (ok, _, stderr) = memhouse(&home, &["template", cmd, &arg], &[]);
                assert!(!ok && stderr.contains("is a symbolic link"), "{cmd} {arg}: {stderr}");
            }
        }
    }

    // Published unsigned on the operator's word, then signed and published again: the
    // registry's copy carries the signature from then on, and the output says so.
    let trusted = [("MEMHOUSE_TEMPLATE_KEYS", public.as_str())];
    let (ok, stdout, stderr) = memhouse(&home, &["template", "publish", pkg_arg, "--allow-unsigned"], &trusted);
    assert!(ok && stdout.contains("published helpdesk@1.0.0 (not signed)"), "{stdout}\n{stderr}");
    assert!(!home.join("templates/helpdesk/1.0.0/template.sig").exists());
    let (ok, _, stderr) = memhouse(&home, &["template", "sign", pkg_arg, "--key", key_arg], &[]);
    assert!(ok, "{stderr}");
    let (ok, stdout, stderr) = memhouse(&home, &["template", "publish", pkg_arg], &trusted);
    assert!(ok && stdout.contains("its signature is now this package's (signed by trusted key") && !stdout.contains("✓ published"), "{stdout}\n{stderr}");
    assert_eq!(std::fs::read(home.join("templates/helpdesk/1.0.0/template.sig")).unwrap(), std::fs::read(pkg.join("template.sig")).unwrap());
    let (ok, stdout, _) = memhouse(&home, &["template", "list", "--available"], &trusted);
    assert!(ok && stdout.lines().any(|l| l.contains("helpdesk@1.0.0") && l.contains("trusted (")), "{stdout}");
    // The same again changes nothing; and the unsigned content does not take the signature away.
    let (ok, stdout, _) = memhouse(&home, &["template", "publish", pkg_arg], &trusted);
    assert!(ok && stdout.contains("nothing changed"), "{stdout}");
    std::fs::remove_file(pkg.join("template.sig")).unwrap();
    let (ok, stdout, stderr) = memhouse(&home, &["template", "publish", pkg_arg, "--allow-unsigned"], &trusted);
    assert!(ok && stdout.contains("signed by a trusted key") && stdout.contains("the registry's signature stays"), "{stdout}\n{stderr}");
    assert!(home.join("templates/helpdesk/1.0.0/template.sig").is_file());
    // On a server that does not trust that key the registry's signature is kept too, and
    // is not called a trusted one: the copy still installs only with --allow-unsigned.
    let (ok, stdout, stderr) = memhouse(&home, &["template", "publish", pkg_arg, "--allow-unsigned"], &[]);
    assert!(
        ok && stdout.contains("a signature that is not a trusted key's") && stdout.contains("--allow-unsigned") && !stdout.contains("signed by a trusted key"),
        "{stdout}\n{stderr}"
    );
    assert!(home.join("templates/helpdesk/1.0.0/template.sig").is_file());

    // Finding: a signature in the registry that does not verify (here one made for other
    // content) is not called an untrusted one, and no --allow-unsigned is suggested for a
    // copy no install accepts. Publishing the unsigned package takes the bad signature away
    // and says so; the registry's copy is then the unsigned one, which does install on the
    // operator's word.
    let other = tmp.path().join("other");
    write_package(&other);
    std::fs::write(other.join("guidance.md"), "Other content.\n").unwrap();
    let (ok, _, stderr) = memhouse(&home, &["template", "sign", other.to_str().unwrap(), "--key", key_arg], &[]);
    assert!(ok, "{stderr}");
    let stored_sig = home.join("templates/helpdesk/1.0.0/template.sig");
    let break_it = || std::fs::copy(other.join("template.sig"), &stored_sig).unwrap();
    break_it();
    let (ok, stdout, _) = memhouse(&home, &["template", "list", "--available"], &trusted);
    assert!(ok && stdout.lines().any(|l| l.contains("helpdesk@1.0.0") && l.contains("REFUSED") && l.contains("does not verify")), "{stdout}");
    let (ok, stdout, stderr) = memhouse(&home, &["template", "publish", pkg_arg, "--allow-unsigned"], &trusted);
    assert!(
        ok && stdout.contains("a signature that does not verify")
            && stdout.contains("the bad template.sig is removed")
            && stdout.contains("not signed")
            && !stdout.contains("not a trusted key's")
            && !stdout.contains("still installs only with --allow-unsigned"),
        "{stdout}\n{stderr}"
    );
    assert!(!stored_sig.exists(), "the signature that does not verify is still in the registry");
    let (ok, stdout, _) = memhouse(&home, &["template", "list", "--available"], &trusted);
    assert!(ok && stdout.lines().any(|l| l.contains("helpdesk@1.0.0") && l.contains("needs --allow-unsigned (unsigned)")), "{stdout}");
    // A correctly signed package replaces a signature that does not verify.
    break_it();
    let (ok, _, stderr) = memhouse(&home, &["template", "sign", pkg_arg, "--key", key_arg], &[]);
    assert!(ok, "{stderr}");
    let (ok, stdout, stderr) = memhouse(&home, &["template", "publish", pkg_arg], &trusted);
    assert!(ok && stdout.contains("its signature is now this package's (signed by trusted key"), "{stdout}\n{stderr}");
    assert_eq!(std::fs::read(&stored_sig).unwrap(), std::fs::read(pkg.join("template.sig")).unwrap());
    std::fs::remove_file(pkg.join("template.sig")).unwrap();

    // 64 files without a signature: `sign` refuses to write the 65th, and the package still packs.
    for i in 0..60 {
        std::fs::write(
            pkg.join(format!("suites/s{i}.yaml")),
            format!("name: s{i}\nconversations:\n  - id: c1\n    sessions:\n      - turns:\n          - {{ say: \"The printer is on floor two\", expect: commit, key: printer }}\n        ask:\n          - {{ q: \"Where is the printer?\", key: printer }}\n"),
        )
        .unwrap();
    }
    let (ok, stdout, stderr) = memhouse(&home, &["template", "pack", pkg_arg], &[]);
    assert!(ok && stdout.matches(" bytes  ").count() == 64, "{stdout}\n{stderr}");
    let (ok, _, stderr) = memhouse(&home, &["template", "sign", pkg_arg, "--key", key_arg], &[]);
    assert!(!ok && stderr.contains("over its limits") && !pkg.join("template.sig").exists(), "{stderr}");
    let (ok, _, stderr) = memhouse(&home, &["template", "pack", pkg_arg], &[]);
    assert!(ok, "{stderr}");
}
