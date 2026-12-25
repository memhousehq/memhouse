// SPDX-License-Identifier: Apache-2.0
//! `memhouse connect <agent>`: write the agent's MCP configuration in one command (TR-TPL-04),
//! then verify that the configured command answers a real recall over MCP.

use anyhow::Context;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Agent {
    pub name: &'static str,
    pub title: &'static str,
}

pub const AGENTS: &[Agent] = &[
    Agent { name: "claude-code", title: "Claude Code" },
    Agent { name: "claude-desktop", title: "Claude Desktop" },
    Agent { name: "cursor", title: "Cursor" },
    Agent { name: "vscode", title: "VS Code (GitHub Copilot agent mode)" },
    Agent { name: "windsurf", title: "Windsurf" },
    Agent { name: "codex", title: "OpenAI Codex CLI" },
    Agent { name: "gemini", title: "Gemini CLI" },
    Agent { name: "zed", title: "Zed" },
    Agent { name: "goose", title: "Goose" },
    Agent { name: "http", title: "Any MCP client over HTTP (OpenAI Agents SDK, LangGraph, n8n...)" },
];

/// Where a connection is written, and so which sessions of the agent have it.
pub enum Place {
    /// The user's own configuration: every project.
    User,
    /// The project's configuration in the current directory. It holds the agent's key.
    Project,
    /// The repository at this root, for this user alone: files git is told to leave out.
    Local(PathBuf),
}

impl Place {
    /// `file` in the project's directory, or `user` in the user's.
    fn file(&self, file: &str, user: PathBuf) -> PathBuf {
        match self {
            Place::User => user,
            Place::Project => PathBuf::from(file),
            Place::Local(root) => root.join(file),
        }
    }
    /// The root of the one repository this connection is for.
    pub fn local(&self) -> Option<&Path> {
        match self {
            Place::Local(root) => Some(root),
            _ => None,
        }
    }
}

/// The file in the repository that a `--local` connection of this agent writes; `None` when it
/// writes none there (Claude Code keeps its own list per project). An error for an agent that
/// has no configuration per project: its connection would be for the whole machine.
pub fn local_file(agent: &str) -> anyhow::Result<Option<&'static str>> {
    Ok(Some(match agent {
        "claude-code" => return Ok(None),
        "codex" => ".codex/config.toml",
        "cursor" => ".cursor/mcp.json",
        "vscode" => ".vscode/mcp.json",
        "gemini" => ".gemini/settings.json",
        other => anyhow::bail!("{other} has no configuration for one repository; --local works with claude-code, codex, cursor, vscode and gemini"),
    }))
}

