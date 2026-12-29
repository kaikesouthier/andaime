//! One good turn: a bad attempt is followed by what the ladder says, until an answer is good or no
//! step is left.

use super::attempt::{jitter, plain};
use super::compaction::Compacted;
use super::outside::Resolution;
use super::{Ctl, Session, TurnEnd};
use crate::ladder::{BadKind, Ladder, Retry, Route, Step};
use crate::reply::Bad;
use std::time::Duration;

/// How far up the ladder a turn is.
struct Climb {
    ladder: Ladder,
    /// The next attempt.
    retry: Retry,
    bads: Vec<Bad>,
    compacted: bool,
}

impl Climb {
    /// What it was that helped after the bad attempts.
    fn resolution(&self) -> Resolution {
        match self.retry.route {
            Route::Rescue => Resolution::Rescue,
            Route::Fallback => Resolution::Fallback,
            Route::Main if self.compacted => Resolution::Compaction,
            Route::Main => Resolution::Retry,
        }
    }
}

impl Session {
    /// One good turn, through the ladder.
    pub(super) async fn turn(&mut self, ctl: &Ctl) -> TurnEnd {
        let ladder = Ladder::new(self.spec.ladder, self.fallback_usable(), self.rescue_usable());
        let mut climb = Climb { ladder, retry: plain(), bads: Vec::new(), compacted: false };
        self.forget_last_turn();
        loop {
            // No answer is under way while the retry waits: a stop lands here.
            if !waited(climb.retry.wait, ctl).await {
                return TurnEnd::Aborted;
            }
            let retry = &climb.retry;
            let Some(result) = self.attempt(retry.route, retry, ctl, true).await else { return TurnEnd::Aborted };
            let bad = match result {
                Ok((reply, model)) => {
                    if !climb.bads.is_empty() {
                        self.journal.bad_turns(&climb.bads, climb.resolution()).await;
                    }
                    self.end_streaks();
                    return TurnEnd::Good { reply, model };
                }
                Err(bad) => bad,
            };
            if let Some(end) = self.climb_on(&mut climb, bad, ctl).await {
                return end;
            }
        }
    }

    /// This turn's per-route failures start empty; the sticky route from the last good turn
    /// is kept for cache locality and honored only while healthy and near the best load.
    fn forget_last_turn(&mut self) {
        self.route_failures.clear();
        self.model_limited.clear();
        self.lazy_attempts_turn.clear();
        self.turn_lazy_counted.clear();
        self.turn_truncated_counted.clear();
        self.turn_had_lazy = false;
        self.turn_had_truncated = false;
    }

    /// A turn with no lazy or cut-off attempt ends that streak; the next such
    /// answer starts from one again.
    fn end_streaks(&mut self) {
        if !self.turn_had_lazy {
            self.lazy_streaks.clear();
            self.lazy_flagged.clear();
        }
        if !self.turn_had_truncated {
            self.truncated_streaks.clear();
            self.truncated_flagged.clear();
        }
    }

    /// Prepares the next attempt after a `bad` one. The end of the turn when there is none.
    async fn climb_on(&mut self, climb: &mut Climb, bad: Bad, ctl: &Ctl) -> Option<TurnEnd> {
        tracing::info!(agent = %self.spec.agent, kind = ?bad.kind, detail = %bad.detail, "bad turn");
        let (kind, retry_after) = (bad.kind, bad.retry_after);
        climb.bads.push(bad);
        // A route that became unavailable (cap reached, key refused) was dropped by
        // the attempt. While the main route or a pool route remains, go back to it
        // at once instead of letting the ladder park the session.
        if kind == BadKind::Unavailable && self.main_usable() {
            climb.retry = plain();
            self.sticky = None;
            return None;
        }
        climb.ladder.set_routes(self.fallback_usable(), self.rescue_usable());
        match climb.ladder.on_bad(kind, retry_after, jitter()) {
            Step::Retry(retry) => climb.retry = self.on_a_usable_route(retry, kind),
            Step::Compact => {
                match self.compact(kind == BadKind::Overflow, ctl).await {
                    Ok(Compacted::Done) => {}
                    Ok(Compacted::Aborted) => return Some(TurnEnd::Aborted),
                    Err(e) => return Some(TurnEnd::Failed(e.to_string())),
                }
                climb.compacted = true;
                self.sticky = None;
                climb.retry = plain();
            }
            Step::Park => return Some(self.park(&climb.bads).await),
        }
        None
    }

    /// The ladder's `retry` after a bad attempt of `kind`, on a route that is there.
    fn on_a_usable_route(&mut self, mut retry: Retry, kind: BadKind) -> Retry {
        // `Routes::get` gives the main route for the fallback once it moved.
        let moved_now = kind == BadKind::Unavailable && retry.route == Route::Fallback && self.fallback_usable();
        if moved_now {
            self.move_to_fallback();
        }
        // A fallback or rescue route that turned out unavailable is not an
        // option any more; use the remaining main/pool routes instead. Keep
        // the wait: a route cooldown (model limit) may still be running.
        if retry.route == Route::Fallback && !moved_now && !self.fallback_usable() && self.main_usable() {
            retry.route = Route::Main;
        }
        if retry.route == Route::Rescue && !self.rescue_usable() && self.main_usable() {
            retry.route = Route::Main;
        }
        retry
    }

    async fn park(&self, bads: &[Bad]) -> TurnEnd {
        self.journal.bad_turns(bads, Resolution::Parked).await;
        let last = bads.last().map_or(BadKind::Failed, |b| b.kind);
        TurnEnd::Park(format!("{} bad attempts in a row; the last: {}", bads.len(), last.label()))
    }
}

/// Waits before a retry. False when the session was stopped or aborted meanwhile.
async fn waited(wait: Duration, ctl: &Ctl) -> bool {
    if wait.is_zero() {
        return true;
    }
    tokio::select! {
        biased;
        () = ctl.abort.cancelled() => false,
        () = ctl.stop.cancelled() => false,
        () = tokio::time::sleep(wait) => true,
    }
}
