//! A [`Provider`] whose every attempt, retries included, starts through a [`Limiter`].
//!
//! Each attempt takes its execution slot first, then its permit and start token from the limiter:
//! only a request that can go out holds a stream of the account, and a start token is spent right
//! before the start it paces.
//!
//! Retrying happens here, and only before the stream produced output. Each attempt waits for a
//! start token and a permit like any request; how long it waits first depends on why the last
//! one failed:
//!
//! - **The account sent too fast** (429): the limiter's pause, exactly `Retry-After` plus a
//!   little jitter, and its reduced start rate. Nothing more here: the limit is per second.
//! - **The model's shared limit** (`provider_usage_limit_exceeded`): the error's own longer wait,
//!   here, without touching the account's rate. A caller that would rather switch model sets
//!   `max_attempts` low and checks [`ProviderError::is_model_limited`].
//! - **An empty reply**: no wait, at most twice.
//! - **Anything else retryable** (a proxy's 502, a reset connection): `Retry-After` plus jitter
//!   when the server gave one, else an exponential backoff with a low cap.
//!
//! A failure after output is passed on: redoing such a turn is the agent loop's decision, and
//! its next request goes through the limiter like any other.
//!
//! The caller never sees a failed attempt's stream, so it cannot count what that attempt cost:
//! its usage goes to the [`UsageSink`], if one is set, here. Every attempt that was sent is booked
//! exactly once: by the sink when it failed before its output or the caller dropped the request
//! while it was out, by the caller when its stream was handed over.
//!
//! - **Reported**: what the server reported, when it did.
//! - **Never billed**: nothing, when the request cannot have been billed
//!   ([`ProviderError::never_billed`]): no connection, or the server refused it with a status.
//! - **Anything else**: the request's [`Ceiling`], the most it can have cost: a stream cut short,
//!   a timeout waiting for the answer, an empty reply without usage, the caller cancelling or
//!   dropping the request while it was out.
//!
//! A request dropped while it waits for a permit or between attempts has nothing out and books
//! nothing more. The sink learns whom the attempt served from the [`booked_to`] scope the request
//! was started in.

mod booking;
mod estimate;
mod slot;
#[cfg(test)]
mod testkit;

pub use booking::{UsageSink, booked_role, booked_to};
pub use estimate::{
    IMAGE_TOKENS, estimate_output_tokens, estimate_prompt_tokens, estimate_prompt_tokens_for, estimate_text_tokens,
    estimate_tokens, estimate_tokens_for,
};
pub use slot::Slot;

use crate::ceiling::{Arrived, Ceiling};
use crate::limiter::{Lane, Limiter, MAX_PAUSE, Permit, jitter};
use crate::trace::{Paces, RequestTrace};
use crate::{EventStream, Provider, ProviderError, ProviderLoad, SlotSource};
use andaime_core::{ChatRequest, StreamEvent, Usage, UsageRole};
use async_trait::async_trait;
use futures::StreamExt;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Retries of a request whose answers keep coming back empty.
pub(crate) const MAX_EMPTY_RETRIES: u32 = 2;
/// First backoff ceiling after a failure without `Retry-After`; it doubles per attempt.
const BACKOFF_BASE: Duration = Duration::from_millis(250);
/// Largest backoff ceiling.
const BACKOFF_CAP: Duration = Duration::from_secs(4);
/// Most `Usage` events held while waiting for a stream's first output.
const MAX_HELD_EVENTS: usize = 8;
/// The longest server-requested wait the limiter pauses for; a longer `Retry-After` means the
/// account is out of quota, not busy, and the error is returned to the caller at once.
pub const MAX_RETRY_PAUSE: Duration = MAX_PAUSE;

/// The wait before retrying a failure that is not a rate limit, using the same rules as
/// [`LimitedProvider`]: the server's `Retry-After` plus jitter when it gave one, else an
/// exponential backoff with a low cap. A pool provider uses this across key attempts.
#[must_use]
pub fn retry_delay(error: &ProviderError, attempt: u32) -> Duration {
    error.retry_after().map_or_else(|| backoff(attempt), |wait| wait + jitter())
}

/// A provider wrapped in its account's limiter, for one lane.
pub struct LimitedProvider {
    inner: Arc<dyn Provider>,
    limiter: Arc<Limiter>,
    lane: Lane,
    max_attempts: u32,
    sink: Option<Arc<dyn UsageSink>>,
    /// The name of the key it sends, for the log.
    key: String,
    /// The selected key's configured id, carried to the [`UsageSink`]; `None` for a legacy
    /// provider without explicit keys.
    usage_key: Option<String>,
    /// How fast each model answered lately.
    paces: Arc<Paces>,
}

