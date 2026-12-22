// SPDX-License-Identifier: Apache-2.0
//! The licence boundary (RP-02, ADR 0009): commercial features live in `ee/`, and nothing outside
//! it may use them, so the open source build is complete and Apache-2.0 throughout. The other
//! direction is allowed. Crates in `ee/` are also kept off the public registries (PK-01).
//!
//! This reads manifests and symbolic links. Source can also reach a file of `ee/` without a
//! dependency (`include!`, `#[path]`, a build script), and only a build resolves those for certain:
//! hosted CI deletes `ee/` before it compiles and tests the workspace, with default features on Linux
//! (`.github/workflows/ci.yml`).

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The directory of the commercial features, and the prefix of its crates' names.
pub const DIR: &str = "ee/";
const PREFIX: &str = "memhouse-ee-";

/// What breaks the boundary in `metadata`, the answer of `cargo metadata --no-deps`.
fn manifest_problems(root: &Path, metadata: &Value) -> Vec<String> {
    let ee = root.join(DIR);
    let mut problems = vec![];
    for p in metadata["packages"].as_array().into_iter().flatten() {
        let name = p["name"].as_str().unwrap_or("?");
        if p["manifest_path"].as_str().is_some_and(|m| Path::new(m).starts_with(&ee)) {
            if !name.starts_with(PREFIX) {
                problems.push(format!("{name}: a crate in {DIR} must be named {PREFIX}*"));
            }
            // `publish = false` is an empty list of registries here; no key at all is null.
            if !p["publish"].as_array().is_some_and(|r| r.is_empty()) {
                problems.push(format!("{name}: a crate in {DIR} must set `publish = false`"));
            }
            continue;
        }
        // Every kind counts, dev and build dependencies too, and so does an optional one. `name`
        // is the real name of a dependency that was renamed.
        for d in p["dependencies"].as_array().into_iter().flatten() {
            let dep = d["name"].as_str().unwrap_or("?");
            if dep.starts_with(PREFIX) || d["path"].as_str().is_some_and(|x| Path::new(x).starts_with(&ee)) {
                problems.push(format!("{name}: depends on {dep}, which is in {DIR}"));
            }
        }
    }
    problems
}

/// `cargo metadata` for one manifest: its package, or its whole workspace.
fn metadata(root: &Path, manifest: &str) -> Result<Value, String> {
    let out = std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["metadata", "--no-deps", "--format-version", "1", "--manifest-path", manifest])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo metadata for {manifest}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata for {manifest}: {e}"))
}

