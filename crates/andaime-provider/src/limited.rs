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

use crate::ceiling::{Arrived, Ceiling};
use crate::limiter::{Lane, Limiter, MAX_PAUSE, Permit, jitter};
use crate::trace::{Paces, RequestTrace};
use crate::{
    EventStream, Provider, ProviderError, ProviderLoad, SlotGuard, SlotLease, SlotSource, active_slot, hold_guard,
};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, StreamEvent, Usage, UsageRole};
use async_trait::async_trait;
use futures::StreamExt;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Output tokens assumed for a request that sets no `max_tokens`.
const DEFAULT_OUTPUT_ESTIMATE: u64 = 2048;
/// Tokens assumed per picture. What one costs depends on its size and the model: about 1,100 at
/// OpenAI for a desktop screenshot, and one token per 28×28 pixels at Qwen, so 1,800 for
/// 1600×900.
pub const IMAGE_TOKENS: u64 = 1600;
/// Bytes of text per token, roughly, for English prose and code.
const BYTES_PER_TOKEN: u64 = 4;
/// Bytes counted for each message's role and framing.
const MESSAGE_OVERHEAD_BYTES: usize = 16;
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

/// A rough token estimate for the limiter's token reservation: the prompt
/// ([`estimate_prompt_tokens`]) plus the answer's limit ([`estimate_output_tokens`]). The permit
/// corrects it with the real usage once the stream reports it.
#[must_use]
pub fn estimate_tokens(req: &ChatRequest) -> u64 {
    estimate_prompt_tokens(req).saturating_add(estimate_output_tokens(req))
}

/// The most output tokens a request may be billed: its `max_tokens`, or a default when it sets
/// none.
#[must_use]
pub fn estimate_output_tokens(req: &ChatRequest) -> u64 {
    req.max_tokens.map_or(DEFAULT_OUTPUT_ESTIMATE, u64::from)
}

/// Tokens of `bytes` bytes of text, roughly: about four bytes per token of English prose and
/// code.
#[must_use]
pub fn estimate_text_tokens(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX).div_ceil(BYTES_PER_TOKEN)
}

/// A rough estimate of a request's prompt tokens: about four bytes per token of text (system
/// prompt, messages, tool definitions) and a flat cost per image.
#[must_use]
pub fn estimate_prompt_tokens(req: &ChatRequest) -> u64 {
    let mut bytes = req.system.len();
    let mut images = 0u64;
    for message in &req.messages {
        bytes += MESSAGE_OVERHEAD_BYTES;
        match message {
            ChatMessage::User { content } => {
                for part in content {
                    match part {
                        ContentPart::Text { text } => bytes += text.len(),
                        ContentPart::Image { .. } | ContentPart::Picture(_) => images += 1,
                    }
                }
            }
            ChatMessage::Assistant { reasoning, text, tool_calls } => {
                bytes += reasoning.as_ref().map_or(0, String::len) + text.as_ref().map_or(0, String::len);
                bytes += tool_calls.iter().map(|c| c.id.len() + c.name.len() + c.arguments.len()).sum::<usize>();
            }
            // Its pictures count where a request shows them: in a user message after the results.
            ChatMessage::Tool { call_id, content, .. } => bytes += call_id.len() + content.len(),
        }
    }
    for tool in &req.tools {
        bytes += tool.name.len() + tool.description.len() + tool.parameters.to_string().len();
    }
    estimate_text_tokens(bytes).saturating_add(images.saturating_mul(IMAGE_TOKENS))
}

/// Where a [`LimitedProvider`] books the usage of attempts its caller never sees: those that
/// failed before their output, retried or returned as the error, and those the caller dropped
/// while they were out.
pub trait UsageSink: Send + Sync {
    /// One attempt of `provider` and `model`, started for `role`, used `usage`.
    fn book(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage);
}

tokio::task_local! {
    /// Whom the requests started in a [`booked_to`] scope serve.
    static BOOKED_TO: UsageRole;
}

/// Runs `f` with the requests it starts booked to `role`: the attempts a [`LimitedProvider`]
/// books in its [`UsageSink`] (those its caller never sees) count for `role`. The caller books
/// the attempts it does see under the same role itself.
pub async fn booked_to<F: Future>(role: UsageRole, f: F) -> F::Output {
    BOOKED_TO.scope(role, f).await
}

/// The role of the [`booked_to`] scope this runs in; [`UsageRole::Unattributed`] outside any.
#[must_use]
pub fn booked_role() -> UsageRole {
    BOOKED_TO.try_with(|role| *role).unwrap_or(UsageRole::Unattributed)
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
            sink.book(self.role, self.provider, self.model, &usage);
        }
    }

    /// The stream goes to the caller, who books it.
    fn hand_over(&mut self) {
        self.settled = true;
    }
}

/// The execution slot of one attempt. It is taken before the attempt asks the limiter for its
/// start: a request that waited for a slot with a permit and a start token in hand would keep
/// both from one that has a slot, such as an audit on the stream reserved for it. It is held
/// until the attempt's stream ends, or given back when the attempt fails.
pub struct Slot {
    held: HeldSlot,
    /// Who gave it, to hear when the request is withdrawn.
    source: Option<Arc<dyn SlotSource>>,
}

enum HeldSlot {
    /// The caller uses no slots.
    None,
    Guard(Box<dyn SlotGuard>),
    /// An outer wrapper's slot.
    Lease(Arc<SlotLease>),
}

