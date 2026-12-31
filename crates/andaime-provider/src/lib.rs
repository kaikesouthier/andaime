//! Andaime's model provider layer: one OpenAI-compatible streaming client, and the per-account
//! limiter that every model request of the machine goes through.
//!
//! - [`Provider`] is what an agent calls: a [`ChatRequest`] in, a stream of [`StreamEvent`]s out.
//!   [`OpenAiClient`] implements it over `POST {base_url}/chat/completions` with server-sent
//!   events.
//! - [`Limiter`] paces the request starts of one provider account (every key and model of it):
//!   a start-token bucket with AIMD rate control after 429s, a concurrency cap, an optional token
//!   budget. [`LimitedProvider`] wraps a provider so that every attempt, retries included, starts
//!   through its account's limiter, and books what each attempt its caller never sees was billed.
//! - [`Ceiling`] is the most a request can be billed: what an attempt is booked at when its
//!   provider reported no usage, so a paid account's budget can only count high.
//!
//! The client never retries on its own. A retry must take a fresh start token, or the agents
//! sharing an account would all retry at once right after it said "slow down".
//!
//! ```no_run
//! use andaime_provider::{Lane, LimitedProvider, Limiter, Limits, OpenAiClient, OpenAiConfig, Provider, Secret};
//! use futures::StreamExt;
//! use std::sync::Arc;
//! use tokio_util::sync::CancellationToken;
//!
//! # async fn run(request: andaime_core::ChatRequest, key: String) -> Result<(), Box<dyn std::error::Error>> {
//! let client = OpenAiClient::new(OpenAiConfig {
//!     api_key: Some(Secret::new(key)),
//!     ..OpenAiConfig::new("bulk", "https://api.example.com/v1")
//! })?;
//! // One limiter per account, shared by every provider of the account.
//! let account = Limiter::new("example-account", Limits::default())?;
//! let provider = LimitedProvider::new(Arc::new(client), account, Lane::Bulk, 4);
//! let mut events = provider.stream(request, CancellationToken::new()).await?;
//! while let Some(event) = events.next().await {
//!     let event = event?; // a failure after output: the agent loop decides what to do
//!     # let _ = event;
//! }
//! # Ok(())
//! # }
//! ```
//!
//! [`ChatRequest`]: andaime_core::ChatRequest
//! [`StreamEvent`]: andaime_core::StreamEvent

mod assemble;
mod balance;
mod ceiling;
mod error;
mod limited;
mod limiter;
mod openai;
mod redact;
mod share;
mod sse;
mod trace;
mod wire;

pub use balance::{BalanceClient, parse_usd_balance};
pub use ceiling::{
    ANSWER_FRAME, Arrived, CALL_FRAME, Ceiling, IMAGE_CEILING, MESSAGE_FRAME, REQUEST_FRAME, TOOL_FRAME,
    UNLIMITED_OUTPUT,
};
pub use error::ProviderError;
pub use limited::{
    IMAGE_TOKENS, LimitedProvider, MAX_RETRY_PAUSE, Slot, UsageSink, booked_role, booked_to, estimate_output_tokens,
    estimate_prompt_tokens, estimate_prompt_tokens_for, estimate_text_tokens, estimate_tokens, estimate_tokens_for,
    retry_delay,
};
pub use limiter::{Bound, Lane, LimitTelemetry, Limiter, LimiterSnapshot, Limits, LimitsError, Permit, RateCut};
pub use openai::{OpenAiClient, OpenAiConfig};
pub use redact::Secret;
pub use share::{Share, Turns, at_rank, current_share, on_share, with_rank, with_share};
pub use trace::{Caller, RequestTrace, caller, on_behalf_of};

use andaime_core::{ChatRequest, StreamEvent, ToolSpec};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The events of one completion, in order. It ends after exactly one
/// [`StreamEvent::Finish`], or after one error.
pub type EventStream = BoxStream<'static, Result<StreamEvent, ProviderError>>;

