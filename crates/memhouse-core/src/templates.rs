// SPDX-License-Identifier: Apache-2.0
//! Ready-made use-case templates (TPL). A template sets how subjects are named, which kinds of
//! memory matter, governance defaults and the guidance given to the agent over MCP.
//!
//! Since G24 a template is a package ([`crate::template_pkg`]). The five built-in ones are
//! packages compiled into the binary from `crates/memhouse-core/templates/<name>/`: the same
//! files an operator's own package has, trusted because the binary is (TR-TPL-01).

use crate::config::Config;
use crate::template_pkg::{Manifest, Package};
use once_cell::sync::Lazy;

/// What a template sets, whether it is built in, from the registry or installed for a tenant.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub name: String,
    pub title: String,
    pub subject_hint: String,
    pub default_subject: String,
    pub redact: Vec<String>,
    pub recency_weight: f32,
    pub tags: Vec<String>,
    pub guidance: String,
}

impl Template {
    pub fn of(m: &Manifest, guidance: &str) -> Template {
        Template {
            name: m.name.clone(),
            title: m.title.clone(),
            subject_hint: m.subject_hint.clone(),
            default_subject: m.default_subject.clone(),
            redact: m.redact.clone(),
            recency_weight: m.recency_weight,
            tags: m.tags.clone(),
            guidance: guidance.to_string(),
        }
    }
}

macro_rules! embedded {
    ($name:literal $(, $file:literal)*) => {
        &[
            ("template.yaml", include_str!(concat!("../templates/", $name, "/template.yaml"))),
            ("guidance.md", include_str!(concat!("../templates/", $name, "/guidance.md"))),
            $(($file, include_str!(concat!("../templates/", $name, "/", $file))),)*
        ]
    };
}

/// The files of the built-in packages, in the order the templates are listed.
const EMBEDDED: &[&[(&str, &str)]] =
    &[embedded!("personal"), embedded!("coding"), embedded!("support", "policy.yaml"), embedded!("sales", "policy.yaml"), embedded!("success", "policy.yaml")];

/// The built-in packages. They are read once; a file that does not read is a build defect,
/// caught by this module's tests, so it stops the process instead of leaving a template out.
static PACKAGES: Lazy<Vec<Package>> =
    Lazy::new(|| EMBEDDED.iter().map(|files| Package::builtin(files).unwrap_or_else(|e| panic!("a built-in template package does not read: {e:#}"))).collect());

/// The built-in templates.
pub static TEMPLATES: Lazy<Vec<Template>> = Lazy::new(|| PACKAGES.iter().map(|p| Template::of(&p.manifest, p.guidance())).collect());

/// The built-in templates as packages.
pub fn packages() -> &'static [Package] {
    &PACKAGES
}

pub fn find(name: &str) -> Option<&'static Template> {
    TEMPLATES.iter().find(|t| t.name.eq_ignore_ascii_case(name))
}

/// Apply a template's defaults to a configuration.
pub fn apply(cfg: &mut Config, t: &Template) {
    cfg.memory.template = Some(t.name.to_string());
    cfg.memory.default_subject = t.default_subject.to_string();
    cfg.memory.recency_weight = t.recency_weight;
    cfg.governance.redact = t.redact.iter().map(|s| s.to_string()).collect();
}

/// The MCP instructions of the configuration's template (`[memory] template`), or of the
/// personal one when none is set.
pub fn guidance(cfg: &Config) -> String {
    let t = cfg.memory.template.as_deref().and_then(find).unwrap_or(&TEMPLATES[0]);
    guidance_of(cfg, t)
}

