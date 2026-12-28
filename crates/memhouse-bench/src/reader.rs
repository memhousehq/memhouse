// SPDX-License-Identifier: Apache-2.0
//! The answer and judge models of a QA run: an API endpoint, or the ChatGPT plan its owner signed
//! MemHouse in to (`--llm-provider chatgpt`). On a plan one call runs at a time, and a reached
//! limit is waited out: a run that skipped or failed those questions would not be a measurement.

use async_trait::async_trait;
use memhouse_core::config::LlmConfig;
use memhouse_core::economics::Pricing;
use memhouse_core::traits::{Always, ChatModel, MaySend, ModelUnavailable};
use memhouse_core::types::LlmUsage;
use memhouse_models::chatgpt::{AccountChanged, ChatGpt, ConversationAccount};
use memhouse_models::{Completion, Llm, ToolCalls, Turn};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A plan's longest short-term limit is 5 hours: after a little more than that without one
/// successful call, the run stops.
pub const LONGEST_WAIT: Duration = Duration::from_secs(6 * 3600);
/// Attempts of a call that fails for a reason of its own, as for an API endpoint.
const ATTEMPTS: u32 = 5;
/// The wait before such a call is made again.
const RETRY: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub enum Reader {
    Api(Box<Llm>),
    Plan { chat: Arc<ChatGpt>, turn: Arc<tokio::sync::Mutex<()>> },
}

impl Reader {
    pub fn plan(cfg: &LlmConfig) -> anyhow::Result<Reader> {
        Ok(Reader::Plan { chat: Arc::new(ChatGpt::new(cfg)?), turn: Default::default() })
    }

    /// Another reader of the same model on the same plan: one hourly allowance, one pause and
    /// one call at a time for both, whatever each is set up for. An API's reader stays as it is.
    pub fn sharing(self, with: &Reader) -> Reader {
        match (self, with) {
            (Reader::Plan { chat, .. }, Reader::Plan { chat: other, turn }) if chat.id() == other.id() => Reader::Plan { chat: Arc::new(chat.sharing(other)), turn: turn.clone() },
            (r, _) => r,
        }
    }

    pub fn id(&self) -> String {
        match self {
            Reader::Api(l) => l.id(),
            Reader::Plan { chat, .. } => chat.id(),
        }
    }

    /// `account`: as for [`ChatGpt::converse`], the same cell for the calls that show one text.
    pub async fn complete(&self, system: &str, user: &str, account: &ConversationAccount) -> anyhow::Result<Completion> {
        match self {
            Reader::Api(l) => l.complete_with_usage(system, user).await,
            Reader::Plan { chat, turn } => {
                let ((text, usage), made) = patient(turn, || chat.paused(), || chat.chat_as(system, user, account)).await?;
                Ok(Completion { text, usage: made.of(usage) })
            }
        }
    }

    pub async fn converse(&self, messages: &[Value], tools: &Value, calls: ToolCalls, account: &ConversationAccount) -> anyhow::Result<Turn> {
        match self {
            Reader::Api(l) => l.converse(messages, tools, calls).await,
            Reader::Plan { chat, turn } => {
                let (t, made) = patient(turn, || chat.paused(), || chat.converse(messages, tools, calls, account)).await?;
                Ok(Turn { usage: made.of(t.usage), ..t })
            }
        }
    }
}

/// The extraction model on the plan, in the same queue as the readers. A pause is the
/// worker's to handle: it puts the job back.
#[async_trait]
impl ChatModel for Reader {
    fn id(&self) -> String {
        Reader::id(self)
    }

    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.chat_while(system, user, &Always).await
    }

    async fn chat_while(&self, system: &str, user: &str, may: &dyn MaySend) -> anyhow::Result<(String, LlmUsage)> {
        match self {
            Reader::Api(l) => l.chat_while(system, user, may).await,
            Reader::Plan { chat, turn } => {
                let _one = turn.lock().await;
                // Others were answered while this waited for its turn.
                may.check().await?;
                chat.chat(system, user).await
            }
        }
    }

    fn pricing(&self) -> Option<Pricing> {
        match self {
            Reader::Api(l) => l.pricing(),
            Reader::Plan { chat, .. } => chat.pricing(),
        }
    }

    fn paused(&self) -> Option<Duration> {
        match self {
            Reader::Api(l) => l.paused(),
            Reader::Plan { chat, .. } => chat.paused(),
        }
    }
}

/// What one logical call took: the calls that reached the provider, the failed ones included,
/// and the time of those calls and of the short waits between them. Waiting for the plan (its
/// limit, the hourly cap, another call's turn) is not the model's latency and is left out.
#[derive(Debug, Default)]
struct Made {
    attempts: u32,
    ms: f64,
}

impl Made {
    fn of(&self, usage: LlmUsage) -> LlmUsage {
        LlmUsage { attempts: self.attempts, ms: self.ms, ..usage }
    }
}

