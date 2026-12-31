//! What one model request waited for and how it went: its log line, the measured pace of its
//! model, and the session it serves.
//!
//! Every request that goes through a [`LimitedProvider`](crate::LimitedProvider) (or a pool of
//! them) logs one `model request` line when it ends, however it ends.

use crate::{EventStream, ProviderError};
use andaime_core::{FinishReason, StreamEvent, Usage, UsageRole};
use futures::StreamExt;
use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;
use tokio::time::Instant;

/// The answer a pace is given for, in output tokens.
const PACE_TOKENS: f64 = 1000.0;
/// How much the newest request weighs in the moving average.
const PACE_WEIGHT: f64 = 0.25;
/// A pace is forgotten this long after its last request: the provider may be faster by now.
const PACE_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// The session a request serves. Its [`on_behalf_of`] scope tells the provider layer the agent,
/// for the request's log line, and lets a key pool keep the session on one key: the provider's
/// prompt cache is per key.
#[derive(Debug)]
pub struct Caller {
    agent: String,
    /// What it asks for: the piece of work, or what else it is at.
    about: String,
    /// The key the session last used, by the pool's provider id.
    keys: Mutex<HashMap<String, String>>,
}

impl Caller {
    #[must_use]
    pub fn new(agent: impl Into<String>) -> Arc<Self> {
        Self::about(agent, "")
    }

    /// A caller at work on `what`, such as `T-012 plan picker`: of a piece its id is told in the log, not its title.
    #[must_use]
    pub fn about(agent: impl Into<String>, what: &str) -> Arc<Self> {
        let piece = what.split_whitespace().next().filter(|word| word.starts_with("T-"));
        let about = piece.unwrap_or(what).to_owned();
        Arc::new(Self { agent: agent.into(), about, keys: Mutex::new(HashMap::new()) })
    }

    fn keys(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.keys.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// The key of the pool `provider` this session is on, if any.
    #[must_use]
    pub fn key(&self, provider: &str) -> Option<String> {
        self.keys().get(provider).cloned()
    }

    /// Puts the session on `key` of the pool `provider`; `None` leaves its next request free to
    /// take any key.
    pub fn set_key(&self, provider: &str, key: Option<&str>) {
        match key {
            Some(key) => self.keys().insert(provider.to_owned(), key.to_owned()),
            None => self.keys().remove(provider),
        };
    }
}

tokio::task_local! {
    static CALLER: Arc<Caller>;
}

/// Runs `f` with the requests it starts made for `caller`.
pub async fn on_behalf_of<F: Future>(caller: Arc<Caller>, f: F) -> F::Output {
    CALLER.scope(caller, f).await
}

/// The caller of the [`on_behalf_of`] scope this runs in, if any.
#[must_use]
pub fn caller() -> Option<Arc<Caller>> {
    CALLER.try_with(Arc::clone).ok()
}

/// How fast each model of a provider answered lately, waits before the start not counted.
#[derive(Debug, Default)]
pub(crate) struct Paces(Mutex<HashMap<String, Pace>>);

/// Moving averages over a model's recent requests.
#[derive(Clone, Copy, Debug)]
struct Pace {
    /// Seconds from the request to its first output.
    first: f64,
    /// Seconds from the first output to the end.
    writing: f64,
    /// Output tokens. The two sums give the time per token, so a long answer counts for more.
    tokens: f64,
    at: Instant,
}

impl Paces {
    fn paces(&self) -> MutexGuard<'_, HashMap<String, Pace>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, model: &str, first: Duration, writing: Duration, output_tokens: u64) {
        let now = Instant::now();
        let new =
            Pace { first: first.as_secs_f64(), writing: writing.as_secs_f64(), tokens: output_tokens as f64, at: now };
        let mut paces = self.paces();
        let old = paces.get(model).filter(|p| now.saturating_duration_since(p.at) < PACE_MAX_AGE);
        let pace = old.map_or(new, |old| {
            let mix = |old: f64, new: f64| old + (new - old) * PACE_WEIGHT;
            Pace {
                first: mix(old.first, new.first),
                writing: mix(old.writing, new.writing),
                tokens: mix(old.tokens, new.tokens),
                at: now,
            }
        });
        paces.insert(model.to_owned(), pace);
    }

    /// How long a 1,000-token answer of `model` takes; `None` without a recent request.
    pub(crate) fn of(&self, model: &str) -> Option<Duration> {
        let now = Instant::now();
        let pace = self.paces().get(model).copied()?;
        if now.saturating_duration_since(pace.at) >= PACE_MAX_AGE {
            return None;
        }
        let writing = if pace.tokens > 0.0 { pace.writing / pace.tokens * PACE_TOKENS } else { 0.0 };
        Duration::try_from_secs_f64(pace.first + writing).ok()
    }
}