/// Keep a file that holds this machine's paths or a key out of the repository's commits, and the
/// copy of its earlier content that is left beside it: both are named in the repository's own
/// exclude file (`.git/info/exclude`), which is never committed. Refused, before anything is
/// written: one that git tracks, that git would still offer to commit, or that is a symbolic
/// link, behind which there may be a file git tracks.
pub fn keep_out_of_git(root: &Path, file: &str) -> anyhow::Result<()> {
    let git = |args: &[&str]| crate::hook::git_at(root).args(args).output().context("--local needs git, to keep the agent's key out of the repository");
    let backup = backup_of(Path::new(file)).display().to_string();
    let both = [file, backup.as_str()];
    for f in both {
        anyhow::ensure!(
            !std::fs::symlink_metadata(root.join(f)).is_ok_and(|m| m.file_type().is_symlink()),
            "{f} is a symbolic link: --local does not write a key through it. Replace it with a file, or connect without --local"
        );
        anyhow::ensure!(
            !git(&["ls-files", "--error-unmatch", "--", f])?.status.success(),
            "{f} is committed in this repository, and a key must not be: connect without --local, or stop tracking it (git rm --cached {f})"
        );
    }
    // `check-ignore` answers 0 when any path it is given is ignored, so each is asked alone.
    let ignored = |f: &str| anyhow::Ok(git(&["check-ignore", "-q", "--", f])?.status.success());
    if ignored(file)? && ignored(&backup)? {
        return Ok(());
    }
    let asked = git(&["rev-parse", "--git-path", "info/exclude"])?;
    anyhow::ensure!(asked.status.success(), "git does not know the repository at {}: {}", root.display(), String::from_utf8_lossy(&asked.stderr).trim());
    let exclude = root.join(String::from_utf8_lossy(&asked.stdout).trim());
    let last_line_open = std::fs::read(&exclude).is_ok_and(|t| t.last().is_some_and(|b| *b != b'\n'));
    let lines = format!("{}# memhouse connect --local\n/{file}\n/{backup}\n", if last_line_open { "\n" } else { "" });
    if let Some(dir) = exclude.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Added at the end in one write, never written anew from what was read: another connect
    // that runs at the same time keeps its lines.
    let mut open = std::fs::OpenOptions::new();
    open.append(true).create(true).open(&exclude).and_then(|mut f| f.write_all(lines.as_bytes())).with_context(|| format!("writing {}", exclude.display()))?;
    for f in both {
        // A `!` rule of the repository's .gitignore wins over the exclude file.
        anyhow::ensure!(ignored(f)?, "git still does not ignore {f} (see `git check-ignore -v {f}`); nothing was connected");
    }
    Ok(())
}

/// Wait for another `memhouse connect` of this installation to end. Until the file returned here
/// is dropped, no other one starts.
// `File::lock` is in Rust 1.89, and the workspace needs 1.94; clippy.toml names an older level.
#[allow(clippy::incompatible_msrv)]
pub fn one_at_a_time() -> anyhow::Result<std::fs::File> {
    let dir = memhouse_core::config::home_dir();
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("connect.lock");
    let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(&file).with_context(|| format!("opening {}", file.display()))?;
    lock.lock().with_context(|| format!("locking {}", file.display()))?;
    Ok(lock)
}

/// The copy of a configuration's earlier content, left beside it.
fn backup_of(file: &Path) -> PathBuf {
    file.with_extension(format!("{}.memhouse.bak", file.extension().and_then(|e| e.to_str()).unwrap_or("json")))
}

/// Write a configuration that holds a key, with a copy of the earlier content beside it. All
/// of it is the user's alone, also when the file was there with wider permissions. When it
/// cannot be written the earlier content is put back: an error means that no new key is in it.
fn write_config(file: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let earlier = if file.exists() { Some(std::fs::read(file)?) } else { None };
    if earlier.is_some() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // First, because the copy takes the file's permissions.
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("making {} readable by you alone, for the key it gets", file.display()))?;
        }
        std::fs::copy(file, backup_of(file))?;
    }
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let written = open.open(file).and_then(|mut f| f.write_all(text.as_bytes()));
    if written.is_err() {
        let _ = match earlier {
            Some(text) => std::fs::write(file, text),
            None => std::fs::remove_file(file),
        };
    }
    written.with_context(|| format!("writing {}", file.display()))
}