impl Slot {
    /// Waits for a slot from `slots`, or takes an outer wrapper's; without either there is
    /// nothing to wait for.
    ///
    /// # Errors
    /// [`ProviderError::Cancelled`] when `cancel` fired first, or the source gave up.
    pub async fn take(
        slots: Option<&Arc<dyn SlotSource>>,
        cancel: &CancellationToken,
        trace: &mut RequestTrace,
    ) -> Result<Self, ProviderError> {
        if let Some(source) = slots {
            trace.wait_for_slot(Duration::ZERO);
            let guard = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                guard = source.acquire(cancel) => guard,
            };
            let held = HeldSlot::Guard(guard.ok_or(ProviderError::Cancelled)?);
            return Ok(Self { held, source: Some(Arc::clone(source)) });
        }
        let Some(lease) = active_slot() else { return Ok(Self { held: HeldSlot::None, source: None }) };
        trace.wait_for_slot(lease.take_waited());
        if !lease.hold().await {
            return Err(ProviderError::Cancelled);
        }
        let source = Some(Arc::clone(lease.source()));
        Ok(Self { held: HeldSlot::Lease(lease), source })
    }

    /// Resolves when the slot's source withdraws the request.
    async fn withdrawn(&self) {
        match &self.source {
            Some(source) => source.withdrawn().await,
            None => std::future::pending().await,
        }
    }

    /// Keeps the slot until `events` ends.
    fn hold(mut self, events: EventStream) -> EventStream {
        match std::mem::replace(&mut self.held, HeldSlot::None) {
            HeldSlot::Guard(guard) => hold_guard(events, guard),
            // The wrapper that installed the lease holds it with the returned stream.
            HeldSlot::Lease(_) | HeldSlot::None => events,
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // A lease outlives the attempt: the slot goes back now, not when the wrapper is done.
        if let HeldSlot::Lease(lease) = &self.held {
            lease.release();
        }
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
            sink.book(self.role, self.provider, self.model, &usage);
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
            paces: Arc::default(),
        }
    }

    /// Names the key `inner` sends, for the log: its configured id, never the key itself.
    #[must_use]
    pub fn with_key_name(mut self, name: impl Into<String>) -> Self {
        self.key = name.into();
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
        let mut permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            () = slot.withdrawn() => return Err(ProviderError::Cancelled),
            permit = self.limiter.acquire(self.lane, estimate_tokens(req)) => permit,
        };
        trace.sent(&self.paces);
        let ceiling = Ceiling::of(req);
        let mut out = Out {
            sink: self.sink.as_deref(),
            // Read inside the caller's scope: an attempt dropped later books to it too.
            role: booked_role(),
            provider: self.inner.id(),
            model: &req.model,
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

    fn load(&self) -> ProviderLoad {
        let s = self.limiter.snapshot();
        ProviderLoad {
            in_use: s.in_use,
            queued: s.queued_control.saturating_add(s.queued_bulk),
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
mod tests {
    use super::*;
    use crate::limiter::{Limits, MAX_JITTER};
    use andaime_core::{FinishReason, Picture, ToolCall, ToolSpec, Usage};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tokio::time::Instant;

    type Script = Vec<Result<StreamEvent, ProviderError>>;

    /// Answers each call with the next scripted outcome, and records when each call came.
    struct Scripted {
        calls: Mutex<VecDeque<Result<Script, ProviderError>>>,
        times: Mutex<Vec<Instant>>,
    }

    impl Scripted {
        fn new(script: Vec<Result<Script, ProviderError>>) -> Arc<Self> {
            Arc::new(Self { calls: Mutex::new(script.into()), times: Mutex::new(Vec::new()) })
        }

        fn calls(&self) -> usize {
            self.times.lock().unwrap().len()
        }

        fn gaps(&self) -> Vec<Duration> {
            self.times.lock().unwrap().windows(2).map(|w| w[1] - w[0]).collect()
        }
    }

    #[async_trait]
    impl Provider for Scripted {
        fn id(&self) -> &str {
            "scripted"
        }

        async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
            self.times.lock().unwrap().push(Instant::now());
            let events = self.calls.lock().unwrap().pop_front().expect("an unscripted call")?;
            Ok(futures::stream::iter(events).boxed())
        }
    }

    fn req() -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            system: "s".into(),
            messages: vec![ChatMessage::user_text("hi")],
            tools: Vec::new(),
            max_tokens: Some(100),
            temperature: None,
            tool_choice: andaime_core::ToolChoice::Auto,
        }
    }

    fn status(status: u16, retry_after: Option<Duration>) -> ProviderError {
        ProviderError::Status { status, message: "no".into(), retry_after }
    }

    fn model_limited(retry_after: Duration) -> ProviderError {
        ProviderError::ModelLimited { status: Some(429), message: "shared usage limit".into(), retry_after }
    }

    fn usage(input_tokens: u64, output_tokens: u64) -> StreamEvent {
        StreamEvent::Usage { usage: Usage { input_tokens, output_tokens, ..Usage::default() } }
    }

    fn ok_turn() -> Script {
        vec![
            Ok(StreamEvent::TextDelta { text: "hi".into() }),
            Ok(usage(40, 2)),
            Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
        ]
    }

    fn limiter(limits: Limits) -> Arc<Limiter> {
        limiter_of("scripted", limits)
    }

    fn limiter_of(account: &str, limits: Limits) -> Arc<Limiter> {
        Limiter::new(account, limits).unwrap()
    }

    fn fast() -> Limits {
        Limits { max_rps: 1000.0, ..Limits::default() }
    }

    async fn collect(p: &LimitedProvider) -> Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError> {
        Ok(p.stream(req(), CancellationToken::new()).await?.collect().await)
    }

    fn between(d: Duration, low: Duration, high: Duration) -> bool {
        d >= low && d <= high
    }

    #[tokio::test(start_paused = true)]
    async fn an_account_429_is_retried_right_after_its_retry_after() {
        let inner = Scripted::new(vec![Err(status(429, Some(Duration::from_secs(1)))), Ok(ok_turn())]);
        let limiter = limiter(Limits { max_rps: 10.0, ..Limits::default() });
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
        let events = collect(&p).await.unwrap();
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(Result::is_ok));
        let gaps = inner.gaps();
        let one = Duration::from_secs(1);
        assert!(
            between(gaps[0], one, one + MAX_JITTER + Duration::from_millis(2)),
            "no backoff beyond Retry-After: {gaps:?}"
        );
        let s = limiter.snapshot();
        assert_eq!((s.rate_limited, s.requests, s.in_use), (1, 2, 0));
        assert_eq!(s.rps, 8.0, "the 429 cut the rate gently");
        assert_eq!(s.tokens_used, 42, "real usage, not the estimate");
    }

    #[tokio::test(start_paused = true)]
    async fn a_429_as_the_first_event_counts_like_a_429_status() {
        let first = vec![Err(ProviderError::Api { status: Some(429), message: "busy".into() })];
        let inner = Scripted::new(vec![Ok(first), Ok(ok_turn())]);
        let limiter = limiter(Limits::default());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 2);
        assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
        assert_eq!(inner.calls(), 2);
        assert_eq!(limiter.snapshot().rate_limited, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_model_limit_is_returned_at_once_for_the_caller_to_switch_models() {
        let inner = Scripted::new(vec![
            Err(model_limited(Duration::from_secs(20))),
            Err(model_limited(Duration::from_secs(20))),
            Ok(ok_turn()),
        ]);
        let limiter = limiter(Limits::default());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
        let started = tokio::time::Instant::now();
        assert!(collect(&p).await.unwrap_err().is_model_limited());
        assert_eq!(inner.calls(), 1, "no hidden retry before the caller can choose another model");
        assert_eq!(started.elapsed(), Duration::ZERO, "no 20 s wait when another route may answer");
        let s = limiter.snapshot();
        assert_eq!((s.rate_limited, s.rps, s.paused_ms), (0, 2.0, 0), "the account was not slowed down");
    }

    #[tokio::test(start_paused = true)]
    async fn empty_replies_are_retried_at_most_twice() {
        let empty = || Ok(vec![Ok(usage(90, 10)), Err(ProviderError::EmptyReply)]);
        let inner = Scripted::new(vec![empty(), Ok(ok_turn())]);
        let limiter = limiter(fast());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
        assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
        assert_eq!(inner.calls(), 2);
        assert_eq!(limiter.snapshot().tokens_used, 100 + 42, "the empty reply's usage is booked");

        let inner = Scripted::new(vec![empty(), empty(), empty()]);
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
        assert_eq!(collect(&p).await.unwrap_err(), ProviderError::EmptyReply);
        assert_eq!(inner.calls(), 1 + MAX_EMPTY_RETRIES as usize);
        assert_eq!(limiter.snapshot().rate_limited, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn each_retry_waits_for_a_permit_like_any_request() {
        let inner = Scripted::new(vec![Err(status(503, None)), Ok(ok_turn())]);
        let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 2);
        // Someone else takes the only slot while the first attempt backs off.
        let other = limiter.clone();
        let holder = tokio::spawn(async move {
            let permit = other.acquire(Lane::Control, 0).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(permit);
        });
        let held_from = Instant::now();
        let mut stream = Box::pin(p.stream(req(), CancellationToken::new()));
        let first = tokio::time::timeout(Duration::from_secs(30), stream.as_mut()).await;
        assert!(first.is_err(), "the retry is still waiting for the slot");
        let events: Vec<_> = stream.await.unwrap().collect().await;
        assert!(events.iter().all(Result::is_ok));
        assert!(held_from.elapsed() >= Duration::from_secs(60), "{:?}", held_from.elapsed());
        assert_eq!((inner.calls(), limiter.snapshot().requests), (2, 3));
        holder.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn errors_that_are_not_retryable_are_returned_at_once() {
        for error in [
            status(401, None),
            status(400, None),
            ProviderError::Decode("x".into()),
            ProviderError::IdleTimeout(Duration::from_secs(1)),
        ] {
            let inner = Scripted::new(vec![Err(error.clone())]);
            let limiter = limiter(Limits::default());
            let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
            assert_eq!(collect(&p).await.unwrap_err(), error);
            assert_eq!(inner.calls(), 1, "{error} is not retried");
            let s = limiter.snapshot();
            assert_eq!((s.rate_limited, s.in_use, s.tokens_used), (0, 0, 0), "{error}: reservation refunded");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_stop_at_max_attempts() {
        let inner = Scripted::new(vec![
            Err(status(500, None)),
            Err(ProviderError::Transport("reset".into())),
            Err(status(502, None)),
        ]);
        let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 3);
        assert_eq!(collect(&p).await.unwrap_err().status(), Some(502));
        assert_eq!(inner.calls(), 3);

        let inner = Scripted::new(vec![Err(status(429, None))]);
        let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 0);
        assert_eq!(collect(&p).await.unwrap_err().status(), Some(429));
        assert_eq!(inner.calls(), 1, "0 attempts means 1");
    }

    #[tokio::test(start_paused = true)]
    async fn without_retry_after_failures_back_off_exponentially_with_a_low_cap() {
        let inner =
            Scripted::new(vec![Err(status(502, None)), Err(status(502, None)), Err(status(502, None)), Ok(ok_turn())]);
        let p = LimitedProvider::new(inner.clone(), limiter(fast()), Lane::Bulk, 4);
        collect(&p).await.unwrap();
        let gaps = inner.gaps();
        assert_eq!(gaps.len(), 3);
        for (i, gap) in gaps.iter().enumerate() {
            let ceiling = BACKOFF_BASE * (1 << i);
            assert!(between(*gap, ceiling / 2, ceiling + Duration::from_millis(2)), "gap {i}: {gap:?}");
        }
        for _ in 0..100 {
            assert!(between(backoff(1), BACKOFF_BASE / 2, BACKOFF_BASE));
            assert!(between(backoff(40), BACKOFF_CAP / 2, BACKOFF_CAP));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_after_on_another_failure_is_waited_exactly() {
        let inner = Scripted::new(vec![Err(status(503, Some(Duration::from_secs(2)))), Ok(ok_turn())]);
        let limiter = limiter(fast());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 2);
        collect(&p).await.unwrap();
        let two = Duration::from_secs(2);
        assert!(between(inner.gaps()[0], two, two + MAX_JITTER + Duration::from_millis(2)), "{:?}", inner.gaps());
        assert_eq!(limiter.snapshot().rate_limited, 0, "a 503 is not a rate limit");
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_after_longer_than_the_limiter_pauses_is_returned_at_once() {
        let inner = Scripted::new(vec![Err(status(429, Some(Duration::from_secs(3600))))]);
        let limiter = limiter(Limits::default());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
        let start = Instant::now();
        assert_eq!(collect(&p).await.unwrap_err().retry_after(), Some(Duration::from_secs(3600)));
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(inner.calls(), 1);
        let s = limiter.snapshot();
        assert_eq!(s.rate_limited, 1, "the quota refusal is counted");
        assert_eq!((s.paused_ms, s.rps), (0, 2.0), "but the shared account limiter is not paused or cut");
    }

    #[tokio::test(start_paused = true)]
    async fn a_concurrency_429_lowers_the_capacity_the_load_reports() {
        let inner = Scripted::new(vec![Err(ProviderError::Status {
            status: 429,
            message: "Temporarily limited to 1 request at a time (account_concurrency)".into(),
            retry_after: None,
        })]);
        let limiter = limiter(Limits { max_concurrency: 4, max_rps: 100.0, ..Limits::default() });
        let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
        assert_eq!(p.load().capacity, 4);
        let error = collect(&p).await.unwrap_err();
        assert!(error.is_concurrency_limited());
        assert_eq!(limiter.effective_concurrency(), 1);
        assert_eq!(p.load().capacity, 1, "route scoring sees the cap in force, not the configured one");
    }

    #[tokio::test(start_paused = true)]
    async fn a_concurrency_429_after_output_settles_the_account_without_cutting_the_rate() {
        let inner = Scripted::new(vec![Ok(vec![
            Ok(StreamEvent::TextDelta { text: "par".into() }),
            Err(ProviderError::Api { status: Some(429), message: "1 request at a time".into() }),
        ])]);
        let limiter = limiter(Limits::default());
        let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 5);
        let events = collect(&p).await.unwrap();
        assert!(matches!(events.last(), Some(Err(ProviderError::Api { .. }))));
        let s = limiter.snapshot();
        assert_eq!((s.rate_limited, s.rps, s.in_use), (1, 2.0, 0), "concurrency does not cut the start rate");
        assert!(s.paused_ms > 0, "a short settle pause");
        assert_eq!(limiter.effective_concurrency(), 1, "the mid-stream concurrency limit lowers the cap too");
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_after_the_first_output_is_passed_on_not_retried() {
        let script = vec![
            Ok(StreamEvent::TextDelta { text: "par".into() }),
            Err(ProviderError::Api { status: Some(429), message: "late".into() }),
        ];
        let inner = Scripted::new(vec![Ok(script)]);
        let limiter = limiter(Limits::default());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
        let events = collect(&p).await.unwrap();
        assert!(
            matches!(events.as_slice(), [Ok(StreamEvent::TextDelta { .. }), Err(ProviderError::Api { .. })]),
            "{events:?}"
        );
        assert_eq!(inner.calls(), 1);
        let s = limiter.snapshot();
        assert_eq!((s.rate_limited, s.in_use), (1, 0), "the mid-stream 429 pauses the account; no retry");
        assert_eq!(s.rps, 1.6, "the account rate is cut for a genuine rate limit");
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_stream_is_incomplete_and_retried() {
        let inner = Scripted::new(vec![Ok(Vec::new()), Ok(ok_turn())]);
        let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 2);
        assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
        assert_eq!(inner.calls(), 2);
        let inner = Scripted::new(vec![Ok(Vec::new())]);
        let p = LimitedProvider::new(inner, limiter(Limits::default()), Lane::Bulk, 1);
        assert_eq!(collect(&p).await.unwrap_err(), ProviderError::Incomplete);
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_start_lets_the_rate_recover() {
        let limiter = limiter(Limits::default());
        limiter.on_rate_limited(Some(Duration::ZERO));
        assert_eq!(limiter.snapshot().rps, 1.6);
        tokio::time::sleep(Duration::from_secs(4)).await;
        let p = LimitedProvider::new(Scripted::new(vec![Ok(ok_turn())]), limiter.clone(), Lane::Bulk, 1);
        let _stream = p.stream(req(), CancellationToken::new()).await.unwrap();
        assert!((limiter.snapshot().rps - 1.8).abs() < 1e-9, "{}", limiter.snapshot().rps);
    }

    #[tokio::test(start_paused = true)]
    async fn the_permit_is_held_until_the_stream_ends_not_finish() {
        let inner = Scripted::new(vec![Ok(ok_turn())]);
        let limiter = limiter(Limits::default());
        let p = LimitedProvider::new(inner, limiter.clone(), Lane::Control, 1);
        let mut stream = p.stream(req(), CancellationToken::new()).await.unwrap();
        assert_eq!((limiter.snapshot().in_use, limiter.snapshot().in_use_control), (1, 1));
        stream.next().await.unwrap().unwrap();
        stream.next().await.unwrap().unwrap();
        assert_eq!(limiter.snapshot().in_use, 1);
        assert!(matches!(stream.next().await, Some(Ok(StreamEvent::Finish { .. }))));
        assert_eq!(limiter.snapshot().in_use, 1, "still held at Finish: trailing events/connection close");
        assert!(stream.next().await.is_none());
        assert_eq!(limiter.snapshot().in_use, 0, "released when the stream ends");
    }

    #[tokio::test(start_paused = true)]
    async fn the_load_reports_active_requests_and_effective_capacity() {
        let inner = Scripted::new(vec![Ok(ok_turn())]);
        let limiter = limiter(Limits { max_concurrency: 3, ..Limits::default() });
        let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
        let load = p.load();
        assert_eq!((load.in_use, load.queued, load.capacity), (0, 0, 3));
        let stream = p.stream(req(), CancellationToken::new()).await.unwrap();
        let load = p.load();
        assert_eq!((load.in_use, load.capacity), (1, 3));
        drop(stream);
        assert_eq!(p.load().in_use, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_stream_early_settles_with_the_estimate() {
        let inner = Scripted::new(vec![Ok(ok_turn())]);
        let limiter = limiter(Limits { max_tpm: 100_000, ..Limits::default() });
        let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
        let mut stream = p.stream(req(), CancellationToken::new()).await.unwrap();
        stream.next().await.unwrap().unwrap();
        drop(stream);
        let s = limiter.snapshot();
        assert_eq!((s.in_use, s.tokens_used), (0, estimate_tokens(&req())), "no usage seen: the estimate counts");
    }

    #[tokio::test(start_paused = true)]
    async fn usage_corrects_the_token_budget() {
        let inner = Scripted::new(vec![Ok(ok_turn())]);
        let limiter = limiter(Limits { max_tpm: 10_000, ..Limits::default() });
        let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
        let est = estimate_tokens(&req());
        let mut stream = p.stream(req(), CancellationToken::new()).await.unwrap();
        assert!((limiter.snapshot().tpm_available - (10_000 - est) as f64).abs() < 1.0, "the estimate is reserved");
        while stream.next().await.is_some() {}
        assert!((limiter.snapshot().tpm_available - 9_958.0).abs() < 1.0, "settled at the real 42");
        assert_eq!(limiter.snapshot().tokens_used, 42);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_ends_the_wait_for_a_permit() {
        let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
        let _held = limiter.acquire(Lane::Control, 0).await;
        let inner = Scripted::new(Vec::new());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
        let cancel = CancellationToken::new();
        let mut waiting = Box::pin(p.stream(req(), cancel.clone()));
        assert!(tokio::time::timeout(Duration::from_secs(5), waiting.as_mut()).await.is_err());
        assert_eq!(limiter.snapshot().queued_bulk, 1);
        cancel.cancel();
        assert_eq!(waiting.await.err(), Some(ProviderError::Cancelled));
        assert_eq!(limiter.snapshot().queued_bulk, 0, "the cancelled request left the queue");
        assert_eq!(inner.calls(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_ends_the_wait_between_attempts() {
        let busy =
            ProviderError::Status { status: 503, message: "busy".into(), retry_after: Some(Duration::from_secs(20)) };
        let inner = Scripted::new(vec![Err(busy)]);
        let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 3);
        let cancel = CancellationToken::new();
        let mut retrying = Box::pin(p.stream(req(), cancel.clone()));
        assert!(tokio::time::timeout(Duration::from_secs(5), retrying.as_mut()).await.is_err());
        cancel.cancel();
        assert_eq!(retrying.await.err(), Some(ProviderError::Cancelled));
        assert_eq!(inner.calls(), 1);
    }

    /// Books what the limiter hands it.
    #[derive(Default)]
    struct Booked(Mutex<Vec<(UsageRole, String, String, Usage)>>);

    impl UsageSink for Booked {
        fn book(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
            self.0.lock().unwrap().push((role, provider.to_owned(), model.to_owned(), *usage));
        }
    }

    impl Booked {
        fn usages(&self) -> Vec<Usage> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(_, p, m, u)| {
                    assert_eq!((p.as_str(), m.as_str()), ("scripted", "m"));
                    *u
                })
                .collect()
        }

        fn roles(&self) -> Vec<UsageRole> {
            self.0.lock().unwrap().iter().map(|(role, ..)| *role).collect()
        }
    }

    fn booking(p: LimitedProvider) -> (LimitedProvider, Arc<Booked>) {
        let booked = Arc::new(Booked::default());
        (p.with_usage_sink(Arc::clone(&booked) as Arc<dyn UsageSink>), booked)
    }

    #[tokio::test(start_paused = true)]
    async fn failed_attempts_book_what_they_were_billed() {
        let inner = Scripted::new(vec![
            // Billed, and reported: booked as reported.
            Ok(vec![Ok(usage(90, 10)), Err(ProviderError::EmptyReply)]),
            // Refused: an error status, before the stream or inside it; no connection. Not billed.
            Err(status(503, None)),
            Ok(vec![Err(ProviderError::Api { status: Some(429), message: "busy".into() })]),
            Err(ProviderError::Connect("refused".into())),
            // Started, then cut before any output, with no usage: the ceiling, whole answer.
            Ok(Vec::new()),
            // A server error inside the stream: it may have run.
            Ok(vec![Err(ProviderError::Api { status: Some(500), message: "overloaded".into() })]),
            // Sent, and no answer: it may be running on the server.
            Err(ProviderError::Transport("reset".into())),
            // Done, and said nothing, and reported nothing: the ceiling's prompt and an end.
            Ok(vec![Err(ProviderError::EmptyReply)]),
            // The caller's attempt: the caller books it.
            Ok(ok_turn()),
        ]);
        let (p, booked) = booking(LimitedProvider::new(inner.clone(), limiter(fast()), Lane::Bulk, 9));
        assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
        assert_eq!(inner.calls(), 9);
        let ceiling = Ceiling::of(&req());
        let reported = Usage { input_tokens: 90, output_tokens: 10, ..Usage::default() };
        let empty = ceiling.unreported(Arrived { finished: true, ..Arrived::default() });
        assert_eq!(booked.usages(), [reported, ceiling.most(), ceiling.most(), ceiling.most(), empty]);
        assert_eq!(ceiling.most().output_tokens, 100, "the request's max_tokens");

        // The last attempt, returned to the caller as the error, is booked too.
        let inner = Scripted::new(vec![Ok(Vec::new())]);
        let (p, booked) = booking(LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 1));
        assert_eq!(collect(&p).await.unwrap_err(), ProviderError::Incomplete);
        assert_eq!(booked.usages(), [ceiling.most()]);
    }

    /// Sends nothing until its gate opens: a request out on the wire, waiting for its answer.
    struct Slow {
        gate: CancellationToken,
        calls: Mutex<u32>,
    }

    #[async_trait]
    impl Provider for Slow {
        fn id(&self) -> &str {
            "scripted"
        }

        async fn stream(&self, _req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
            *self.calls.lock().unwrap() += 1;
            tokio::select! {
                () = cancel.cancelled() => Err(ProviderError::Cancelled),
                () = self.gate.cancelled() => Ok(futures::stream::iter(ok_turn()).boxed()),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_dropped_while_out_is_booked_once_at_its_ceiling() {
        let slow = Arc::new(Slow { gate: CancellationToken::new(), calls: Mutex::new(0) });
        let (p, booked) = booking(LimitedProvider::new(slow.clone(), limiter(fast()), Lane::Bulk, 3));
        let mut out = Box::pin(booked_to(UsageRole::Audit, p.stream(req(), CancellationToken::new())));
        assert!(tokio::time::timeout(Duration::from_secs(5), out.as_mut()).await.is_err());
        assert_eq!(*slow.calls.lock().unwrap(), 1, "the request is out");
        assert!(booked.usages().is_empty());
        drop(out);
        assert_eq!(booked.usages(), [Ceiling::of(&req()).most()]);
        assert_eq!(booked.roles(), [UsageRole::Audit], "to the scope that sent it");

        // Cancelled instead of dropped: the same, once.
        let (p, booked) = booking(LimitedProvider::new(slow.clone(), limiter(fast()), Lane::Bulk, 3));
        let cancel = CancellationToken::new();
        let mut out = Box::pin(p.stream(req(), cancel.clone()));
        assert!(tokio::time::timeout(Duration::from_secs(5), out.as_mut()).await.is_err());
        cancel.cancel();
        assert_eq!(out.await.err(), Some(ProviderError::Cancelled));
        assert_eq!(booked.usages(), [Ceiling::of(&req()).most()]);
        assert_eq!(*slow.calls.lock().unwrap(), 2, "a cancelled request is not retried");

        // Answered: the stream is the caller's to book; dropping it books nothing here.
        let (p, booked) = booking(LimitedProvider::new(slow.clone(), limiter(fast()), Lane::Bulk, 3));
        slow.gate.cancel();
        let stream = p.stream(req(), CancellationToken::new()).await.unwrap();
        drop(stream);
        assert!(booked.usages().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_dropped_with_nothing_out_books_nothing_more() {
        // Waiting for a permit: nothing was sent.
        let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
        let held = limiter.acquire(Lane::Control, 0).await;
        let inner = Scripted::new(Vec::new());
        let (p, booked) = booking(LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3));
        let mut waiting = Box::pin(p.stream(req(), CancellationToken::new()));
        assert!(tokio::time::timeout(Duration::from_secs(5), waiting.as_mut()).await.is_err());
        drop(waiting);
        drop(held);
        assert_eq!(inner.calls(), 0);
        assert!(booked.usages().is_empty());

        // Waiting between attempts: the failed one is booked once, when it failed.
        let cut = Ok(vec![Err(ProviderError::Transport("reset".into()))]);
        let inner = Scripted::new(vec![cut]);
        let (p, booked) = booking(LimitedProvider::new(inner.clone(), limiter, Lane::Bulk, 3));
        let mut retrying = Box::pin(p.stream(req(), CancellationToken::new()));
        assert!(tokio::time::timeout(Duration::from_millis(1), retrying.as_mut()).await.is_err());
        assert_eq!(inner.calls(), 1);
        drop(retrying);
        assert_eq!(booked.usages(), [Ceiling::of(&req()).most()]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_attempts_are_booked_to_the_scope_that_started_them() {
        let inner = Scripted::new(vec![Ok(Vec::new()), Ok(ok_turn()), Ok(Vec::new()), Ok(ok_turn())]);
        let booked = Arc::new(Booked::default());
        let p = LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 2)
            .with_usage_sink(Arc::clone(&booked) as Arc<dyn UsageSink>);
        assert!(booked_to(UsageRole::Watchdog, collect(&p)).await.is_ok());
        assert!(collect(&p).await.is_ok(), "outside any scope");
        assert_eq!(booked.roles(), [UsageRole::Watchdog, UsageRole::Unattributed]);
        assert_eq!(booked_role(), UsageRole::Unattributed);
    }

    #[test]
    fn the_estimate_counts_prompt_images_tools_and_answer() {
        let mut r = req();
        r.messages.clear();
        r.system = "x".repeat(400);
        assert_eq!(estimate_tokens(&r), 100 + 100);
        r.max_tokens = None;
        assert_eq!(estimate_tokens(&r), 100 + DEFAULT_OUTPUT_ESTIMATE);
        r.messages = vec![
            ChatMessage::User {
                content: vec![ContentPart::Image { mime: "image/png".into(), data_base64: "A".repeat(1 << 20) }],
            },
            ChatMessage::Assistant {
                reasoning: Some("r".repeat(40)),
                text: Some("t".repeat(40)),
                tool_calls: vec![ToolCall { id: "i".repeat(10), name: "n".repeat(10), arguments: "a".repeat(20) }],
            },
            ChatMessage::tool_text("c".repeat(4), "o".repeat(36)),
        ];
        r.tools =
            vec![ToolSpec { name: "n".repeat(8), description: "d".repeat(30), parameters: serde_json::json!({}) }];
        let bytes = 400 + 3 * MESSAGE_OVERHEAD_BYTES as u64 + 120 + 40 + 40;
        assert_eq!(
            estimate_tokens(&r),
            bytes.div_ceil(4) + IMAGE_TOKENS + DEFAULT_OUTPUT_ESTIMATE,
            "a 1 MiB image is not a million tokens"
        );
        assert_eq!(estimate_prompt_tokens(&r), bytes.div_ceil(4) + IMAGE_TOKENS);
        r.messages.push(ChatMessage::User {
            content: vec![ContentPart::Picture(Picture { file: Some("ab.jpg".into()), ..Picture::default() })],
        });
        let bytes = bytes + MESSAGE_OVERHEAD_BYTES as u64;
        assert_eq!(
            estimate_prompt_tokens(&r),
            bytes.div_ceil(4) + 2 * IMAGE_TOKENS,
            "a picture whose bytes are read later counts as much"
        );
        assert_eq!(estimate_output_tokens(&r), DEFAULT_OUTPUT_ESTIMATE);
        assert_eq!((estimate_text_tokens(0), estimate_text_tokens(1), estimate_text_tokens(8)), (0, 1, 2));
    }

    /// A slot source whose guards count acquisitions, releases and how many are held now.
    #[derive(Clone, Default)]
    struct SlotLog(Arc<Mutex<SlotState>>);

    #[derive(Default)]
    struct SlotState {
        active: u32,
        acquired: u32,
        released: u32,
    }

    impl SlotLog {
        fn source(&self) -> Arc<dyn SlotSource> {
            Arc::new(LoggedSlots { log: self.clone() })
        }

        fn counts(&self) -> (u32, u32, u32) {
            let s = self.0.lock().unwrap();
            (s.active, s.acquired, s.released)
        }
    }

    struct LoggedSlots {
        log: SlotLog,
    }

    #[async_trait]
    impl SlotSource for LoggedSlots {
        async fn acquire(&self, _cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>> {
            let mut s = self.log.0.lock().unwrap();
            s.active += 1;
            s.acquired += 1;
            drop(s);
            Some(Box::new(LoggedSlot { log: self.log.clone() }))
        }
    }

    struct LoggedSlot {
        log: SlotLog,
    }

    impl SlotGuard for LoggedSlot {}

    impl Drop for LoggedSlot {
        fn drop(&mut self) {
            let mut s = self.log.0.lock().unwrap();
            s.active -= 1;
            s.released += 1;
        }
    }

    /// A wrapper that keeps the default slot handling, like a provider wrapped for budgeting.
    struct Wrapper(Arc<dyn Provider>);

    #[async_trait]
    impl Provider for Wrapper {
        fn id(&self) -> &str {
            self.0.id()
        }

        async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
            self.0.stream(req, cancel).await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slot_is_held_from_before_the_start_until_the_stream_ends() {
        let limiter = limiter(Limits { max_concurrency: 4, max_rps: 1.0, ..Limits::default() });
        drop(limiter.acquire(Lane::Bulk, 0).await); // the next start waits one second
        let inner = Scripted::new(vec![Ok(ok_turn())]);
        let p = LimitedProvider::new(inner, limiter, Lane::Bulk, 1);
        let log = SlotLog::default();
        let mut call = Box::pin(p.stream_with_slot(req(), CancellationToken::new(), Some(log.source())));
        assert!(tokio::time::timeout(Duration::from_millis(1), call.as_mut()).await.is_err());
        assert_eq!(log.counts(), (1, 1, 0), "the slot comes first, then the wait for the start");
        let mut stream = call.await.unwrap();
        assert_eq!(log.counts(), (1, 1, 0), "one slot for the attempt");
        assert!(matches!(stream.next().await, Some(Ok(StreamEvent::TextDelta { .. }))));
        assert_eq!(log.counts(), (1, 1, 0), "the slot is held while the response streams");
        assert!(matches!(stream.next().await, Some(Ok(StreamEvent::Usage { .. }))));
        assert_eq!(log.counts(), (1, 1, 0));
        assert!(matches!(stream.next().await, Some(Ok(StreamEvent::Finish { .. }))));
        assert_eq!(log.counts(), (1, 1, 0), "held at Finish until the stream ends");
        assert!(stream.next().await.is_none());
        assert_eq!(log.counts(), (0, 1, 1), "the slot is released when the stream ends");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slot_is_released_during_backoff_and_retaken_for_the_retry() {
        let inner = Scripted::new(vec![Err(status(503, None)), Ok(ok_turn())]);
        let p = LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 2);
        let log = SlotLog::default();
        let mut call = Box::pin(p.stream_with_slot(req(), CancellationToken::new(), Some(log.source())));
        assert!(tokio::time::timeout(Duration::from_millis(1), call.as_mut()).await.is_err());
        assert_eq!(log.counts(), (0, 1, 1), "the failed attempt's slot is released while backing off");
        let mut stream = call.await.unwrap();
        assert_eq!(log.counts(), (1, 2, 1));
        while stream.next().await.is_some() {}
        assert_eq!(log.counts(), (0, 2, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wrapper_hands_the_slot_to_its_limited_provider_to_release_while_backing_off() {
        let inner = Scripted::new(vec![Err(status(503, None)), Ok(ok_turn())]);
        let limited: Arc<dyn Provider> = Arc::new(LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 2));
        let wrapped = Wrapper(limited);
        let log = SlotLog::default();
        let mut call = Box::pin(wrapped.stream_with_slot(req(), CancellationToken::new(), Some(log.source())));
        assert!(tokio::time::timeout(Duration::from_millis(1), call.as_mut()).await.is_err());
        assert_eq!(log.counts(), (0, 1, 1), "the nested provider gives the slot back while it backs off");
        let mut stream = call.await.unwrap();
        assert_eq!(log.counts(), (1, 2, 1));
        while stream.next().await.is_some() {}
        assert_eq!(log.counts(), (0, 2, 2));
    }

    /// One slot, given once `free` fires; the request is withdrawn when `withdrawn` fires.
    #[derive(Default)]
    struct OneSlot {
        free: CancellationToken,
        withdrawn: CancellationToken,
        log: SlotLog,
    }

    #[async_trait]
    impl SlotSource for OneSlot {
        async fn acquire(&self, cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>> {
            self.free.cancelled().await;
            self.log.source().acquire(cancel).await
        }

        async fn withdrawn(&self) {
            self.withdrawn.cancelled().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waiting_for_a_slot_holds_no_permit_and_no_start_token() {
        let limiter = limiter(Limits { max_concurrency: 1, max_rps: 0.1, min_rps: 0.02, ..Limits::default() });
        let inner = Scripted::new(vec![Ok(ok_turn()), Ok(ok_turn())]);
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Control, 1);
        let slots = Arc::new(OneSlot::default());
        let source = Arc::clone(&slots) as Arc<dyn SlotSource>;
        let mut waiting = Box::pin(p.stream_with_slot(req(), CancellationToken::new(), Some(source)));
        assert!(tokio::time::timeout(Duration::from_secs(60), waiting.as_mut()).await.is_err());
        let s = limiter.snapshot();
        assert_eq!((s.in_use, s.requests, s.queued_control), (0, 0, 0), "nothing is taken from the account yet");
        // Another request, with a slot of its own, starts at once: the stream and the token are free.
        let asked = Instant::now();
        let mut other = p.stream(req(), CancellationToken::new()).await.unwrap();
        assert_eq!(asked.elapsed(), Duration::ZERO);
        while other.next().await.is_some() {}
        // The slot comes: the start is paced as usual, ten seconds after the other one.
        slots.free.cancel();
        let mut stream = waiting.await.unwrap();
        while stream.next().await.is_some() {}
        assert!(between(inner.gaps()[0], Duration::from_secs(10), Duration::from_millis(10_010)), "{:?}", inner.gaps());
        assert_eq!((slots.log.counts(), limiter.snapshot().in_use), ((0, 1, 1), 0), "everything came back");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_cancelled_or_withdrawn_while_it_waits_gives_everything_back() {
        for (n, wait_for_slot) in [(0, true), (1, false), (2, false), (3, true), (4, false)] {
            let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
            let _held = limiter.acquire(Lane::Control, 0).await;
            let inner = Scripted::new(Vec::new());
            let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
            let slots = Arc::new(OneSlot::default());
            if !wait_for_slot {
                slots.free.cancel();
            }
            let cancel = CancellationToken::new();
            let source = Arc::clone(&slots) as Arc<dyn SlotSource>;
            let mut call = Box::pin(p.stream_with_slot(req(), cancel.clone(), Some(source)));
            assert!(tokio::time::timeout(Duration::from_secs(5), call.as_mut()).await.is_err());
            assert_eq!(limiter.snapshot().queued_bulk, u32::from(!wait_for_slot));
            match n {
                0 | 1 => {
                    cancel.cancel();
                    assert_eq!(call.await.err(), Some(ProviderError::Cancelled));
                }
                2 => {
                    slots.withdrawn.cancel();
                    assert_eq!(call.await.err(), Some(ProviderError::Cancelled));
                }
                _ => drop(call),
            }
            let s = limiter.snapshot();
            assert_eq!((s.in_use, s.queued_bulk, s.requests), (1, 0, 1), "case {n}: only the other holder is left");
            let (active, taken, released) = slots.log.counts();
            assert_eq!((active, taken), (0, released), "case {n}: the slot came back");
            assert_eq!(inner.calls(), 0);
        }
    }

    /// Sends its first output after `first`, then ends `writing` later with 500 output tokens.
    struct Timed {
        first: Duration,
        writing: Duration,
    }

    #[async_trait]
    impl Provider for Timed {
        fn id(&self) -> &str {
            "timed"
        }

        async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
            tokio::time::sleep(self.first).await;
            let writing = self.writing;
            let rest = futures::stream::once(async move {
                tokio::time::sleep(writing).await;
                Ok(usage(9000, 500))
            });
            let text = Ok(StreamEvent::TextDelta { text: "hi".into() });
            let finish = Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls });
            Ok(futures::stream::iter([text]).chain(rest).chain(futures::stream::iter([finish])).boxed())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_pace_is_measured_from_the_start_and_its_waits_are_not_in_it() {
        let limiter = limiter(Limits { max_rps: 0.1, min_rps: 0.02, ..Limits::default() });
        let timed = Timed { first: Duration::from_secs(2), writing: Duration::from_secs(5) };
        let p = LimitedProvider::new(Arc::new(timed), limiter.clone(), Lane::Bulk, 1);
        assert_eq!(p.pace("m"), None);
        for _ in 0..2 {
            // The second one waits for its start token first.
            collect(&p).await.unwrap();
        }
        assert_eq!(p.pace("m"), Some(Duration::from_secs(12)), "2 s, then 10 s per 1,000 tokens");
        assert_eq!(p.pace("another"), None);
        // The next start is paced from the last one: the load says how long.
        assert_eq!(p.load().start_wait_ms, 3000);
        // A route that says nothing until its timeout is slow, not unmeasured.
        let silent = Scripted::new(vec![Err(ProviderError::IdleTimeout(Duration::from_secs(120)))]);
        let p = LimitedProvider::new(silent, limiter, Lane::Bulk, 1);
        collect(&p).await.unwrap_err();
        assert!(p.pace("m").is_some());
    }

    /// Keeps the fields of every `model request` line logged while it is the subscriber.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<std::collections::BTreeMap<String, String>>>>);

    impl tracing::field::Visit for Fields<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}").trim_matches('"').to_owned());
        }
    }

    struct Fields<'a>(&'a mut std::collections::BTreeMap<String, String>);

    impl tracing::Subscriber for Lines {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::INFO
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = std::collections::BTreeMap::new();
            event.record(&mut Fields(&mut fields));
            if fields.get("message").is_some_and(|m| m == "model request") {
                self.0.lock().unwrap().push(fields);
            }
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    impl Lines {
        /// The lines so far, each as the values of `names`; a field that was not logged is `-`.
        fn take(&self, names: &[&str]) -> Vec<Vec<String>> {
            let lines = std::mem::take(&mut *self.0.lock().unwrap());
            let value = |line: &std::collections::BTreeMap<String, String>, name: &str| {
                line.get(name).cloned().unwrap_or_else(|| "-".to_owned())
            };
            lines.iter().map(|line| names.iter().map(|name| value(line, name)).collect()).collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn every_request_logs_one_line_with_its_waits_and_its_tokens() {
        let lines = Lines::default();
        let _logging = tracing::subscriber::set_default(lines.clone());
        // With one subscriber, the first thread to reach a log line decides for all whether it is
        // on. In `cargo test` that may be another test's, which has none; with two, both are asked.
        let _second = tracing::Dispatch::new(Lines::default());
        let limiter = limiter(Limits { max_rps: 0.1, min_rps: 0.02, ..Limits::default() });
        drop(limiter.acquire(Lane::Bulk, 0).await); // the next start waits ten seconds
        let timed = Timed { first: Duration::from_secs(2), writing: Duration::from_secs(5) };
        let p = LimitedProvider::new(Arc::new(timed), limiter, Lane::Bulk, 1).with_key_name("k1");
        let slots = Arc::new(OneSlot::default());
        let source = Arc::clone(&slots) as Arc<dyn SlotSource>;
        let request = crate::on_behalf_of(
            crate::Caller::about("builder-07", "T-012 plan picker"),
            booked_to(UsageRole::Worker, p.stream_with_slot(req(), CancellationToken::new(), Some(source))),
        );
        let free = async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            slots.free.cancel();
        };
        let (stream, ()) = tokio::join!(request, free);
        assert!(lines.take(&["outcome"]).is_empty(), "not finished yet");
        let _: Vec<_> = stream.unwrap().collect().await;
        let who = ["role", "agent", "provider", "key", "model", "attempts", "about", "outcome"];
        let numbers = [
            "slot_wait_ms",
            "limiter_wait_ms",
            "first_token_ms",
            "total_ms",
            "output_tokens",
            "input_tokens",
            "cached_tokens",
        ];
        let all: Vec<&str> = who.into_iter().chain(numbers).collect();
        let logged = lines.take(&all);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert_eq!(logged[0][..8], ["worker", "builder-07", "timed", "k1", "m", "1", "T-012", "ok"]);
        let number = |at: usize| logged[0][at].parse::<u64>().unwrap();
        assert_eq!((number(8), number(10), number(12), number(13), number(14)), (4000, 2000, 500, 9000, 0));
        assert!((5990..=6010).contains(&number(9)), "the rest of the ten seconds: {logged:?}");
        assert!((16_990..=17_010).contains(&number(11)), "{logged:?}");

        // A request that fails for good, one that is retried, and one its caller dropped: a line each.
        let inner = Scripted::new(vec![Err(status(400, None)), Err(status(503, None)), Ok(ok_turn()), Ok(ok_turn())]);
        let p = LimitedProvider::new(inner, limiter_of("other", fast()), Lane::Bulk, 2);
        collect(&p).await.unwrap_err();
        collect(&p).await.unwrap();
        drop(p.stream(req(), CancellationToken::new()).await.unwrap());
        assert_eq!(
            lines.take(&["agent", "key", "attempts", "outcome"]),
            [
                ["", "default", "1", "HTTP 400: no"],
                ["", "default", "2", "ok"],
                ["", "default", "1", "dropped by the caller"]
            ]
        );
    }

    #[test]
    fn debug_names_the_provider_the_account_and_the_lane() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        let p = rt.block_on(async {
            LimitedProvider::new(Scripted::new(Vec::new()), limiter(Limits::default()), Lane::Control, 2)
        });
        let shown = format!("{p:?}");
        assert!(shown.contains("scripted") && shown.contains("Control"), "{shown}");
        assert_eq!(p.id(), "scripted");
        assert_eq!(p.limiter().account(), "scripted");
    }
}