impl std::fmt::Debug for LimitedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LimitedProvider")
            .field("provider", &self.inner.id())
            .field("account", &self.limiter.account())
            .field("lane", &self.lane)
            .field("max_attempts", &self.max_attempts)
            .field("books_failed_attempts", &self.sink.is_some())
            .finish_non_exhaustive()
    }
}

/// A failed attempt, with what its server reported using before it failed.
struct Failure {
    error: ProviderError,
    /// Every token the server reported, for the limiter.
    used: u64,
    /// The last usage the server reported.
    usage: Option<Usage>,
}

impl Failure {
    /// Before the stream started: no connection, or no answer, or an error status.
    fn before_stream(error: ProviderError) -> Self {
        Self { error, used: 0, usage: None }
    }

    /// What the attempt is billed, at most: the usage its server reported; nothing when it
    /// cannot have been billed; else the request's ceiling. An empty reply's server said it was
    /// done, so it wrote nothing more; anything else may have run on unseen.
    fn billed(&self, ceiling: Ceiling) -> Option<Usage> {
        if self.usage.is_some() {
            return self.usage;
        }
        if self.error.never_billed() {
            return None;
        }
        let finished = matches!(self.error, ProviderError::EmptyReply);
        Some(ceiling.unreported(Arrived { finished, ..Arrived::default() }))
    }
}

/// One attempt while it is out: sent, its stream not yet handed to the caller nor its failure
/// booked. Dropped like that (the caller dropped the request), it books the attempt: what the
/// server reported, if anything, else the request's ceiling.
struct Out<'a> {
    sink: Option<&'a dyn UsageSink>,
    role: UsageRole,
    provider: &'a str,
    model: &'a str,
    /// The selected key's configured id; `None` for a legacy provider.
    key: Option<&'a str>,
    ceiling: Ceiling,
    /// The last usage the server reported.
    reported: Option<Usage>,
    /// Booked, or handed to the caller to book: nothing more to do.
    settled: bool,
}

impl Out<'_> {
    /// Books what a failed attempt was billed, if anything.
    fn fail(&mut self, usage: Option<Usage>) {
        self.settled = true;
        if let (Some(sink), Some(usage)) = (self.sink, usage) {
            sink.book(self.role, self.provider, self.model, self.key, &usage);
        }
    }

    /// The stream goes to the caller, who books it.
    fn hand_over(&mut self) {
        self.settled = true;
    }
}

impl Drop for Out<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let usage = self.reported.unwrap_or_else(|| self.ceiling.most());
        tracing::debug!(provider = %self.provider, model = %self.model, "a request dropped while out: booked at most");
        if let Some(sink) = self.sink {
            sink.book(self.role, self.provider, self.model, self.key, &usage);
        }
    }
}

impl LimitedProvider {
    /// `inner` must not retry on its own. `max_attempts` counts the first try: 1 means no
    /// retries (0 is treated as 1).
    #[must_use]
    pub fn new(inner: Arc<dyn Provider>, limiter: Arc<Limiter>, lane: Lane, max_attempts: u32) -> Self {
        Self {
            inner,
            limiter,
            lane,
            max_attempts: max_attempts.max(1),
            sink: None,
            key: "default".to_owned(),
            usage_key: None,
            paces: Arc::default(),
        }
    }