pub struct Launch {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Launch {
    fn env_json(&self) -> Value {
        Value::Object(self.env.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect())
    }
    fn std_entry(&self) -> Value {
        let mut v = json!({ "command": self.command, "args": self.args });
        if !self.env.is_empty() {
            v["env"] = self.env_json();
        }
        v
    }
}

fn home() -> PathBuf {
    memhouse_core::config::user_home().unwrap_or_else(|| PathBuf::from("."))
}

fn claude_desktop_path() -> PathBuf {
    if cfg!(target_os = "macos") {
        home().join("Library/Application Support/Claude/claude_desktop_config.json")
    } else if cfg!(target_os = "windows") {
        memhouse_core::config::user_config_dir().unwrap_or_else(home).join("Claude/claude_desktop_config.json")
    } else {
        memhouse_core::config::user_config_dir().unwrap_or_else(|| home().join(".config")).join("Claude/claude_desktop_config.json")
    }
}

/// Merge `entry` at `path_keys` into a JSON config file, keeping a backup. Refuses to touch
/// files it can't parse (e.g. JSON with comments) and prints the snippet instead.
fn merge_json(file: &Path, path_keys: &[&str], entry: Value) -> anyhow::Result<bool> {
    let mut root: Value = if file.exists() {
        let text = std::fs::read_to_string(file)?;
        if text.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("! {} is not plain JSON ({e}); not modifying it. Add this yourself:", file.display());
                    let mut snippet = entry;
                    for k in path_keys.iter().rev() {
                        snippet = json!({ *k: snippet });
                    }
                    println!("{}", serde_json::to_string_pretty(&snippet)?);
                    return Ok(false);
                }
            }
        }
    } else {
        json!({})
    };
    {
        let mut cur = &mut root;
        for (i, k) in path_keys.iter().enumerate() {
            if !cur.is_object() {
                anyhow::bail!("{}: expected an object at {}", file.display(), path_keys[..i].join("."));
            }
            let last = i == path_keys.len() - 1;
            let obj = cur.as_object_mut().unwrap();
            if last {
                obj.insert(k.to_string(), entry.clone());
                break;
            }
            cur = obj.entry(k.to_string()).or_insert_with(|| json!({}));
        }
    }
    write_config(file, &(serde_json::to_string_pretty(&root)? + "\n"))?;
    Ok(true)
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

/// Codex's entry for the MCP server, as it goes under `[mcp_servers.memhouse]`.
fn codex_entry(launch: &Launch) -> toml::Table {
    let mut entry = toml::Table::new();
    entry.insert("command".into(), toml::Value::String(launch.command.clone()));
    entry.insert("args".into(), toml::Value::Array(launch.args.iter().cloned().map(toml::Value::String).collect()));
    if !launch.env.is_empty() {
        entry.insert("env".into(), toml::Value::Table(launch.env.iter().map(|(k, v)| (k.clone(), toml::Value::String(v.clone()))).collect()));
    }
    entry
}

/// What `--print` shows for Codex: the same entry the command writes, environment included.
fn codex_snippet(launch: &Launch) -> anyhow::Result<String> {
    let servers = toml::Table::from_iter([("memhouse".to_string(), toml::Value::Table(codex_entry(launch)))]);
    Ok(toml::to_string_pretty(&toml::Table::from_iter([("mcp_servers".to_string(), toml::Value::Table(servers))]))?)
}

/// What is printed for Goose; its stdio extensions take their environment as `envs`.
fn goose_snippet(launch: &Launch) -> String {
    let args = launch.args.iter().map(|a| toml_str(a)).collect::<Vec<_>>().join(", ");
    let mut s = format!("extensions:\n  memhouse:\n    type: stdio\n    enabled: true\n    cmd: {}\n    args: [{args}]\n    timeout: 300", toml_str(&launch.command));
    if !launch.env.is_empty() {
        s.push_str("\n    envs:");
        for (k, v) in &launch.env {
            s.push_str(&format!("\n      {k}: {}", toml_str(v)));
        }
    }
    s
}

fn write_codex(file: &Path, launch: &Launch) -> anyhow::Result<()> {
    let existing = std::fs::read_to_string(file).unwrap_or_default();
    let mut doc: toml::Table = if existing.trim().is_empty() { toml::Table::new() } else { existing.parse().with_context(|| format!("parsing {}", file.display()))? };
    let servers = doc.entry("mcp_servers").or_insert_with(|| toml::Value::Table(Default::default()));
    servers.as_table_mut().context("mcp_servers is not a table")?.insert("memhouse".into(), toml::Value::Table(codex_entry(launch)));
    write_config(file, &toml::to_string_pretty(&doc)?)
}

