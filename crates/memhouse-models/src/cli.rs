// SPDX-License-Identifier: Apache-2.0
//! Enrichment through an agent command line the user is signed in to (Claude Code, Codex,
//! Antigravity, Gemini CLI, Copilot, or any other command), so it runs on their subscription
//! and needs no API key. Which model each is asked for and under which terms is data in
//! [`memhouse_core::harness`].
//!
//! The session text is untrusted, and the program reading it is an agent. So each call:
//!
//! - gives the agent no tools to run commands or read files, as far as the program allows, and
//!   leaves out the user's own hooks, MCP servers, plugins and instruction files (which would
//!   also be paid for on every call);
//! - runs in an empty directory under `MEMHOUSE_HOME`;
//! - passes the text on stdin, never as an argument, which other users could read in the
//!   process list;
//! - hides MemHouse's own settings and the provider's API keys from the program: with a key in
//!   its environment it would bill the key instead of using the subscription;
//! - repeats nothing of what the program printed in an error (threat model T13).

use anyhow::Context;
use async_trait::async_trait;
use memhouse_core::config::LlmConfig;
use memhouse_core::harness::{self, Harness};
use memhouse_core::traits::ModelUnavailable;
use memhouse_core::types::LlmUsage;
use memhouse_core::ChatModel;
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

/// How long nothing is sent after a usage limit, a missing sign-in or a missing program. The
/// programs give the reset time as free text, if at all, so the limit is probed instead.
const PAUSE: Duration = Duration::from_secs(15 * 60);
const HOUR: Duration = Duration::from_secs(3600);

/// API keys and endpoints that would take a program off its subscription, and the marker
/// Claude Code sets for programs it starts.
const HIDDEN_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "COPILOT_PROVIDER_API_KEY",
    "COPILOT_PROVIDER_BASE_URL",
    "OPENROUTER_API_KEY",
    "DATABASE_URL",
    "CLAUDECODE",
];

pub struct CliChat {
    /// `None`: `provider = "command"`.
    harness: Option<&'static Harness>,
    provider: String,
    model: String,
    argv: Vec<String>,
    timeout: Duration,
    max_calls_per_hour: usize,
    /// Its settings and working directory.
    dir: PathBuf,
    /// When the calls of the last hour started.
    calls: Mutex<VecDeque<Instant>>,
    paused_until: Mutex<Option<Instant>>,
}

/// Why a call gave no answer, told from what the program printed.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Failure {
    Limit,
    SignIn,
    Model,
    Other,
}

struct Answer {
    text: String,
    prompt_tokens: u64,
    completion_tokens: u64,
}

impl CliChat {
    pub fn new(cfg: &LlmConfig) -> anyhow::Result<CliChat> {
        CliChat::in_dir(cfg, memhouse_core::config::home_dir().join("cli").join(&cfg.provider))
    }

    fn in_dir(cfg: &LlmConfig, dir: PathBuf) -> anyhow::Result<CliChat> {
        let harness = harness::find(&cfg.provider);
        let argv = match (cfg.cli.command.is_empty(), harness) {
            (false, _) => cfg.cli.command.clone(),
            (true, Some(h)) => vec![h.program.to_string()],
            (true, None) => anyhow::bail!("provider = \"command\" needs cli.command: the program and its arguments. It gets the prompt on stdin and prints the answer"),
        };
        anyhow::ensure!(harness.is_none() || !cfg.model.is_empty(), "provider = {:?} needs a model here", cfg.provider);
        // It is an argument of the program: a value that reads as an option is a mistake at best.
        anyhow::ensure!(!cfg.model.starts_with('-'), "{:?} is not a model name", cfg.model);
        Ok(CliChat {
            harness,
            provider: cfg.provider.clone(),
            model: cfg.model.clone(),
            argv,
            timeout: Duration::from_secs(cfg.cli.timeout_secs.max(1)),
            max_calls_per_hour: cfg.cli.max_calls_per_hour,
            dir,
            calls: Mutex::new(VecDeque::new()),
            paused_until: Mutex::new(None),
        })
    }