    /// Names the key `inner` sends, for the log and for the usage it books: its configured id,
    /// never the key itself. Legacy providers without explicit keys never call it, so their
    /// bookings carry no key.
    #[must_use]
    pub fn with_key_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.usage_key = Some(name.clone());
        self.key = name;
        self
    }

    /// Books the usage of failed attempts, which the caller never sees, in `sink`.
    #[must_use]
    pub fn with_usage_sink(mut self, sink: Arc<dyn UsageSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    #[must_use]
    pub fn limiter(&self) -> &Arc<Limiter> {
        &self.limiter
    }

    /// Sends one attempt: the inner stream with its first output (or its end) already in hand, or
    /// why it failed. `Usage` alone is not output: an empty reply reports usage, then fails.
    async fn first_output(
        &self,
        req: ChatRequest,
        cancel: &CancellationToken,
        out: &mut Out<'_>,
    ) -> Result<EventStream, Failure> {
        let mut stream = self.inner.stream(req, cancel.clone()).await.map_err(Failure::before_stream)?;
        let mut held = Vec::new();
        let mut used = 0u64;
        let mut last = None;
        let failed = |error, used, usage| Failure { error, used, usage };
        loop {
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(failed(ProviderError::Cancelled, used, last)),
                next = stream.next() => next,
            };
            let event = match next {
                Some(Ok(event)) => event,
                Some(Err(error)) => return Err(failed(error, used, last)),
                // A stream must end with Finish or an error; one that just ends was cut.
                None => return Err(failed(ProviderError::Incomplete, used, last)),
            };
            if let StreamEvent::Usage { usage } = &event
                && held.len() < MAX_HELD_EVENTS
            {
                used = used.saturating_add(usage.total());
                last = Some(*usage);
                out.reported = last;
                held.push(event);
                continue;
            }
            held.push(event);
            return Ok(futures::stream::iter(held.into_iter().map(Ok)).chain(stream).boxed());
        }
    }

    /// How long to wait before attempt `attempt + 1` after `error`, or `None` to give up.
    fn retry_wait(&self, error: &ProviderError, attempt: u32, empty_replies: &mut u32) -> Option<Duration> {
        if !error.is_retryable() || attempt >= self.max_attempts {
            return None;
        }
        // A model over its usage limit is the caller's signal to switch model (fallback or
        // another pool route) now: waiting here only stalls the agent and the control lane.
        if error.is_model_limited() {
            return None;
        }
        // A server asking for a longer wait than the limiter takes is out of quota, not busy:
        // the caller hears it now instead of after every attempt failed the same way.
        if error.retry_after().is_some_and(|wait| wait > MAX_PAUSE) {
            return None;
        }
        if matches!(error, ProviderError::EmptyReply) {
            *empty_replies += 1;
            return (*empty_replies <= MAX_EMPTY_RETRIES).then_some(Duration::ZERO);
        }
        if error.is_rate_limited() {
            // The limiter pauses every start of the account and queues this retry under the
            // (possibly lowered) effective concurrency cap; waiting here too would double it.
            return Some(Duration::ZERO);
        }
        Some(error.retry_after().map_or_else(|| backoff(attempt), |wait| wait + jitter()))
    }

    /// One attempt on `slot`, without a retry: waits for its permit and start token, sends the
    /// request, books what a failed one was billed, and tells the limiter of a rate limit. A
    /// failed attempt gives its slot back at once. For a pool, which retries across its keys
    /// itself; everyone else starts requests with [`Provider::stream`].
    ///
    /// # Errors
    /// The attempt failed before its first output, or was cancelled or withdrawn.
    pub async fn attempt(
        &self,
        req: &ChatRequest,
        cancel: &CancellationToken,
        slot: Slot,
        trace: &mut RequestTrace,
    ) -> Result<EventStream, ProviderError> {
        trace.wait_for_start(&self.key);
        let send_reasoning = self.inner.sends_reasoning();
        let (estimate, again) = (estimate_tokens_for(req, send_reasoning), trace.was_refused());
        let turn = async {
            match again {
                true => self.limiter.acquire_again(self.lane, estimate).await,
                false => self.limiter.acquire(self.lane, estimate).await,
            }
        };
        let mut permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            () = slot.withdrawn() => return Err(ProviderError::Cancelled),
            permit = turn => permit,
        };
        slot.goes_out();
        trace.sent(&self.paces);
        let ceiling = Ceiling::of_for(req, send_reasoning);
        let mut out = Out {
            sink: self.sink.as_deref(),
            // Read inside the caller's scope: an attempt dropped later books to it too.
            role: booked_role(),
            provider: self.inner.id(),
            model: &req.model,
            key: self.usage_key.as_deref(),
            ceiling,
            reported: None,
            settled: false,
        };
        let failure = match self.first_output(req.clone(), cancel, &mut out).await {
            Ok(stream) => {
                out.hand_over();
                trace.first_output();
                self.limiter.on_success();
                return Ok(slot.hold(guard(stream, permit)));
            }
            Err(failure) => failure,
        };
        // The slot is not held while the failed attempt is booked, backed off and retried.
        drop(slot);
        out.fail(failure.billed(ceiling));
        drop(out);
        let Failure { error, used, .. } = failure;
        trace.attempt_failed(&error);
        // A failed start used what its server reported, usually nothing: the rest of the
        // reservation comes back. A cancelled one may have run on the server for a while, so
        // it keeps its estimate.
        if !matches!(error, ProviderError::Cancelled) {
            permit.record_tokens(used);
        }
        drop(permit);
        if error.is_rate_limited() {
            self.limiter.on_rate_limit_error(&error);
        }
        Err(error)
    }

    /// One request through the limiter and retries, taking an execution slot from `slots` (or
    /// from an outer wrapper's lease) for each attempt.
    async fn run(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        let mut trace = RequestTrace::new(self.inner.id(), &req.model);
        let mut attempt = 0u32;
        let mut empty_replies = 0u32;
        let error = loop {
            attempt += 1;
            let tried = match Slot::take(slots.as_ref(), &cancel, &mut trace).await {
                Ok(slot) => self.attempt(&req, &cancel, slot, &mut trace).await,
                Err(error) => Err(error),
            };
            let error = match tried {
                Ok(stream) => return Ok(trace.follow(stream)),
                Err(error) => error,
            };
            let Some(wait) = self.retry_wait(&error, attempt, &mut empty_replies) else { break error };
            tracing::warn!(
                provider = %self.inner.id(),
                attempt,
                max_attempts = self.max_attempts,
                wait_ms = wait.as_millis(),
                error = %error,
                "retrying a model request"
            );
            if !wait.is_zero() {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break ProviderError::Cancelled,
                    () = tokio::time::sleep(wait) => {}
                }
            }
        };
        trace.failed(&error);
        Err(error)
    }
}

