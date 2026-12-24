// SPDX-License-Identifier: Apache-2.0
//! `memhouse enrich`: choose what runs background memory processing (enrichment). `use` sets up
//! the supported ways first (Sign in with ChatGPT, a Claude API key), and an agent command line
//! on a plan only after a warning. It shows the terms of use and asks before anything is sent;
//! the terms are also written above the setting as a comment.

use anyhow::Context;
use clap::Subcommand;
use memhouse_core::config::{default_config_path, Config};
use memhouse_core::harness::{self, Standing};
use memhouse_models::chatgpt::SignIn;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;
use toml_edit::{Array, DocumentMut, Item, Table, Value};

#[derive(Subcommand)]
pub enum EnrichCmd {
    /// Choose what runs it: `chatgpt` (your ChatGPT plan) or `claude` (an API key, with the credits
    /// of your plan). Grey areas, after a warning: claude-code, codex, gemini-cli, copilot, or
    /// `command` for any other program
    Use {
        provider: String,
        /// Another model than the provider's cheap default (see `memhouse enrich terms`)
        #[arg(long)]
        model: Option<String>,
        /// The program to run, when it is not on the server's PATH; required for `command`,
        /// followed by its arguments
        #[arg(long, num_args = 1.., allow_hyphen_values = true)]
        command: Vec<String>,
        /// Agree to the terms shown and to background use without being asked
        #[arg(long)]
        yes: bool,
    },
    /// Extract facts from a made-up sentence with the configured model, and show them
    Test,
    /// Show the terms of use of a subscription (default: the configured one, else all)
    Terms { provider: Option<String> },
    /// Turn background processing off (the model settings and the ChatGPT sign-in are kept)
    Off,
    /// Revoke MemHouse's access to your ChatGPT plan and delete the sign-in from this machine
    SignOut {
        /// Forget the account too, to sign in with another one
        #[arg(long)]
        forget: bool,
    },
}

