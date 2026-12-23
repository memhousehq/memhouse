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
/// `support`, `sales` and `success` ship a starter evaluation suite (TPL-08): written by
/// `memhouse bench starter --write` from the synthetic generator and the template's cases,
/// and held to that by a test of the bench crate (this crate cannot generate).
const EMBEDDED: &[&[(&str, &str)]] = &[
    embedded!("personal"),
    embedded!("coding"),
    embedded!("support", "policy.yaml", "suites/starter.yaml"),
    embedded!("sales", "policy.yaml", "suites/starter.yaml"),
    embedded!("success", "policy.yaml", "suites/starter.yaml"),
];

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

/// Apply a template's defaults to a configuration, and return the settings that were kept.
///
/// The configuration may be one its operator has edited (`memhouse up` run again). A setting
/// that is not what the configuration's template wrote (the default, when it has none) is
/// taken as edited and kept: a default subject put back to the template's sends every call
/// without a subject to the wrong one. Redaction only widens: who added a category cannot be
/// told from the list, so none is removed, also when the template changes.
pub fn apply(cfg: &mut Config, t: &Template) -> Vec<String> {
    let before = cfg.memory.template.as_deref().and_then(find);
    let defaults = Config::default().memory;
    let mut kept = Vec::new();

    let subject = &cfg.memory.default_subject;
    if *subject == before.map_or(defaults.default_subject, |b| b.default_subject.clone()) {
        cfg.memory.default_subject = t.default_subject.clone();
    } else if *subject != t.default_subject {
        kept.push(format!("default_subject = \"{subject}\" (the template's is \"{}\")", t.default_subject));
    }

    let recency = cfg.memory.recency_weight;
    if recency == before.map_or(defaults.recency_weight, |b| b.recency_weight) {
        cfg.memory.recency_weight = t.recency_weight;
    } else if recency != t.recency_weight {
        kept.push(format!("recency_weight = {recency} (the template's is {})", t.recency_weight));
    }

    let redact = &mut cfg.governance.redact;
    let more: Vec<&str> = redact.iter().filter(|c| !t.redact.contains(c)).map(String::as_str).collect();
    if !more.is_empty() {
        kept.push(format!("redact has {} besides the template's categories", more.join(", ")));
    }
    for c in &t.redact {
        if !redact.contains(c) {
            redact.push(c.clone());
        }
    }

    cfg.memory.template = Some(t.name.clone());
    kept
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

    /// The personal and coding templates as they were written in this file before they
    /// became packages (G24), and the support, sales and success templates as their
    /// version 2 has them.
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
        // Version 2 of the package (G24 part 5; TPL-02, TR-TPL-05): PII redaction, and
        // guidance for commitments that stay open until the ticketing system confirms them.
        Before {
            name: "support",
            title: "Customer support",
            subject_hint: "customer:<account-or-contact-id>",
            default_subject: "customer:unknown",
            redact: &["secret", "card", "ssn", "iban", "email", "phone"],
            recency_weight: 0.05,
            tags: &["issue", "resolution", "plan", "sentiment", "environment", "escalation"],
            guidance: "The subject is the customer. Recall before replying. Remember the customer's product, environment and plan as `semantic`, communication preferences as `preference`, and issue/resolution pairs tagged `issue` and `resolution`. Remember every promise made to the customer as `commitment`: say what is promised and by when in the text, give the due date as metadata {\"commitment\": {\"due_at\": \"<RFC 3339 time>\"}} and name the ticket it belongs to as metadata {\"commitment\": {\"ref\": \"zendesk:ticket:<ticket id>\"}}. A commitment stays open until the ticketing system reports that ticket solved: never tell the customer that something promised was done because a commitment exists, only when recall shows it as fulfilled. Recall lists open and overdue commitments first; bring up an overdue one yourself. Help-centre articles come back marked as organisation knowledge: use them to answer, and do not attribute them to the customer. Never store payment details or passwords. When a fact about the customer changes, supersede the old memory with revise.",
        },
        // Version 2 of the packages (G24 part 3; TPL-08): contact details redacted, guidance
        // for the deal's stage, for plan, usage, renewal and health, and for commitments
        // that nothing confirms.
        Before {
            name: "sales",
            title: "Sales",
            subject_hint: "account:<crm-account-id> or contact:<id>",
            default_subject: "account:unknown",
            redact: &["secret", "card", "ssn", "iban", "email", "phone"],
            recency_weight: 0.05,
            tags: &["stakeholder", "pain", "budget", "timeline", "competitor", "objection", "next-step", "stage"],
            guidance: "The subject is the account. Recall before every call, mail or proposal. Remember the account's contacts and their roles (tag `stakeholder`), pains, budget, timeline, competitors and objections as `semantic` with tags, and the deal's stage as one `semantic` memory tagged `stage`. Keep facts attributed (\"the CFO said...\"). When the stage or another deal fact changes, supersede the old memory with revise instead of adding a contradicting one, so that only the current stage is recalled. Remember agreed next steps and promises to the account as `commitment`: say what is promised, who owes it and by when in the text. A commitment is stored as it is written and nothing confirms it for you: when a next step is done or dropped, revise or forget it, and never tell the account that something was done because a commitment exists. Contact details stay in the CRM: do not store e-mail addresses or telephone numbers (they are redacted), payment details or passwords. A fact a CRM connector imported names its record (\"HubSpot contact 501\"): use it, do not store it again.",
        },
        Before {
            name: "success",
            title: "Customer success",
            subject_hint: "account:<id>",
            default_subject: "account:unknown",
            redact: &["secret", "card", "ssn", "iban", "email", "phone"],
            recency_weight: 0.05,
            tags: &["plan", "usage", "renewal", "health", "goal", "adoption", "risk", "expansion", "stakeholder"],
            guidance: "The subject is the account. Recall before every QBR, renewal or escalation conversation. Remember the account's plan, its usage (seats in use, adoption milestones), its renewal date and its health with the reason, each as one `semantic` memory with its tag (`plan`, `usage`, `renewal`, `health`); remember goals and success criteria, risks, expansion signals and stakeholder changes the same way. When one of them changes, supersede the old memory with revise instead of adding a contradicting one, so that only the current plan, usage, renewal date and health are recalled. Record follow-ups and promises to the customer as `commitment`: say what is promised, who owes it and by when in the text. A commitment is stored as it is written and nothing confirms it for you: when a follow-up is done or dropped, revise or forget it, never tell the customer that something was done because a commitment exists, and go through the open ones before a renewal. Do not store e-mail addresses or telephone numbers (they are redacted), payment details or passwords.",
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
        assert_eq!(cfg.governance.redact, ["secret", "card", "ssn", "iban", "email", "phone"]);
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
    fn applying_a_template_again_keeps_what_the_operator_edited() {
        let coding = find("coding").unwrap();
        let mut cfg = Config::default();
        assert!(apply(&mut cfg, coding).is_empty());
        cfg.memory.default_subject = "repo:memhouse".into();
        cfg.memory.recency_weight = 0.2;
        cfg.governance.redact = vec!["secret".into(), "email".into()];
        let kept = apply(&mut cfg, coding);
        assert_eq!((cfg.memory.default_subject.as_str(), cfg.memory.recency_weight), ("repo:memhouse", 0.2));
        // Redaction only widens: the operator's category stays, the template's come back.
        assert_eq!(cfg.governance.redact, ["secret", "email", "card", "ssn", "iban"]);
        assert_eq!(kept.len(), 3, "{kept:?}");
        assert!(kept[0].contains("repo:memhouse") && kept[0].contains("repo:default"), "{kept:?}");

        // Another template: the edited subject is still the operator's.
        apply(&mut cfg, find("support").unwrap());
        assert_eq!((cfg.memory.template.as_deref(), cfg.memory.default_subject.as_str()), (Some("support"), "repo:memhouse"));
        assert_eq!(cfg.governance.redact, ["secret", "email", "card", "ssn", "iban", "phone"]);
    }

    #[test]
    fn a_setting_edited_to_the_global_default_is_kept_too() {
        let support = find("support").unwrap();
        let mut cfg = Config::default();
        apply(&mut cfg, support);
        cfg.memory.recency_weight = 0.0;
        let kept = apply(&mut cfg, support);
        assert_eq!(cfg.memory.recency_weight, 0.0);
        assert!(kept.len() == 1 && kept[0].starts_with("recency_weight = 0 "), "{kept:?}");
    }

    #[test]
    fn changing_the_template_takes_its_defaults_and_never_narrows_redaction() {
        let mut cfg = Config::default();
        assert!(apply(&mut cfg, find("support").unwrap()).is_empty());
        let kept = apply(&mut cfg, find("coding").unwrap());
        assert_eq!((cfg.memory.template.as_deref(), cfg.memory.default_subject.as_str(), cfg.memory.recency_weight), (Some("coding"), "repo:default", 0.0));
        assert_eq!(cfg.governance.redact, ["secret", "card", "ssn", "iban", "email", "phone"]);
        assert!(kept.len() == 1 && kept[0].contains("email, phone"), "{kept:?}");
    }

    #[test]
    fn the_built_in_packages_are_trusted_and_their_policies_compile() {
        let cfg = Config::default();
        for p in packages() {
            assert_eq!(p.trust(&[]).unwrap(), Trust::Builtin, "{}", p.id());
            let version = match p.name() {
                "support" => "2.1.0",
                "sales" | "success" => "2.0.0",
                _ => "1.0.0",
            };
            assert_eq!(p.manifest.version, version, "{}", p.name());
            // Each of the three ships its starter suite, and only that (TPL-08).
            let suites: Vec<&str> = p.suites().iter().map(|s| s.name.as_str()).collect();
            assert_eq!(suites, if version == "1.0.0" { vec![] } else { vec![format!("{}.starter", p.name())] }, "{}", p.name());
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

    /// What version 2 of the sales and success templates sets through the tenant's policy:
    /// contact details redacted, two years of conversations, the recency bonus; commitments
    /// are not held.
    #[test]
    fn sales_2_and_success_2_redact_contact_details_keep_two_years_and_hold_nothing() {
        use crate::types::MemoryKind;
        for name in ["sales", "success"] {
            let package = packages().iter().find(|p| p.name() == name).unwrap();
            let spec = package.policy_spec("acme").unwrap().unwrap();
            let p = crate::policy::compile(&spec, &Config::default(), "acme", None).unwrap();
            assert!(MemoryKind::ALL.iter().all(|k| p.of(*k).commitments.is_none()), "{name}");
            assert_eq!((p.policy.retention.episodic_days, p.of(MemoryKind::Episodic).retention_days), (730, 730), "{name}");
            assert_eq!(p.policy.redaction.categories, ["secret", "card", "ssn", "iban", "email", "phone"], "{name}");
            // What `--template` writes into the configuration is what the policy redacts.
            assert_eq!(package.manifest.redact, p.policy.redaction.categories, "{name}");
            assert!(package.guidance().contains("nothing confirms it for you") && package.guidance().contains("`commitment`"), "{name}");
            // `memhouse up --template <name>` and `init --template <name>` still take it by
            // name, and write a configuration that passes the floor.
            let mut cfg = Config::default();
            apply(&mut cfg, find(name).unwrap());
            assert_eq!((cfg.memory.template.as_deref(), cfg.memory.default_subject.as_str(), cfg.memory.recency_weight), (Some(name), "account:unknown", 0.05));
            assert_eq!(cfg.governance.redact, ["secret", "card", "ssn", "iban", "email", "phone"], "{name}");
            cfg.check_floor().unwrap();
            assert!(guidance(&cfg).contains(package.guidance()), "{name}");
        }
    }

    /// TPL-02: what version 2 of the support template sets through the tenant's policy.
    #[test]
    fn support_2_holds_commitments_redacts_pii_keeps_a_year_and_names_the_org_partition() {
        use crate::types::MemoryKind;
        let support = packages().iter().find(|p| p.name() == "support").unwrap();
        let spec = support.policy_spec("acme").unwrap().unwrap();
        let p = crate::policy::compile(&spec, &Config::default(), "acme", None).unwrap();
        assert_eq!(p.of(MemoryKind::Commitment).commitments, Some(crate::policy::CommitmentRules { default_due_days: 14, manual_fulfilment: false }));
        assert!(MemoryKind::ALL.iter().all(|k| *k == MemoryKind::Commitment || p.of(*k).commitments.is_none()));
        assert_eq!((p.policy.retention.episodic_days, p.of(MemoryKind::Episodic).retention_days), (365, 365));
        for category in ["email", "phone", "card", "secret"] {
            assert!(p.policy.redaction.categories.iter().any(|c| c == category), "{category}: {:?}", p.policy.redaction.categories);
        }
        assert_eq!(p.policy.recall.org_subjects, ["zendesk:help_center:articles"]);
        // The other templates hold nothing and name no org partition: their compiled policy
        // has neither field. For sales and success that is decided (version 2): no connector
        // has an object that settles their commitments, so a hold would only expire them.
        for other in packages().iter().filter(|p| p.name() != "support") {
            if let Some(spec) = other.policy_spec("acme").unwrap() {
                let body = serde_json::to_value(&crate::policy::compile(&spec, &Config::default(), "acme", None).unwrap().policy).unwrap();
                assert!(body["types"]["commitment"].get("commitments").is_none() && body["recall"].get("org_subjects").is_none(), "{}", other.id());
            }
        }
    }
}
