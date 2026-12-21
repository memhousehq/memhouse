// SPDX-License-Identifier: Apache-2.0
//! The licence boundary (RP-02, ADR 0009): commercial features live in `ee/`, and nothing outside
//! it may use them, so the open source build is complete and Apache-2.0 throughout. The other
//! direction is allowed. Crates in `ee/` are also kept off the public registries (PK-01).

use regex::Regex;
use serde_json::Value;
use std::path::Path;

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

/// Source outside `ee/` can also reach into it without a dependency: by including a file.
fn includes_ee(text: &str) -> bool {
    Regex::new(r#"(?:\bpath\s*=|\binclude(?:_str|_bytes)?!\s*\()\s*"(?:[^"]*/)?ee/"#).unwrap().is_match(text)
}

pub fn check(root: &Path, files: &[String]) -> Result<Vec<String>, String> {
    let out = std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo metadata: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let metadata = serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))?;
    let mut problems = manifest_problems(root, &metadata);
    let ee = root.join(DIR);
    let ee = ee.canonicalize().unwrap_or(ee);
    for f in files.iter().filter(|f| !f.starts_with(DIR)) {
        let path = root.join(f);
        // Crates reach shared directories through symbolic links (`languages`, `LICENSE`).
        if path.is_symlink() && path.canonicalize().is_ok_and(|to| to.starts_with(&ee)) {
            problems.push(format!("{f}: is a symbolic link into {DIR}"));
        }
        if f.ends_with(".rs") && std::fs::read_to_string(&path).is_ok_and(|t| includes_ee(&t)) {
            problems.push(format!("{f}: includes a file of {DIR}"));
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

    #[test]
    fn including_a_commercial_file_is_found() {
        for bad in ["#[path = \"../../../ee/crates/x/src/a.rs\"]", "include!(\"../../ee/a.rs\")", "include_str!(\n    \"ee/a.sql\")"] {
            assert!(includes_ee(bad), "{bad}");
        }
        for good in ["include_str!(\"../tree/a.sql\")", "// see ee/README.md", "const DIR: &str = \"ee/\";"] {
            assert!(!includes_ee(good), "{good}");
        }
    }

    /// The repository itself keeps the boundary.
    #[test]
    fn the_repository_keeps_the_boundary() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert_eq!(check(root, &[]).unwrap(), Vec::<String>::new());
    }
}