#[async_trait]
impl Provider for LimitedProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn sends_reasoning(&self) -> bool {
        self.inner.sends_reasoning()
    }

    fn stream_capacity(&self) -> Option<u32> {
        Some(self.limiter.effective_concurrency())
    }

    fn load(&self) -> ProviderLoad {
        let s = self.limiter.snapshot();
        ProviderLoad {
            in_use: s.in_use,
            queued: self.limiter.ahead(self.lane),
            paused_ms: s.paused_ms,
            start_wait_ms: u64::try_from(self.limiter.start_wait(self.lane).as_millis()).unwrap_or(u64::MAX),
            requests: s.requests,
            // The cap in force, not the configured one: a provider that states a smaller
            // concurrency limit must not be scored as if it still had the configured streams.
            capacity: self.limiter.effective_concurrency(),
        }
    }

    fn pace(&self, model: &str) -> Option<Duration> {
        self.paces.of(model)
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.run(req, cancel, None).await
    }

    async fn stream_with_slot(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        self.run(req, cancel, slots).await
    }
}

/// Holds the permit while the stream runs and books the usage it reports against the token
/// reservation. The permit is released at the stream's last event (`None`) or error, or when
/// the stream is dropped, not at `Finish`: a strict provider can still be closing its previous
/// request while trailing events arrive. A rate limit reported after output is fed back to the
/// account's limiter so the next start waits for it.
fn guard(stream: EventStream, permit: Permit) -> EventStream {
    let limiter = Arc::clone(permit.limiter());
    let mut inner = stream;
    let mut permit = Some(permit);
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        match &item {
            Poll::Ready(None) => drop(permit.take()),
            Poll::Ready(Some(Ok(StreamEvent::Usage { usage }))) => {
                if let Some(p) = permit.as_mut() {
                    p.record_tokens(usage.total());
                }
            }
            Poll::Ready(Some(Err(error))) => {
                let rate_limited = error.is_rate_limited();
                // Release the permit before feeding the limiter: a concurrency 429 lowers the cap
                // using the requests still in flight, which excludes the failing one.
                drop(permit.take());
                if rate_limited {
                    limiter.on_rate_limit_error(error);
                }
            }
            _ => {}
        }
        item
    })
    .fuse()
    .boxed()
}

/// Exponential backoff with equal jitter: between half and all of
/// `BACKOFF_BASE * 2^(attempt-1)`, capped at [`BACKOFF_CAP`]. The floor keeps a retry from
/// hitting a failing server again at once; the jitter keeps retries from lining up.
fn backoff(attempt: u32) -> Duration {
    use rand::RngExt as _;
    let ceiling = BACKOFF_BASE.saturating_mul(1u32 << attempt.saturating_sub(1).min(16)).min(BACKOFF_CAP);
    ceiling.mul_f64(rand::rng().random_range(0.5..=1.0))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod retry_tests;

#[cfg(test)]
mod trace_tests;