pub async fn run(cfg_path: Option<&Path>, cmd: EnrichCmd) -> anyhow::Result<()> {
    let path = cfg_path.map(PathBuf::from).unwrap_or_else(default_config_path);
    match cmd {
        EnrichCmd::Use { provider, model, command, yes } => {
            check_provider(&provider)?;
            if let Some(m) = &model {
                anyhow::ensure!(!m.trim().is_empty() && !m.starts_with('-'), "{m:?} is not a model name");
            }
            for line in harness::terms_lines(&provider) {
                println!("{line}");
            }
            // Before any sign-in: a file that can't be changed is found out now.
            anyhow::ensure!(path.exists(), "no configuration at {}: run `memhouse up` first", path.display());
            if harness::is_subscription(&provider) && !agreed(&provider, yes)? {
                println!("Nothing was changed.");
                return Ok(());
            }
            if provider == harness::CHATGPT {
                connect_chatgpt(model.as_deref()).await?;
            }
            edit(&path, |text| use_provider(text, &provider, model.as_deref(), &command))?;
            let cfg = Config::load_file(Some(&path))?;
            println!("\n✓ background processing uses {} with model {:?} ({})", provider, cfg.enrich.llm.model, path.display());
            if let Some((false, line)) = status(&cfg) {
                println!("✗ {line}");
            }
            if provider == harness::CLAUDE_API {
                println!("Set {CLAUDE_KEY} for `memhouse serve` to a key from https://platform.claude.com (MemHouse does not store it).");
            }
            println!("What is processed is what is sent to `ingest`. A coding agent's conversations are sent with `memhouse connect claude-code --local --conversations` (or codex), run in the repository.");
            println!("Next: `memhouse enrich test`, then restart `memhouse serve`. The terms above are in the configuration file too.");
        }
        EnrichCmd::Test => {
            let mut cfg = Config::load(Some(&path))?;
            anyhow::ensure!(cfg.enrich.enabled, "background processing is off: `memhouse enrich use <provider>`");
            cfg.enrich.escalate = false;
            let chat = memhouse_models::enrich_chat(&cfg, None)?.context("no model is configured")?;
            println!("Asking {} ...", chat.id());
            if cfg.enrich.llm.provider == harness::CHATGPT {
                println!("Using ChatGPT plan. Manage usage: {}", harness::CHATGPT_USAGE);
            }
            let (facts, usage) = memhouse_core::enrich::try_model(chat.as_ref()).await?;
            anyhow::ensure!(!facts.is_empty(), "the model answered, but found no facts in the sample");
            println!("✓ {} facts in {:.1} s ({} tokens read, {} written)", facts.len(), usage.ms / 1000.0, usage.prompt_tokens, usage.completion_tokens);
            for f in facts {
                println!("  - {f}");
            }
        }
        EnrichCmd::Terms { provider } => {
            let configured = Config::load_file(Some(&path)).ok().map(|c| c.enrich.llm.provider).filter(|p| harness::is_subscription(p));
            let which: Vec<String> = match provider.or(configured) {
                Some(p) => {
                    check_provider(&p)?;
                    vec![p]
                }
                None => [harness::CLAUDE_API].into_iter().chain(harness::HARNESSES.iter().map(|h| h.provider)).map(String::from).collect(),
            };
            for p in which {
                match harness::find(&p) {
                    Some(h) => println!("{} (`memhouse enrich use {p}`, model {})", h.name, h.model),
                    None if p == harness::CLAUDE_API => println!("Claude API (`memhouse enrich use {p}`, model {})", harness::CLAUDE_API_MODEL),
                    None => println!("Your own command (`memhouse enrich use {p}`)"),
                }
                println!("{}\n", harness::terms_lines(&p).join("\n"));
            }
        }
        EnrichCmd::Off => {
            edit(&path, |text| {
                let mut doc: DocumentMut = text.parse()?;
                enrich_table(&mut doc)?.insert("enabled", toml_edit::value(false));
                Ok(doc.to_string())
            })?;
            println!("✓ background processing is off ({}). Restart `memhouse serve`.", path.display());
        }
        EnrichCmd::SignOut { forget } => {
            let revoked = SignIn::new()?.sign_out(forget).await?;
            println!("✓ the ChatGPT sign-in is deleted from this machine");
            if !revoked {
                println!("✗ OpenAI did not confirm that it is revoked: disconnect MemHouse in ChatGPT, Settings > Security and login > Sign in with ChatGPT");
            }
        }
    }
    Ok(())
}

/// The variable the Claude API key is read from.
const CLAUDE_KEY: &str = "ANTHROPIC_API_KEY";