/// Whether a request's stored assistant reasoning goes on the wire to a provider whose
/// `send_reasoning` setting is `send_reasoning`: only when tools are offered, as the client
/// builds its body (`wire.rs`). Sizing, compaction and billing use this same rule.
#[must_use]
pub fn replays_reasoning(send_reasoning: bool, tools: &[ToolSpec]) -> bool {
    send_reasoning && !tools.is_empty()
}

/// How busy and healthy a provider is right now, for pool routing: requests in flight or waiting
/// for the limiter, and how soon it lets another one start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProviderLoad {
    /// Requests at the provider: holding a limiter permit, so starting or streaming.
    pub in_use: u32,
    /// Requests waiting for the limiter, for a permit or their start token, that go before one asked for
    /// now, for the share and at the rank this is asked. Each already holds its execution slot, when the
    /// provider's callers use slots.
    pub queued: u32,
    /// Time left in a 429 pause, in milliseconds; 0 when not paused.
    pub paused_ms: u64,
    /// How long a request asked for now would wait for its start token, in milliseconds: what is
    /// left of a pause, then a token for every request queued ahead and one for itself. A wait for
    /// a free stream is not in it (see `in_use` and `capacity`).
    pub start_wait_ms: u64,
    /// Request starts granted so far, retries included: a cumulative fairness tie-break.
    pub requests: u64,
    /// Effective concurrency the provider's limiter(s) allow, over the enabled keys; 0 when the
    /// provider reports no capacity (a test double or a simple wrapper).
    pub capacity: u32,
}

/// An execution slot held while a request starts and streams (for example, one of a provider
/// pool's streams). Dropping it gives the slot back.
pub trait SlotGuard: Send + Sync {}

/// Where a provider takes an execution slot. [`LimitedProvider`] takes one for each attempt,
/// before it asks the limiter for a start, and gives it back while it backs off between attempts.
#[async_trait]
pub trait SlotSource: Send + Sync {
    /// Waits for a slot; `None` when `cancel` fires first.
    async fn acquire(&self, cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>>;

    /// The request that has a slot of this source goes out now: it was its turn at the account too.
    fn goes_out(&self) {}

    /// Resolves once the request should not start any more although nobody cancelled it (its
    /// session was asked to stop): it ends an attempt that has its slot and still waits for its
    /// start. By default never.
    async fn withdrawn(&self) {
        std::future::pending::<()>().await;
    }
}

/// The slot held for an outer request, shared with a pacing provider nested in a wrapper so that
/// provider can give it back while it backs off and take it again to attempt.
pub(crate) struct SlotLease {
    source: Arc<dyn SlotSource>,
    cancel: CancellationToken,
    guard: Mutex<Option<Box<dyn SlotGuard>>>,
    /// How long the wrapper waited for the slot, until the nested provider has counted it.
    waited: Mutex<Duration>,
}

impl SlotLease {
    fn new(
        source: Arc<dyn SlotSource>,
        cancel: CancellationToken,
        guard: Box<dyn SlotGuard>,
        waited: Duration,
    ) -> Arc<Self> {
        Arc::new(Self { source, cancel, guard: Mutex::new(Some(guard)), waited: Mutex::new(waited) })
    }

    fn guard(&self) -> MutexGuard<'_, Option<Box<dyn SlotGuard>>> {
        self.guard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn source(&self) -> &Arc<dyn SlotSource> {
        &self.source
    }

