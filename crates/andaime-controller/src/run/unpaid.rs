//! A provider key or account's health: does it answer, is it refused, has it no money, or is it cooling down?
//!
//! A provider says an account has no money with HTTP 402, and only the owner can mend it. Until then
//! that key is left alone, and whoever sent the request goes to another key or model. The first
//! refusal of an episode is announced once (for the owner); probes then back off ([`UNPAID_BACKOFF`],
//! one minute up to one hour) so a key is never starved behind healthy siblings yet a failed probe
//! never repeats the warning. One successful answer ends the episode and is announced once.
//!
//! A refused key (401/403) stays refused until the controller restarts or an explicit balance check
//! re-enables it; run starts do not clear it. A cooling key (a long quota 429 or a model-scoped
//! limit) becomes ready again when its wait passes.

use super::budget::Budget;
use super::models::KeyState;
use andaime_core::{ChatRequest, StreamEvent};
use andaime_provider::{EventStream, Provider, ProviderError, ProviderLoad, SlotSource};
use async_trait::async_trait;
use futures::StreamExt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Capped backoff between probes of a key that answered 402: 1m, 5m, 15m, 30m, then 60m.
pub(super) const UNPAID_BACKOFF: [Duration; 5] = [
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(900),
    Duration::from_secs(1800),
    Duration::from_secs(3600),
];

/// The longest a key is left cooling down after a long out-of-quota 429 (its `Retry-After`).
pub(super) const MAX_KEY_COOLDOWN: Duration = Duration::from_secs(3600);

/// The wait after a model-scoped limit that named none.
pub(super) const MODEL_LIMIT_COOLDOWN: Duration = Duration::from_secs(20);

/// How long to leave a key alone before its next probe after `attempts` 402 refusals in one episode.
pub(super) fn unpaid_backoff(attempts: u32) -> Duration {
    let idx = usize::try_from(attempts.saturating_sub(1)).unwrap_or(usize::MAX).min(UNPAID_BACKOFF.len() - 1);
    UNPAID_BACKOFF.get(idx).copied().unwrap_or(MAX_KEY_COOLDOWN)
}

/// A wait in words for announcements and errors: `45s`, `1m`, `1h`.
pub(super) fn wait_text(wait: Duration) -> String {
    let secs = wait.as_secs();
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{}s", secs.max(1))
    }
}

/// One key's or account's health now.
#[derive(Clone, Debug)]
pub(super) struct KeyHealth {
    pub(super) state: KeyState,
    pub(super) reason: Option<String>,
    pub(super) since_ms: Option<u64>,
    pub(super) retry_in: Option<Duration>,
    pub(super) attempts: u32,
}

/// What a key can do for a request now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyUse {
    /// A healthy key that takes normal traffic.
    Ready,
    /// An unpaid key whose backoff has passed: prefer it for one probe.
    Probe,
    /// A refused, cooling, or not-yet-due unpaid key.
    Unusable,
}

#[derive(Clone, Debug)]
enum HealthState {
    Ready,
    Unpaid(Unpaid),
    Refused(Refused),
    Cooling(Cooling),
}

#[derive(Clone, Debug)]
struct Unpaid {
    since: Instant,
    reason: String,
    retry_at: Instant,
    attempts: u32,
    /// A probe was claimed (its retry time already moved to the next check); if the probe returns
    /// nothing or fails without a 402, the next check still happens at `retry_at`.
    probing: bool,
}

#[derive(Clone, Debug)]
struct Refused {
    since: Instant,
    reason: String,
    status: u16,
}

#[derive(Clone, Debug)]
struct Cooling {
    since: Instant,
    until: Instant,
    reason: String,
}

impl HealthState {
    fn refresh(&mut self, now: Instant) {
        if let Self::Cooling(cooling) = self
            && now >= cooling.until
        {
            *self = Self::Ready;
        }
    }
}

/// One account's or one key's health state, shared by its [`Paying`] wrapper and its pool slot.
pub(super) struct Purse {
    provider: String,
    key: Option<String>,
    account: String,
    budget: Arc<Budget>,
    state: Mutex<HealthState>,
}

impl Purse {
    pub(super) fn new(provider: &str, key: Option<&str>, account: &str, budget: &Arc<Budget>) -> Arc<Self> {
        Arc::new(Self {
            provider: provider.to_owned(),
            key: key.map(str::to_owned),
            account: account.to_owned(),
            budget: Arc::clone(budget),
            state: Mutex::new(HealthState::Ready),
        })
    }

    pub(super) fn provider(&self) -> &str {
        &self.provider
    }

    pub(super) fn account(&self) -> &str {
        &self.account
    }

