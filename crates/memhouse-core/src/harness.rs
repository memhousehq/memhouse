// SPDX-License-Identifier: Apache-2.0
//! The user's own subscriptions that can run enrichment instead of an API key: which model each
//! one is asked for, how it is reached, and which terms its plan puts on that use.
//!
//! Two kinds, and the difference is shown wherever one is chosen ([`Standing`]):
//!
//! - `chatgpt`: Sign in with ChatGPT, OpenAI's own way for an open-source app to use a plan;
//! - agent command lines (Claude Code, Codex, Gemini CLI, Copilot): the program works on the
//!   plan, but no provider says that a background job may use it that way.
//!
//! This is data only. `memhouse-models` makes the calls (`chatgpt.rs` and `cli.rs` there);
//! `memhouse enrich` prints the terms and writes them into the configuration as a comment.
//!
//! The terms below are a reading of the providers' pages on [`TERMS_READ_ON`], not legal advice.
//! They change often: when you touch an entry, read its pages again, and update the date and
//! `docs/subscriptions.md` with it.

/// The day the providers' terms and model lists were last read.
pub const TERMS_READ_ON: &str = "22 December 2026";

/// The provider value for any other command line: `[enrich.llm.cli] command` is run as it is.
pub const COMMAND: &str = "command";

/// Sign in with ChatGPT.
pub const CHATGPT: &str = "chatgpt";
/// Where a user sees and limits what apps use of their ChatGPT plan.
pub const CHATGPT_USAGE: &str = "https://chatgpt.com/settings/usage";
/// What `memhouse enrich use claude` sets up: the Claude API with a key, which is what Anthropic
/// asks of applications. Not a provider value: the provider is `anthropic`.
pub const CLAUDE_API: &str = "claude";
pub const CLAUDE_API_URL: &str = "https://api.anthropic.com/v1";
pub const CLAUDE_API_MODEL: &str = "claude-haiku-5-5";

/// Whether the provider says that its plan may be used this way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Its terms cover background use by an app like this one.
    Supported,
    /// The program works, but the terms leave background use open or advise against it.
    GreyArea,
}

