// SPDX-License-Identifier: Apache-2.0
//! Agent command lines that can run enrichment on the user's own subscription instead of an API
//! key: which model each one is asked for, and which terms its plan puts on that use.
//!
//! This is data only. `memhouse-models` starts the programs (`cli.rs` there); `memhouse enrich`
//! prints the terms and writes them into the configuration as a comment.
//!
//! The terms below are a reading of the providers' pages on [`TERMS_READ_ON`], not legal advice.
//! They change often (Google's twice in 2026): when you touch an entry, read its pages again,
//! and update the date and `docs/subscriptions.md` with it.

/// The day the providers' terms and model lists were last read.
pub const TERMS_READ_ON: &str = "22 December 2026";

/// The provider value for any other command line: `[enrich.llm.cli] command` is run as it is.
pub const COMMAND: &str = "command";

/// One supported command line.
#[derive(Debug)]
pub struct Harness {
    /// The value of `[enrich.llm] provider`.
    pub provider: &'static str,
    pub name: &'static str,
    /// The program looked up on `PATH`.
    pub program: &'static str,
    /// The cheapest model of the provider that fits extraction. An alias where the program has
    /// one, so the default follows the provider's current small model.
    pub model: &'static str,
    /// Which subscriptions work.
    pub plan: &'static str,
    /// How the user signs in, once.
    pub sign_in: &'static str,
    /// What the plan's terms say about this use, a sentence or two per line.
    pub terms: &'static [&'static str],
    pub links: &'static [&'static str],
}

/// What holds for every subscription, whoever sells it.
pub const COMMON_TERMS: &[&str] = &[
    "Use only your own subscription, for your own memories, on your own machine. Don't share it, pool it, or serve other people with it: for a team or a product, use an API key.",
    "Every extraction counts against the same plan limits as your own work in that tool.",
    "The redacted text of your sessions is sent to the provider under your plan's data settings, which can allow training on it: check them.",
];

pub const HARNESSES: &[Harness] = &[
    Harness {
        provider: "claude-code",
        name: "Claude Code",
        program: "claude",
        model: "haiku",
        plan: "Claude Pro, Max, Ultra, Team or Enterprise",
        sign_in: "run `claude` once and sign in with your Claude account",
        terms: &[
            "`claude -p` counts against your plan's usage limits, which assume ordinary, individual use.",
            "Anthropic does not allow developers to route requests through plan credentials on behalf of their users. MemHouse only starts the unmodified `claude` that you signed in to yourself; it never sees the credentials.",
            "Whether a background job is \"ordinary use\" is Anthropic's call. An API key has no such question.",
        ],
        links: &["https://code.claude.com/docs/en/legal-and-compliance", "https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan"],
    },
    Harness {
        provider: "codex",
        name: "OpenAI Codex CLI",
        program: "codex",
        model: "gpt-6-luna",
        plan: "ChatGPT Plus, Pro, Business, Enterprise or Edu",
        sign_in: "run `codex login` and choose ChatGPT",
        terms: &[
            "`codex exec` is OpenAI's documented non-interactive mode and works with a ChatGPT sign-in, but OpenAI recommends an API key for automation.",
            "OpenAI's Terms of Use forbid programmatically extracting data or output, and getting around rate limits. They don't say how that applies to `codex exec`.",
        ],
        links: &["https://learn.chatgpt.com/docs/non-interactive-mode", "https://learn.chatgpt.com/docs/auth", "https://openai.com/policies/row-terms-of-use/"],
    },
    Harness {
        provider: "antigravity",
        name: "Google Antigravity CLI",
        program: "agy",
        model: "gemini-4-hydrogen-low",
        plan: "a personal Google account, Google AI Pro or Ultra",
        sign_in: "run `agy` once and sign in with your Google account",
        terms: &[
            "RISK: Google can suspend your Antigravity access for breaking these terms, and what they say about this use is not settled.",
            "The terms and the FAQ allow the unmodified CLI in headless mode, also when another tool calls it. They forbid using it as \"a raw model proxy for an external agent loop\", and sharing or pooling plans.",
            "Answers on Google's developer forum about programs that start `agy` have gone both ways. A Gemini API key avoids the question.",
        ],
        links: &["https://antigravity.google/terms", "https://antigravity.google/docs/faq"],
    },
    Harness {
        provider: "gemini-cli",
        name: "Gemini CLI",
        program: "gemini",
        model: "flash-lite",
        plan: "Gemini Code Assist Standard or Enterprise only",
        sign_in: "run `gemini` once and choose Login with Google",
        terms: &[
            "Since 18 June 2026 Gemini CLI no longer accepts personal accounts, Google AI Pro or Google AI Ultra: use `antigravity` for those.",
            "Code Assist Standard and Enterprise are covered by your organization's Google Cloud agreement: ask its administrator before running background jobs on a licence.",
        ],
        links: &["https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals"],
    },
    Harness {
        provider: "copilot",
        name: "GitHub Copilot CLI",
        program: "copilot",
        model: "gpt-6-luna",
        plan: "a paid GitHub Copilot plan (the Free plan can't choose a model)",
        sign_in: "run `copilot login`",
        terms: &[
            "GitHub documents running Copilot CLI from scripts. Its terms say nothing specific about background jobs on a personal plan.",
            "Calls use your plan's AI credits. If you allowed additional paid usage, they can cost money once the credits are gone.",
        ],
        links: &["https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features", "https://docs.github.com/en/site-policy/github-terms/github-terms-of-service"],
    },
];

pub fn find(provider: &str) -> Option<&'static Harness> {
    HARNESSES.iter().find(|h| h.provider == provider)
}

/// Whether `provider` starts a program instead of calling an HTTP endpoint.
pub fn is_cli(provider: &str) -> bool {
    provider == COMMAND || find(provider).is_some()
}

/// The terms of a provider as plain lines: what `memhouse enrich use` prints and writes above
/// the setting in the configuration file.
pub fn terms_lines(provider: &str) -> Vec<String> {
    let mut out = vec![];
    match find(provider) {
        Some(h) => {
            out.push(format!("Terms of use: enrichment runs on your own {} subscription.", h.name));
            out.push(format!("Works with: {}.", h.plan));
            out.extend(h.terms.iter().chain(COMMON_TERMS).map(|t| format!("- {t}")));
            out.push(format!("Read on {TERMS_READ_ON}; terms change, and the provider's own pages decide:"));
            out.extend(h.links.iter().map(|l| format!("  {l}")));
        }
        None => {
            out.push("Terms of use: enrichment runs through a command of your own. Check that its plan allows background use.".into());
            out.extend(COMMON_TERMS.iter().map(|t| format!("- {t}")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_harness_names_a_model_and_the_terms_it_runs_under() {
        for h in HARNESSES {
            assert!(!h.model.is_empty() && !h.terms.is_empty() && !h.links.is_empty(), "{}", h.provider);
            assert!(h.links.iter().all(|l| l.starts_with("https://")), "{}", h.provider);
            let text = terms_lines(h.provider).join("\n");
            assert!(text.contains(TERMS_READ_ON) && text.contains(h.links[0]) && text.contains("your own subscription"), "{text}");
        }
        assert!(is_cli("codex") && is_cli(COMMAND) && !is_cli("openai") && !is_cli("anthropic"));
    }
}