    fn lock(&self) -> MutexGuard<'_, HealthState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What this key can do now: ready, probe due, or unusable. Expired cooling turns ready.
    pub(super) fn usage(&self) -> KeyUse {
        let now = Instant::now();
        let mut state = self.lock();
        state.refresh(now);
        match &*state {
            HealthState::Ready => KeyUse::Ready,
            HealthState::Unpaid(unpaid) if now >= unpaid.retry_at => KeyUse::Probe,
            HealthState::Unpaid(_) | HealthState::Refused(_) | HealthState::Cooling(_) => KeyUse::Unusable,
        }
    }

    /// Whether the key can take normal traffic now (not a probe, not unpaid/refused/cooling).
    pub(super) fn healthy(&self) -> bool {
        self.usage() == KeyUse::Ready
    }

    /// Whether the key can take a request or a probe now.
    pub(super) fn usable(&self) -> bool {
        self.usage() != KeyUse::Unusable
    }

    /// Whether an unpaid key's probe time has arrived.
    #[cfg(test)]
    pub(super) fn probe_due(&self) -> bool {
        self.usage() == KeyUse::Probe
    }

    pub(super) fn is_refused(&self) -> bool {
        matches!(&*self.lock(), HealthState::Refused(_))
    }

    /// Marks an unpaid key whose backoff has passed as claimed for one probe, moving its next
    /// check out to the following backoff in case the probe yields nothing. Selection calls this
    /// once so a due probe is preferred once and not piled on by concurrent requests.
    pub(super) fn claim_probe(&self) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        state.refresh(now);
        match &mut *state {
            HealthState::Unpaid(unpaid) if now >= unpaid.retry_at => {
                unpaid.probing = true;
                unpaid.retry_at = now + unpaid_backoff(unpaid.attempts);
                true
            }
            _ => false,
        }
    }

    /// Claims one attempt on this key. A ready key or a probe already claimed by selection may
    /// go; a direct request on an unpaid key whose backoff passed starts its probe here; anything
    /// else is refused before the limiter or provider is called.
    pub(super) fn begin_attempt(&self) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        state.refresh(now);
        match &mut *state {
            HealthState::Ready => true,
            HealthState::Unpaid(unpaid) if unpaid.probing && now < unpaid.retry_at => {
                unpaid.probing = false;
                true
            }
            HealthState::Unpaid(unpaid) if now >= unpaid.retry_at => {
                unpaid.probing = false;
                unpaid.retry_at = now + unpaid_backoff(unpaid.attempts);
                true
            }
            HealthState::Unpaid(_) | HealthState::Refused(_) | HealthState::Cooling(_) => false,
        }
    }

    /// A 402: the key has no money. The first refusal of an episode is announced once; later
    /// refusals (failed probes) only move the backoff out.
    pub(super) fn refused(&self, error: &ProviderError) {
        let now = Instant::now();
        let reason = error.to_string();
        let (announce, retry_in) = {
            let mut state = self.lock();
            let (announce, retry_in) = match &mut *state {
                HealthState::Refused(_) => return,
                HealthState::Unpaid(unpaid) => {
                    unpaid.attempts = unpaid.attempts.saturating_add(1);
                    unpaid.reason.clone_from(&reason);
                    unpaid.retry_at = now + unpaid_backoff(unpaid.attempts);
                    unpaid.probing = false;
                    (false, unpaid_backoff(unpaid.attempts))
                }
                _ => {
                    let retry_in = unpaid_backoff(1);
                    *state = HealthState::Unpaid(Unpaid {
                        since: now,
                        reason: reason.clone(),
                        retry_at: now + retry_in,
                        attempts: 1,
                        probing: false,
                    });
                    (true, retry_in)
                }
            };
            (announce, retry_in)
        };
        let attempts = self.status().attempts;
        tracing::warn!(
            provider = %self.provider,
            key = ?self.key,
            attempts,
            retry_in_ms = retry_in.as_millis(),
            said = %reason,
            "a provider key has no money: left alone until its next check"
        );
        if announce {
            self.budget.announce_unpaid(&self.provider, self.key.as_deref(), &reason, retry_in);
        }
    }

    /// A 401/403: the key is refused until the controller restarts or its account is checked.
    pub(super) fn refused_key(&self, status: u16, error: &ProviderError) {
        let now = Instant::now();
        let reason = error.to_string();
        let changed = {
            let mut state = self.lock();
            let changed = !matches!(&*state, HealthState::Refused(old) if old.status == status && old.reason == reason);
            if changed {
                *state = HealthState::Refused(Refused { since: now, reason, status });
            }
            changed
        };
        if changed {
            tracing::warn!(
                provider = %self.provider,
                key = ?self.key,
                status,
                error = %error,
                "provider key was rejected: quarantined and skipped"
            );
        }
    }

    /// A successful answer (the stream produced output): an unpaid key is ready again, and the
    /// end of the episode is announced once. A refusal or cooldown is not cleared by an older
    /// request's answer.
    pub(super) fn answered(&self) {
        let was_unpaid = {
            let mut state = self.lock();
            if matches!(&*state, HealthState::Unpaid(_)) {
                *state = HealthState::Ready;
                true
            } else {
                false
            }
        };
        if was_unpaid {
            self.budget.announce_recovered(&self.provider, self.key.as_deref());
        }
    }

    /// An attempt on this key failed without a health-specific status (a 5xx, a cut stream, a
    /// cancelled probe): release a probe claim. The next check stays at the retry time the claim
    /// already set.
    pub(super) fn failed_attempt(&self) {
        let mut state = self.lock();
        if let HealthState::Unpaid(unpaid) = &mut *state {
            unpaid.probing = false;
        }
    }

    /// Cools the key down after a long quota 429 or a model-scoped limit.
    pub(super) fn cool_down(&self, wait: Duration, error: &ProviderError) {
        if wait.is_zero() {
            return;
        }
        let now = Instant::now();
        let until = now + wait.min(MAX_KEY_COOLDOWN);
        let reason = error.to_string();
        let mut state = self.lock();
        state.refresh(now);
        match &mut *state {
            HealthState::Unpaid(unpaid) => {
                // Keep the unpaid episode; delay its next check until after the cooldown.
                unpaid.probing = false;
                if until > unpaid.retry_at {
                    unpaid.retry_at = until;
                }
            }
            HealthState::Refused(_) => {}
            HealthState::Cooling(cooling) => {
                if until > cooling.until {
                    cooling.until = until;
                    cooling.reason = reason;
                }
            }
            HealthState::Ready => {
                *state = HealthState::Cooling(Cooling { since: now, until, reason });
            }
        }
    }

    pub(super) fn cooling_for(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut state = self.lock();
        state.refresh(now);
        match &*state {
            HealthState::Cooling(cooling) => Some(cooling.until.saturating_duration_since(now)),
            _ => None,
        }
    }

    /// When this key is next worth trying, when it is unpaid or cooling.
    pub(super) fn retry_in(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut state = self.lock();
        state.refresh(now);
        match &*state {
            HealthState::Unpaid(unpaid) => Some(unpaid.retry_at.saturating_duration_since(now)),
            HealthState::Cooling(cooling) => Some(cooling.until.saturating_duration_since(now)),
            HealthState::Ready | HealthState::Refused(_) => None,
        }
    }

    /// Re-enables an unpaid key after a balance check found its account funded. Returns whether
    /// it was unpaid. Announces the end of the episode like an answered probe.
    pub(super) fn retry_unpaid(&self) -> bool {
        let cleared = {
            let mut state = self.lock();
            if matches!(&*state, HealthState::Unpaid(_)) {
                *state = HealthState::Ready;
                true
            } else {
                false
            }
        };
        if cleared {
            self.budget.announce_recovered(&self.provider, self.key.as_deref());
        }
        cleared
    }

    /// The key's health as the panel sees it.
    pub(super) fn status(&self) -> KeyHealth {
        let now = Instant::now();
        let mut state = self.lock();
        state.refresh(now);
        let since_ms =
            |since: Instant| {
                Some(wall_now_ms().saturating_sub(
                    u64::try_from(now.saturating_duration_since(since).as_millis()).unwrap_or(u64::MAX),
                ))
            };
        match &*state {
            HealthState::Ready => {
                KeyHealth { state: KeyState::Ready, reason: None, since_ms: None, retry_in: None, attempts: 0 }
            }
            HealthState::Unpaid(unpaid) => KeyHealth {
                state: KeyState::Unpaid,
                reason: Some(unpaid.reason.clone()),
                since_ms: since_ms(unpaid.since),
                retry_in: Some(unpaid.retry_at.saturating_duration_since(now)),
                attempts: unpaid.attempts,
            },
            HealthState::Refused(refused) => KeyHealth {
                state: KeyState::Refused,
                reason: Some(refused.reason.clone()),
                since_ms: since_ms(refused.since),
                retry_in: None,
                attempts: 0,
            },
            HealthState::Cooling(cooling) => KeyHealth {
                state: KeyState::Cooling,
                reason: Some(cooling.reason.clone()),
                since_ms: since_ms(cooling.since),
                retry_in: Some(cooling.until.saturating_duration_since(now)),
                attempts: 0,
            },
        }
    }

    /// A short description of this key's state for the error when nothing can serve.
    pub(super) fn describe(&self) -> String {
        let now = Instant::now();
        let mut state = self.lock();
        state.refresh(now);
        match &*state {
            HealthState::Ready => "ready".to_owned(),
            HealthState::Unpaid(unpaid) => {
                let wait = unpaid.retry_at.saturating_duration_since(now);
                let next =
                    if wait.is_zero() { "probe due".to_owned() } else { format!("next check in {}", wait_text(wait)) };
                format!("unpaid ({}; {next})", unpaid.reason)
            }
            HealthState::Refused(refused) => format!("refused ({})", refused.reason),
            HealthState::Cooling(cooling) => format!(
                "cooling down ({}; retry in {})",
                cooling.reason,
                wait_text(cooling.until.saturating_duration_since(now))
            ),
        }
    }

    /// A route-unavailable error naming this key (or provider) and its earliest retry.
    pub(super) fn unavailable_error(&self) -> ProviderError {
        let described = self.describe();
        let retry = match self.retry_in() {
            Some(wait) => format!("; earliest retry in {}", wait_text(wait)),
            None => "; no retry scheduled until the key or controller is mended".to_owned(),
        };
        ProviderError::Unavailable(format!("provider `{}` has no usable key: {described}{retry}", self.provider))
    }

    /// Milliseconds from now to retry, and the wall-clock time that is, for the panel.
    pub(super) fn retry_times(&self, retry_in: Option<Duration>) -> (Option<u64>, Option<u64>) {
        let Some(wait) = retry_in else { return (None, None) };
        let ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        (Some(wall_now_ms().saturating_add(ms)), Some(ms))
    }
}