/// One call at a time on `turn`, which is free again during every wait.
async fn patient<T, F: std::future::Future<Output = anyhow::Result<T>>>(
    turn: &tokio::sync::Mutex<()>,
    paused: impl Fn() -> Option<Duration>,
    mut call: impl FnMut() -> F,
) -> anyhow::Result<(T, Made)> {
    let (mut waited, mut failed, mut made) = (Duration::ZERO, 0, Made::default());
    loop {
        let one = turn.lock().await;
        // Asked first: a call that is not let out is no attempt.
        let e = match paused() {
            Some(retry_after) => ModelUnavailable { reason: "the plan is paused".into(), retry_after }.into(),
            None => {
                let start = Instant::now();
                let r = call().await;
                made.attempts += 1;
                made.ms += start.elapsed().as_secs_f64() * 1000.0;
                match r {
                    Ok(v) => return Ok((v, made)),
                    Err(e) => e,
                }
            }
        };
        drop(one);
        let pause = match e.downcast_ref::<ModelUnavailable>() {
            Some(u) => {
                let pause = u.retry_after.max(Duration::from_secs(1));
                waited += pause;
                if waited > LONGEST_WAIT {
                    return Err(e.context("the plan stayed unavailable"));
                }
                eprintln!("waiting {} s: {}", pause.as_secs(), u.reason);
                pause
            }
            // The first account does not come back by asking again.
            None if e.is::<AccountChanged>() => return Err(e),
            None => {
                failed += 1;
                if failed >= ATTEMPTS {
                    return Err(e);
                }
                made.ms += RETRY.as_secs_f64() * 1000.0;
                RETRY
            }
        };
        tokio::time::sleep(pause).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test(start_paused = true)]
    async fn a_limit_is_waited_out_and_a_lasting_one_ends_the_run() {
        let limit = || anyhow::Error::from(ModelUnavailable { reason: "limit".into(), retry_after: Duration::from_secs(900) });
        let n = AtomicU32::new(0);
        let turn = tokio::sync::Mutex::new(());
        let r = patient(
            &turn,
            || None,
            || async {
                if n.fetch_add(1, Ordering::Relaxed) < 20 {
                    Err(limit())
                } else {
                    Ok(7)
                }
            },
        )
        .await;
        let (v, made) = r.unwrap();
        assert_eq!((v, made.attempts), (7, 21));
        let r: anyhow::Result<((), Made)> = patient(&turn, || None, || async { Err(limit()) }).await;
        assert!(format!("{:#}", r.unwrap_err()).contains("stayed unavailable"));
        n.store(0, Ordering::Relaxed);
        let r: anyhow::Result<((), Made)> = patient(
            &turn,
            || None,
            || async {
                n.fetch_add(1, Ordering::Relaxed);
                anyhow::bail!("broken")
            },
        )
        .await;
        assert!(r.is_err() && n.load(Ordering::Relaxed) == ATTEMPTS);
        // Another account signed in: asked once, not again.
        n.store(0, Ordering::Relaxed);
        let r: anyhow::Result<((), Made)> = patient(
            &turn,
            || None,
            || async {
                n.fetch_add(1, Ordering::Relaxed);
                Err(AccountChanged.into())
            },
        )
        .await;
        assert!(r.unwrap_err().is::<AccountChanged>() && n.load(Ordering::Relaxed) == 1);
    }
    /// A pause is waited out before the call, and is no attempt; a failed call is one, and its
    /// time and the wait after it are the logical call's.
    #[tokio::test(start_paused = true)]
    async fn usage_counts_every_call_that_was_made() {
        let (turn, pauses, n) = (tokio::sync::Mutex::new(()), AtomicU32::new(2), AtomicU32::new(0));
        let paused = || pauses.try_update(Ordering::Relaxed, Ordering::Relaxed, |p| p.checked_sub(1)).ok().map(|_| Duration::from_secs(3600));
        let call = || async {
            anyhow::ensure!(n.fetch_add(1, Ordering::Relaxed) > 0, "timed out");
            Ok(())
        };
        let ((), made) = patient(&turn, paused, call).await.unwrap();
        assert_eq!((made.attempts, n.load(Ordering::Relaxed)), (2, 2));
        assert!((2000.0..60_000.0).contains(&made.ms), "{}", made.ms);
    }

    /// Readers of one model share the allowance; another model has its own.
    #[test]
    fn the_same_model_is_one_allowance_and_one_queue() {
        let plan = |model: &str| Reader::plan(&LlmConfig { model: model.into(), ..Default::default() }).unwrap();
        let first = plan("a");
        let same = |r: &Reader| match (r, &first) {
            (Reader::Plan { chat, turn }, Reader::Plan { chat: c, turn: t }) => (chat.shares_with(c), Arc::ptr_eq(turn, t)),
            _ => unreachable!(),
        };
        assert_eq!(same(&plan("a").sharing(&first)), (true, true));
        assert_eq!(same(&plan("b").sharing(&first)), (false, false));
    }
}
