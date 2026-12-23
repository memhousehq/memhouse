// SPDX-License-Identifier: Apache-2.0
//! When a model may be called: an hourly cap, so background work can't use up the limits a
//! person works under, and pauses after a failure that has nothing to do with the job.

use memhouse_core::traits::ModelUnavailable;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long nothing is sent after a usage limit, a missing sign-in or a missing program. The
/// providers give no dependable reset time, so the limit is probed instead.
pub(crate) const PAUSE: Duration = Duration::from_secs(15 * 60);
/// The first pause after a failure that is expected to pass; doubled up to [`PAUSE`].
const BACKOFF: Duration = Duration::from_secs(30);
const HOUR: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct State {
    /// When the calls of the last hour started.
    calls: VecDeque<Instant>,
    paused_until: Option<Instant>,
    /// Passing failures in a row.
    failures: u32,
}

pub(crate) struct Throttle {
    /// 0 = no cap.
    max_calls_per_hour: usize,
    state: Mutex<State>,
}

impl Throttle {
    pub fn new(max_calls_per_hour: usize) -> Throttle {
        Throttle { max_calls_per_hour, state: Mutex::default() }
    }

    /// Take one call from the hour's allowance.
    pub fn admit(&self, who: &str) -> anyhow::Result<()> {
        // One lock for the check and the reservation, so callers at once can't share the last call.
        let mut s = self.state.lock().expect("throttle");
        if let Some(retry_after) = self.wait(&mut s) {
            return Err(ModelUnavailable { reason: format!("{who} is paused"), retry_after }.into());
        }
        s.calls.push_back(Instant::now());
        Ok(())
    }

    /// An error that is not the job's: nothing is sent for `pause`.
    pub fn pause(&self, reason: String, pause: Duration) -> anyhow::Error {
        tracing::warn!("enrichment is paused for {} s: {reason}", pause.as_secs());
        self.state.lock().expect("throttle").paused_until = Some(Instant::now() + pause);
        ModelUnavailable { reason, retry_after: pause }.into()
    }

    /// Like [`Throttle::pause`], for a failure that is expected to pass: short at first, longer
    /// each time in a row.
    pub fn back_off(&self, reason: String) -> anyhow::Error {
        let n = {
            let mut s = self.state.lock().expect("throttle");
            s.failures = s.failures.saturating_add(1);
            s.failures - 1
        };
        self.pause(reason, (BACKOFF * 2u32.pow(n.min(10))).min(PAUSE))
    }

    pub fn succeeded(&self) {
        self.state.lock().expect("throttle").failures = 0;
    }

    pub fn paused(&self) -> Option<Duration> {
        self.wait(&mut self.state.lock().expect("throttle"))
    }

    fn wait(&self, s: &mut State) -> Option<Duration> {
        let now = Instant::now();
        let limit = s.paused_until.and_then(|t| t.checked_duration_since(now)).filter(|d| !d.is_zero());
        while s.calls.front().is_some_and(|t| now.duration_since(*t) >= HOUR) {
            s.calls.pop_front();
        }
        let full =
            (self.max_calls_per_hour > 0 && s.calls.len() >= self.max_calls_per_hour).then(|| s.calls.front().map(|t| HOUR.saturating_sub(now.duration_since(*t)))).flatten();
        limit.max(full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passing_failures_back_off_up_to_the_long_pause_and_a_success_resets_them() {
        let t = Throttle::new(0);
        let wait = |e: anyhow::Error| e.downcast_ref::<ModelUnavailable>().unwrap().retry_after.as_secs();
        assert_eq!([(); 6].map(|_| wait(t.back_off("down".into()))), [30, 60, 120, 240, 480, 900]);
        assert!(t.paused().is_some() && t.admit("x").is_err());
        t.succeeded();
        assert_eq!(wait(t.back_off("down".into())), 30);
    }

    #[test]
    fn callers_at_once_do_not_exceed_the_cap() {
        let t = Throttle::new(5);
        let admitted: usize = std::thread::scope(|s| {
            let calls: Vec<_> = (0..16).map(|_| s.spawn(|| usize::from(t.admit("x").is_ok()))).collect();
            calls.into_iter().map(|c| c.join().unwrap()).sum()
        });
        assert_eq!(admitted, 5);
    }
}
