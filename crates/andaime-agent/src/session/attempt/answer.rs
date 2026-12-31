//! What a request brought, good or bad, and what the session remembers of its route for the next one.

use super::Tried;
use crate::ladder::BadKind;
use crate::reply::{self, Bad, Collected};
use crate::session::compaction::COUNTED_FROM;
use crate::session::outside::Streaming;
use crate::session::request::Asked;
use crate::session::routes::{DEFAULT_MODEL_WAIT, is_nobodys_fault, may_go_elsewhere, route_cooldown};
use crate::session::{Ctl, Session};
use andaime_provider::{EventStream, ProviderError};

/// Consecutive turns in which a route answered without a tool call (Lazy) before another
/// eligible route is preferred. Each of those turns still ended in a tool call, so the session goes
/// on; a turn that never gets one is the ladder's to end.
const LAZY_STREAK_LIMIT: u32 = 3;

/// Consecutive turns with a cut-off answer (Truncated) before another route is preferred.
const TRUNCATED_STREAK_LIMIT: u32 = 3;

impl Session {
    /// The request did not start. Another route is tried when it may do better, unless this was the
    /// `last` one.
    pub(super) fn not_started(&mut self, asked: &Asked<'_>, error: &ProviderError, last: bool, ctl: &Ctl) -> Tried {
        let Asked { route, key, .. } = asked;
        let mut bad = reply::classify_start(error);
        self.note_failed_start(route, key, error, bad.kind);
        if let Some(mut wait) = route_cooldown(error) {
            if bad.kind == BadKind::ModelLimited {
                wait = self.model_wait(key, wait);
                bad.retry_after = Some(wait);
            }
            route.breaker.cool_down(wait);
        }
        self.journal.streaming(Streaming::Dropped);
        if may_go_elsewhere(error, bad.kind) && !last {
            tracing::warn!(
                agent = %self.spec.agent,
                provider = %route.provider.id(),
                model = %route.model,
                error = %error,
                "failed over to another route in the pool"
            );
            return Tried::Next(None);
        }
        if ctl.abort.is_cancelled() { Tried::Stopped } else { Tried::Ended(Err(bad)) }
    }

    /// Reads the answer to its end, books it, and tells it from a bad turn. Its prompt was `taken_for`
    /// that many tokens.
    pub(super) async fn answered(
        &mut self,
        asked: &Asked<'_>,
        events: EventStream,
        taken_for: u64,
        ctl: &Ctl,
    ) -> Tried {
        let Asked { route, key, ceiling, sent } = asked;
        self.sticky = Some(key.clone());
        let collected = reply::collect(events, |e| self.journal.streaming(Streaming::Event(e))).await;
        let billed = collected.billed(*ceiling);
        let nobodys_fault = matches!(&collected, Collected::Failed { error, .. } if is_nobodys_fault(error));
        let cut = self.was_cut(route, *sent, &collected).or_else(|| self.lost_a_part(route, *sent, &collected));
        if !sent.pictures {
            self.count_prompt(asked, &collected, taken_for);
        }
        let outcome = cut.map_or_else(|| reply::classify(collected), Err);
        if outcome.is_err() || ctl.abort.is_cancelled() {
            self.journal.streaming(Streaming::Dropped);
        }
        if let Some(u) = billed {
            let key = self.caller.key(route.provider.id());
            self.journal
                .usage(self.spec.role.usage_role(), route.provider.id(), &route.model, key.as_deref(), &u)
                .await;
        }
        if ctl.abort.is_cancelled() {
            return Tried::Stopped;
        }
        Tried::Ended(match outcome {
            Ok(reply) => {
                self.note_answer(route, key);
                Ok((reply, route.model.clone()))
            }
            Err(bad) => Err(self.bad_answer(asked, bad, nobodys_fault)),
        })
    }

    /// Keeps what the prompt came to, for the count of the next one on the same route.
    fn count_prompt(&mut self, asked: &Asked<'_>, collected: &Collected, taken_for: u64) {
        if let Collected::Done(reply) = collected
            && let Some(usage) = reply.usage
            && taken_for >= COUNTED_FROM
        {
            self.counted.insert(asked.route.counted_key(), (taken_for, usage.input_tokens));
        }
    }

    /// Holds the bad answer against its route. Returns it with the wait that a model limit asks for.
    fn bad_answer(&mut self, asked: &Asked<'_>, mut bad: Bad, nobodys_fault: bool) -> Bad {
        let Asked { route, key, .. } = asked;
        self.note_bad_answer(route, key, bad.kind, nobodys_fault);
        if bad.kind == BadKind::ModelLimited {
            let wait = self.model_wait(key, bad.retry_after.unwrap_or(DEFAULT_MODEL_WAIT));
            bad.retry_after = Some(wait);
            route.breaker.cool_down(wait);
        }
        match bad.kind {
            BadKind::Lazy => self.note_lazy(asked, &bad.detail),
            BadKind::Truncated => self.note_truncated(asked, &bad.detail),
            // Any other bad turn clears the sticky preference: the route is not
            // the safe choice for the next turn.
            _ => self.sticky = None,
        }
        bad
    }

    fn note_lazy(&mut self, asked: &Asked<'_>, detail: &str) {
        let Asked { route, key, .. } = asked;
        self.turn_had_lazy = true;
        let attempts = {
            let n = self.lazy_attempts_turn.entry(key.clone()).or_insert(0);
            *n = n.saturating_add(1);
            *n
        };
        // One streak step per route per turn: repeated lazy answers inside
        // one turn are the ladder's to retry, compact, rescue and park.
        let streak = if self.turn_lazy_counted.insert(key.clone()) {
            self.bump_quality_streak(true, key)
        } else {
            self.lazy_streaks.get(key).copied().unwrap_or(0)
        };
        tracing::info!(
            agent = %self.spec.agent,
            provider = %route.provider.id(),
            model = %route.model,
            streak,
            attempts,
            detail = %detail,
            "bad turn: the model answered without a tool call"
        );
        // Repeated lazy answers stop being sticky after the second turn (or
        // the second attempt of this one) and flag the route after the
        // limit, so another eligible route wins.
        if streak >= 2 || attempts >= 2 {
            self.sticky = None;
        }
        if streak >= LAZY_STREAK_LIMIT {
            self.flag_route(true, key);
            self.note_route_failure(key);
        }
    }

    fn note_truncated(&mut self, asked: &Asked<'_>, detail: &str) {
        let Asked { route, key, .. } = asked;
        self.turn_had_truncated = true;
        let streak = if self.turn_truncated_counted.insert(key.clone()) {
            self.bump_quality_streak(false, key)
        } else {
            self.truncated_streaks.get(key).copied().unwrap_or(0)
        };
        tracing::info!(
            agent = %self.spec.agent,
            provider = %route.provider.id(),
            model = %route.model,
            streak,
            detail = %detail,
            "bad turn: the answer hit the output limit"
        );
        if streak >= TRUNCATED_STREAK_LIMIT {
            self.flag_route(false, key);
            self.note_route_failure(key);
        }
    }
}
