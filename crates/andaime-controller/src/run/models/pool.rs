//! A provider with several keys: each request goes to the key that is soonest free, and to another when one is refused.

mod attempts;

use super::key::{KeyBudgetedProvider, KeySlot, hold_in_flight};
use super::{KeyState, KeyStatus, ModelsError};
use crate::config::ResolvedKey;
use crate::run::budget::Budget;
use crate::run::unpaid::{KeyUse, Paying, Purse, wait_text};
use andaime_core::ChatRequest;
use andaime_provider::{
    Caller, EventStream, Lane, LimitedProvider, Limiter, Provider, ProviderError, ProviderLoad, RequestTrace,
    SlotSource, UsageSink,
};
use async_trait::async_trait;
use std::cmp::Ordering as CmpOrdering;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The longest a key is skipped after a long out-of-quota 429 (its `Retry-After`).
pub(super) const MAX_KEY_COOLDOWN: Duration = crate::run::unpaid::MAX_KEY_COOLDOWN;
/// A session leaves its key when another one starts its request this much sooner: a shorter wait
/// is worth the prompt cache the provider keeps per key.
const KEY_WAIT_MARGIN: Duration = Duration::from_secs(2);

/// A logical provider backed by a pool of credential slots (explicit `[[providers.<id>.keys]]`).
///
/// Each slot has its own single-attempt [`LimitedProvider`] (its own limiter, or a shared
/// billing-account limiter under `rate_scope = "account"`) and its own in-flight counter. A
/// session stays on its key while that is about as quick as the others (the prompt cache is per
/// key); other attempts pick the least-loaded usable key, or a due probe of an unpaid key first.
/// Retryable failures fail over to another key, 429s pause only the failing key's limiter, long
/// 429s and model-scoped limits cool only that key, 401/403 quarantine that key, and one without
/// money (402) is left alone with capped probes ([`super::unpaid`]). Attempts are bounded by
/// `max_attempts`; a failure after output is handed to the caller untouched, as
/// [`LimitedProvider`] does.
pub(in crate::run) struct PooledProvider {
    pub(super) id: String,
    pub(super) lane: Lane,
    pub(super) slots: Vec<Arc<KeySlot>>,
    pub(super) max_attempts: u32,
    pub(super) cursor: AtomicUsize,
    budget: Arc<Budget>,
}

/// How a key stands for the next request; the lowest is picked.
struct Score {
    idx: usize,
    /// An unpaid key whose probe is due: preferred once so it is not starved behind healthy keys.
    probe: bool,
    /// Its start would come more than [`KEY_WAIT_MARGIN`] after the soonest key's.
    late: bool,
    /// Every request its limiter lets out at once is out.
    full: bool,
    paused_ms: u64,
    load: f64,
    requests: u64,
    tokens: u64,
    rr: usize,
}

impl Score {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (!self.probe, self.late, self.full, self.paused_ms)
            .cmp(&(!other.probe, other.late, other.full, other.paused_ms))
            .then(self.load.total_cmp(&other.load))
            .then((self.requests, self.tokens, self.rr).cmp(&(other.requests, other.tokens, other.rr)))
    }
}

impl PooledProvider {
    pub(in crate::run) fn new(
        provider: String,
        lane: Lane,
        keys: Vec<(ResolvedKey, Arc<dyn Provider>, Arc<Limiter>)>,
        budget: Arc<Budget>,
        max_tokens: u32,
        max_attempts: u32,
    ) -> Result<Self, ModelsError> {
        let slots: Vec<Arc<KeySlot>> = keys
            .into_iter()
            .map(|(key, client, limiter)| {
                let purse = Purse::new(&provider, Some(&key.id), &key.billing_account, &budget);
                let client: Arc<dyn Provider> = Arc::new(Paying { inner: client, purse: Arc::clone(&purse) });
                let client: Arc<dyn Provider> = if budget.is_budgeted_account(&key.billing_account) {
                    Arc::new(KeyBudgetedProvider {
                        inner: client,
                        budget: Arc::clone(&budget),
                        provider: provider.clone(),
                        billing_account: key.billing_account.clone(),
                        max_tokens,
                    })
                } else {
                    client
                };
                let limited = Arc::new(
                    LimitedProvider::new(client, Arc::clone(&limiter), lane, 1)
                        .with_key_name(key.id.clone())
                        .with_usage_sink(Arc::clone(&budget) as Arc<dyn UsageSink>),
                );
                Arc::new(KeySlot {
                    id: key.id,
                    billing_account: key.billing_account,
                    weight: key.weight.max(1),
                    streams: key.streams,
                    client: limited,
                    limiter,
                    in_flight: AtomicU32::new(0),
                    purse,
                    limited_log: Mutex::new((None, 0)),
                })
            })
            .collect();
        // A provider has one reasoning capability for sizing, reach and compaction: a mixed
        // pool would count stored reasoning for a request that goes to a key that does not
        // send it (or miss it for one that does).
        if let Some((first, sends)) = slots.first().map(|s| (s.id.as_str(), s.client.sends_reasoning()))
            && let Some(other) = slots.iter().find(|s| s.client.sends_reasoning() != sends)
        {
            return Err(ModelsError::MixedReasoning { provider, first: first.to_owned(), key: other.id.clone() });
        }
        Ok(Self { id: provider, lane, slots, max_attempts: max_attempts.max(1), cursor: AtomicUsize::new(0), budget })
    }

