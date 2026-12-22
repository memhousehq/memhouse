// SPDX-License-Identifier: Apache-2.0
//! `memhouse bench starter`: the starter evaluation suites the `support`, `sales` and
//! `success` template packages ship (roadmap G24, TPL-08).
//!
//! A package's suite is written out in full: the core crate reads packages and cannot
//! generate (the generator is here). So the packaged file is made by this module and checked
//! in, and a test holds it, byte for byte, to what this module writes: it cannot drift from
//! the generator or from the cases without the test failing.
//!
//! A starter is, in this order:
//!
//! 1. the conversations of the synthetic generator for the template's profile
//!    ([`CONVERSATIONS`] of them from seed [`SEED`]: the same conversations as
//!    `bench/suites/<template>/starter.yaml`);
//! 2. the template's own cases, written by hand from the provider fixtures
//!    (`crates/memhouse-bench/starters/<template>.cases.yaml`).

use anyhow::Context;
use memhouse_core::eval::{Suite, SuiteConversation, SUITE_FORMAT};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The templates that ship a starter suite.
pub const TEMPLATES: [&str; 3] = ["support", "sales", "success"];
/// The generator's seed, as in `bench/suites/<template>/starter.yaml`.
pub const SEED: u64 = 7;
/// Generated conversations of a starter. With the cases a starter is replayed twice at a
/// policy approval (once when the running policy's replay is known): about 4 seconds a replay
/// on a laptop with the local embedding model (docs/templates.md has the measurement).
pub const CONVERSATIONS: usize = 20;
/// The suite's name in its package; it is registered as `<template>.starter`.
pub const NAME: &str = "starter";

const CASES: [(&str, &str); 3] = [
    ("support", include_str!("../starters/support.cases.yaml")),
    ("sales", include_str!("../starters/sales.cases.yaml")),
    ("success", include_str!("../starters/success.cases.yaml")),
];

/// A cases file: conversations only. The suite's name, format and `k` are the starter's.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cases {
    conversations: Vec<SuiteConversation>,
}

/// The template's own cases.
pub fn cases(template: &str) -> anyhow::Result<Vec<SuiteConversation>> {
    let text = CASES
        .iter()
        .find(|(t, _)| *t == template)
        .map(|(_, text)| *text)
        .ok_or_else(|| anyhow::anyhow!("template '{template}' ships no starter suite (one of: {})", TEMPLATES.join(", ")))?;
    let cases: Cases = serde_yaml_ng::from_str(text).with_context(|| format!("starters/{template}.cases.yaml"))?;
    Ok(cases.conversations)
}

/// The starter suite of a template, as its package holds it (named [`NAME`]).
pub fn suite(template: &str) -> anyhow::Result<Suite> {
    let own = cases(template)?;
    let (generated, _) = crate::synth::generate(template, SEED, CONVERSATIONS, Some(NAME))?;
    anyhow::ensure!(generated.format == SUITE_FORMAT, "the {template} profile generates format {}, which a starter does not expect", generated.format);
    let mut conversations = generated.conversations;
    let n = own.len();
    conversations.extend(own);
    let suite = Suite {
        format: SUITE_FORMAT,
        name: NAME.into(),
        description: format!(
            "Starter suite of the {template} template: {CONVERSATIONS} synthetic {template} conversations (facts, corrections, plans carried out or dropped, guesses, small talk) and {n} cases of the template's own."
        ),
        language: None,
        k: 5,
        conversations,
    };
    suite.validate().with_context(|| format!("the starter suite of {template}"))?;
    Ok(suite)
}

/// The text of `suites/starter.yaml` in the template's package.
pub fn render(template: &str) -> anyhow::Result<String> {
    let suite = suite(template)?;
    Ok(format!(
        "# SPDX-License-Identifier: Apache-2.0\n\
         # Starter evaluation suite of the \"{template}\" template package (docs/templates.md): registered\n\
         # as `{template}.{NAME}` when the template is installed, and replayed before every policy approval.\n\
         #\n\
         # GENERATED, do not edit: {CONVERSATIONS} conversations of the synthetic generator (profile {template}, seed {SEED}:\n\
         # the conversations of bench/suites/{template}/starter.yaml), then the template's own cases\n\
         # from crates/memhouse-bench/starters/{template}.cases.yaml. Write it again with\n\
         #   memhouse bench starter --write\n\
         # A test of the bench crate holds this file to what that command writes. A changed file is\n\
         # a changed package: give the template a new version with it.\n\
         {}",
        crate::suites::to_yaml(&suite)?
    ))
}

/// Where a template's starter is in the repository, under the directory of the built-in packages.
pub fn path(packages: &Path, template: &str) -> PathBuf {
    packages.join(template).join("suites").join(format!("{NAME}.yaml"))
}

