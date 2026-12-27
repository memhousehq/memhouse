// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! The phrasings a policy text is read by without a model (POL-02), `phrases/en.toml`: compiled
//! once and used only when an operator asks for a draft. They are part of the program, so a
//! mistake in them fails this crate's tests, not a request.

use memhouse_core::types::MemoryKind;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    forbid_kind: Vec<String>,
    review: Vec<String>,
    redact: Vec<String>,
    retention: Vec<String>,
    deny_label: Vec<String>,
    max_chars: Vec<String>,
    kinds: HashMap<String, String>,
    categories: HashMap<String, String>,
}

pub(crate) struct Phrases {
    /// "never store documents": the group `kind` is no longer allowed.
    pub forbid_kind: Vec<Regex>,
    /// "all writes wait for review": admission becomes `review`.
    pub review: Vec<Regex>,
    /// "never store card numbers": the group `category` is redacted.
    pub redact: Vec<Regex>,
    /// "keep chat episodes 90 days": the groups `kind` and `days`.
    pub retention: Vec<Regex>,
    /// "nobody may see hr notes": the group `label` is denied.
    pub deny_label: Vec<Regex>,
    /// "limit memories to 2000 characters": the group `chars`.
    pub max_chars: Vec<Regex>,
    /// What a memory type is called, in lower case.
    pub kinds: HashMap<String, MemoryKind>,
    /// What a redaction category is called, in lower case.
    pub categories: HashMap<String, String>,
}

fn read(text: &str) -> Result<Phrases, String> {
    let f: File = toml::from_str(text).map_err(|e| e.to_string())?;
    let list = |name: &str, patterns: &[String], groups: &[&str]| -> Result<Vec<Regex>, String> {
        patterns
            .iter()
            .map(|p| {
                let re = Regex::new(&format!(r"(?i)^\s*(?:{p})\s*$")).map_err(|e| format!("{name}: {e}"))?;
                match groups.iter().find(|g| !re.capture_names().flatten().any(|n| n == **g)) {
                    Some(g) => Err(format!("{name}: {p:?} has no group named {g}")),
                    None => Ok(re),
                }
            })
            .collect()
    };
    let kinds = f.kinds.iter().map(|(phrase, k)| Ok((phrase.to_lowercase(), MemoryKind::parse(k).ok_or(format!("{phrase:?}: {k:?} is not a memory type"))?)));
    let categories = f.categories.iter().map(|(phrase, c)| {
        let known = memhouse_core::gate::CATEGORIES.contains(&c.as_str());
        known.then(|| (phrase.to_lowercase(), c.clone())).ok_or(format!("{phrase:?}: {c:?} is not a redaction category"))
    });
    Ok(Phrases {
        forbid_kind: list("forbid_kind", &f.forbid_kind, &["kind"])?,
        review: list("review", &f.review, &[])?,
        redact: list("redact", &f.redact, &["category"])?,
        retention: list("retention", &f.retention, &["kind", "days"])?,
        deny_label: list("deny_label", &f.deny_label, &["label"])?,
        max_chars: list("max_chars", &f.max_chars, &["chars"])?,
        kinds: kinds.collect::<Result<_, String>>()?,
        categories: categories.collect::<Result<_, String>>()?,
    })
}

pub(crate) static ENGLISH: Lazy<Phrases> = Lazy::new(|| read(include_str!("../phrases/en.toml")).expect("phrases/en.toml"));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phrasings_are_read_and_checked() {
        assert!(ENGLISH.kinds["chat episodes"] == MemoryKind::Episodic && ENGLISH.categories["card numbers"] == "card");
        let good = include_str!("../phrases/en.toml");
        for (from, to, why) in [
            ("(?P<days>\\\\d+) days", "\\\\d+ days", "no group named days"),
            ("\"set admission to review\"", "\"(\"", "review: regex parse error"),
            ("\"facts\" = \"semantic\"", "\"facts\" = \"unicorn\"", "not a memory type"),
            ("\"ibans\" = \"iban\"", "\"ibans\" = \"passport\"", "not a redaction category"),
            ("[kinds]", "[sorts]", "unknown field"),
        ] {
            assert!(good.contains(from), "{from}");
            let bad = read(&good.replacen(from, to, 1)).err().unwrap_or_default();
            assert!(bad.contains(why), "{why} is not in {bad:?}");
        }
    }
}