/// Unix milliseconds now, for status fields.
fn wall_now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// The client of an account or key, which leaves it alone while it has no money or is refused,
/// and watches what its answers say about its health.
pub(super) struct Paying {
    pub(super) inner: Arc<dyn Provider>,
    pub(super) purse: Arc<Purse>,
}

impl Paying {
    async fn send(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        if !self.purse.begin_attempt() {
            return Err(self.purse.unavailable_error());
        }
        let started = match slots {
            Some(slots) => self.inner.stream_with_slot(req, cancel, Some(slots)).await,
            None => self.inner.stream(req, cancel).await,
        };
        match started {
            Ok(events) => Ok(watch_events(events, Arc::clone(&self.purse))),
            Err(error) => {
                record_failure(&self.purse, &error);
                // A legacy account has no sibling key to fail over to: a 402 returns the clear
                // route error with its reason and next check, not just the bare HTTP status.
                if self.purse.key.is_none() && error.status() == Some(402) && !self.purse.usable() {
                    Err(self.purse.unavailable_error())
                } else {
                    Err(error)
                }
            }
        }
    }
}

/// Notes what an error says about the key: 402 unpaid, 401/403 refused, anything else releases a
/// probe claim.
fn record_failure(purse: &Purse, error: &ProviderError) {
    match error.status() {
        Some(402) => purse.refused(error),
        Some(status @ (401 | 403)) => purse.refused_key(status, error),
        _ => purse.failed_attempt(),
    }
}