/// `memhouse bench starter`: print one template's starter, write all of them into the
/// packages' directory, or check that the files there are what would be written.
pub fn command(template: Option<&str>, write: bool, check: bool, packages: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(!(write && check), "give --write or --check, not both");
    if !write && !check {
        let template = template.context("give --template <name> to print one starter, or --write / --check for the packaged files")?;
        print!("{}", render(template)?);
        return Ok(());
    }
    if let Some(name) = template {
        // A name that filters everything out would pass the check with nothing checked.
        anyhow::ensure!(TEMPLATES.contains(&name), "no starter for template '{name}'; there is one for {}", TEMPLATES.join(", "));
    }
    let mut differ = vec![];
    for t in TEMPLATES.iter().filter(|t| template.is_none_or(|only| only == **t)) {
        let (text, file) = (render(t)?, path(packages, t));
        if write {
            std::fs::create_dir_all(file.parent().context("a starter is in a directory")?)?;
            std::fs::write(&file, &text).with_context(|| format!("writing {}", file.display()))?;
            eprintln!("wrote {} ({} bytes)", file.display(), text.len());
        } else if std::fs::read_to_string(&file).ok().as_deref() != Some(text.as_str()) {
            differ.push(file.display().to_string());
        }
    }
    anyhow::ensure!(differ.is_empty(), "not what `memhouse bench starter --write` writes: {}", differ.join(", "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use memhouse_core::eval::Expect;
    use memhouse_core::template_pkg::{MAX_FILE_BYTES, MAX_PACKAGE_BYTES};
    use memhouse_core::types::MemoryKind;

    const PACKAGED: [(&str, &str); 3] = [
        ("support", include_str!("../../memhouse-core/templates/support/suites/starter.yaml")),
        ("sales", include_str!("../../memhouse-core/templates/sales/suites/starter.yaml")),
        ("success", include_str!("../../memhouse-core/templates/success/suites/starter.yaml")),
    ];

    /// The packaged starters cannot drift: each file is, byte for byte, what the generator and
    /// the cases give today, and what the built-in package registers is that suite.
    #[test]
    fn the_packaged_starters_are_what_the_generator_writes() {
        for (template, file) in PACKAGED {
            let text = render(template).unwrap();
            assert!(
                text == file,
                "crates/memhouse-core/templates/{template}/suites/starter.yaml is not what `memhouse bench starter --write` writes: run it, and give the package a new version"
            );
            assert!(text.len() < MAX_FILE_BYTES / 4, "{template}: {} bytes", text.len());
            let package = memhouse_core::templates::packages().iter().find(|p| p.name() == template).unwrap();
            let mut expected = suite(template).unwrap();
            expected.name = format!("{template}.{NAME}");
            assert_eq!(package.suites(), [expected], "{template}");
            assert!(package.paths().iter().map(|p| package.file(p).unwrap().len()).sum::<usize>() < MAX_PACKAGE_BYTES / 4, "{template}");
        }
        // The other built-in templates ship none.
        for p in memhouse_core::templates::packages().iter().filter(|p| !TEMPLATES.contains(&p.name())) {
            assert!(p.suites().is_empty(), "{}", p.id());
        }
    }

    /// A misspelt name is an error, never a check that passes because it checked nothing.
    #[test]
    fn a_template_without_a_starter_is_refused() {
        let packages = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../memhouse-core/templates");
        command(Some("sales"), false, true, &packages).unwrap();
        let nowhere = std::env::temp_dir().join(format!("memhouse-no-starter-{}", std::process::id()));
        for write in [true, false] {
            let err = command(Some("saels"), write, !write, &nowhere).unwrap_err().to_string();
            assert!(err.contains("no starter for template 'saels'"), "{err}");
        }
        assert!(!nowhere.exists());
    }

    /// A starter begins with the conversations of `bench/suites/<template>/starter.yaml`, so
    /// what is measured on that file is measured on the packaged suite's generated part.
    #[test]
    fn a_starter_begins_with_the_generated_starter_of_bench_suites() {
        for template in TEMPLATES {
            let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/suites").join(template).join("starter.yaml");
            let generated = crate::suites::load(&file).unwrap();
            let starter = suite(template).unwrap();
            assert_eq!(generated.conversations.len(), CONVERSATIONS, "{template}");
            assert_eq!(starter.conversations[..CONVERSATIONS], generated.conversations[..], "{template}");
            assert!(starter.conversations[CONVERSATIONS..].iter().all(|c| c.id.starts_with("case-")), "{template}");
            assert_eq!(starter.conversations.len(), CONVERSATIONS + cases(template).unwrap().len());
        }
        assert!(suite("personal").is_err() && suite("coding").is_err());
    }

    /// What the cases are there for: support's promises are turns that must not be committed;
    /// the sales and success templates store a commitment as a fact when it is written.
    #[test]
    fn the_cases_say_what_each_template_does_with_a_commitment() {
        let commitments = |template: &str| -> Vec<Expect> {
            cases(template).unwrap().iter().flat_map(|c| &c.sessions).flat_map(|s| &s.turns).filter(|t| t.kind == Some(MemoryKind::Commitment)).map(|t| t.expect).collect()
        };
        assert_eq!(commitments("support"), [Expect::Hold; 3]);
        assert_eq!(commitments("sales"), [Expect::Commit]);
        assert_eq!(commitments("success"), [Expect::Commit]);
        // Every case asks at least one question about a fact that was replaced.
        for template in TEMPLATES {
            let corrected = cases(template).unwrap().iter().any(|c| {
                let keys: Vec<&str> = c.sessions.iter().flat_map(|s| &s.turns).filter_map(|t| t.key.as_deref()).collect();
                keys.iter().any(|k| keys.iter().filter(|x| x == &k).count() > 1)
            });
            assert!(corrected, "{template}");
        }
    }
}
