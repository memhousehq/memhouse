// SPDX-License-Identifier: Apache-2.0
//! Conversation hooks: what `memhouse hook prompt-sent` and `turn-ended` do, so that a coding
//! agent's conversations reach `ingest` (and from there background extraction) without the
//! agent having to call it.
//!
//! A harness tells a hook what the user typed when a prompt is sent, and what the agent
//! answered when the turn ends. The first is kept in a file of the user's alone until the
//! second arrives; then both go to `POST /v1/ingest` as one round. Only these two texts are
//! ever read from the hook's input: not the transcript file it names, no tool call, no tool
//! output and no file. The server redacts and gates them as any other ingest.
//!
//! What could not be delivered stays in the file and goes with the next turn, up to
//! [`MAX_WAITING`] messages; sending a round again is safe, `ingest` keeps one of each.
//!
//! Hook input formats (looked up on 24 December 2026), JSON on stdin with `session_id` and `cwd`:
//! - Claude Code (code.claude.com/docs/en/hooks): `UserPromptSubmit` with `prompt`, `Stop`
//!   with `last_assistant_message`.
//! - Codex (learn.chatgpt.com/docs/hooks): the same events and fields; the stdout of its
//!   `Stop` must be JSON.

use crate::hook::Transport;
use anyhow::Context;
use chrono::Utc;
use memhouse_core::types::{IngestRequest, Message};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The most messages kept for a server that does not answer; the oldest go first.
pub const MAX_WAITING: usize = 40;

/// The longest text kept of one message, in characters: the default of
/// `[governance] max_content_chars`, over which the server shortens a round anyway.
pub const MAX_MESSAGE_CHARS: usize = 20_000;

/// What a session left behind is deleted after this long.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// The file that holds a session's undelivered messages. The session's id is the harness's
/// text, so the name is its hash, never the id.
fn waiting_file(dir: &Path, session: &str) -> PathBuf {
    dir.join(format!("{}.json", &memhouse_core::engine::content_hash(session)[..32]))
}

fn text<'a>(input: &'a Value, field: &str) -> Option<&'a str> {
    input[field].as_str().filter(|s| !s.trim().is_empty())
}

fn session(input: &Value) -> anyhow::Result<&str> {
    text(input, "session_id").context("the hook's input has no session_id")
}

fn message(role: &str, content: &str) -> Message {
    Message { role: role.into(), content: content.chars().take(MAX_MESSAGE_CHARS).collect(), timestamp: Some(Utc::now()), id: None }
}

fn read(file: &Path) -> anyhow::Result<Vec<Message>> {
    match std::fs::read(file) {
        // A file that is not ours to read any more (cut short, another version) is started again.
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Write the waiting messages, whole or not at all, readable by the user alone.
fn write(file: &Path, messages: &[Message]) -> anyhow::Result<()> {
    use std::io::Write;
    let dir = file.parent().context("no directory")?;
    std::fs::create_dir_all(dir)?;
    let part = file.with_extension(format!("{}.part", std::process::id()));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        open.mode(0o600);
    }
    let latest = &messages[messages.len().saturating_sub(MAX_WAITING)..];
    open.open(&part).and_then(|mut f| f.write_all(&serde_json::to_vec(latest)?)).with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, file).with_context(|| format!("writing {}", file.display()))
}

/// Delete what sessions that ended without delivering left behind.
fn tidy(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > KEEP);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The user sent a prompt: keep its text until the turn ends. Nothing is sent.
pub fn prompt_sent(dir: &Path, input: &Value) -> anyhow::Result<()> {
    tidy(dir);
    let Some(prompt) = text(input, "prompt") else { return Ok(()) };
    let file = waiting_file(dir, session(input)?);
    let mut waiting = read(&file)?;
    waiting.push(message("user", prompt));
    write(&file, &waiting)
}