/// Ask before a subscription is used in the background: OpenAI's terms require the user's
/// express consent, and a grey area is the user's own risk to take.
fn agreed(provider: &str, yes: bool) -> anyhow::Result<bool> {
    let question = match harness::standing(provider) {
        Standing::Supported => {
            "MemHouse will send the redacted text of your sessions to OpenAI in the background, whenever there are new ones, and use your ChatGPT plan for it. Do you agree?"
        }
        Standing::GreyArea => "This plan does not clearly allow background use, and your account could be limited. `memhouse enrich use chatgpt` and `memhouse enrich use claude` are the supported ways. Use this one anyway?",
    };
    if yes {
        println!("\n{question} yes (--yes)");
        return Ok(true);
    }
    anyhow::ensure!(std::io::stdin().is_terminal(), "this needs your agreement to the terms above: run it in a terminal, or add --yes");
    eprint!("\n{question} [y/N] ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Sign in to ChatGPT unless that is done already, and record the consent just given.
async fn connect_chatgpt(model: Option<&str>) -> anyhow::Result<()> {
    let account = SignIn::new()?;
    account.consent().await?;
    let known = account.account()?;
    if !known.ready() {
        if known.revoke_unconfirmed {
            // The new sign-in replaces this note, and says nothing about the access it is about.
            println!("\n✗ OpenAI did not confirm that MemHouse's earlier access was revoked. If you change accounts, disconnect MemHouse in the earlier one: ChatGPT, Settings > Security and login");
        }
        println!("\nContinue with ChatGPT in your browser, on this machine:");
        account
            .sign_in(
                |url| {
                    println!("{url}\n");
                    open_browser(url);
                },
                Duration::from_secs(600),
            )
            .await?;
        println!("✓ signed in. You're using your ChatGPT plan. Manage usage: {}", harness::CHATGPT_USAGE);
    }
    let want = model.or(harness::find(harness::CHATGPT).map(|h| h.model)).unwrap_or_default();
    match account.models().await {
        Ok(m) if !m.is_empty() && !m.iter().any(|x| x == want) => println!("✗ your plan does not list {want:?}. Choose one with --model: {}", m.join(", ")),
        Ok(_) => {}
        Err(e) => println!("✗ the plan's models could not be listed: {e:#}"),
    }
    Ok(())
}

/// Best effort: the address is printed too.
fn open_browser(url: &str) {
    let (program, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[])
    } else if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else {
        ("xdg-open", &[])
    };
    let quiet = std::process::Stdio::null;
    let _ = std::process::Command::new(program).args(args).arg(url).stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn();
}

/// For `memhouse doctor` and after `use`: whether the subscription can be used (signed in, the
/// program found), and a line that says so. `None` when enrichment is off or uses an API.
pub fn status(cfg: &Config) -> Option<(bool, String)> {
    let llm = &cfg.enrich.llm;
    if !cfg.enrich.enabled || !llm.is_subscription() {
        return None;
    }
    if llm.provider == harness::CHATGPT {
        return Some(match SignIn::new().and_then(|s| s.account()) {
            Ok(a) if a.ready() => (true, format!("enrichment: using ChatGPT plan with model {:?}; manage usage: {}", llm.model, harness::CHATGPT_USAGE)),
            Ok(_) => (false, "enrichment: not signed in to ChatGPT: `memhouse enrich use chatgpt`".into()),
            Err(e) => (false, format!("enrichment: {e:#}")),
        });
    }
    let chat = match memhouse_models::cli::CliChat::new(llm) {
        Ok(c) => c,
        Err(e) => return Some((false, format!("enrichment: {e:#}"))),
    };
    Some(match (chat.program(), harness::find(&llm.provider)) {
        (Some(p), _) => (
            true,
            format!(
                "enrichment runs on your subscription, a grey area of its terms: {} with model {:?} ({}); terms: `memhouse enrich terms`",
                llm.provider,
                llm.model,
                p.display()
            ),
        ),
        (None, Some(h)) => (
            false,
            format!("enrichment: {} (`{}`) is not on PATH; install it, {}, or name it with `memhouse enrich use {} --command <path>`", h.name, h.program, h.sign_in, h.provider),
        ),
        (None, None) => (false, "enrichment: the program of [enrich.llm.subscription] command is not found".into()),
    })
}

fn check_provider(p: &str) -> anyhow::Result<()> {
    if p == "gemini" || p == "antigravity" {
        anyhow::bail!(
            "Google's personal plans don't allow this: use a Gemini API key ([enrich.llm], docs/configuration.md). `gemini-cli` is for Gemini Code Assist Standard or Enterprise"
        );
    }
    let known: Vec<&str> = [harness::CLAUDE_API].into_iter().chain(harness::HARNESSES.iter().map(|h| h.provider)).chain([harness::COMMAND]).collect();
    anyhow::ensure!(known.contains(&p), "unknown provider {p:?}; use one of {}. For another API endpoint, edit [enrich.llm] (docs/configuration.md)", known.join(", "));
    Ok(())
}

/// Change the configuration file, keeping everything else in it, comments included. The file as
/// it was stays beside it: it may hold API settings that are replaced here.
fn edit(path: &Path, change: impl FnOnce(&str) -> anyhow::Result<String>) -> anyhow::Result<()> {
    anyhow::ensure!(path.exists(), "no configuration at {}: run `memhouse up` first", path.display());
    let text = std::fs::read_to_string(path)?;
    let new = change(&text).with_context(|| format!("changing {}", path.display()))?;
    let parsed: Config = toml::from_str(&new)?;
    parsed.check_ranges()?;
    if new != text {
        // A copy keeps the file's mode (0600: it holds the database password).
        std::fs::copy(path, path.with_extension("toml.memhouse.bak"))?;
        std::fs::write(path, new)?;
    }
    Ok(())
}

fn enrich_table(doc: &mut DocumentMut) -> anyhow::Result<&mut Table> {
    let item = doc.entry("enrich").or_insert_with(|| Item::Table(Table::new()));
    // `enrich = { ... }` reads the same as a table; it becomes one, to hold the comment.
    if let Some(inline) = item.as_inline_table() {
        *item = Item::Table(inline.clone().into_table());
    }
    let table = item.as_table_mut().context("[enrich] is not a table")?;
    table.set_implicit(false);
    Ok(table)
}

fn use_provider(text: &str, provider: &str, model: Option<&str>, command: &[String]) -> anyhow::Result<String> {
    let mut doc: DocumentMut = text.parse()?;
    let enrich = enrich_table(&mut doc)?;
    enrich.insert("enabled", toml_edit::value(true));
    let mut llm = Table::new();
    if provider == harness::CLAUDE_API {
        llm.insert("provider", toml_edit::value("anthropic"));
        llm.insert("base_url", toml_edit::value(harness::CLAUDE_API_URL));
        llm.insert("model", toml_edit::value(model.unwrap_or(harness::CLAUDE_API_MODEL)));
        llm.insert("api_key_env", toml_edit::value(CLAUDE_KEY));
        llm.insert("max_tokens", toml_edit::value(3000));
        // Extraction needs no reasoning; it would be paid for. A model that can't turn it off
        // (current Opus and Sonnet) gets the low effort alone.
        let mut extra = String::from("{ output_config = { effort = \"low\" }");
        if model.is_none_or(|m| m.contains("haiku")) {
            extra.push_str(", thinking = { type = \"disabled\" }");
        }
        llm.insert("extra", toml_edit::value(format!("{extra} }}").parse::<Value>()?));
    } else {
        llm.insert("provider", toml_edit::value(provider));
        if let Some(m) = model.or(harness::find(provider).map(|h| h.model)) {
            llm.insert("model", toml_edit::value(m));
        }
    }
    // Another model of the same provider: its program and limits stay as they were set.
    let mut cli = Table::new();
    if let Some(old) = enrich.get("llm").filter(|l| l.get("provider").and_then(Item::as_str) == Some(provider)) {
        for (k, v) in old.get("subscription").and_then(Item::as_table_like).into_iter().flat_map(|t| t.iter()) {
            cli.insert(k, v.clone());
        }
    }
    if !command.is_empty() {
        cli.insert("command", toml_edit::value(Value::Array(command.iter().map(String::as_str).collect::<Array>())));
    }
    let has_command = cli.get("command").and_then(Item::as_array).is_some_and(|c| !c.is_empty());
    anyhow::ensure!(provider != harness::COMMAND || has_command, "`memhouse enrich use command` needs --command <program> [arguments]");
    if !cli.is_empty() {
        llm.insert("subscription", Item::Table(cli));
    }
    let comment: String = harness::terms_lines(provider).iter().map(|l| format!("# {l}\n")).collect();
    llm.decor_mut().set_prefix(format!("\n{comment}"));
    enrich.remove("llm");
    enrich.insert("llm", Item::Table(llm));
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> Config {
        toml::from_str(text).unwrap_or_else(|e| panic!("{e}\n{text}"))
    }

    #[test]
    fn use_writes_the_provider_its_cheap_model_and_its_terms() {
        for h in harness::HARNESSES {
            let out = use_provider("# mine\n[memory]\ntenant = \"acme\" # kept\n", h.provider, None, &[]).unwrap();
            let c = cfg(&out);
            assert!(c.enrich.enabled && out.contains("# mine") && out.contains("# kept"), "{out}");
            assert_eq!((c.enrich.llm.provider.as_str(), c.enrich.llm.model.as_str(), c.memory.tenant.as_str()), (h.provider, h.model, "acme"));
            let above = &out[..out.find("[enrich.llm]").unwrap()];
            assert!(h.links.iter().all(|l| above.contains(&format!("#   {l}"))) && above.contains("# Terms of use"), "{out}");
        }
    }

    #[test]
    fn use_replaces_a_whole_written_configuration_only_where_it_must() {
        // As `memhouse up` writes it: every key, with the API model's own tables.
        let mut before = Config::default();
        before.memory.tenant = "acme".into();
        before.enrich.workers = 3;
        let out = use_provider(&toml::to_string_pretty(&before).unwrap(), "codex", Some("gpt-6.1-terra"), &["/opt/codex".into()]).unwrap();
        let after = cfg(&out);
        assert_eq!((after.enrich.llm.model.as_str(), &after.enrich.llm.subscription.command[..]), ("gpt-6.1-terra", &["/opt/codex".to_string()][..]));
        assert!(after.enrich.llm.extra.is_none());
        let mut same = after.clone();
        same.enrich.enabled = false;
        same.enrich.llm = before.enrich.llm.clone();
        assert_eq!(toml::to_string(&same).unwrap(), toml::to_string(&before).unwrap());
        // Twice, or another provider after it: one table, one set of terms.
        let again = use_provider(&out, "claude-code", None, &[]).unwrap();
        assert_eq!((again.matches("Terms of use").count(), again.matches("[enrich.llm]").count()), (1, 1), "{again}");
        assert_eq!(cfg(&again).enrich.llm.model, "haiku");
        // Another model alone keeps the program and the limits; another provider does not.
        let limited = out.replace("[enrich.llm.subscription]", "[enrich.llm.subscription]\nmax_calls_per_hour = 7");
        let model = cfg(&use_provider(&limited, "codex", Some("other"), &[]).unwrap()).enrich.llm;
        assert_eq!((model.model.as_str(), model.subscription.command.len(), model.subscription.max_calls_per_hour), ("other", 1, 7));
        assert!(cfg(&again).enrich.llm.subscription.command.is_empty());
        // An inline table, as in the README.
        let inline = use_provider("[enrich]\nenabled = false\nllm = { model = \"x\", api_key_env = \"K\" }\nmax_cost_usd = 2.0\n", "copilot", None, &[]).unwrap();
        assert_eq!((cfg(&inline).enrich.llm.provider.as_str(), cfg(&inline).enrich.max_cost_usd), ("copilot", 2.0));
    }

    #[test]
    fn claude_is_an_api_key_and_not_a_plan() {
        let out = use_provider("[memory]\ntenant = \"acme\"\n", "claude", None, &[]).unwrap();
        let llm = cfg(&out).enrich.llm;
        assert_eq!((llm.provider.as_str(), llm.model.as_str(), llm.api_key_env.as_deref()), ("anthropic", "claude-haiku-5-5", Some("ANTHROPIC_API_KEY")));
        assert_eq!(llm.extra.unwrap(), serde_json::json!({ "output_config": { "effort": "low" }, "thinking": { "type": "disabled" } }));
        assert!(!harness::is_subscription("anthropic") && out.contains("monthly API credits"), "{out}");
        let bigger = cfg(&use_provider("", "claude", Some("claude-sonnet-5-6"), &[]).unwrap()).enrich.llm;
        assert!(bigger.extra.unwrap().get("thinking").is_none());
    }

    #[test]
    fn unknown_names_are_explained() {
        assert!(check_provider("gemini").unwrap_err().to_string().contains("API key") && check_provider("antigravity").is_err());
        assert!(check_provider("chatgpt").is_ok() && check_provider("claude").is_ok());
        assert!(check_provider("openai").unwrap_err().to_string().contains("[enrich.llm]"));
        assert!(use_provider("", "command", None, &[]).is_err());
        let own = use_provider("", "command", None, &["llm".into(), "-m".into(), "{model}".into()]).unwrap();
        assert_eq!(cfg(&own).enrich.llm.subscription.command.len(), 3);
        // Another model for a command that is set already.
        let other = cfg(&use_provider(&own, "command", Some("m2"), &[]).unwrap()).enrich.llm;
        assert_eq!((other.model.as_str(), other.subscription.command.len()), ("m2", 3));
    }
}