/// `files` are the repository's, symbolic links to directories among them.
pub fn check(root: &Path, files: &[String]) -> Result<Vec<String>, String> {
    // Cargo reports real paths.
    let root = &root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
    let ee = root.join(DIR);
    let mut problems = vec![];
    // Every manifest, not only the members of the root workspace: `ee/` is a workspace of its own,
    // and a crate can be left out of any.
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for f in files.iter().filter(|f| *f == "Cargo.toml" || f.ends_with("/Cargo.toml")) {
        if seen.contains(&root.join(f)) {
            continue;
        }
        let mut m = metadata(root, f)?;
        let open_workspace = m["workspace_root"].as_str().is_some_and(|w| Path::new(w) == root);
        if let Some(packages) = m["packages"].as_array_mut() {
            packages.retain(|p| p["manifest_path"].as_str().is_some_and(|x| seen.insert(x.into())));
            for p in packages.iter().filter(|_| open_workspace) {
                if p["manifest_path"].as_str().is_some_and(|x| Path::new(x).starts_with(&ee)) {
                    problems.push(format!("{}: is a member of the root workspace, which must build without {DIR}", p["name"].as_str().unwrap_or("?")));
                }
            }
        }
        problems.extend(manifest_problems(root, &m));
    }
    for f in files.iter().filter(|f| !f.starts_with(DIR)) {
        let path = root.join(f);
        // Crates reach shared directories through symbolic links (`languages`, `LICENSE`).
        if path.is_symlink() && path.canonicalize().is_ok_and(|to| to.starts_with(&ee)) {
            problems.push(format!("{f}: is a symbolic link into {DIR}"));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn package(name: &str, dir: &str, publish: Value, dependencies: Value) -> Value {
        json!({ "name": name, "manifest_path": format!("/r/{dir}/Cargo.toml"), "publish": publish, "dependencies": dependencies })
    }

    fn problems(packages: Vec<Value>) -> Vec<String> {
        manifest_problems(Path::new("/r"), &json!({ "packages": packages }))
    }

    #[test]
    fn commercial_code_may_use_the_engine_and_not_the_reverse() {
        let core = |deps| package("memhouse-core", "crates/memhouse-core", Value::Null, deps);
        let ee = package("memhouse-ee-x", "ee/crates/memhouse-ee-x", json!([]), json!([{ "name": "memhouse-core", "path": "/r/crates/memhouse-core" }]));
        assert_eq!(problems(vec![core(json!([])), ee.clone()]), Vec::<String>::new());
        for dep in [
            json!({ "name": "memhouse-ee-x", "path": "/r/ee/crates/memhouse-ee-x" }),
            json!({ "name": "memhouse-ee-x", "path": null, "optional": true, "kind": "dev" }),
            json!({ "name": "other", "path": "/r/ee/crates/other" }),
        ] {
            assert_eq!(problems(vec![core(json!([dep])), ee.clone()]).len(), 1, "{dep}");
        }
        // A directory whose name only begins with `ee` is not the commercial one.
        assert_eq!(problems(vec![core(json!([{ "name": "eel", "path": "/r/eel" }]))]), Vec::<String>::new());
    }

    #[test]
    fn commercial_crates_are_named_and_never_published() {
        for (name, publish) in [("memhouse-ee-x", Value::Null), ("memhouse-ee-x", json!(["crates-io"])), ("memhouse-x", json!([]))] {
            assert_eq!(problems(vec![package(name, "ee/crates/x", publish.clone(), json!([]))]).len(), 1, "{name} {publish}");
        }
    }

    /// A repository on disk that breaks every rule `check` reads from files, each found once.
    #[cfg(unix)]
    #[test]
    fn a_broken_repository_is_reported() {
        let root = std::env::temp_dir().join(format!("memhouse-boundary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |f: &str, text: &str| {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        let package = |name: &str, more: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{more}");
        write("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"a\", \"ee/crates/in\"]\nexclude = [\"b\", \"ee/crates/out\"]\n");
        write("a/Cargo.toml", &package("a", ""));
        write("a/src/lib.rs", "");
        // Outside the root workspace, and so not in its metadata.
        write("b/Cargo.toml", &package("b", "[dependencies]\nmemhouse-ee-out = { path = \"../ee/crates/out\" }\n[workspace]\n"));
        write("b/src/lib.rs", "");
        write("ee/crates/in/Cargo.toml", &package("memhouse-ee-in", "publish = false\n"));
        write("ee/crates/in/src/lib.rs", "");
        write("ee/crates/out/Cargo.toml", &package("memhouse-ee-out", "[workspace]\n"));
        write("ee/crates/out/src/lib.rs", "");
        std::os::unix::fs::symlink("ee", root.join("alias")).unwrap();
        let files = ["Cargo.toml", "a/Cargo.toml", "alias", "b/Cargo.toml", "ee/crates/in/Cargo.toml", "ee/crates/out/Cargo.toml"].map(String::from);
        let found = check(&root, &files);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            found.unwrap(),
            [
                "memhouse-ee-in: is a member of the root workspace, which must build without ee/",
                "b: depends on memhouse-ee-out, which is in ee/",
                "memhouse-ee-out: a crate in ee/ must set `publish = false`",
                "alias: is a symbolic link into ee/",
            ]
        );
    }

    /// Git quotes a name that isn't ASCII unless asked not to; the file must not drop out for it.
    #[cfg(unix)]
    #[test]
    fn a_name_outside_ascii_is_listed() {
        let root = std::env::temp_dir().join(format!("memhouse-entries-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("ee/crates/café")).unwrap();
        std::fs::write(root.join("ee/crates/café/Cargo.toml"), "").unwrap();
        std::os::unix::fs::symlink("ee", root.join("alias")).unwrap();
        let git = std::process::Command::new("git").args(["init", "-q"]).current_dir(&root).status();
        let mut listed = crate::entries(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(git.unwrap().success());
        if let Ok(l) = &mut listed {
            l.sort();
        }
        assert_eq!(listed.unwrap(), ["alias", "ee/crates/café/Cargo.toml"]);
    }

    /// The repository itself keeps the boundary: the same files as `cargo xtask boundary` reads.
    #[test]
    fn the_repository_keeps_the_boundary() {
        let root = crate::workspace_root();
        let files = crate::entries(&root).unwrap();
        assert!(files.iter().any(|f| f == "xtask/src/boundary.rs"), "the source files are listed");
        assert_eq!(check(&root, &files).unwrap(), Vec::<String>::new());
    }
}
