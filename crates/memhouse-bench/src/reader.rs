// SPDX-License-Identifier: Apache-2.0
//! The answer and judge models of a QA run: an API endpoint, or the ChatGPT plan its owner signed
//! MemHouse in to (`--llm-provider chatgpt`). On a plan one call runs at a time, and a reached
//! limit is waited out: a run that skipped or failed those questions would not be a measurement.

use memhouse_core::config::LlmConfig;
use memhouse_core::traits::{ChatModel, ModelUnavailable};
use memhouse_models::chatgpt::ChatGpt;
use memhouse_models::{Completion, Llm, ToolCalls, Turn};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// A plan's longest short-term limit is 5 hours: after a little more than that without one
/// successful call, the run stops.
const LONGEST_WAIT: Duration = Duration::from_secs(6 * 3600);
/// Attempts of a call that fails for a reason of its own, as for an API endpoint.
const ATTEMPTS: u32 = 5;

#[derive(Clone)]
pub enum Reader {
    Api(Box<Llm>),
    Plan { chat: Arc<ChatGpt>, turn: Arc<tokio::sync::Mutex<()>> },
}

impl Reader {
    pub fn plan(cfg: &LlmConfig) -> anyhow::Result<Reader> {
        Ok(Reader::Plan { chat: Arc::new(ChatGpt::new(cfg)?), turn: Default::default() })
    }

    pub fn id(&self) -> String {
        match self {
            Reader::Api(l) => l.id(),
            Reader::Plan { chat, .. } => chat.id(),
        }
    }

    pub async fn complete(&self, system: &str, user: &str) -> anyhow::Result<Completion> {
        match self {
            Reader::Api(l) => l.complete_with_usage(system, user).await,
            Reader::Plan { chat, turn } => {
                let _one = turn.lock().await;
                let (text, usage) = patient(|| chat.chat(system, user)).await?;
                Ok(Completion { text, usage })
            }
        }
    }

    pub async fn converse(&self, messages: &[Value], tools: &Value, calls: ToolCalls) -> anyhow::Result<Turn> {
        match self {
            Reader::Api(l) => l.converse(messages, tools, calls).await,
            Reader::Plan { chat, turn } => {
                let _one = turn.lock().await;
                patient(|| chat.converse(messages, tools, calls)).await
            }
        }
    }
}

async fn patient<T, F: std::future::Future<Output = anyhow::Result<T>>>(mut call: impl FnMut() -> F) -> anyhow::Result<T> {
    let (mut waited, mut failed) = (Duration::ZERO, 0);
    loop {
        let e = match call().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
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
            None => {
                failed += 1;
                if failed >= ATTEMPTS {
                    return Err(e);
                }
                Duration::from_secs(2)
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
        let r = patient(|| async {
            if n.fetch_add(1, Ordering::Relaxed) < 20 {
                Err(limit())
            } else {
                Ok(7)
            }
        })
        .await;
        assert_eq!(r.unwrap(), 7);
        let r: anyhow::Result<()> = patient(|| async { Err(limit()) }).await;
        assert!(format!("{:#}", r.unwrap_err()).contains("stayed unavailable"));
        n.store(0, Ordering::Relaxed);
        let r: anyhow::Result<()> = patient(|| async {
            n.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("broken")
        })
        .await;
        assert!(r.is_err() && n.load(Ordering::Relaxed) == ATTEMPTS);
    }
}