/// The turn ended: send what the user wrote and what the agent answered. A turn whose prompt
/// was not seen (the hooks were installed in the middle of it, or a stop hook made the agent
/// go on after its answer was sent) has nothing to send.
///
/// `wait` is for an API that runs in this process, which ends with the hook: the answer comes
/// once the round is stored, where work still under way would be cut off and left to another
/// process. A server is not waited for; it goes on by itself.
pub async fn turn_ended(api: &dyn Transport, dir: &Path, input: &Value, subject: &str, source: &str, wait: bool) -> anyhow::Result<()> {
    let session = session(input)?;
    let file = waiting_file(dir, session);
    let mut waiting = read(&file)?;
    if waiting.is_empty() {
        return Ok(());
    }
    if let Some(answer) = text(input, "last_assistant_message") {
        waiting.push(message("assistant", answer));
        // Kept first: a server that does not answer gets the whole turn next time.
        write(&file, &waiting)?;
    }
    let request = IngestRequest { subject: Some(subject.into()), session_id: Some(session.into()), messages: waiting, source: Some(source.into()), wait, ..Default::default() };
    let (status, answer) = api.post("/v1/ingest", &serde_json::to_value(&request)?).await?;
    // Sent, or refused for what it says (which another try does not change).
    let done = matches!(status, 200 | 400 | 413 | 422);
    if done {
        std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
    }
    anyhow::ensure!(
        status == 200,
        "MemHouse answered {status}: {}; the conversation was {}",
        answer["error"].as_str().unwrap_or("no message"),
        if done { "not stored" } else { "kept for the next turn" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// Answers with the next status of a list, and keeps what it was sent.
    struct Api(Mutex<Vec<u16>>, Mutex<Vec<Value>>);

    impl Api {
        fn new(answers: &[u16]) -> Api {
            Api(Mutex::new(answers.iter().rev().copied().collect()), Default::default())
        }
        fn sent(&self, i: usize) -> Vec<(String, String)> {
            let of = |m: &Value, k: &str| m[k].as_str().unwrap().to_string();
            self.1.lock().unwrap()[i]["messages"].as_array().unwrap().iter().map(|m| (of(m, "role"), of(m, "content"))).collect()
        }
    }

    #[async_trait::async_trait]
    impl Transport for Api {
        async fn post(&self, path: &str, body: &Value) -> anyhow::Result<(u16, Value)> {
            assert_eq!(path, "/v1/ingest");
            self.1.lock().unwrap().push(body.clone());
            Ok((self.0.lock().unwrap().pop().expect("an answer"), json!({"error": "no"})))
        }
    }

    fn prompt(session: &str, text: &str) -> Value {
        json!({"session_id": session, "cwd": "/repo", "hook_event_name": "UserPromptSubmit", "transcript_path": "/secret/transcript.jsonl", "prompt": text})
    }
    fn stop(session: &str, text: &str) -> Value {
        json!({"session_id": session, "cwd": "/repo", "hook_event_name": "Stop", "transcript_path": "/secret/transcript.jsonl", "stop_hook_active": false, "last_assistant_message": text})
    }
    fn files(dir: &Path) -> usize {
        std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
    }

    #[tokio::test]
    async fn a_turn_is_sent_once_with_the_two_texts_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("turns");
        let api = Api::new(&[200]);
        prompt_sent(&dir, &prompt("../../s", "Use pnpm here, never npm.")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let kept = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
            assert_eq!(kept.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        turn_ended(&api, &dir, &stop("../../s", "Done: pnpm it is."), "repo:shop", "claude-code", false).await.unwrap();
        assert_eq!(api.sent(0), vec![("user".into(), "Use pnpm here, never npm.".into()), ("assistant".into(), "Done: pnpm it is.".into())]);
        let body = api.1.lock().unwrap()[0].clone();
        assert_eq!((body["subject"].as_str(), body["session_id"].as_str(), body["source"].as_str()), (Some("repo:shop"), Some("../../s"), Some("claude-code")));
        assert!(!body.to_string().contains("transcript"), "{body}");
        assert_eq!(files(&dir), 0, "nothing stays behind");
        // The harness goes on after a stop hook of the user's: no prompt, nothing to send.
        turn_ended(&api, &dir, &stop("../../s", "And tidied."), "repo:shop", "claude-code", false).await.unwrap();
        assert_eq!(api.1.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_undelivered_turn_goes_with_the_next_one() {
        let tmp = tempfile::tempdir().unwrap();
        let api = Api::new(&[503, 200, 400]);
        prompt_sent(tmp.path(), &prompt("s", "one")).unwrap();
        // Another session's messages never mix in.
        prompt_sent(tmp.path(), &prompt("other", "elsewhere")).unwrap();
        let e = turn_ended(&api, tmp.path(), &stop("s", "first"), "repo:shop", "codex", false).await.unwrap_err().to_string();
        assert!(e.contains("503") && e.contains("kept for the next turn"), "{e}");
        prompt_sent(tmp.path(), &prompt("s", "two")).unwrap();
        turn_ended(&api, tmp.path(), &stop("s", "second"), "repo:shop", "codex", false).await.unwrap();
        assert_eq!(api.sent(1).into_iter().map(|m| m.1).collect::<Vec<_>>(), ["one", "first", "two", "second"]);
        assert_eq!(files(tmp.path()), 1, "only the other session waits");
        // What the server refuses for its content is not tried again.
        let e = turn_ended(&api, tmp.path(), &stop("other", "x"), "repo:shop", "codex", false).await.unwrap_err().to_string();
        assert!(e.contains("not stored") && files(tmp.path()) == 0, "{e}");
    }

    #[test]
    fn what_waits_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..MAX_WAITING + 5 {
            prompt_sent(tmp.path(), &prompt("s", &format!("{i} {}", "é".repeat(MAX_MESSAGE_CHARS)))).unwrap();
        }
        let kept = read(&waiting_file(tmp.path(), "s")).unwrap();
        assert_eq!((kept.len(), kept[0].content.starts_with("5 "), kept[0].content.chars().count()), (MAX_WAITING, true, MAX_MESSAGE_CHARS));
        prompt_sent(tmp.path(), &prompt("empty", "  \n")).unwrap();
        assert_eq!(files(tmp.path()), 1);
        assert!(prompt_sent(tmp.path(), &json!({"prompt": "no session"})).is_err());
    }
}