    /// The program that is run, as a path if it is found.
    pub fn program(&self) -> Option<PathBuf> {
        let name = Path::new(&self.argv[0]);
        if name.components().count() > 1 {
            return name.is_file().then(|| name.to_path_buf());
        }
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
    }

    /// Write the settings the program is started with; returns its (empty) working directory.
    fn prepare(&self, system: &str) -> anyhow::Result<PathBuf> {
        let cwd = self.dir.join("work");
        std::fs::create_dir_all(&cwd).with_context(|| format!("creating {}", cwd.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Gemini CLI ignores a settings file in a directory others can write to.
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        match self.provider.as_str() {
            "codex" => replace(&self.dir.join("system.md"), system)?,
            "gemini-cli" => {
                replace(&self.dir.join("system.md"), system)?;
                replace(&self.dir.join("settings.json"), GEMINI_SETTINGS)?;
            }
            _ => {}
        }
        Ok(cwd)
    }

    /// The program's arguments after `argv`, and its extra environment.
    fn arguments(&self, system: &str) -> (Vec<String>, Vec<(&'static str, String)>) {
        let file = |name: &str| self.dir.join(name).display().to_string();
        let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let model = self.model.as_str();
        match self.provider.as_str() {
            "claude-code" => (
                s(&[
                    "-p",
                    "--model",
                    model,
                    "--effort",
                    "low",
                    "--tools",
                    "",
                    // Not `--bare`: that mode does not use the subscription's sign-in.
                    "--safe-mode",
                    "--strict-mcp-config",
                    "--disable-slash-commands",
                    "--no-session-persistence",
                    "--output-format",
                    "json",
                    "--system-prompt",
                    system,
                ]),
                vec![],
            ),
            "codex" => {
                let mut a = s(&["exec", "--ephemeral", "--ignore-user-config", "--ignore-rules", "--skip-git-repo-check", "--sandbox", "read-only", "--json", "--model", model]);
                // A path in quotes is a TOML string for every character a path is likely to hold.
                let instructions = format!("model_instructions_file={}", Value::String(file("system.md")));
                for c in [
                    "approval_policy=\"never\"",
                    "web_search=\"disabled\"",
                    "model_reasoning_effort=\"low\"",
                    "project_doc_max_bytes=0",
                    "features.shell_tool=false",
                    "features.unified_exec=false",
                    "features.apps=false",
                    "features.plugins=false",
                    "features.hooks=false",
                    "features.multi_agent=false",
                    "skills.include_instructions=false",
                    "include_environment_context=false",
                    "include_permissions_instructions=false",
                    &instructions,
                ] {
                    a.extend(s(&["-c", c]));
                }
                a.push("-".into());
                (a, vec![])
            }
            "gemini-cli" => (
                s(&["--model", model, "--skip-trust", "--extensions", "none", "--allowed-mcp-server-names", "memhouse-none", "--output-format", "json"]),
                vec![("GEMINI_CLI_SYSTEM_SETTINGS_PATH", file("settings.json")), ("GEMINI_SYSTEM_MD", file("system.md"))],
            ),
            "antigravity" => (
                s(&[
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--model",
                    model,
                    "--sandbox",
                    "--disable-slash-commands",
                    "--settings",
                    ANTIGRAVITY_SETTINGS,
                ]),
                vec![],
            ),
            "copilot" => (
                s(&[
                    "--model",
                    model,
                    "--available-tools",
                    "",
                    "--disable-builtin-mcps",
                    "--no-custom-instructions",
                    "--no-ask-user",
                    "--no-auto-update",
                    "--no-color",
                    "--silent",
                ]),
                vec![],
            ),
            _ => (vec![], vec![]),
        }
    }

    /// What goes to the program's stdin.
    fn input(&self, system: &str, user: &str) -> String {
        match self.provider.as_str() {
            "claude-code" | "codex" | "gemini-cli" => user.to_string(),
            "antigravity" => format!("{}\n", serde_json::json!({ "event": "user", "message": { "content": format!("{system}\n\n{user}") } })),
            _ => format!("{system}\n\n{user}"),
        }
    }

    /// Take one call from the hour's allowance.
    fn admit(&self) -> anyhow::Result<()> {
        if let Some(wait) = self.paused() {
            return Err(ModelUnavailable { reason: format!("{} is paused", self.provider), retry_after: wait }.into());
        }
        self.calls.lock().expect("calls").push_back(Instant::now());
        Ok(())
    }

    /// An error that is not the job's: nothing is sent for a while.
    fn unavailable(&self, reason: String) -> anyhow::Error {
        tracing::warn!("enrichment is paused for {} minutes: {reason}", PAUSE.as_secs() / 60);
        *self.paused_until.lock().expect("paused_until") = Some(Instant::now() + PAUSE);
        ModelUnavailable { reason, retry_after: PAUSE }.into()
    }

    async fn run(&self, system: &str, user: &str) -> anyhow::Result<Answer> {
        let cwd = self.prepare(system)?;
        let (args, env) = self.arguments(system);
        let mut cmd = tokio::process::Command::new(&self.argv[0]);
        cmd.args(self.argv[1..].iter().map(|a| a.replace("{model}", &self.model))).args(args);
        cmd.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(|k| k.starts_with("MEMHOUSE_") || HIDDEN_ENV.contains(&k)) {
                cmd.env_remove(k);
            }
        }
        cmd.envs(env);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(self.unavailable(format!("{} is not installed, or not on this process's PATH (set its full path in cli.command)", self.argv[0])))
            }
            Err(e) => return Err(anyhow::Error::new(e).context(format!("starting {}", self.argv[0]))),
        };
        // Several of these programs are a launcher around the real one: stopping has to reach both.
        let group = Group(child.id());
        let mut stdin = child.stdin.take().context("no stdin")?;
        let input = self.input(system, user);
        let feed = async move {
            // A program that ends without reading everything closes the pipe: its exit says why.
            let _ = stdin.write_all(input.as_bytes()).await;
            drop(stdin);
        };
        let done = tokio::time::timeout(self.timeout, async { tokio::join!(feed, child.wait_with_output()).1 }).await;
        let out = done.map_err(|_| anyhow::anyhow!("{} gave no answer in {} s", self.provider, self.timeout.as_secs()))??;
        group.ended();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let answer = parse(&self.provider, &stdout);
        if let (true, Ok(a)) = (out.status.success(), &answer) {
            if !a.text.trim().is_empty() {
                return Ok(answer.unwrap_or_else(|_| unreachable!()));
            }
        }
        // What was printed is read for the kind of failure and not repeated.
        let printed = match answer {
            Err(message) => format!("{message}\n{}", String::from_utf8_lossy(&out.stderr)),
            Ok(_) => String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        let sign_in = self.harness.map_or("sign in to it", |h| h.sign_in);
        Err(match failure(&printed) {
            Failure::Limit => self.unavailable(format!("{}: the plan's usage limit is reached", self.provider)),
            Failure::SignIn => self.unavailable(format!("{} is not signed in: {sign_in}", self.provider)),
            Failure::Model => self.unavailable(format!("{} does not offer the model {:?} on this plan: set another one", self.provider, self.model)),
            Failure::Other => anyhow::anyhow!("{} failed ({}) without an answer", self.provider, out.status),
        })
    }
}

#[async_trait]
impl ChatModel for CliChat {
    fn id(&self) -> String {
        match self.harness {
            Some(_) => format!("{}:{}", self.provider, self.model),
            // Part of the extraction-cache key: another command is another model.
            None => format!("command:{}:{}", self.argv.join(" "), self.model),
        }
    }

    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.admit()?;
        let start = Instant::now();
        let a = self.run(system, user).await?;
        // The plan covers the call, so it adds nothing to `max_cost_usd`; `max_calls_per_hour`
        // is the limit here.
        let usage = LlmUsage {
            prompt_tokens: a.prompt_tokens,
            completion_tokens: a.completion_tokens,
            cost_usd: Some(0.0),
            cost_reported: false,
            ms: start.elapsed().as_secs_f64() * 1000.0,
            attempts: 1,
        };
        Ok((a.text, usage))
    }

