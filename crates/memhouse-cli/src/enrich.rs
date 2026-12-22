// SPDX-License-Identifier: Apache-2.0
//! `memhouse enrich`: choose what runs background memory processing (enrichment). `use` puts it
//! on an agent command line the user is signed in to, so it runs on their subscription, and
//! shows that plan's terms of use; they are also written above the setting as a comment.

use anyhow::Context;
use clap::Subcommand;
use memhouse_core::config::{default_config_path, Config};
use memhouse_core::harness;
use std::path::{Path, PathBuf};
use toml_edit::{Array, DocumentMut, Item, Table, Value};

#[derive(Subcommand)]
pub enum EnrichCmd {
    /// Run it on a subscription: claude-code, codex, antigravity, gemini-cli, copilot, or `command` for any other program
    Use {
        provider: String,
        /// Another model than the provider's cheap default (see `memhouse enrich terms`)
        #[arg(long)]
        model: Option<String>,
        /// The program to run, when it is not on the server's PATH; required for `command`,
        /// followed by its arguments
        #[arg(long, num_args = 1.., allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Extract facts from a made-up sentence with the configured model, and show them
    Test,
    /// Show the terms of use of a subscription (default: the configured one, else all)
    Terms { provider: Option<String> },
    /// Turn background processing off (the model settings are kept)
    Off,
}

pub async fn run(cfg_path: Option<&Path>, cmd: EnrichCmd) -> anyhow::Result<()> {
    let path = cfg_path.map(PathBuf::from).unwrap_or_else(default_config_path);
    match cmd {
        EnrichCmd::Use { provider, model, command } => {
            check_provider(&provider)?;
            for line in harness::terms_lines(&provider) {
                println!("{line}");
            }
            edit(&path, |text| use_provider(text, &provider, model.as_deref(), &command))?;
            let cfg = Config::load_file(Some(&path))?;
            println!("\n✓ background processing uses {} with model {:?} ({})", provider, cfg.enrich.llm.model, path.display());
            if let Some((false, line)) = status(&cfg) {
                println!("✗ {line}");
            }
            println!("Next: `memhouse enrich test`, then restart `memhouse serve`. The terms above are in the configuration file too.");
        }
        EnrichCmd::Test => {
            let mut cfg = Config::load(Some(&path))?;
            anyhow::ensure!(cfg.enrich.enabled, "background processing is off: `memhouse enrich use <provider>`");
            cfg.enrich.escalate = false;
            let chat = memhouse_models::enrich_chat(&cfg, None)?.context("no model is configured")?;
            println!("Asking {} ...", chat.id());
            let (facts, usage) = memhouse_core::enrich::try_model(chat.as_ref()).await?;
            anyhow::ensure!(!facts.is_empty(), "the model answered, but found no facts in the sample");
            println!("✓ {} facts in {:.1} s ({} tokens read, {} written)", facts.len(), usage.ms / 1000.0, usage.prompt_tokens, usage.completion_tokens);
            for f in facts {
                println!("  - {f}");
            }
        }
        EnrichCmd::Terms { provider } => {
            let configured = Config::load_file(Some(&path)).ok().map(|c| c.enrich.llm.provider).filter(|p| harness::is_cli(p));
            let which: Vec<String> = match provider.or(configured) {
                Some(p) => {
                    check_provider(&p)?;
                    vec![p]
                }
                None => harness::HARNESSES.iter().map(|h| h.provider.to_string()).collect(),
            };
            for p in which {
                match harness::find(&p) {
                    Some(h) => println!("{} (`memhouse enrich use {p}`, model {})", h.name, h.model),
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
    }
    Ok(())
}

/// For `memhouse doctor` and after `use`: whether the program of a command-line provider is
/// found, and a line that says so. `None` when enrichment is off or uses an HTTP endpoint.
pub fn status(cfg: &Config) -> Option<(bool, String)> {
    let llm = &cfg.enrich.llm;
    if !cfg.enrich.enabled || !llm.is_cli() {
        return None;
    }
    let chat = match memhouse_models::cli::CliChat::new(llm) {
        Ok(c) => c,
        Err(e) => return Some((false, format!("enrichment: {e:#}"))),
    };
    Some(match (chat.program(), harness::find(&llm.provider)) {
        (Some(p), _) => (true, format!("enrichment runs on your subscription: {} with model {:?} ({}); terms: `memhouse enrich terms`", llm.provider, llm.model, p.display())),
        (None, Some(h)) => (
            false,
            format!("enrichment: {} (`{}`) is not on PATH; install it, {}, or name it with `memhouse enrich use {} --command <path>`", h.name, h.program, h.sign_in, h.provider),
        ),
        (None, None) => (false, "enrichment: the program of [enrich.llm.cli] command is not found".into()),
    })
}

fn check_provider(p: &str) -> anyhow::Result<()> {
    if p == "gemini" {
        anyhow::bail!("Google has two command lines: `antigravity` for a personal account, Google AI Pro or Ultra; `gemini-cli` for Gemini Code Assist Standard or Enterprise");
    }
    let known: Vec<&str> = harness::HARNESSES.iter().map(|h| h.provider).chain([harness::COMMAND]).collect();
    anyhow::ensure!(harness::is_cli(p), "unknown provider {p:?}; use one of {}. For an API endpoint, edit [enrich.llm] (docs/configuration.md)", known.join(", "));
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
    anyhow::ensure!(provider != harness::COMMAND || !command.is_empty(), "`memhouse enrich use command` needs --command <program> [arguments]");
    let mut doc: DocumentMut = text.parse()?;
    let enrich = enrich_table(&mut doc)?;
    enrich.insert("enabled", toml_edit::value(true));
    let mut llm = Table::new();
    llm.insert("provider", toml_edit::value(provider));
    if let Some(m) = model.or(harness::find(provider).map(|h| h.model)) {
        llm.insert("model", toml_edit::value(m));
    }
    if !command.is_empty() {
        let mut cli = Table::new();
        cli.insert("command", toml_edit::value(Value::Array(command.iter().map(String::as_str).collect::<Array>())));
        llm.insert("cli", Item::Table(cli));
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
        assert_eq!((after.enrich.llm.model.as_str(), &after.enrich.llm.cli.command[..]), ("gpt-6.1-terra", &["/opt/codex".to_string()][..]));
        assert!(after.enrich.llm.extra.is_none());
        let mut same = after.clone();
        same.enrich.enabled = false;
        same.enrich.llm = before.enrich.llm.clone();
        assert_eq!(toml::to_string(&same).unwrap(), toml::to_string(&before).unwrap());
        // Twice, or another provider after it: one table, one set of terms.
        let again = use_provider(&out, "claude-code", None, &[]).unwrap();
        assert_eq!((again.matches("Terms of use").count(), again.matches("[enrich.llm]").count()), (1, 1), "{again}");
        assert_eq!(cfg(&again).enrich.llm.model, "haiku");
        // An inline table, as in the README.
        let inline = use_provider("[enrich]\nenabled = false\nllm = { model = \"x\", api_key_env = \"K\" }\nmax_cost_usd = 2.0\n", "copilot", None, &[]).unwrap();
        assert_eq!((cfg(&inline).enrich.llm.provider.as_str(), cfg(&inline).enrich.max_cost_usd), ("copilot", 2.0));
    }

    #[test]
    fn unknown_names_are_explained() {
        assert!(check_provider("gemini").unwrap_err().to_string().contains("antigravity"));
        assert!(check_provider("openai").unwrap_err().to_string().contains("[enrich.llm]"));
        assert!(use_provider("", "command", None, &[]).is_err());
        let own = use_provider("", "command", None, &["llm".into(), "-m".into(), "{model}".into()]).unwrap();
        assert_eq!(cfg(&own).enrich.llm.cli.command.len(), 3);
    }
}
