// SPDX-License-Identifier: Apache-2.0
//! The licence boundary (RP-02, ADR 0009): commercial features live in `ee/`, and nothing outside
//! it may use them, so the open source build is complete and Apache-2.0 throughout. The other
//! direction is allowed. Crates in `ee/` are also kept off the public registries (PK-01).
//!
//! This reads manifests, symbolic links and source text, so it names the place that is wrong. It
//! cannot see a path that is put together while building; for the CLI, the bindings and the SDKs,
//! hosted CI covers that by building them with `ee/` removed (`.github/workflows/ci.yml`).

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

/// A piece of Rust source, as far as the search for included files needs it.
#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    /// The content of a string literal of any kind or of a character, escapes left as written.
    Text(String),
    Mark(char),
}

/// `source` without its comments and white space.
fn tokens(source: &str) -> Vec<Token> {
    let c: Vec<char> = source.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let mut out = vec![];
    let mut i = 0;
    while i < c.len() {
        if at(i) == '/' && at(i + 1) == '/' {
            while i < c.len() && at(i) != '\n' {
                i += 1;
            }
        } else if at(i) == '/' && at(i + 1) == '*' {
            // Block comments nest.
            let mut depth = 1;
            i += 2;
            while i < c.len() && depth > 0 {
                match (at(i), at(i + 1)) {
                    ('/', '*') => (depth, i) = (depth + 1, i + 2),
                    ('*', '/') => (depth, i) = (depth - 1, i + 2),
                    _ => i += 1,
                }
            }
        } else if at(i) == '"' {
            let start = i + 1;
            i = start;
            while i < c.len() && at(i) != '"' {
                i += if at(i) == '\\' { 2 } else { 1 };
            }
            out.push(Token::Text(c[start.min(c.len())..i.min(c.len())].iter().collect()));
            i += 1;
        } else if at(i) == '\'' {
            // A character, or a lifetime, which has no closing quote.
            if at(i + 1) == '\\' {
                i += 3;
                while i < c.len() && at(i) != '\'' {
                    i += 1;
                }
                i += 1;
            } else {
                if at(i + 2) == '\'' {
                    out.push(Token::Text(at(i + 1).to_string()));
                    i += 3;
                } else {
                    i += 1;
                }
            }
        } else if word(at(i)) {
            let start = i;
            while i < c.len() && word(at(i)) {
                i += 1;
            }
            let w: String = c[start..i].iter().collect();
            let hashes = c[i..].iter().take_while(|&&x| x == '#').count();
            if matches!(w.as_str(), "r" | "br" | "cr") && at(i + hashes) == '"' {
                let start = i + hashes + 1;
                i = start;
                while i < c.len() && !(at(i) == '"' && (1..=hashes).all(|h| at(i + h) == '#')) {
                    i += 1;
                }
                out.push(Token::Text(c[start.min(c.len())..i.min(c.len())].iter().collect()));
                i += 1 + hashes;
            } else {
                out.push(Token::Word(w));
            }
        } else {
            if !at(i).is_whitespace() {
                out.push(Token::Mark(at(i)));
            }
            i += 1;
        }
    }
    out
}

/// The tokens inside the bracket that opens at `open`, up to the one that closes it.
fn bracketed(t: &[Token], open: usize) -> &[Token] {
    let mut depth = 0;
    for (n, token) in t[open..].iter().enumerate() {
        match token {
            Token::Mark('(' | '[' | '{') => depth += 1,
            Token::Mark(')' | ']' | '}') => {
                depth -= 1;
                if depth == 0 {
                    return &t[open + 1..open + n];
                }
            }
            _ => {}
        }
    }
    &t[open + 1..]
}

/// The path an `include!` argument builds, as far as the source tells: what `concat!` joins, with
/// `/` for a value only the build knows (`env!`), so that what follows it starts a new name.
fn built_path(t: &[Token]) -> String {
    let mut path = String::new();
    let mut i = 0;
    while i < t.len() {
        match &t[i] {
            Token::Text(s) => path.push_str(s),
            Token::Word(w) => match t.get(i + 1) {
                Some(Token::Mark('!')) if matches!(w.as_str(), "env" | "option_env") && i + 2 < t.len() => {
                    path.push('/');
                    i += 2 + bracketed(t, i + 2).len() + 1;
                }
                // The name of a macro (`concat!`), or of the module it comes from.
                Some(Token::Mark('!' | ':')) => {}
                // A number, or a word inside `stringify!`.
                _ => path.push_str(w),
            },
            Token::Mark(_) => {}
        }
        i += 1;
    }
    path
}

