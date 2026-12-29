//! One key of such a provider: what it is doing now, how long it rests, and the budget of its account.

use super::budgeted::hold;
use super::pool::{MAX_KEY_COOLDOWN, PooledProvider};
use crate::run::budget::Budget;
use crate::run::unpaid::Purse;
use andaime_core::ChatRequest;
use andaime_provider::{Ceiling, EventStream, LimitedProvider, Limiter, Provider, ProviderError, ProviderLoad};
use async_trait::async_trait;
use futures::StreamExt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The rate limits of one key are logged at most this often.
pub(super) const RATE_LIMIT_LOG_EVERY: Duration = Duration::from_secs(5);

pub(super) struct KeySlot {
    pub(super) id: String,
    pub(super) billing_account: String,
    pub(super) weight: u32,
    /// Single-attempt limiter wrapper: retries, failover and waits are the pool's.
    pub(super) client: Arc<LimitedProvider>,
    pub(super) limiter: Arc<Limiter>,
    pub(super) in_flight: AtomicU32,
    pub(super) quarantined: AtomicBool,
    pub(super) purse: Arc<Purse>,
    /// Set after a long out-of-quota 429: the key is skipped until the wait passes, for every
    /// session sharing the pool.
    pub(super) cooldown_until: Mutex<Option<tokio::time::Instant>>,
    /// When a rate limit of this key was last logged, and how many came since.
    pub(super) limited_log: Mutex<(Option<tokio::time::Instant>, u32)>,
}

impl KeySlot {
    /// Counts a rate limit for the log. Returns how many went unlogged since the last logged one
    /// when this one is to be logged; `None` right after one: a burst of refusals is one fact.
    pub(super) fn rate_limit_to_log(&self) -> Option<u32> {
        let now = tokio::time::Instant::now();
        let mut log = self.limited_log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if log.0.is_some_and(|at| now.saturating_duration_since(at) < RATE_LIMIT_LOG_EVERY) {
            log.1 = log.1.saturating_add(1);
            return None;
        }
        Some(std::mem::replace(&mut *log, (Some(now), 0)).1)
    }

    pub(super) fn log_rate_limit(&self, provider: &str, error: &ProviderError) {
        let Some(unlogged) = self.rate_limit_to_log() else { return };
        tracing::warn!(
            provider,
            key = %self.id,
            paused_ms = self.limiter.snapshot().paused_ms,
            unlogged,
            error = %error,
            "a provider key hit its rate limit"
        );
    }

    pub(super) fn cooling_for(&self) -> Option<Duration> {
        let mut until = self.cooldown_until.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = (*until)?;
        let now = tokio::time::Instant::now();
        if at > now {
            Some(at.saturating_duration_since(now))
        } else {
            *until = None;
            None
        }
    }

    pub(super) fn cool_down(&self, wait: Duration) {
        if wait.is_zero() {
            return;
        }
        let now = tokio::time::Instant::now();
        let at = now + wait.min(MAX_KEY_COOLDOWN);
        let mut until = self.cooldown_until.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *until = Some(until.map_or(at, |old| old.max(at)));
    }
}

impl std::fmt::Debug for PooledProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledProvider")
            .field("provider", &self.id)
            .field("keys", &self.slots.iter().map(|s| s.id.as_str()).collect::<Vec<_>>())
            .field("lane", &self.lane)
            .field("max_attempts", &self.max_attempts)
            .finish_non_exhaustive()
    }
}

/// Counts one request as assigned to a key until its stream ends or the request is dropped.
pub(super) struct InFlight {
    slot: Arc<KeySlot>,
}

impl InFlight {
    pub(super) fn new(slot: Arc<KeySlot>) -> Self {
        slot.in_flight.fetch_add(1, Ordering::SeqCst);
        Self { slot }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.slot.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) fn hold_in_flight(events: EventStream, guard: InFlight) -> EventStream {
    let mut inner = events;
    let mut guard = Some(guard);
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        if matches!(&item, Poll::Ready(None | Some(Err(_)))) {
            drop(guard.take());
        }
        item
    })
    .fuse()
    .boxed()
}

/// The client of one key on a budgeted billing account: reserves from that billing account's
/// budget and holds the reservation with the stream.
pub(super) struct KeyBudgetedProvider {
    pub(super) inner: Arc<dyn Provider>,
    pub(super) budget: Arc<Budget>,
    pub(super) provider: String,
    pub(super) billing_account: String,
    pub(super) max_tokens: u32,
}

impl std::fmt::Debug for KeyBudgetedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyBudgetedProvider")
            .field("provider", &self.provider)
            .field("billing_account", &self.billing_account)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Provider for KeyBudgetedProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        self.inner.load()
    }

    async fn stream(&self, mut req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        req.max_tokens.get_or_insert(self.max_tokens);
        let ceiling = Ceiling::of(&req);
        let reservation = self
            .budget
            .reserve_account(&self.billing_account, &self.provider, ceiling.prompt_tokens(), ceiling.output_tokens())
            .map_err(|over| ProviderError::Unavailable(over.to_string()))?;
        let events = self.inner.stream(req, cancel).await?;
        Ok(hold(events, reservation))
    }
}