    fn paused(&self) -> Option<Duration> {
        let now = Instant::now();
        let limit = self.paused_until.lock().expect("paused_until").and_then(|t| t.checked_duration_since(now)).filter(|d| !d.is_zero());
        let mut calls = self.calls.lock().expect("calls");
        while calls.front().is_some_and(|t| now.duration_since(*t) >= HOUR) {
            calls.pop_front();
        }
        let full = (self.max_calls_per_hour > 0 && calls.len() >= self.max_calls_per_hour).then(|| calls.front().map(|t| HOUR.saturating_sub(now.duration_since(*t)))).flatten();
        limit.max(full)
    }
}

/// Settings that win over the user's own: no tools, hooks, skills, MCP servers or context files.
const GEMINI_SETTINGS: &str =
    r#"{"tools":{"core":[]},"hooksConfig":{"enabled":false},"skills":{"enabled":false},"mcp":{"allowed":[]},"context":{"fileName":["MEMHOUSE_NO_CONTEXT.md"]}}"#;
/// Antigravity has no switch for "no tools"; its deny rules win over what the user allowed.
const ANTIGRAVITY_SETTINGS: &str = r#"{"permissions":{"deny":["command(*)","read_file(*)","write_file(*)","read_url(*)","execute_url(*)","mcp(*)"]}}"#;

