//! The summary of the turns that a compaction drops: a model writes it, on whichever route does.

use crate::ladder::BadKind;
use crate::reply::{self, Bad, Collected};
use crate::session::attempt::{admitted, plain};
use crate::session::request::Asked;
use crate::session::routes::{
    DEFAULT_MODEL_WAIT, MAX_ROUTE_COOLDOWN, PlannedRoute, is_nobodys_fault, may_go_elsewhere, route_cooldown,
};
use crate::session::{Ctl, Session, start};
use andaime_core::{ChatRequest, UsageRole};
use andaime_provider::{EventStream, MAX_RETRY_PAUSE, ProviderError, SlotSource};
use std::ops::RangeInclusive;
use std::sync::Arc;

/// The room for a summary's answer, as much of it as the model's window leaves. The summary itself is
/// half of the least at most: a model that thinks first spends the rest on that, and a summary cut
/// off in the middle loses what comes last, the next step.
pub(super) const SUMMARY_TOKENS: RangeInclusive<u32> = 3000..=8000;

/// The compaction summarizer's answer.
pub(super) enum Summary {
    Text(String),
    /// The route gave its model only part of the turns to summarize.
    Cut,
    /// Three tries brought no summary: the plain digest stands in.
    Failed,
    Aborted,
}

/// What came of asking one route.
enum Tried {
    Ended(Summary),
    /// The next route is asked.
    Next,
    /// The routes are planned anew, for another try.
    Again,
}

impl Session {
    pub(super) async fn summarize(&mut self, template: ChatRequest, ctl: &Ctl) -> Summary {
        for _ in 0..3 {
            if let Some(gate) = &ctl.gate
                && !gate.wait(&ctl.stop, &ctl.abort).await
            {
                return Summary::Aborted;
            }
            let Some(planned) = self.summary_routes(&template) else { return Summary::Failed };
            if let Some(summary) = self.first_summary(&planned, &template, ctl).await {
                return summary;
            }
        }
        Summary::Failed
    }

    /// The routes to ask, the best one first.
    fn summary_routes(&self, template: &ChatRequest) -> Option<Vec<PlannedRoute>> {
        let candidates = self.summary_candidates();
        if candidates.is_empty() {
            tracing::info!(agent = %self.spec.agent, "no route for the compaction summary");
            return None;
        }
        match self.plan_routes_from(candidates, template, &plain(), Some(&SUMMARY_TOKENS), false) {
            Ok(planned) => Some(planned),
            Err(error) => {
                tracing::info!(agent = %self.spec.agent, error = %error, "no route for the compaction summary");
                None
            }
        }
    }

    /// Asks the `planned` routes in turn. `None` when another try may bring a summary.
    async fn first_summary(&mut self, planned: &[PlannedRoute], template: &ChatRequest, ctl: &Ctl) -> Option<Summary> {
        for (pos, candidate) in planned.iter().enumerate() {
            let last = pos + 1 == planned.len();
            match self.ask_for_summary(candidate, template, last, ctl).await {
                Tried::Ended(summary) => return Some(summary),
                Tried::Next => {}
                Tried::Again => return None,
            }
        }
        None
    }

