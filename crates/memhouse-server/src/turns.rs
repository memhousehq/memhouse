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
//! The answer is kept in the file too before anything else is tried. What could not be
//! delivered stays there, one entry per turn, and is sent unchanged after the next turn, up to
//! [`MAX_TURNS`]. Sending a turn again is safe: `ingest` keeps one round of the same words per
//! session. The file belongs to one subject and installation, and each turn in it to the
//! database it was said to ([`Spool`]): what was kept for one never goes to another.
//!
//! Hook input formats (looked up on 24 December 2026), JSON on stdin with `session_id` and `cwd`:
//! - Claude Code (code.claude.com/docs/en/hooks): `UserPromptSubmit` with `prompt`, `Stop`
//!   with `last_assistant_message`.
//! - Codex (learn.chatgpt.com/docs/hooks): the same events and fields; the stdout of its
//!   `Stop` must be JSON.

use crate::hook::Transport;
use anyhow::Context;
use chrono::Utc;
use memhouse_core::types::{IngestRequest, IngestResult, Message};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The most turns kept for a server that does not answer; the oldest go first.
pub const MAX_TURNS: usize = 20;

/// The most prompts of one turn: those of turns the user interrupted go with the next one that
/// ends. With [`MAX_MESSAGE_CHARS`] a turn stays under the 2 MB the server reads of a request.
pub const MAX_PROMPTS: usize = 10;

/// The longest text kept of one message, in characters: the default of
/// `[governance] max_content_chars`, over which the server shortens a round anyway.
pub const MAX_MESSAGE_CHARS: usize = 20_000;

/// What a session left behind is deleted after this long.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// The name of the lock file in a spool's directory.
const LOCK: &str = ".lock";

/// One turn of a session: what the user typed and, once it has ended, the agent's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Turn {
    /// [`Spool::store`] when the prompt was sent.
    store: String,
    prompts: Vec<Message>,
    answer: Option<Message>,
    /// Nothing is added to a turn that has ended, so that sending it again sends the same words.
    ended: bool,
}

/// Where one connection keeps what it has not delivered, and where that goes.
pub struct Spool {
    /// The directory, of the user's alone.
    pub dir: PathBuf,
    /// Whose memory the conversations are.
    pub subject: String,
    /// The installation or server they are for: the configuration's path or the server's URL.
    pub destination: String,
    /// The database behind it, without its credentials. A configuration can be pointed at
    /// another one, and a turn said to the first is not sent there. Not needed by
    /// [`turn_ended`], so that an answer is kept also when the configuration cannot be read.
    pub store: String,
}

impl Spool {
    /// The file of a session's undelivered turns. Its name is a hash of the session, the subject
    /// and the destination: text collected for one is never sent to another, and the session's id,
    /// which is the harness's text, is not used as a path.
    fn file(&self, input: &Value) -> anyhow::Result<PathBuf> {
        let of = format!("{}\u{1f}{}\u{1f}{}", self.destination, self.subject, session(input)?);
        Ok(self.dir.join(format!("{}.json", &memhouse_core::engine::content_hash(&of)[..32])))
    }
}

/// The lock of a spool's directory: hooks of one session can overlap (a prompt is sent while
/// the turn before is still being delivered), and each reads the file and writes it again. Held
/// for that only, never while a server is waited for; it ends with the returned file.
// `File::lock` is in Rust 1.89, and the workspace needs 1.94; clippy.toml names an older level.
#[allow(clippy::incompatible_msrv)]
fn locked(dir: &Path) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let file = dir.join(LOCK);
    let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(&file).with_context(|| format!("opening {}", file.display()))?;
    lock.lock().with_context(|| format!("locking {}", file.display()))?;
    Ok(lock)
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