/// What a request is doing, for the time it spends there.
#[derive(Clone, Copy, Debug)]
enum Phase {
    /// Waiting for an execution slot.
    Slot,
    /// Waiting for the limiter: a permit and a start token.
    Start,
    /// Out at the provider, or backing off between attempts.
    Other,
}

/// One request on its way, over all its attempts. It logs its line once, when it ends or is
/// dropped.
#[derive(Debug)]
pub struct RequestTrace {
    role: UsageRole,
    agent: String,
    about: String,
    provider: String,
    /// The key of the last attempt, by name.
    key: String,
    model: String,
    asked: Instant,
    attempts: u32,
    phase: Phase,
    since: Instant,
    slot_wait: Duration,
    limiter_wait: Duration,
    /// When the last attempt went out, and when its first output came.
    sent: Option<Instant>,
    first: Option<Instant>,
    /// Bytes of what the model thought, and of what it wrote: text and tool calls.
    thought: usize,
    written: usize,
    /// When the last piece of the answer came.
    newest: Option<Instant>,
    usage: Option<Usage>,
    paces: Option<Arc<Paces>>,
    /// The account refused the last attempt for its limit.
    refused: bool,
    logged: bool,
}

impl RequestTrace {
    /// A request for `model` of `provider`, asked for now, in the scopes this runs in
    /// ([`booked_to`](crate::booked_to), [`on_behalf_of`]).
    #[must_use]
    pub fn new(provider: &str, model: &str) -> Self {
        let now = Instant::now();
        Self {
            role: crate::booked_role(),
            agent: caller().map_or_else(String::new, |c| c.agent.clone()),
            about: caller().map_or_else(String::new, |c| c.about.clone()),
            provider: provider.to_owned(),
            key: String::new(),
            model: model.to_owned(),
            asked: now,
            attempts: 0,
            phase: Phase::Other,
            since: now,
            slot_wait: Duration::ZERO,
            limiter_wait: Duration::ZERO,
            sent: None,
            first: None,
            thought: 0,
            written: 0,
            newest: None,
            usage: None,
            paces: None,
            refused: false,
            logged: false,
        }
    }

    fn enter(&mut self, phase: Phase) {
        let now = Instant::now();
        let spent = now.saturating_duration_since(self.since);
        match self.phase {
            Phase::Slot => self.slot_wait += spent,
            Phase::Start => self.limiter_wait += spent,
            Phase::Other => {}
        }
        self.phase = phase;
        self.since = now;
    }

    /// The request waits for its slot; `waited` is what an outer wrapper already waited for it.
    pub(crate) fn wait_for_slot(&mut self, waited: Duration) {
        self.enter(Phase::Slot);
        self.slot_wait += waited;
    }

    /// An attempt on `key` waits for the limiter.
    pub(crate) fn wait_for_start(&mut self, key: &str) {
        self.enter(Phase::Start);
        self.attempts += 1;
        key.clone_into(&mut self.key);
        (self.sent, self.first, self.usage) = (None, None, None);
    }

    /// The attempt goes out; its speed counts in `paces`.
    pub(crate) fn sent(&mut self, paces: &Arc<Paces>) {
        self.enter(Phase::Other);
        self.sent = Some(Instant::now());
        self.paces = Some(Arc::clone(paces));
    }

    /// The attempt's first output came.
    pub(crate) fn first_output(&mut self) {
        self.first = Some(Instant::now());
    }

    /// The attempt failed. One that timed out counts for its route's pace with the time it took:
    /// a route that hangs must not pass for one nobody has measured.
    pub(crate) fn attempt_failed(&mut self, error: &ProviderError) {
        self.refused = error.is_rate_limited();
        if let (ProviderError::IdleTimeout(_), Some(paces), Some(sent)) = (error, &self.paces, self.sent) {
            paces.record(&self.model, sent.elapsed(), Duration::ZERO, 0);
        }
    }

    /// Whether the last attempt had its turn for nothing: the account refused it for its limit.
    pub(crate) fn was_refused(&self) -> bool {
        self.refused
    }

    /// The request failed for good, before its stream reached the caller.
    pub fn failed(&mut self, error: &ProviderError) {
        self.log(error);
    }

    /// The answer is complete.
    fn finished(&mut self, reason: FinishReason) {
        if let (Some(paces), Some(sent), Some(first), Some(usage)) = (&self.paces, self.sent, self.first, self.usage)
            && usage.output_tokens > 0
        {
            let to_first = first.saturating_duration_since(sent);
            paces.record(&self.model, to_first, first.elapsed(), usage.output_tokens);
        }
        self.log(match reason {
            FinishReason::Length => &"cut off by the output limit",
            FinishReason::ContentFilter => &"stopped by the content filter",
            FinishReason::Stop | FinishReason::ToolCalls | FinishReason::Other => &"ok",
        });
    }