/// One supported subscription.
#[derive(Debug)]
pub struct Harness {
    /// The value of `[enrich.llm] provider`.
    pub provider: &'static str,
    pub name: &'static str,
    pub standing: Standing,
    /// The program looked up on `PATH`; empty for `chatgpt`, which starts none.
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
        provider: CHATGPT,
        name: "ChatGPT",
        standing: Standing::Supported,
        program: "",
        model: "gpt-6-luna",
        plan: "ChatGPT Go, Plus, Pro or Business (a Business admin may have to allow it)",
        sign_in: "run `memhouse enrich use chatgpt`",
        terms: &[
            "This is OpenAI's own way for an open-source app on your machine to use your plan: Sign in with ChatGPT. It is a preview, and OpenAI can change it or suspend it.",
            "Its terms ask for your express consent before background use. MemHouse asks when you turn it on, and uses the plan for nothing but its own background processing.",
            "MemHouse never charges for this. Your sign-in is kept in a file on this machine that only your user can read; `memhouse enrich sign-out` revokes it.",
            "See the use, and set a weekly cap for MemHouse, at https://chatgpt.com/settings/usage.",
        ],
        links: &["https://openai.com/policies/sign-in-with-chatgpt-terms/", "https://learn.chatgpt.com/docs/sign-in-with-chatgpt"],
    },
    Harness {
        provider: "claude-code",
        name: "Claude Code",
        standing: Standing::GreyArea,
        program: "claude",
        model: "haiku",
        plan: "Claude Pro, Max, Ultra, Team or Enterprise",
        sign_in: "run `claude` once and sign in with your Claude account",
        terms: &[
            "`claude -p` counts against your plan's usage limits, which assume ordinary, individual use.",
            "Anthropic does not allow developers to route requests through plan credentials on behalf of their users. MemHouse only starts the unmodified `claude` that you signed in to yourself; it never sees the credentials.",
            "Whether a background job is \"ordinary use\" is Anthropic's call. An API key has no such question, and Max, Ultra and Team plans include monthly API credits: `memhouse enrich use claude`.",
        ],
        links: &["https://code.claude.com/docs/en/legal-and-compliance", "https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan"],
    },
    Harness {
        provider: "codex",
        name: "OpenAI Codex CLI",
        standing: Standing::GreyArea,
        program: "codex",
        model: "gpt-6-luna",
        plan: "ChatGPT Plus, Pro, Business, Enterprise or Edu",
        sign_in: "run `codex login` and choose ChatGPT",
        terms: &[
            "`codex exec` is OpenAI's documented non-interactive mode and works with a ChatGPT sign-in, but OpenAI recommends an API key for automation.",
            "OpenAI's Terms of Use forbid programmatically extracting data or output, and getting around rate limits. They don't say how that applies to `codex exec`.",
            "Sign in with ChatGPT uses the same plan and its terms do cover background use: `memhouse enrich use chatgpt`.",
        ],
        links: &["https://learn.chatgpt.com/docs/non-interactive-mode", "https://learn.chatgpt.com/docs/auth", "https://openai.com/policies/row-terms-of-use/"],
    },
    Harness {
        provider: "gemini-cli",
        name: "Gemini CLI",
        standing: Standing::GreyArea,
        program: "gemini",
        model: "flash-lite",
        plan: "Gemini Code Assist Standard or Enterprise only",
        sign_in: "run `gemini` once and choose Login with Google",
        terms: &[
            "Since 18 June 2026 Gemini CLI no longer accepts personal accounts, Google AI Pro or Google AI Ultra. MemHouse does not use Antigravity, their replacement: its terms forbid use as \"a raw model proxy\", and Google can suspend the account. Use a Gemini API key.",
            "Code Assist Standard and Enterprise are covered by your organization's Google Cloud agreement: ask its administrator before running background jobs on a licence.",
        ],
        links: &["https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals"],
    },
    Harness {
        provider: "copilot",
        name: "GitHub Copilot CLI",
        standing: Standing::GreyArea,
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

/// Whether `provider` runs on the user's own subscription instead of an API key.
pub fn is_subscription(provider: &str) -> bool {
    provider == COMMAND || find(provider).is_some()
}

/// What the terms say about a provider in one word; `command` is the user's own to judge.
pub fn standing(provider: &str) -> Standing {
    find(provider).map_or(Standing::GreyArea, |h| h.standing)
}

/// The terms of a provider (or of `claude`, the API key) as plain lines: what `memhouse enrich
/// use` prints and writes above the setting in the configuration file.
pub fn terms_lines(provider: &str) -> Vec<String> {
    let mut out = vec![];
    if provider == CLAUDE_API {
        out.push("Terms of use: enrichment uses the Claude API with your own key, under Anthropic's Commercial Terms. This is what Anthropic asks of applications.".into());
        out.push("- Claude Max, Ultra and Team plans include monthly API credits (22 December 2026: $100, $200, and $20 to $100 a seat); Pro does not. Claim them once in Settings > Billing on claude.ai, and create the key in the Console organization you link there.".into());
        out.push("- A small model costs a fraction of a cent per session. Calls stop when the credits are used up, unless you add your own or turn on auto-reload.".into());
        out.push(format!("Read on {TERMS_READ_ON}; terms change, and the provider's own pages decide:"));
        out.extend(
            ["https://platform.claude.com/docs/en/about-claude/api-credits-for-subscribers", "https://code.claude.com/docs/en/legal-and-compliance"].map(|l| format!("  {l}")),
        );
        return out;
    }
    match find(provider) {
        Some(h) => {
            out.push(format!("Terms of use: enrichment runs on your own {} subscription.", h.name));
            out.push(match h.standing {
                Standing::Supported => "SUPPORTED: the provider's terms cover this use.".into(),
                Standing::GreyArea => "GREY AREA: the provider does not clearly allow this use on a plan, and could limit your account. An API key is the safe choice.".to_string(),
            });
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
            assert_eq!((h.standing == Standing::Supported, h.program.is_empty()), (h.provider == CHATGPT, h.provider == CHATGPT));
            assert_eq!(text.contains("GREY AREA"), h.standing == Standing::GreyArea);
            assert!(text.contains(TERMS_READ_ON) && text.contains(h.links[0]) && text.contains("your own subscription"), "{text}");
        }
        assert!(is_subscription("codex") && is_subscription(CHATGPT) && is_subscription(COMMAND));
        assert!(!is_subscription("openai") && !is_subscription("anthropic") && !is_subscription(CLAUDE_API));
    }
}