pub struct ConnectOpts {
    pub agent: String,
    pub launch: Launch,
    pub print_only: bool,
    pub place: Place,
    pub http_url: String,
    pub api_key: Option<String>,
}

/// Write the agent's configuration, or print it. Whether it was written is returned: a printed
/// one, also in place of a file that could not be merged, is the user's to install.
pub fn connect(o: &ConnectOpts) -> anyhow::Result<bool> {
    let l = &o.launch;
    let print = |what: &str, v: Value| -> anyhow::Result<bool> {
        println!("{what}:\n{}", serde_json::to_string_pretty(&v)?);
        Ok(false)
    };
    match o.agent.as_str() {
        "claude-code" => {
            let scope = match o.place {
                Place::User => "user",
                Place::Project => "project",
                Place::Local(_) => "local",
            };
            // Claude Code keeps a local server under the project it is run in.
            let claude = || {
                let mut c = Command::new("claude");
                if let Some(root) = o.place.local() {
                    c.current_dir(root);
                }
                c
            };
            let mut args = vec!["mcp".to_string(), "add".into(), "--scope".into(), scope.into()];
            for (k, v) in &l.env {
                args.push("-e".into());
                args.push(format!("{k}={v}"));
            }
            args.push("memhouse".into());
            args.push("--".into());
            args.push(l.command.clone());
            args.extend(l.args.iter().cloned());
            if o.print_only || which("claude").is_none() {
                if which("claude").is_none() && !o.print_only {
                    eprintln!("`claude` CLI not found on PATH; run this once it is installed:");
                }
                println!("claude {}", args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "));
                if matches!(o.place, Place::Project) {
                    print("or add to .mcp.json", json!({"mcpServers": {"memhouse": l.std_entry()}}))?;
                }
                return Ok(false);
            }
            let _ = claude().args(["mcp", "remove", "--scope", scope, "memhouse"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            let st = claude().args(&args).status().context("running `claude mcp add`")?;
            if !st.success() {
                anyhow::bail!("`claude mcp add` failed");
            }
            println!("✓ Claude Code: memhouse added ({scope} scope)");
        }
        "claude-desktop" => {
            let f = claude_desktop_path();
            if o.print_only {
                return print(&f.display().to_string(), json!({"mcpServers": {"memhouse": l.std_entry()}}));
            }
            if merge_json(&f, &["mcpServers", "memhouse"], l.std_entry())? {
                println!("✓ Claude Desktop: wrote {} (restart Claude Desktop to load it)", f.display());
            } else {
                return Ok(false);
            }
        }
        "cursor" => {
            let f = o.place.file(".cursor/mcp.json", home().join(".cursor/mcp.json"));
            if o.print_only {
                return print(&f.display().to_string(), json!({"mcpServers": {"memhouse": l.std_entry()}}));
            }
            if merge_json(&f, &["mcpServers", "memhouse"], l.std_entry())? {
                println!("✓ Cursor: wrote {}", f.display());
            } else {
                return Ok(false);
            }
        }
        "windsurf" => {
            let f = home().join(".codeium/windsurf/mcp_config.json");
            if o.print_only {
                return print(&f.display().to_string(), json!({"mcpServers": {"memhouse": l.std_entry()}}));
            }
            if merge_json(&f, &["mcpServers", "memhouse"], l.std_entry())? {
                println!("✓ Windsurf: wrote {}", f.display());
            } else {
                return Ok(false);
            }
        }
        "vscode" => {
            let f = o.place.file(".vscode/mcp.json", PathBuf::from(".vscode/mcp.json"));
            let mut e = l.std_entry();
            e["type"] = json!("stdio");
            if o.print_only {
                return print(&f.display().to_string(), json!({"servers": {"memhouse": e}}));
            }
            if merge_json(&f, &["servers", "memhouse"], e)? {
                println!("✓ VS Code: wrote {} in this workspace", f.display());
            } else {
                return Ok(false);
            }
        }
        "gemini" => {
            let f = o.place.file(".gemini/settings.json", home().join(".gemini/settings.json"));
            if o.print_only {
                return print(&f.display().to_string(), json!({"mcpServers": {"memhouse": l.std_entry()}}));
            }
            if merge_json(&f, &["mcpServers", "memhouse"], l.std_entry())? {
                println!("✓ Gemini CLI: wrote {}", f.display());
            } else {
                return Ok(false);
            }
        }
        "codex" => {
            let f = o.place.file(".codex/config.toml", home().join(".codex/config.toml"));
            if o.print_only {
                println!("{}:\n{}", f.display(), codex_snippet(l)?);
                return Ok(false);
            }
            write_codex(&f, l)?;
            println!("✓ Codex: wrote {}", f.display());
            if !matches!(o.place, Place::User) {
                println!("  Codex reads it once you trust this folder in Codex");
            }
        }
        "zed" => {
            print("Add to ~/.config/zed/settings.json", json!({"context_servers": {"memhouse": {"command": l.command, "args": l.args, "env": l.env_json()}}}))?;
            return Ok(false);
        }
        "goose" => {
            println!("Add to ~/.config/goose/config.yaml:\n{}", goose_snippet(l));
            return Ok(false);
        }
        "http" => {
            let key = o.api_key.clone().unwrap_or_else(|| "<api key from `memhouse key`>".into());
            println!("Start the server with `memhouse serve`, then point any MCP client at:\n");
            println!("  URL:     {}/mcp", o.http_url);
            println!("  Header:  Authorization: Bearer {key}\n");
            print(
                "Example (mcp.json style)",
                json!({"mcpServers": {"memhouse": {"type": "http", "url": format!("{}/mcp", o.http_url), "headers": {"Authorization": format!("Bearer {key}")}}}}),
            )?;
            println!("\nREST: POST {}/v1/recall  {{\"subject\":\"user:alice\",\"query\":\"...\"}}", o.http_url);
            return Ok(false);
        }
        other => anyhow::bail!("unknown agent '{other}'. Supported: {}", AGENTS.iter().map(|a| a.name).collect::<Vec<_>>().join(", ")),
    }
    Ok(true)
}

pub fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|p| p.join(bin)).find(|p| p.is_file())
}

fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Launch the configured MCP command exactly as an agent would and run a real recall through it.
pub fn verify(launch: &Launch) -> anyhow::Result<String> {
    let mut child = Command::new(&launch.command)
        .args(&launch.args)
        .envs(launch.env.iter().cloned())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("starting {}", launch.command))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let msgs = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"memhouse-verify","version":"1"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"recall","arguments":{"query":"memhouse connection check","k":1}}}),
    ];
    for m in &msgs {
        writeln!(stdin, "{m}")?;
    }
    stdin.flush()?;
    let mut tools = 0;
    let mut recall_ok = false;
    let mut line = String::new();
    for _ in 0..3 {
        line.clear();
        if out.read_line(&mut line)? == 0 {
            break;
        }
        let v: Value = serde_json::from_str(&line).context("MCP server wrote a non-JSON line to stdout")?;
        match v["id"].as_i64() {
            Some(2) => tools = v["result"]["tools"].as_array().map(|a| a.len()).unwrap_or(0),
            Some(3) => {
                if v["result"]["isError"].as_bool() == Some(true) {
                    let msg = v["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
                    drop(stdin);
                    let _ = child.kill();
                    anyhow::bail!("recall over MCP failed: {msg}");
                }
                recall_ok = v["result"].is_object();
            }
            _ => {}
        }
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    if tools == 0 || !recall_ok {
        anyhow::bail!("MCP handshake incomplete (tools: {tools}, recall: {recall_ok})");
    }
    Ok(format!("{tools} tools, recall OK"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch() -> Launch {
        Launch {
            command: "/opt/my tools/memhouse".into(),
            args: vec!["mcp".into(), "--subject".into(), "repo:shop".into()],
            env: vec![("MEMHOUSE_CONFIG".into(), "/home/ada/.memhouse/config.toml".into()), ("MEMHOUSE_MCP_KEY".into(), "mh_example".into())],
        }
    }

    /// Without its environment the server has neither a configuration nor a key.
    #[test]
    fn a_printed_snippet_is_what_the_command_writes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".codex/config.toml");
        write_codex(&file, &launch()).unwrap();
        let written: toml::Table = std::fs::read_to_string(&file).unwrap().parse().unwrap();
        let printed: toml::Table = codex_snippet(&launch()).unwrap().parse().unwrap();
        assert_eq!(written, printed);
        assert_eq!(printed["mcp_servers"]["memhouse"]["env"]["MEMHOUSE_MCP_KEY"].as_str(), Some("mh_example"));
        let goose = goose_snippet(&launch());
        assert!(goose.contains("\n    envs:\n") && goose.contains("\n      MEMHOUSE_MCP_KEY: \"mh_example\"") && goose.contains("cmd: \"/opt/my tools/memhouse\""), "{goose}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |f: &Path| std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            // Also a file that others could read before it got the key, and the copy of it.
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            write_codex(&file, &launch()).unwrap();
            assert_eq!((mode(&file), mode(&backup_of(&file))), (0o600, 0o600));
        }
    }

    #[test]
    fn a_local_file_is_kept_out_of_commits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| crate::hook::git_at(root).args(args).output();
        if !git(&["init", "-q"]).is_ok_and(|o| o.status.success()) {
            return; // no git on this machine
        }
        let file = local_file("codex").unwrap().unwrap();
        // What is in the exclude file stays, also without a line end.
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join(".git/info/exclude"), "/notes").unwrap();
        for _ in 0..2 {
            keep_out_of_git(root, file).unwrap();
        }
        let exclude = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        assert!(exclude.starts_with("/notes\n# memhouse"), "{exclude}");
        assert_eq!(exclude.matches("/.codex/config.toml\n").count(), 1, "{exclude}");
        write_codex(&root.join(file), &launch()).unwrap();
        write_codex(&root.join(file), &launch()).unwrap();
        assert!(root.join(".codex/config.toml.memhouse.bak").exists());
        assert_eq!(String::from_utf8_lossy(&git(&["status", "--porcelain"]).unwrap().stdout), "");
        // A file the repository already tracks is never given a key.
        std::fs::create_dir_all(root.join(".cursor")).unwrap();
        std::fs::write(root.join(".cursor/mcp.json"), "{}").unwrap();
        assert!(git(&["add", ".cursor/mcp.json"]).unwrap().status.success());
        assert!(keep_out_of_git(root, ".cursor/mcp.json").unwrap_err().to_string().contains("is committed"));
        // Neither is its backup, tracked or un-ignored by the repository, which would get the earlier key.
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(root.join(".vscode/mcp.json.memhouse.bak"), "{}").unwrap();
        assert!(git(&["add", ".vscode/mcp.json.memhouse.bak"]).unwrap().status.success());
        assert!(keep_out_of_git(root, ".vscode/mcp.json").unwrap_err().to_string().contains("mcp.json.memhouse.bak is committed"));
        std::fs::write(root.join(".gitignore"), "!/.gemini/settings.json.memhouse.bak\n").unwrap();
        assert!(keep_out_of_git(root, ".gemini/settings.json").unwrap_err().to_string().contains("does not ignore .gemini/settings.json.memhouse.bak"));
        #[cfg(unix)]
        {
            std::fs::remove_file(root.join(file)).unwrap();
            std::os::unix::fs::symlink(root.join(".cursor/mcp.json"), root.join(file)).unwrap();
            assert!(keep_out_of_git(root, file).unwrap_err().to_string().contains("symbolic link"));
        }
        assert!(local_file("claude-code").unwrap().is_none() && local_file("windsurf").is_err());
    }
}