    /// Follows the answer to its end, for the log line and the pace.
    pub fn follow(mut self, events: EventStream) -> EventStream {
        let mut inner = events;
        futures::stream::poll_fn(move |cx| {
            let item = inner.as_mut().poll_next(cx);
            match &item {
                Poll::Ready(Some(Ok(StreamEvent::Usage { usage }))) => self.usage = Some(*usage),
                Poll::Ready(Some(Ok(StreamEvent::Finish { reason }))) => self.finished(*reason),
                Poll::Ready(Some(Err(error))) => {
                    self.attempt_failed(error);
                    self.log(error);
                }
                Poll::Ready(None) => self.log(&ProviderError::Incomplete),
                Poll::Ready(Some(Ok(piece))) => self.came(piece),
                Poll::Pending => {}
            }
            item
        })
        .fuse()
        .boxed()
    }

    /// A piece of the answer came.
    fn came(&mut self, piece: &StreamEvent) {
        self.newest = Some(Instant::now());
        let (thought, written) = match piece {
            StreamEvent::ReasoningDelta { text } => (text.len(), 0),
            StreamEvent::TextDelta { text } => (0, text.len()),
            StreamEvent::ToolCallArgsDelta { delta, .. } => (0, delta.len()),
            StreamEvent::ToolCallStart { .. } | StreamEvent::Usage { .. } | StreamEvent::Finish { .. } => (0, 0),
        };
        self.thought = self.thought.saturating_add(thought);
        self.written = self.written.saturating_add(written);
    }

    fn log(&mut self, outcome: &dyn Display) {
        if self.logged {
            return;
        }
        self.logged = true;
        self.enter(Phase::Other);
        let usage = self.usage.unwrap_or_default();
        let first_token = self.sent.zip(self.first).map(|(sent, first)| first.saturating_duration_since(sent));
        tracing::info!(
            role = self.role.as_str(),
            agent = %self.agent,
            provider = %self.provider,
            key = %self.key,
            model = %self.model,
            attempts = self.attempts,
            slot_wait_ms = self.slot_wait.as_millis(),
            limiter_wait_ms = self.limiter_wait.as_millis(),
            first_token_ms = first_token.map(|d| d.as_millis()),
            thought_bytes = self.thought,
            written_bytes = self.written,
            silent_ms = self.newest.or(self.sent).map(|at| at.elapsed().as_millis()),
            total_ms = self.asked.elapsed().as_millis(),
            output_tokens = usage.output_tokens,
            input_tokens = usage.input_tokens,
            cached_tokens = usage.cache_read_tokens,
            about = %self.about,
            outcome = %outcome,
            "model request"
        );
    }
}

impl Drop for RequestTrace {
    fn drop(&mut self) {
        self.log(&"dropped by the caller");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = "qwen";

    #[tokio::test(start_paused = true)]
    async fn a_pace_averages_recent_requests_and_is_forgotten() {
        let paces = Paces::default();
        assert_eq!(paces.of(MODEL), None, "nothing measured yet");
        // Two seconds to the first output, then 500 tokens in five: twelve for a thousand.
        paces.record(MODEL, Duration::from_secs(2), Duration::from_secs(5), 500);
        assert_eq!(paces.of(MODEL), Some(Duration::from_secs(12)));
        assert_eq!(paces.of("another"), None, "one model's pace says nothing about another's");
        // Slower requests move it, but one does not decide it.
        paces.record(MODEL, Duration::from_secs(2), Duration::from_secs(20), 500);
        let after_one = paces.of(MODEL).unwrap();
        assert!(after_one > Duration::from_secs(12) && after_one < Duration::from_secs(25), "{after_one:?}");
        for _ in 0..30 {
            paces.record(MODEL, Duration::from_secs(2), Duration::from_secs(20), 500);
        }
        assert!(paces.of(MODEL).unwrap() > Duration::from_secs(41));
        tokio::time::advance(PACE_MAX_AGE).await;
        assert_eq!(paces.of(MODEL), None, "forgotten");
        paces.record(MODEL, Duration::from_secs(1), Duration::from_secs(1), 1000);
        assert_eq!(paces.of(MODEL), Some(Duration::from_secs(2)), "a new measurement starts afresh");
    }

    #[test]
    fn a_caller_keeps_a_key_per_pool() {
        let caller = Caller::new("builder-01");
        assert_eq!(caller.key("driftwood"), None);
        caller.set_key("driftwood", Some("k1"));
        caller.set_key("other", Some("k9"));
        assert_eq!(caller.key("driftwood").as_deref(), Some("k1"));
        caller.set_key("driftwood", None);
        assert_eq!((caller.key("driftwood"), caller.key("other").as_deref()), (None, Some("k9")));
    }
}
