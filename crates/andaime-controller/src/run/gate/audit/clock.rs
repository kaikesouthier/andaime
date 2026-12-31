//! The time of a session that has only so much of it. What it waits for a model costs it nothing: when all
//! models are busy, a reader who answers in seconds would else be out of time before a word was read.

use super::AUDIT_STOP_GRACE;
use crate::run::{PauseGate, RunCtx};
use andaime_agent::{Activity, Bad, Ctl, Ended, Journal, JournalError, Resolution, Session, Streaming};
use andaime_core::{ChatMessage, Usage, UsageRole};
use async_trait::async_trait;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A session that mostly waits ends after so many times its budget all the same: it holds a place.
const AT_MOST: u32 = 4;

/// How long a session may take.
#[derive(Clone, Debug)]
pub(crate) struct Time {
    budget: Duration,
    /// So much of it is for the end, and `up` is what it is told then.
    last: Duration,
    up: &'static str,
    clock: Arc<Clock>,
}

impl Time {
    pub(crate) fn new(budget: Duration, last: Duration, up: &'static str) -> Self {
        Self { budget, last, up, clock: Arc::new(Clock::default()) }
    }

    /// `journal` for the session this is the time of: it tells when the session waits.
    pub(crate) fn over(&self, journal: Arc<dyn Journal>) -> Arc<dyn Journal> {
        Arc::new(Timed { journal, clock: Arc::clone(&self.clock) })
    }

    /// Waits until the session, begun at `began`, has used `so_much` of its budget.
    async fn used(&self, began: Instant, so_much: Duration) {
        let most = self.budget * (AT_MOST - 1) + so_much;
        loop {
            let left = so_much.saturating_sub(self.clock.worked()).min(most.saturating_sub(began.elapsed()));
            if left.is_zero() {
                return;
            }
            tokio::time::sleep(left).await;
        }
    }

    /// Waits for as long as the session has, and tells it when only the time for its end is left.
    pub(super) async fn until_the_end(&self, inbox: &mpsc::Sender<String>) {
        let began = Instant::now();
        self.used(began, self.budget.saturating_sub(self.last)).await;
        let _ = inbox.try_send(self.up.to_owned());
        self.used(began, self.budget).await;
    }
}

/// Counts the time a session does not wait for a model.
#[derive(Debug)]
struct Clock(Mutex<Worked>);

#[derive(Debug)]
struct Worked {
    before: Duration,
    /// Since when it works; none while it waits.
    since: Option<Instant>,
}

impl Default for Clock {
    fn default() -> Self {
        Self(Mutex::new(Worked { before: Duration::ZERO, since: Some(Instant::now()) }))
    }
}

impl Clock {
    fn set(&self, works: bool) {
        let mut worked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match (works, worked.since) {
            (true, None) => worked.since = Some(Instant::now()),
            (false, Some(since)) => {
                worked.before += since.elapsed();
                worked.since = None;
            }
            _ => {}
        }
    }

    fn worked(&self) -> Duration {
        let worked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        worked.before + worked.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

/// A journal that also stops the clock from a question to the first word of its answer.
struct Timed {
    journal: Arc<dyn Journal>,
    clock: Arc<Clock>,
}

#[async_trait]
impl Journal for Timed {
    async fn message(&self, seq: u64, message: &ChatMessage, model: Option<&str>) -> Result<(), JournalError> {
        self.journal.message(seq, message, model).await
    }

    async fn checkpoint(&self, first_kept: u64, text: &str) -> Result<(), JournalError> {
        self.journal.checkpoint(first_kept, text).await
    }

    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution) {
        self.journal.bad_turns(bad, resolution).await;
    }

    async fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.journal.usage(role, provider, model, key, usage).await;
    }

    async fn activity(&self, activity: Activity<'_>) {
        match activity {
            Activity::Queued => self.clock.set(false),
            Activity::Tool { .. } => self.clock.set(true),
            // It has its slot, and stands in the account's own line.
            Activity::Thinking { .. } => {}
        }
        self.journal.activity(activity).await;
    }

    fn streaming(&self, streaming: Streaming<'_>) {
        if matches!(streaming, Streaming::Event(_)) {
            self.clock.set(true);
        }
        self.journal.streaming(streaming);
    }
}

/// Runs a session that has only so much time, and nothing of which is kept over a restart; its journal is
/// one of [`Time::over`]. `cancel`: nobody needs it any more. `gone`: its worker left. `None`: it was ended
/// from outside, by one of these or by the clock.
pub(crate) async fn bounded(
    ctx: &RunCtx,
    session: Session,
    time: &Time,
    cancel: &CancellationToken,
    gone: &CancellationToken,
) -> Option<Ended> {
    let (inbox, mut rx) = mpsc::channel(1);
    // Own child tokens so the session can be stopped promptly without cancelling the whole run.
    let stop = ctx.shutdown.child_token();
    let abort = ctx.shutdown.child_token();
    let gate = Some(Arc::new(PauseGate::new(ctx.clone())) as Arc<dyn andaime_agent::Gate>);
    let ctl = Ctl { stop: stop.clone(), abort: abort.clone(), gate, ..Ctl::default() };
    let mut run = Box::pin(session.run(&mut rx, &ctl));
    tokio::select! {
        ended = &mut run => return Some(ended),
        () = cancel.cancelled() => {}
        () = gone.cancelled() => {}
        () = time.until_the_end(&inbox) => {}
    }
    stop.cancel();
    abort.cancel();
    // Give the session a short grace to observe the token, then drop it; the exec calls carry the same
    // cancellation token and stop on the worker side.
    let _ = tokio::time::timeout(AUDIT_STOP_GRACE, &mut run).await;
    None
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod tests;