    /// Re-enables unpaid keys for a balance check: all keys when `account` is `None`, else only
    /// keys billing to that account. Returns how many episodes ended.
    pub(in crate::run) fn retry_unpaid(&self, account: Option<&str>) -> usize {
        self.slots
            .iter()
            .filter(|slot| account.is_none_or(|account| slot.billing_account == account))
            .filter(|slot| slot.purse.retry_unpaid())
            .count()
    }

    pub(in crate::run) fn statuses(&self) -> Vec<KeyStatus> {
        self.slots
            .iter()
            .map(|slot| {
                let health = slot.purse.status();
                let (retry_at_ms, retry_in_ms) = slot.purse.retry_times(health.retry_in);
                KeyStatus {
                    provider: self.id.clone(),
                    id: slot.id.clone(),
                    billing_account: slot.billing_account.clone(),
                    in_use: slot.in_flight.load(Ordering::Relaxed),
                    quarantined: health.state != KeyState::Ready,
                    state: health.state,
                    reason: health.reason,
                    since_ms: health.since_ms,
                    retry_at_ms,
                    retry_in_ms,
                    attempts: health.attempts,
                    limiter: slot.limiter.snapshot(),
                }
            })
            .collect()
    }

    /// Whether the key is healthy (not unpaid, refused or cooling) and its account admits it.
    fn slot_eligible(&self, slot: &KeySlot) -> bool {
        slot.purse.healthy() && self.budget.account_admits(&slot.billing_account)
    }

    /// Whether the key can serve a request or a due probe now.
    fn slot_usable(&self, slot: &KeySlot) -> bool {
        slot.purse.usable() && self.budget.account_admits(&slot.billing_account)
    }