/// Whether a path goes through a directory `ee`: `../ee/a`, and not `../eel/a`.
fn names_ee(path: &str) -> bool {
    path.split(['/', '\\']).any(|part| part == "ee")
}

/// Source outside `ee/` can also reach into it without a dependency: by including a file.
fn includes_ee(source: &str) -> bool {
    let t = tokens(source);
    (0..t.len()).any(|i| match &t[i] {
        // include!, include_str!, include_bytes!, with any argument.
        Token::Word(w) if matches!(w.as_str(), "include" | "include_str" | "include_bytes") => {
            t.get(i + 1) == Some(&Token::Mark('!')) && matches!(t.get(i + 2), Some(Token::Mark('(' | '[' | '{'))) && names_ee(&built_path(bracketed(&t, i + 2)))
        }
        // #[path = "..."], also inside cfg_attr.
        Token::Mark('#') if t.get(i + 1) == Some(&Token::Mark('[')) => bracketed(&t, i + 1).windows(3).any(|w| match w {
            [Token::Word(p), Token::Mark('='), Token::Text(s)] => p == "path" && names_ee(s),
            _ => false,
        }),
        _ => false,
    })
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
        for bad in [
            r#"#[path = "../../../ee/crates/x/src/a.rs"] mod a;"#,
            r##"#[path = r#"../ee/a.rs"#] mod a;"##,
            r#"#[cfg_attr(unix, path = "../ee/a.rs")] mod a;"#,
            r#"include!("../../ee/a.rs")"#,
            r#"include!(r"../ee/a.rs")"#,
            "include_str!(\n    \"ee/a.sql\")",
            r#"include_bytes! /* why */ ["../ee/a.bin"]"#,
            r#"include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../ee/a.sql"))"#,
            r#"include_str!(concat!("../e", "e/a.sql"))"#,
            r#"include_str!(concat!("../", "ee", "/a.sql"))"#,
            r#"include_str!(concat!("../e", 'e', "/a.sql"))"#,
            r#"include_str!(std::concat!(std::env!("ROOT", "set ROOT"), "ee/a.sql"))"#,
            r#"include_str!(concat!("../", stringify!(ee), "/a.sql"))"#,
            // What stands before must not hide it: a quote as a character, a lifetime.
            r#"const Q: char = '"'; fn f<'a>(x: &'a str) {} include!("../ee/a.rs");"#,
        ] {
            assert!(includes_ee(bad), "{bad}");
        }
        for good in [
            r#"include_str!("../tree/a.sql")"#,
            r#"include_str!("../fee/a.sql")"#,
            r#"include_str!(concat!("../", "ee", "l/data.txt"))"#,
            r#"include_str!(concat!("../tr", "ee", "/data.txt"))"#,
            r#"include_str!(concat!(env!("ee"), "/data.txt"))"#,
            r#"// include!("../ee/a.rs");"#,
            r#"/* /* */ include!("../ee/a.rs"); */"#,
            r#"const DIR: &str = "ee/"; let path = "ee/a";"#,
            r##"let s = r#"include!("../ee/a.rs")"#;"##,
        ] {
            assert!(!includes_ee(good), "{good}");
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
        write("a/src/lib.rs", "include!(\"../../ee/x.rs\");\n");
        // Outside the root workspace, and so not in its metadata.
        write("b/Cargo.toml", &package("b", "[dependencies]\nmemhouse-ee-out = { path = \"../ee/crates/out\" }\n[workspace]\n"));
        write("b/src/lib.rs", "");
        write("ee/crates/in/Cargo.toml", &package("memhouse-ee-in", "publish = false\n"));
        write("ee/crates/in/src/lib.rs", "");
        write("ee/crates/out/Cargo.toml", &package("memhouse-ee-out", "[workspace]\n"));
        write("ee/crates/out/src/lib.rs", "");
        std::os::unix::fs::symlink("ee", root.join("alias")).unwrap();
        let files = ["Cargo.toml", "a/Cargo.toml", "a/src/lib.rs", "alias", "b/Cargo.toml", "ee/crates/in/Cargo.toml", "ee/crates/out/Cargo.toml"].map(String::from);
        let found = check(&root, &files);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            found.unwrap(),
            [
                "memhouse-ee-in: is a member of the root workspace, which must build without ee/",
                "b: depends on memhouse-ee-out, which is in ee/",
                "memhouse-ee-out: a crate in ee/ must set `publish = false`",
                "a/src/lib.rs: includes a file of ee/",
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