    /// The wrapper's own wait for the slot, once.
    pub(crate) fn take_waited(&self) -> Duration {
        std::mem::take(&mut *self.waited.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Gives the slot back.
    pub(crate) fn release(&self) {
        let taken = self.guard().take();
        drop(taken);
    }

    /// Takes a slot again unless it is still held; `false` when cancelled first.
    pub(crate) async fn hold(&self) -> bool {
        if self.guard().is_some() {
            return true;
        }
        let Some(guard) = self.source.acquire(&self.cancel).await else { return false };
        let replaced = self.guard().replace(guard);
        drop(replaced);
        true
    }
}

tokio::task_local! {
    static ACTIVE_SLOT: Arc<SlotLease>;
}

/// The slot lease of the current [`Provider::stream_with_slot`] call, when there is one.
pub(crate) fn active_slot() -> Option<Arc<SlotLease>> {
    ACTIVE_SLOT.try_with(Arc::clone).ok()
}

/// Holds `guard` with the stream until its last event or its drop. The guard is released when
/// the stream ends (`None`), fails (`Err`), or is dropped; not at `Finish`, because the provider
/// connection can still be open while trailing events arrive.
pub(crate) fn hold_guard(events: EventStream, guard: Box<dyn SlotGuard>) -> EventStream {
    let mut inner = events;
    let mut guard = Some(guard);
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        if matches!(&item, std::task::Poll::Ready(None | Some(Err(_)))) {
            drop(guard.take());
        }
        item
    })
    .fuse()
    .boxed()
}

/// Holds the lease's slot with the stream until its last event or its drop (not at `Finish`).
fn hold_lease(events: EventStream, lease: Arc<SlotLease>) -> EventStream {
    let mut inner = events;
    let mut lease = Some(lease);
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        if matches!(&item, std::task::Poll::Ready(None | Some(Err(_))))
            && let Some(lease) = lease.take()
        {
            lease.release();
        }
        item
    })
    .fuse()
    .boxed()
}

/// A model endpoint that streams completions.
#[async_trait]
pub trait Provider: Send + Sync {
    /// The provider's configured id (`[providers.<id>]`), for logs and limiter snapshots.
    fn id(&self) -> &str;

    /// How busy this provider is now, for capability-aware pool routing. The default reports
    /// nothing (an idle provider).
    fn load(&self) -> ProviderLoad {
        ProviderLoad::default()
    }

    /// How long `model` lately took here for an answer of 1,000 tokens, from the moment the
    /// request went out: a moving average, for routing. `None` when nothing was measured in the
    /// last ten minutes (the default).
    fn pace(&self, _model: &str) -> Option<Duration> {
        None
    }

    /// Whether this provider's client sends stored assistant reasoning back as
    /// `reasoning_content` when a request offers tools (its `send_reasoning` setting, as the wire
    /// does). Sizing and billing count reasoning only for a request to a provider that does.
    fn sends_reasoning(&self) -> bool {
        false
    }

    /// How many streams this provider can serve right now, when it knows: a key pool sums its
    /// healthy keys' streams capped per limiter, and a single-account client reports its
    /// limiter's effective concurrency (its role scheduler caps it further). `None` for a
    /// provider that does not report its own capacity (test doubles), so callers fall back to
    /// their scheduler pool size.
    fn stream_capacity(&self) -> Option<u32> {
        None
    }

    /// Starts a streaming completion.
    ///
    /// Resolves once the response headers have arrived, so a failure before the first byte (a
    /// refused connection, an HTTP 429) is this call's `Err`: that is what lets
    /// [`LimitedProvider`] retry it. Dropping the stream, or cancelling `cancel`, ends the
    /// request and closes its connection.
    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError>;

    /// As [`stream`](Self::stream), holding a slot from `slots` from before the request asks for
    /// its start until its stream ends. [`LimitedProvider`] overrides this to give the slot back
    /// between attempts; a wrapper that keeps this default hands the slot to a nested pacing
    /// provider so it can still release it while it backs off.
    async fn stream_with_slot(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        let Some(source) = slots else {
            return self.stream(req, cancel).await;
        };
        let asked = Instant::now();
        let Some(guard) = source.acquire(&cancel).await else {
            return Err(ProviderError::Cancelled);
        };
        let lease = SlotLease::new(source, cancel.clone(), guard, asked.elapsed());
        let started = ACTIVE_SLOT.scope(Arc::clone(&lease), self.stream(req, cancel)).await;
        match started {
            Ok(events) => Ok(hold_lease(events, lease)),
            Err(error) => Err(error),
        }
    }
}