    async fn ask_for_summary(
        &mut self,
        candidate: &PlannedRoute,
        template: &ChatRequest,
        last: bool,
        ctl: &Ctl,
    ) -> Tried {
        let route = &candidate.route;
        if ctl.stop.is_cancelled() || ctl.abort.is_cancelled() {
            return Tried::Ended(Summary::Aborted);
        }
        if route.breaker.cooldown_remaining().is_some() {
            if !last {
                return Tried::Next;
            }
            tracing::info!(agent = %self.spec.agent, provider = %route.provider.id(), model = %route.model, "the summary route is cooling down");
            return Tried::Ended(Summary::Failed);
        }
        let Some(req) = Self::request_with(template, route, candidate.max_tokens) else { return Tried::Next };
        let Some(probe) = admitted(route, ctl).await else { return Tried::Ended(Summary::Aborted) };
        let slots: Arc<dyn SlotSource> = Arc::new(self.slots(route, ctl));
        let asked = Asked::of(route, &req);
        let started = start(&self.caller, route, UsageRole::Summary, self.ticket().priority, req, ctl, slots).await;
        let is_stopped = |started: &Result<EventStream, ProviderError>| {
            (ctl.abort.is_cancelled() || ctl.stop.is_cancelled()) && matches!(started, Err(ProviderError::Cancelled))
        };
        let Some(started) = started.filter(|started| !is_stopped(started)) else {
            if probe {
                route.breaker.abandon_probe();
            }
            return Tried::Ended(Summary::Aborted);
        };
        match started {
            Ok(events) => self.read_summary(&asked, events, ctl).await,
            // Not started: the provider layer booked whatever it was billed.
            Err(error) => self.summary_not_started(&asked, &error, last),
        }
    }

    fn summary_not_started(&mut self, asked: &Asked<'_>, error: &ProviderError, last: bool) -> Tried {
        let Asked { route, key, .. } = asked;
        tracing::info!(agent = %self.spec.agent, error = %error, "the compaction summary failed");
        let kind = reply::classify_start(error).kind;
        self.note_failed_start(route, key, error, kind);
        if let Some(wait) = route_cooldown(error) {
            route.breaker.cool_down(wait);
        }
        if !matches!(kind, BadKind::Refused | BadKind::Overflow) {
            self.sticky = None;
        }
        if may_go_elsewhere(error, kind) && !last {
            return Tried::Next;
        }
        if matches!(error, ProviderError::Cancelled) {
            return Tried::Ended(Summary::Aborted);
        }
        // A model limit or an out-of-quota wait is not retried immediately: the
        // route cooldown holds it, and the plainer digest stands in for now.
        if error.is_model_limited()
            || error.retry_after().is_some_and(|wait| wait > MAX_RETRY_PAUSE)
            || !error.is_retryable()
        {
            return Tried::Ended(Summary::Failed);
        }
        Tried::Again
    }

    /// Reads the answer to its end and books it.
    async fn read_summary(&mut self, asked: &Asked<'_>, events: EventStream, ctl: &Ctl) -> Tried {
        let Asked { route, key, ceiling, sent } = asked;
        let collected = reply::collect(events, |_| {}).await;
        let billed = collected.billed(*ceiling);
        let nobodys_fault = matches!(&collected, Collected::Failed { error, .. } if is_nobodys_fault(error));
        let cut = self.was_cut(route, *sent, &collected).is_some();
        // A summary answer is plain text (no tool call), so it is accepted from a Done
        // stream directly rather than through the turn classifier.
        let (text, bad) = match collected {
            Collected::Done(r) if !r.text.trim().is_empty() => (Some(r.text), None),
            other => (None, reply::classify(other).err()),
        };
        if let Some(u) = billed {
            let key = self.caller.key(route.provider.id());
            self.journal.usage(UsageRole::Summary, route.provider.id(), &route.model, key.as_deref(), &u).await;
        }
        if ctl.abort.is_cancelled() {
            return Tried::Ended(Summary::Aborted);
        }
        if cut {
            return Tried::Ended(Summary::Cut);
        }
        if let Some(text) = text {
            self.note_answer(route, key);
            return Tried::Ended(Summary::Text(text));
        }
        if let Some(bad) = bad {
            self.bad_summary(asked, &bad, nobodys_fault);
        }
        Tried::Again
    }

    /// Holds an answer without a summary against its route.
    fn bad_summary(&mut self, asked: &Asked<'_>, bad: &Bad, nobodys_fault: bool) {
        let Asked { route, key, .. } = asked;
        self.note_bad_answer(route, key, bad.kind, nobodys_fault);
        if bad.kind == BadKind::ModelLimited {
            route.breaker.cool_down(bad.retry_after.unwrap_or(DEFAULT_MODEL_WAIT).min(MAX_ROUTE_COOLDOWN));
        }
        self.sticky = None;
    }
}