/// Watches the stream for health signals: its first real output ends an unpaid episode, and any
/// 402 that arrives inside the stream (after output, where the pool can no longer fail over)
/// marks the key unpaid for the next request.
fn watch_events(events: EventStream, purse: Arc<Purse>) -> EventStream {
    let mut inner = events;
    let mut answered = false;
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        match &item {
            Poll::Ready(Some(Ok(StreamEvent::Usage { .. }))) => {}
            Poll::Ready(Some(Ok(_))) => {
                if !answered {
                    answered = true;
                    purse.answered();
                }
            }
            Poll::Ready(Some(Err(error))) => record_failure(&purse, error),
            Poll::Ready(None) => {
                if !answered {
                    purse.failed_attempt();
                }
            }
            Poll::Pending => {}
        }
        item
    })
    .fuse()
    .boxed()
}

#[async_trait]
impl Provider for Paying {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        let mut load = self.inner.load();
        if !self.purse.healthy() {
            load.capacity = 0;
            load.start_wait_ms = 0;
            load.paused_ms = 0;
        }
        load
    }

    fn pace(&self, model: &str) -> Option<Duration> {
        self.inner.pace(model)
    }

    fn sends_reasoning(&self) -> bool {
        self.inner.sends_reasoning()
    }

    fn stream_capacity(&self) -> Option<u32> {
        if self.purse.healthy() { self.inner.stream_capacity() } else { Some(0) }
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.send(req, cancel, None).await
    }

    async fn stream_with_slot(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        self.send(req, cancel, slots).await
    }
}