/// The MCP instructions of a template: the built-in one the configuration names, or the one
/// installed for the caller's tenant (TPL-01). The default subject is the configuration's,
/// since that is the subject a call without one is given.
pub fn guidance_of(cfg: &Config, t: &Template) -> String {
    let tags = if t.tags.is_empty() { String::new() } else { format!(" Suggested tags: {}.", t.tags.join(", ")) };
    // The recommended answer instructions go to every MCP client with the server's own
    // (G38): they are what the QA benchmarks answer with (answer prompt 3). Which wording
    // each published result was measured with is in docs/benchmarks.md.
    format!(
        "MemHouse is long-term memory shared across sessions and agents. Template: {} . Subjects look like `{}`; the default subject is `{}`. {}{} Use recall before answering questions that may depend on the past, remember for durable facts (one fact per call, written so it makes sense on its own, with dates when known), revise to correct a fact, forget when asked to forget.\n\nAnswering from recalled memories. {}",
        t.title,
        t.subject_hint,
        cfg.memory.default_subject,
        t.guidance,
        tags,
        crate::pack::ANSWER_INSTRUCTIONS
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template_pkg::Trust;

    /// The templates as they were written in this file before they became packages (G24).
    struct Before {
        name: &'static str,
        title: &'static str,
        subject_hint: &'static str,
        default_subject: &'static str,
        redact: &'static [&'static str],
        recency_weight: f32,
        tags: &'static [&'static str],
        guidance: &'static str,
    }

    #[rustfmt::skip]
    const BEFORE: &[Before] = &[
        Before {
            name: "personal",
            title: "Personal assistant",
            subject_hint: "user:<id>",
            default_subject: "user:default",
            redact: &["secret", "card", "ssn", "iban"],
            recency_weight: 0.0,
            tags: &[],
            guidance: "Remember stable facts about the user (identity, people, places, plans, decisions) as `semantic`, likes and dislikes as `preference`. Before answering anything personal, recall first.",
        },
        Before {
            name: "coding",
            title: "Coding agent",
            subject_hint: "repo:<name>",
            default_subject: "repo:default",
            redact: &["secret", "card", "ssn", "iban"],
            recency_weight: 0.0,
            tags: &["convention", "decision", "gotcha", "command", "architecture"],
            guidance: "The subject is the repository. Remember conventions, build and test commands, architecture decisions and gotchas as `procedural` or `semantic` with tags. Link a memory to the files it is about with code_refs (path and `git hash-object` hash): when a file changes, the memory is held back until it is checked. When the user corrects how you work, store the rule as `procedural` with metadata {\"correction\": true}. When a remembered fact turns out to be wrong, call revise instead of storing a contradicting memory. Recall at the start of a task; call file_memories when you open or edit a file, and for each memory it lists as needing revalidation, check it against the file and call revalidate (with code_refs: the path and the hash of the file as you checked it), revise or forget.",
        },
        Before {
            name: "support",
            title: "Customer support",
            subject_hint: "customer:<account-or-contact-id>",
            default_subject: "customer:unknown",
            redact: &["secret", "card", "ssn", "iban"],
            recency_weight: 0.05,
            tags: &["issue", "resolution", "plan", "sentiment", "environment", "escalation"],
            guidance: "The subject is the customer. Recall before replying. Remember the customer's environment and plan as `semantic`, communication preferences as `preference`, every promise made to the customer as `commitment` (with the due date in the text), and issue/resolution pairs tagged `issue` and `resolution`. Never store payment details or passwords. When an issue is resolved or a plan changes, supersede the old memory with revise.",
        },
        Before {
            name: "sales",
            title: "Sales",
            subject_hint: "account:<crm-account-id> or contact:<id>",
            default_subject: "account:unknown",
            redact: &["secret", "card", "ssn", "iban"],
            recency_weight: 0.05,
            tags: &["stakeholder", "pain", "budget", "timeline", "competitor", "objection", "next-step"],
            guidance: "The subject is the account. Remember stakeholders and their roles, pains, budget, timeline, competitors and objections as `semantic` with tags; agreed next steps as `commitment`. Keep facts attributed (\"the CFO said...\"). Supersede outdated deal facts instead of adding contradicting ones.",
        },
        Before {
            name: "success",
            title: "Customer success",
            subject_hint: "account:<id>",
            default_subject: "account:unknown",
            redact: &["secret", "card", "ssn", "iban"],
            recency_weight: 0.05,
            tags: &["goal", "adoption", "risk", "renewal", "expansion", "health", "stakeholder"],
            guidance: "The subject is the account. Remember the customer's goals and success criteria, adoption milestones, health risks, renewal and expansion signals and stakeholder changes. Record follow-ups as `commitment`. Recall before every QBR, renewal or escalation conversation.",
        },
    ];

    #[test]
    fn the_built_in_packages_are_the_templates_they_were() {
        assert_eq!(TEMPLATES.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), BEFORE.iter().map(|b| b.name).collect::<Vec<_>>());
        for (t, b) in TEMPLATES.iter().zip(BEFORE) {
            assert_eq!((t.title.as_str(), t.subject_hint.as_str(), t.default_subject.as_str()), (b.title, b.subject_hint, b.default_subject), "{}", b.name);
            assert_eq!(
                (t.redact.iter().map(String::as_str).collect::<Vec<_>>(), t.tags.iter().map(String::as_str).collect::<Vec<_>>()),
                (b.redact.to_vec(), b.tags.to_vec()),
                "{}",
                b.name
            );
            assert_eq!(t.recency_weight, b.recency_weight, "{}", b.name);
            assert_eq!(t.guidance, b.guidance, "{}", b.name);
        }
    }

    #[test]
    fn find_apply_and_guidance_work_as_before() {
        assert_eq!(find("Support").map(|t| t.name.as_str()), Some("support"));
        assert!(find("hr").is_none());
        let mut cfg = Config::default();
        apply(&mut cfg, find("support").unwrap());
        assert_eq!((cfg.memory.template.as_deref(), cfg.memory.default_subject.as_str(), cfg.memory.recency_weight), (Some("support"), "customer:unknown", 0.05));
        assert_eq!(cfg.governance.redact, ["secret", "card", "ssn", "iban"]);
        cfg.check_floor().unwrap();
        let g = guidance(&cfg);
        assert!(g.starts_with("MemHouse is long-term memory shared across sessions and agents. Template: Customer support . Subjects look like `customer:<account-or-contact-id>`; the default subject is `customer:unknown`. The subject is the customer."), "{g}");
        assert!(
            g.contains(" Suggested tags: issue, resolution, plan, sentiment, environment, escalation. Use recall before") && g.ends_with(crate::pack::ANSWER_INSTRUCTIONS),
            "{g}"
        );
        // No template set: the personal one, which suggests no tags.
        let g = guidance(&Config::default());
        assert!(g.contains("Template: Personal assistant .") && !g.contains("Suggested tags"), "{g}");
    }

    #[test]
    fn the_built_in_packages_are_trusted_and_their_policies_compile() {
        let cfg = Config::default();
        for p in packages() {
            assert_eq!(p.trust(&[]).unwrap(), Trust::Builtin, "{}", p.id());
            assert_eq!(p.manifest.version, "1.0.0");
            assert_eq!(p.digest().len(), 64);
            if let Some(spec) = p.policy_spec("acme").unwrap() {
                let compiled = crate::policy::compile(&spec, &cfg, "acme", None).unwrap_or_else(|v| panic!("{}: {v:?}", p.id()));
                // What `--template` writes into the configuration is what the policy sets.
                assert_eq!(compiled.policy.ranking.recency_weight, p.manifest.recency_weight, "{}", p.id());
            } else {
                assert_eq!(p.manifest.recency_weight, 0.0, "{}: a template without a policy changes no ranking", p.id());
            }
        }
        assert_eq!(packages().iter().filter(|p| p.has_policy()).map(|p| p.name()).collect::<Vec<_>>(), ["support", "sales", "success"]);
    }
}