    /// The key for the next request, as its index in `slots`: a due unpaid probe first; else the
    /// one `caller`'s session is on, whose prompt cache holds the conversation, unless it is
    /// paused or full or another key starts clearly sooner; else the least-loaded usable key
    /// among those that start about as soon as any, preferring keys not paused after a rate limit.
    pub(super) fn select(&self, caller: Option<&Caller>) -> Option<usize> {
        let n = self.slots.len();
        if n == 0 {
            return None;
        }
        let cursor = self.cursor.load(Ordering::Relaxed) % n;
        for _ in 0..=n {
            let usable: Vec<(usize, &Arc<KeySlot>, Duration, bool)> = self
                .slots
                .iter()
                .enumerate()
                .filter_map(|(idx, slot)| {
                    if !self.budget.account_admits(&slot.billing_account) {
                        return None;
                    }
                    match slot.purse.usage() {
                        KeyUse::Ready => Some((idx, slot, slot.limiter.start_wait(self.lane), false)),
                        KeyUse::Probe => Some((idx, slot, slot.limiter.start_wait(self.lane), true)),
                        KeyUse::Unusable => None,
                    }
                })
                .collect();
            let soonest = usable.iter().map(|(_, _, wait, _)| *wait).min()?;
            let current = caller.and_then(|c| c.key(&self.id));
            let mut best: Option<Score> = None;
            let mut kept: Option<usize> = None;
            for (idx, slot, wait, probe) in usable {
                let snap = slot.limiter.snapshot();
                let waiting = snap.queued_control.saturating_add(snap.queued_bulk);
                // One count per key: the requests assigned to it (streaming or waiting), not the
                // assignment guard plus the limiter's permit count for the same requests.
                let in_flight = slot.in_flight.load(Ordering::Relaxed);
                let score = Score {
                    idx,
                    probe,
                    late: wait > soonest.saturating_add(KEY_WAIT_MARGIN),
                    full: snap.in_use.saturating_add(waiting) >= slot.limiter.effective_concurrency(),
                    paused_ms: snap.paused_ms,
                    load: f64::from(in_flight) / f64::from(slot.weight),
                    requests: snap.requests,
                    tokens: snap.tokens_used,
                    rr: (idx + n - cursor) % n,
                };
                if current.as_deref() == Some(slot.id.as_str())
                    && !probe
                    && !score.late
                    && !score.full
                    && score.paused_ms == 0
                {
                    kept = Some(idx);
                }
                if best.as_ref().is_none_or(|b| score.cmp(b).is_lt()) {
                    best = Some(score);
                }
            }
            let picked = match best {
                Some(b) if b.probe => {
                    // Claim the probe once: a concurrent request will not prefer it again.
                    if !self.slots.get(b.idx).is_some_and(|slot| slot.purse.claim_probe()) {
                        continue;
                    }
                    b.idx
                }
                _ => kept.or(best.map(|b| b.idx))?,
            };
            self.cursor.store((picked + 1) % n, Ordering::Relaxed);
            return Some(picked);
        }
        None
    }

    /// The shortest remaining key cooldown, when any key is cooling down.
    fn min_cooldown(&self) -> Option<Duration> {
        self.slots.iter().filter_map(|s| s.purse.cooling_for()).min()
    }

    fn has_usable(&self) -> bool {
        self.slots.iter().any(|s| self.slot_usable(s))
    }

    fn has_ready_other(&self, skip: usize) -> bool {
        self.slots
            .iter()
            .enumerate()
            .any(|(i, s)| i != skip && self.slot_eligible(s) && s.limiter.snapshot().paused_ms == 0)
    }

    fn quarantine(&self, slot: &KeySlot, error: &ProviderError) {
        if let Some(status @ (401 | 403)) = error.status() {
            slot.purse.refused_key(status, error);
        }
    }

    /// Why no key can take a request now: a budgeted account over its cap, a model-scoped limit
    /// (left as such for the session), every key cooling after a rate limit, else a clear
    /// unavailable error naming the provider and its earliest retry.
    fn no_key_error(&self, mut last_error: Option<ProviderError>) -> ProviderError {
        for slot in &self.slots {
            if !slot.purse.is_refused()
                && let Some(over) = self.budget.over_budget_for_account(&slot.billing_account)
            {
                return ProviderError::Unavailable(over.to_string());
            }
        }
        last_error = match last_error {
            Some(error) if error.is_model_limited() => return error,
            other => other,
        };
        let all_cooling = !self.slots.is_empty() && self.slots.iter().all(|slot| slot.purse.cooling_for().is_some());
        if all_cooling && let Some(wait) = self.min_cooldown() {
            return ProviderError::Status {
                status: 429,
                message: format!("every key of provider `{}` is cooling down after a rate limit", self.id),
                retry_after: Some(wait),
            };
        }
        if !self.slots.is_empty() && !self.has_usable() {
            let described: Vec<String> =
                self.slots.iter().map(|slot| format!("key `{}` is {}", slot.id, slot.purse.describe())).collect();
            let earliest = self
                .slots
                .iter()
                .filter_map(|slot| slot.purse.retry_in())
                .min()
                .map(|wait| format!("; earliest retry in {}", wait_text(wait)));
            let retry =
                earliest.unwrap_or_else(|| "; no retry scheduled until the key or controller is mended".to_owned());
            return ProviderError::Unavailable(format!(
                "provider `{}` has no usable key: {}{retry}",
                self.id,
                described.join("; ")
            ));
        }
        match last_error {
            Some(error) => error,
            None => ProviderError::Unavailable(format!("provider `{}` has no usable key", self.id)),
        }
    }

    /// The error a request gets when an attempt failed and no other key can take it now.
    fn give_up_error(&self, last_error: ProviderError) -> ProviderError {
        if self.has_usable() { last_error } else { self.no_key_error(Some(last_error)) }
    }