fn read(file: &Path) -> anyhow::Result<Vec<Turn>> {
    match std::fs::read(file) {
        // A file that is not ours to read any more (cut short, another version) is started again.
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Write the waiting turns, whole or not at all, readable by the user alone; with none left
/// the file goes.
fn write(file: &Path, turns: &[Turn]) -> anyhow::Result<()> {
    use std::io::Write;
    if turns.is_empty() {
        return std::fs::remove_file(file).with_context(|| format!("removing {}", file.display()));
    }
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
    let latest = &turns[turns.len().saturating_sub(MAX_TURNS)..];
    open.open(&part).and_then(|mut f| f.write_all(&serde_json::to_vec(latest)?)).with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, file).with_context(|| format!("writing {}", file.display()))
}

/// Delete what sessions that ended without delivering left behind.
fn tidy(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.file_name() != LOCK) {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > KEEP);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The user sent a prompt: keep its text until the turn ends. Nothing is sent.
pub fn prompt_sent(spool: &Spool, input: &Value) -> anyhow::Result<()> {
    let Some(prompt) = text(input, "prompt") else { return Ok(()) };
    let file = spool.file(input)?;
    let _lock = locked(&spool.dir)?;
    tidy(&spool.dir);
    let mut turns = read(&file)?;
    let prompt = message("user", prompt);
    if let Some(other) = turns.last_mut().filter(|t| !t.ended && t.store != spool.store) {
        other.ended = true;
    }
    match turns.last_mut().filter(|t| !t.ended) {
        // The turn before was interrupted: it has no end of its own.
        Some(open) => {
            open.prompts.push(prompt);
            let over = open.prompts.len().saturating_sub(MAX_PROMPTS);
            open.prompts.drain(..over);
        }
        None => turns.push(Turn { store: spool.store.clone(), prompts: vec![prompt], answer: None, ended: false }),
    }
    write(&file, &turns)
}

/// The turn ended: keep the agent's answer with it. This comes before a server or an
/// installation is opened, which can fail. Whether anything waits to be sent is returned.
///
/// A stop with no prompt since the last one (the hooks were installed in the middle of the
/// turn, or a stop hook of the user's made the agent go on) adds nothing.
pub fn turn_ended(spool: &Spool, input: &Value) -> anyhow::Result<bool> {
    let file = spool.file(input)?;
    let _lock = locked(&spool.dir)?;
    let mut turns = read(&file)?;
    if let Some(open) = turns.last_mut().filter(|t| !t.ended) {
        open.answer = text(input, "last_assistant_message").map(|a| message("assistant", a));
        open.ended = true;
        write(&file, &turns)?;
    }
    Ok(!turns.is_empty())
}

/// Send the session's turns that wait, oldest first, each as a request of its own. A turn
/// leaves the file when it was answered for: accepted, or refused for what it says, which
/// another try does not change. The first one that gets no such answer ends the attempt.
///
/// `wait` is for an API that runs in this process, which ends with the hook: the answer comes
/// once the round is stored, where work still under way would be cut off. A round that is still
/// queued when the server's own wait ends is accepted all the same: the queue is durable, and
/// another process stores it. A server is not waited for.
pub async fn deliver(api: &dyn Transport, spool: &Spool, input: &Value, source: &str, wait: bool) -> anyhow::Result<()> {
    let file = spool.file(input)?;
    let waiting = || -> anyhow::Result<Vec<Turn>> {
        let _lock = locked(&spool.dir)?;
        read(&file)
    };
    let mut refused: Vec<String> = vec![];
    while let Some(turn) = waiting()?.into_iter().find(|t| t.ended && t.store == spool.store) {
        let sent = turn.clone();
        let request = IngestRequest {
            subject: Some(spool.subject.clone()),
            session_id: Some(session(input)?.into()),
            messages: turn.prompts.into_iter().chain(turn.answer).collect(),
            source: Some(source.into()),
            wait,
            ..Default::default()
        };
        // What was refused before it is said also when this one does not get through.
        let before = |e: anyhow::Error| if refused.is_empty() { e } else { anyhow::anyhow!("{e:#}; not stored: {}", refused.join("; ")) };
        let (status, answer) = api.post("/v1/ingest", &serde_json::to_value(&request)?).await.map_err(before)?;
        let why = answer["error"].as_str().unwrap_or("no message");
        match status {
            200 => {
                // An answer that was cut off says nothing about the turn; sent again, a round
                // that was stored is not stored twice.
                let receipt = serde_json::from_value::<IngestResult>(answer)
                    .map_err(|_| before(anyhow::anyhow!("MemHouse's answer could not be read; the turn is kept for the next time")))?;
                let left_out = receipt.refused;
                if left_out > 0 {
                    refused.push(format!("the policy refuses {left_out} round(s)"));
                }
            }
            400 | 413 | 422 => refused.push(format!("MemHouse answered {status}: {why}")),
            _ => return Err(before(anyhow::anyhow!("MemHouse answered {status}: {why}; {} turn(s) are kept for the next time", waiting()?.len()))),
        }
        // From the file as it is now: a prompt may have come while the answer was awaited, and
        // another hook may have delivered the same turn.
        let _lock = locked(&spool.dir)?;
        let mut turns = read(&file)?;
        if let Some(i) = turns.iter().position(|t| *t == sent) {
            turns.remove(i);
            write(&file, &turns)?;
        }
    }
    anyhow::ensure!(refused.is_empty(), "not stored: {}", refused.join("; "));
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
            Ok(self.0.lock().unwrap().pop().map(|status| (status, if status == 200 { json!(IngestResult::default()) } else { json!({"error": "no"}) })).expect("an answer"))
        }
    }

    fn prompt(session: &str, text: &str) -> Value {
        json!({"session_id": session, "cwd": "/repo", "hook_event_name": "UserPromptSubmit", "transcript_path": "/secret/transcript.jsonl", "prompt": text})
    }
    fn stop(session: &str, text: &str) -> Value {
        json!({"session_id": session, "cwd": "/repo", "hook_event_name": "Stop", "transcript_path": "/secret/transcript.jsonl", "stop_hook_active": false, "last_assistant_message": text})
    }
    fn files(dir: &Path) -> usize {
        std::fs::read_dir(dir).map(|d| d.flatten().filter(|e| e.file_name() != LOCK).count()).unwrap_or(0)
    }

    fn spool(dir: &Path, subject: &str) -> Spool {
        Spool { dir: dir.into(), subject: subject.into(), destination: "/home/ada/.memhouse/config.toml".into(), store: "sqlite:/home/ada/.memhouse/memhouse.db".into() }
    }
    async fn end(api: &Api, spool: &Spool, input: &Value) -> anyhow::Result<()> {
        turn_ended(spool, input)?;
        deliver(api, spool, input, "claude-code", false).await
    }
    fn words(sent: Vec<(String, String)>) -> Vec<String> {
        sent.into_iter().map(|m| m.1).collect()
    }

    #[tokio::test]
    async fn a_turn_is_sent_once_with_the_two_texts_only() {
        let tmp = tempfile::tempdir().unwrap();
        let shop = spool(&tmp.path().join("turns"), "repo:shop");
        let api = Api::new(&[200]);
        prompt_sent(&shop, &prompt("../../s", "Use pnpm here, never npm.")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let kept = std::fs::read_dir(&shop.dir).unwrap().flatten().find(|e| e.file_name() != LOCK).unwrap();
            assert_eq!(kept.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        end(&api, &shop, &stop("../../s", "Done: pnpm it is.")).await.unwrap();
        assert_eq!(api.sent(0), vec![("user".into(), "Use pnpm here, never npm.".into()), ("assistant".into(), "Done: pnpm it is.".into())]);
        let body = api.1.lock().unwrap()[0].clone();
        assert_eq!((body["subject"].as_str(), body["session_id"].as_str(), body["source"].as_str()), (Some("repo:shop"), Some("../../s"), Some("claude-code")));
        assert!(!body.to_string().contains("transcript"), "{body}");
        assert_eq!(files(&shop.dir), 0, "nothing stays behind");
        // The agent goes on after a stop hook of the user's: no prompt, nothing to send.
        end(&api, &shop, &stop("../../s", "And tidied.")).await.unwrap();
        assert_eq!(api.1.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_undelivered_turn_is_sent_again_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let shop = spool(tmp.path(), "repo:shop");
        let api = Api::new(&[503, 503, 200, 200, 400, 200]);
        prompt_sent(&shop, &prompt("s", "one")).unwrap();
        // Another session's messages never mix in.
        prompt_sent(&shop, &prompt("other", "elsewhere")).unwrap();
        let e = end(&api, &shop, &stop("s", "first")).await.unwrap_err().to_string();
        assert!(e.contains("503") && e.contains("kept for the next time"), "{e}");
        // Another stop of the same turn does not change its words, and so not its round.
        assert!(end(&api, &shop, &stop("s", "more")).await.is_err());
        assert_eq!(api.sent(0), api.sent(1));
        prompt_sent(&shop, &prompt("s", "two")).unwrap();
        end(&api, &shop, &stop("s", "second")).await.unwrap();
        assert_eq!((words(api.sent(2)), words(api.sent(3))), (vec!["one".into(), "first".into()], vec!["two".into(), "second".into()]));
        assert_eq!(files(&shop.dir), 1, "only the other session waits");
        // What the server refuses for its content is not tried again, and does not hold up the next.
        let e = end(&api, &shop, &stop("other", "x")).await.unwrap_err().to_string();
        assert!(e.contains("not stored") && files(&shop.dir) == 0, "{e}");
        prompt_sent(&shop, &prompt("other", "again")).unwrap();
        end(&api, &shop, &stop("other", "y")).await.unwrap();
        // The refusal is said also when a later turn does not get through.
        let api = Api::new(&[503, 422, 503]);
        for text in ["three", "four"] {
            prompt_sent(&shop, &prompt("s", text)).unwrap();
            let e = end(&api, &shop, &stop("s", "ok")).await.unwrap_err().to_string();
            assert!(e.contains("1 turn(s) are kept") && e.contains("422") == (text == "four"), "{e}");
        }
    }

    /// The user sends the next prompt while the turn before is still being delivered.
    #[tokio::test]
    async fn a_prompt_sent_during_a_delivery_is_kept() {
        struct Busy<'a>(&'a Spool, Mutex<usize>);
        #[async_trait::async_trait]
        impl Transport for Busy<'_> {
            async fn post(&self, _: &str, _: &Value) -> anyhow::Result<(u16, Value)> {
                *self.1.lock().unwrap() += 1;
                prompt_sent(self.0, &prompt("s", "and now the tests"))?;
                Ok((200, json!(IngestResult::default())))
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let shop = spool(tmp.path(), "repo:shop");
        prompt_sent(&shop, &prompt("s", "fix it")).unwrap();
        turn_ended(&shop, &stop("s", "fixed")).unwrap();
        let busy = Busy(&shop, Mutex::new(0));
        deliver(&busy, &shop, &stop("s", "fixed"), "claude-code", false).await.unwrap();
        assert_eq!(*busy.1.lock().unwrap(), 1);
        let api = Api::new(&[200]);
        end(&api, &shop, &stop("s", "they pass")).await.unwrap();
        assert_eq!(words(api.sent(0)), ["and now the tests", "they pass"]);
    }

    #[tokio::test]
    async fn what_was_kept_for_one_subject_is_not_sent_to_another() {
        let tmp = tempfile::tempdir().unwrap();
        let (shop, elsewhere) = (spool(tmp.path(), "repo:shop"), spool(tmp.path(), "repo:elsewhere"));
        let api = Api::new(&[200, 200]);
        prompt_sent(&shop, &prompt("s", "for the shop")).unwrap();
        assert!(turn_ended(&shop, &stop("s", "kept before anything is opened")).unwrap());
        // The repository is connected to another subject while the session goes on.
        prompt_sent(&elsewhere, &prompt("s", "for the other")).unwrap();
        end(&api, &elsewhere, &stop("s", "yes")).await.unwrap();
        assert_eq!(words(api.sent(0)), ["for the other", "yes"]);
        end(&api, &shop, &stop("s", "late")).await.unwrap();
        assert_eq!(words(api.sent(1)), ["for the shop", "kept before anything is opened"]);
    }

    #[tokio::test]
    async fn what_was_said_to_one_database_is_not_sent_to_another() {
        let tmp = tempfile::tempdir().unwrap();
        let first = spool(tmp.path(), "repo:shop");
        let second = Spool { store: "sqlite:/srv/other.db".into(), ..spool(tmp.path(), "repo:shop") };
        prompt_sent(&first, &prompt("s", "one")).unwrap();
        // The configuration cannot be read when the turn ends: its answer is kept.
        assert!(turn_ended(&Spool { store: String::new(), ..spool(tmp.path(), "repo:shop") }, &stop("s", "first")).unwrap());
        prompt_sent(&first, &prompt("s", "interrupted")).unwrap();
        let api = Api::new(&[200, 200, 200]);
        prompt_sent(&second, &prompt("s", "two")).unwrap();
        end(&api, &second, &stop("s", "second")).await.unwrap();
        assert_eq!(api.1.lock().unwrap().len(), 1);
        assert_eq!(words(api.sent(0)), ["two", "second"]);
        end(&api, &first, &stop("s", "late")).await.unwrap();
        assert_eq!((words(api.sent(1)), words(api.sent(2))), (vec!["one".into(), "first".into()], vec!["interrupted".into()]));
        assert_eq!(files(tmp.path()), 0);
    }

    #[tokio::test]
    async fn an_answer_that_was_cut_off_does_not_count_as_stored() {
        struct CutOff;
        #[async_trait::async_trait]
        impl Transport for CutOff {
            async fn post(&self, _: &str, _: &Value) -> anyhow::Result<(u16, Value)> {
                Ok((200, Value::Null))
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let shop = spool(tmp.path(), "repo:shop");
        prompt_sent(&shop, &prompt("s", "one")).unwrap();
        turn_ended(&shop, &stop("s", "first")).unwrap();
        assert!(deliver(&CutOff, &shop, &stop("s", ""), "claude-code", false).await.unwrap_err().to_string().contains("kept"));
        let api = Api::new(&[200]);
        end(&api, &shop, &stop("s", "")).await.unwrap();
        assert_eq!(words(api.sent(0)), ["one", "first"]);
    }

    #[test]
    fn what_waits_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let shop = spool(tmp.path(), "repo:shop");
        for i in 0..MAX_TURNS + 5 {
            prompt_sent(&shop, &prompt("s", &format!("{i}"))).unwrap();
            turn_ended(&shop, &stop("s", "ok")).unwrap();
        }
        let kept = read(&shop.file(&prompt("s", "")).unwrap()).unwrap();
        assert_eq!((kept.len(), kept[0].prompts[0].content.as_str()), (MAX_TURNS, "5"));
        // Prompts of interrupted turns, at the longest: one request the server still reads.
        for i in 0..MAX_PROMPTS + 3 {
            prompt_sent(&shop, &prompt("long", &format!("{i} {}", "\u{1}😀".repeat(MAX_MESSAGE_CHARS)))).unwrap();
        }
        turn_ended(&shop, &stop("long", &"\u{1}😀".repeat(MAX_MESSAGE_CHARS))).unwrap();
        let kept = read(&shop.file(&prompt("long", "")).unwrap()).unwrap();
        let size = serde_json::to_string(&kept).unwrap().len();
        assert!(kept[0].prompts.len() == MAX_PROMPTS && kept[0].prompts[0].content.starts_with("3 ") && size < 2_000_000, "{size}");
        let files_before = files(tmp.path());
        prompt_sent(&shop, &prompt("empty", "  \n")).unwrap();
        assert_eq!(files(tmp.path()), files_before);
        assert!(prompt_sent(&shop, &json!({"prompt": "no session"})).is_err());
    }
}