/// Write a file another process may be reading at this moment.
fn replace(path: &Path, text: &str) -> anyhow::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|t| t == text) {
        return Ok(());
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!("{}-{}.tmp", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)).with_context(|| format!("writing {}", path.display()))
}

/// The process group of a running call; stopped when the call is given up (a timeout, the
/// server shutting down).
struct Group(Option<u32>);

impl Group {
    fn ended(mut self) {
        self.0 = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(id) = self.0 {
            let _ = std::process::Command::new("kill").args(["-KILL", "--", &format!("-{id}")]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

/// The answer in a program's output, or the error message it holds instead.
fn parse(provider: &str, stdout: &str) -> Result<Answer, String> {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let plain = |text: &str| Answer { text: text.to_string(), prompt_tokens: 0, completion_tokens: 0 };
    match provider {
        "claude-code" => {
            let v: Value = serde_json::from_str(stdout.trim()).map_err(|_| stdout.to_string())?;
            let text = v["result"].as_str().unwrap_or_default();
            if v["is_error"].as_bool() != Some(false) {
                return Err(text.to_string());
            }
            let u = &v["usage"];
            let prompt_tokens = n(&u["input_tokens"]) + n(&u["cache_creation_input_tokens"]) + n(&u["cache_read_input_tokens"]);
            Ok(Answer { prompt_tokens, completion_tokens: n(&u["output_tokens"]), ..plain(text) })
        }
        "codex" => {
            let (mut answer, mut error) = (None, String::new());
            let mut usage = (0, 0);
            for v in stdout.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
                match v["type"].as_str() {
                    Some("item.completed") if v["item"]["type"] == "agent_message" => answer = v["item"]["text"].as_str().map(String::from),
                    Some("turn.completed") => usage = (n(&v["usage"]["input_tokens"]), n(&v["usage"]["output_tokens"])),
                    Some("turn.failed") => {
                        error = v["error"]["message"].as_str().unwrap_or_default().to_string();
                        answer = None;
                    }
                    Some("error") => error = v["message"].as_str().unwrap_or_default().to_string(),
                    _ => {}
                }
            }
            answer.map(|t| Answer { prompt_tokens: usage.0, completion_tokens: usage.1, ..plain(&t) }).ok_or(error)
        }
        "gemini-cli" => {
            // Start-up notices can come before the object.
            let v: Value = stdout.find('{').and_then(|i| serde_json::from_str(stdout[i..].trim()).ok()).ok_or_else(|| stdout.to_string())?;
            let Some(text) = v["response"].as_str().filter(|_| v["error"].is_null()) else { return Err(v["error"]["message"].as_str().unwrap_or_default().to_string()) };
            let sum = |k: &str| v["stats"]["models"].as_object().map_or(0, |m| m.values().map(|x| n(&x["tokens"][k])).sum());
            Ok(Answer { prompt_tokens: sum("prompt"), completion_tokens: sum("candidates") + sum("thoughts"), ..plain(text) })
        }
        "antigravity" => {
            let result = stdout.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).rfind(|v| v["event"] == "result").ok_or_else(|| stdout.to_string())?;
            let r = &result["result"];
            match (r["status"].as_str(), r["response"].as_str()) {
                (Some("SUCCESS"), Some(text)) => {
                    let u = &r["usage"];
                    Ok(Answer { prompt_tokens: n(&u["input_tokens"]), completion_tokens: n(&u["output_tokens"]), ..plain(text) })
                }
                _ => Err(r["error"].as_str().map_or_else(|| r["error"].to_string(), String::from)),
            }
        }
        _ => Ok(plain(stdout.trim())),
    }
}

/// The kind of failure in a program's message. Each program words these its own way and
/// changes the words between versions, so this looks for what they have in common; a message
/// it can't place is an ordinary failure, retried a few times.
fn failure(message: &str) -> Failure {
    let m = message.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| m.contains(w));
    if any(&["usage limit", "rate limit", "rate_limit", "hit your", "limit reached", "quota", "too many requests", "resource_exhausted", "out of credits", "status 429", "429 "]) {
        Failure::Limit
    } else if any(&[
        "not logged in",
        "log in",
        "/login",
        "login required",
        "not signed in",
        "isn't signed in",
        "sign in",
        "authentication",
        "unauthorized",
        "auth method",
        "no authentication",
        "invalid api key",
        "401 ",
    ]) {
        Failure::SignIn
    } else if m.contains("model")
        && any(&["not found", "not exist", "unknown model", "not supported", "not available", "unavailable", "invalid model", "issue with the selected model"])
    {
        Failure::Model
    } else {
        Failure::Other
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for a provider's program: a shell script, with what it was given kept in `dir`.
    struct Fake {
        dir: PathBuf,
        cfg: LlmConfig,
    }

    impl Fake {
        fn new(name: &str, provider: &str, body: &str) -> Fake {
            let dir = std::env::temp_dir().join(format!("memhouse-cli-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("fake.sh");
            let d = dir.display();
            std::fs::write(&script, format!("printf '%s\\n' \"$@\" > {d}/args\ncat > {d}/stdin\nenv > {d}/env\npwd > {d}/cwd\n{body}\n")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut cfg: LlmConfig = serde_json::from_value(serde_json::json!({ "provider": provider })).unwrap();
            // Through `sh`: a script written a moment ago can still be "busy" when run directly.
            cfg.cli.command = vec!["/bin/sh".into(), script.display().to_string()];
            Fake { dir, cfg }
        }
        fn chat(&self) -> CliChat {
            CliChat::in_dir(&self.cfg, self.dir.join("home")).unwrap()
        }
        fn saw(&self, what: &str) -> String {
            std::fs::read_to_string(self.dir.join(what)).unwrap()
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const CLAUDE: &str =
        r#"echo '{"type":"result","is_error":false,"result":"{\"facts\": []}","total_cost_usd":0.1,"usage":{"input_tokens":3,"cache_read_input_tokens":8,"output_tokens":7}}'"#;
    // Shapes printed by codex-cli 0.179.0 and Gemini CLI 0.74.1, read against a local stand-in for
    // their APIs. Antigravity's is from its documentation.
    const CODEX: &str = r#"echo '{"type":"thread.started","thread_id":"t"}
{"type":"error","message":"Reconnecting... 2/5"}
{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"{\"facts\": []}"}}
{"type":"turn.completed","usage":{"input_tokens":11,"cached_input_tokens":0,"output_tokens":7}}'"#;
    const GEMINI: &str = r#"echo 'Warning: something
{"session_id":"s","response":"{\"facts\": []}","stats":{"models":{"gemini-3.5-flash-lite":{"tokens":{"prompt":11,"candidates":7,"thoughts":0}}}}}'"#;
    const AGY: &str = r#"echo '{"event":"init","init":{}}
{"event":"result","result":{"status":"SUCCESS","response":"{\"facts\": []}","usage":{"input_tokens":11,"output_tokens":7}}}'"#;

    #[tokio::test]
    async fn each_program_is_asked_for_its_cheap_model_and_its_answer_is_read() {
        for (provider, body, tokens) in
            [("claude-code", CLAUDE, 11), ("codex", CODEX, 11), ("gemini-cli", GEMINI, 11), ("antigravity", AGY, 11), ("copilot", "echo '{\"facts\": []}'", 0)]
        {
            let f = Fake::new(provider, provider, body);
            let chat = f.chat();
            let model = harness::find(provider).unwrap().model;
            assert_eq!(chat.id(), format!("{provider}:{model}"));
            let (text, usage) = chat.chat("SYSTEM-RULES", "the user's PRIVATE words").await.unwrap();
            assert_eq!(text, "{\"facts\": []}", "{provider}");
            assert_eq!((usage.prompt_tokens, usage.cost_usd), (tokens, Some(0.0)), "{provider}");
            let args = f.saw("args");
            assert!(args.lines().any(|l| l == model), "{provider}: {args}");
            // The text is on stdin; the process list shows none of it.
            assert!(f.saw("stdin").contains("PRIVATE") && !args.contains("PRIVATE"), "{provider}");
            assert!(f.saw("cwd").trim().ends_with("home/work"), "{provider}");
        }
    }

    /// The text is untrusted: the agent that reads it gets no tools and none of the user's setup.
    #[test]
    fn no_program_is_given_tools() {
        let args = |p: &str| Fake::new(&format!("args-{p}"), p, "").chat().arguments("SYS").0.join(" ");
        let claude = args("claude-code");
        assert!(claude.contains("--tools  --safe-mode --strict-mcp-config") && !claude.contains("--bare"), "{claude}");
        let codex = args("codex");
        for want in ["--sandbox read-only", "--ignore-user-config", "features.shell_tool=false", "features.unified_exec=false", "approval_policy=\"never\"", "--ephemeral"] {
            assert!(codex.contains(want), "{want}: {codex}");
        }
        assert!(args("copilot").contains("--available-tools  --disable-builtin-mcps"));
        assert!(args("antigravity").contains("\"command(*)\"") && !args("antigravity").contains("dangerously"));
        let settings: Value = serde_json::from_str(GEMINI_SETTINGS).unwrap();
        assert_eq!((settings["tools"]["core"].as_array().unwrap().len(), &settings["hooksConfig"]["enabled"]), (0, &Value::Bool(false)));
        assert!(serde_json::from_str::<Value>(ANTIGRAVITY_SETTINGS).is_ok());
    }

    /// An API key in the environment would be billed instead of the subscription.
    #[tokio::test]
    async fn keys_and_memhouse_settings_are_hidden_from_the_program() {
        // Set for the whole test binary; no other test here reads them.
        std::env::set_var("ANTHROPIC_API_KEY", "sk-would-be-billed");
        std::env::set_var("MEMHOUSE_TEST_SECRET", "mh_secret");
        let f = Fake::new("env", "claude-code", CLAUDE);
        f.chat().chat("s", "u").await.unwrap();
        let env = f.saw("env");
        assert!(env.contains("PATH=") && !env.contains("sk-would-be-billed") && !env.contains("mh_secret"), "{env}");
    }

    #[tokio::test]
    async fn a_usage_limit_pauses_and_repeats_nothing_the_program_printed() {
        let body = r#"echo '{"type":"result","is_error":true,"result":"You have hit your limit, resets 3pm. SECRET-WORDS"}'; exit 1"#;
        let f = Fake::new("limit", "claude-code", body);
        let chat = f.chat();
        assert!(chat.paused().is_none());
        let e = chat.chat("s", "u").await.unwrap_err();
        assert!(e.is::<ModelUnavailable>() && e.to_string().contains("usage limit") && !e.to_string().contains("SECRET"), "{e:#}");
        assert!(chat.paused().is_some());
        // Nothing is started while paused.
        std::fs::remove_file(f.dir.join("args")).unwrap();
        assert!(chat.chat("s", "u").await.unwrap_err().is::<ModelUnavailable>());
        assert!(!f.dir.join("args").exists());
    }

    #[tokio::test]
    async fn other_failures_are_the_jobs_own_and_a_missing_program_is_not() {
        let f = Fake::new("crash", "codex", "echo 'boom: PRIVATE' >&2; exit 3");
        let e = f.chat().chat("s", "u").await.unwrap_err();
        assert!(!e.is::<ModelUnavailable>() && !format!("{e:#}").contains("PRIVATE"), "{e:#}");
        // An empty answer is a failure too, not a session without facts.
        let e = Fake::new("empty", "copilot", "exit 0");
        assert!(e.chat().chat("s", "u").await.is_err());
        let mut f = Fake::new("missing", "codex", "");
        f.cfg.cli.command = vec!["memhouse-no-such-program".into()];
        let chat = f.chat();
        assert!(chat.program().is_none());
        assert!(chat.chat("s", "u").await.unwrap_err().is::<ModelUnavailable>());
    }

    #[tokio::test]
    async fn a_call_that_hangs_is_stopped_with_everything_it_started() {
        let mut f = Fake::new("hang", "codex", "");
        // The launcher starts the real program and waits for it, as npm's do.
        let pid = f.dir.join("pid");
        std::fs::write(f.dir.join("fake.sh"), format!("sleep 60 & echo $! > {}; wait", pid.display())).unwrap();
        f.cfg.cli.timeout_secs = 1;
        let e = f.chat().chat("s", "u").await.unwrap_err();
        assert!(e.to_string().contains("no answer in 1 s"), "{e:#}");
        let pid = std::fs::read_to_string(pid).unwrap();
        let alive = || std::process::Command::new("ps").args(["-o", "stat=", "-p", pid.trim()]).output().is_ok_and(|o| !o.stdout.is_empty() && !o.stdout.starts_with(b"Z"));
        for _ in 0..50 {
            if !alive() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the program the launcher started is still running");
    }

    #[tokio::test]
    async fn the_hourly_cap_holds_the_queue_back() {
        let mut f = Fake::new("cap", "copilot", "echo '{\"facts\": []}'");
        f.cfg.cli.max_calls_per_hour = 2;
        let chat = f.chat();
        for _ in 0..2 {
            chat.chat("s", "u").await.unwrap();
        }
        assert!(chat.paused().is_some_and(|d| d > Duration::from_secs(3500)));
        assert!(chat.chat("s", "u").await.unwrap_err().is::<ModelUnavailable>());
    }

    #[tokio::test]
    async fn any_other_command_reads_stdin_and_answers_on_stdout() {
        let mut f = Fake::new("own", "command", "echo '{\"facts\": []}'");
        f.cfg.cli.command.push("--model={model}".into());
        f.cfg.model = "small-1".into();
        assert_eq!(f.chat().chat("RULES", "text").await.unwrap().0, "{\"facts\": []}");
        assert_eq!(f.saw("args"), "--model=small-1\n");
        assert_eq!(f.saw("stdin"), "RULES\n\ntext");
        f.cfg.cli.command.clear();
        assert!(CliChat::in_dir(&f.cfg, f.dir.clone()).is_err());
        // A provider's program with no model (the large tier has no default), or an option for one.
        f.cfg = LlmConfig { provider: "codex".into(), model: "".into(), ..Default::default() };
        assert!(CliChat::in_dir(&f.cfg, f.dir.clone()).is_err());
        f.cfg.model = "--dangerously-bypass-approvals-and-sandbox".into();
        assert!(CliChat::in_dir(&f.cfg, f.dir.clone()).is_err());
    }

    #[test]
    fn failures_are_told_apart() {
        for (message, kind) in [
            ("You've hit your session limit · resets 3pm", Failure::Limit),
            ("You've hit your usage limit. Upgrade to Pro", Failure::Limit),
            ("RESOURCE_EXHAUSTED: quota exceeded", Failure::Limit),
            ("Error: Not logged in. Run `codex login` or set CODEX_API_KEY.", Failure::SignIn),
            ("Invalid auth method selected.", Failure::SignIn),
            ("authentication required", Failure::SignIn),
            ("The 'gpt-6-luna' model is not supported when using Codex with a ChatGPT account.", Failure::Model),
            ("There's an issue with the selected model (x). It may not exist", Failure::Model),
            ("stream disconnected before completion", Failure::Other),
        ] {
            assert_eq!(failure(message), kind, "{message}");
        }
    }
}