    /// One request over the pool's keys, with its log line.
    async fn run(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
        slots: Option<Arc<dyn SlotSource>>,
    ) -> Result<EventStream, ProviderError> {
        let mut trace = RequestTrace::new(&self.id, &req.model);
        match self.attempts(&req, &cancel, slots.as_ref(), &mut trace).await {
            Ok((stream, guard)) => Ok(hold_in_flight(trace.follow(stream), guard)),
            Err(error) => {
                trace.failed(&error);
                Err(error)
            }
        }
    }
}

#[async_trait]
impl Provider for PooledProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn load(&self) -> ProviderLoad {
        let mut out = ProviderLoad::default();
        let mut seen: Vec<Arc<Limiter>> = Vec::new();
        let mut capacity_limiters: Vec<Arc<Limiter>> = Vec::new();
        for slot in &self.slots {
            // Shared-account limiters are snapshotted once: their queue and request counts are
            // the account's, not one copy per key.
            if !seen.iter().any(|l| Arc::ptr_eq(l, &slot.limiter)) {
                let snap = slot.limiter.snapshot();
                out.in_use = out.in_use.saturating_add(snap.in_use);
                out.queued = out.queued.saturating_add(slot.limiter.ahead(self.lane));
                out.requests = out.requests.saturating_add(snap.requests);
                seen.push(Arc::clone(&slot.limiter));
            }
            if self.slot_eligible(slot) && !capacity_limiters.iter().any(|l| Arc::ptr_eq(l, &slot.limiter)) {
                out.capacity = out.capacity.saturating_add(slot.limiter.effective_concurrency());
                capacity_limiters.push(Arc::clone(&slot.limiter));
            }
        }
        // A quarantined or cooling key must not hide a paused eligible key.
        let start_wait =
            self.slots.iter().filter(|s| self.slot_eligible(s)).map(|s| s.limiter.start_wait(self.lane)).min();
        out.start_wait_ms = u64::try_from(start_wait.unwrap_or_default().as_millis()).unwrap_or(u64::MAX);
        let mut any_eligible = false;
        let mut all_paused = true;
        let mut min_paused = u64::MAX;
        for slot in &self.slots {
            if !self.slot_eligible(slot) {
                continue;
            }
            any_eligible = true;
            let paused = slot.limiter.snapshot().paused_ms;
            if paused == 0 {
                all_paused = false;
            } else {
                min_paused = min_paused.min(paused);
            }
        }
        if any_eligible && all_paused && min_paused != u64::MAX {
            out.paused_ms = min_paused;
        }
        out
    }

    /// The mean of its usable keys' paces: a request may go to any of them.
    fn pace(&self, model: &str) -> Option<Duration> {
        let paces: Vec<Duration> =
            self.slots.iter().filter(|s| self.slot_eligible(s)).filter_map(|s| s.client.pace(model)).collect();
        let measured = u32::try_from(paces.len()).ok()?;
        paces.iter().sum::<Duration>().checked_div(measured)
    }

    /// Whether its keys pass reasoning back. Every built key of a pool agrees (checked by
    /// [`PooledProvider::new`]), so the first key's answer is the pool's.
    fn sends_reasoning(&self) -> bool {
        self.slots.first().is_some_and(|slot| slot.client.sends_reasoning())
    }

    /// Streams of its healthy keys, capped per limiter: a key that is unpaid, refused, cooling or
    /// over budget contributes none, so role capacity and autoscaling see the pool's real size.
    fn stream_capacity(&self) -> Option<u32> {
        let mut groups: Vec<(Arc<Limiter>, u32)> = Vec::new();
        for slot in &self.slots {
            if !self.slot_eligible(slot) {
                continue;
            }
            if let Some((_, streams)) = groups.iter_mut().find(|(limiter, _)| Arc::ptr_eq(limiter, &slot.limiter)) {
                *streams = streams.saturating_add(slot.streams);
            } else {
                groups.push((Arc::clone(&slot.limiter), slot.streams));
            }
        }
        Some(
            groups
                .into_iter()
                .map(|(limiter, streams)| streams.min(limiter.effective_concurrency().max(1)))
                .fold(0u32, u32::saturating_add),
        )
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

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
