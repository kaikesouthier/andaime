//! A provider with several keys: each request goes to the key that is soonest free, and to another when one is refused.

mod attempts;

use super::KeyStatus;
use super::key::{KeyBudgetedProvider, KeySlot, hold_in_flight};
use crate::config::ResolvedKey;
use crate::run::budget::Budget;
use crate::run::unpaid::{Paying, Purse};
use andaime_core::ChatRequest;
use andaime_provider::{
    Caller, EventStream, Lane, LimitedProvider, Limiter, Provider, ProviderError, ProviderLoad, RequestTrace,
    SlotSource, UsageSink,
};
use async_trait::async_trait;
use std::cmp::Ordering as CmpOrdering;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The longest a key is skipped after a long out-of-quota 429 (its `Retry-After`).
pub(super) const MAX_KEY_COOLDOWN: Duration = Duration::from_secs(3600);
/// A session leaves its key when another one starts its request this much sooner: a shorter wait
/// is worth the prompt cache the provider keeps per key.
const KEY_WAIT_MARGIN: Duration = Duration::from_secs(2);

/// A logical provider backed by a pool of credential slots (explicit `[[providers.<id>.keys]]`).
///
/// Each slot has its own single-attempt [`LimitedProvider`] (its own limiter, or a shared
/// billing-account limiter under `rate_scope = "account"`) and its own in-flight counter. A
/// session stays on its key while that is about as quick as the others (the prompt cache is per
/// key); other attempts pick the least-loaded usable key. Retryable failures fail over to another
/// key, 429s pause only the failing key's limiter, 401/403 quarantine that key, and one without
/// money (402) is left alone for a while ([`super::unpaid`]). Attempts are
/// bounded by `max_attempts`; a failure after output is handed to the caller untouched, as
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
        (self.late, self.full, self.paused_ms)
            .cmp(&(other.late, other.full, other.paused_ms))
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
    ) -> Self {
        let slots = keys
            .into_iter()
            .map(|(key, client, limiter)| {
                let purse = Purse::new(&provider, Some(&key.id), &budget);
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
                    client: limited,
                    limiter,
                    in_flight: AtomicU32::new(0),
                    quarantined: AtomicBool::new(false),
                    purse,
                    cooldown_until: Mutex::new(None),
                    limited_log: Mutex::new((None, 0)),
                })
            })
            .collect();
        Self { id: provider, lane, slots, max_attempts: max_attempts.max(1), cursor: AtomicUsize::new(0), budget }
    }

    /// Gives the keys the provider refused (401, 402, 403) another chance.
    pub(in crate::run) fn retry_refused_keys(&self) {
        for slot in &self.slots {
            slot.purse.try_again();
            if slot.quarantined.swap(false, Ordering::SeqCst) {
                tracing::info!(provider = %self.id, key = %slot.id, "a refused provider key is tried again");
            }
        }
    }

    pub(in crate::run) fn statuses(&self) -> Vec<KeyStatus> {
        self.slots
            .iter()
            .map(|s| KeyStatus {
                provider: self.id.clone(),
                id: s.id.clone(),
                billing_account: s.billing_account.clone(),
                in_use: s.in_flight.load(Ordering::Relaxed),
                quarantined: s.quarantined.load(Ordering::SeqCst) || s.purse.is_empty(),
                limiter: s.limiter.snapshot(),
            })
            .collect()
    }

    fn slot_eligible(&self, slot: &KeySlot) -> bool {
        !slot.quarantined.load(Ordering::SeqCst)
            && !slot.purse.is_empty()
            && slot.cooling_for().is_none()
            && self.budget.account_admits(&slot.billing_account)
    }

    /// The key for the next request, as its index in `slots`: the one `caller`'s session is on,
    /// whose prompt cache holds the conversation, unless it is paused or full or another key
    /// starts clearly sooner; else the least-loaded usable key among those that start about as
    /// soon as any, preferring keys that are not paused after a rate limit.
    pub(super) fn select(&self, caller: Option<&Caller>) -> Option<usize> {
        let n = self.slots.len();
        if n == 0 {
            return None;
        }
        let cursor = self.cursor.load(Ordering::Relaxed) % n;
        let usable: Vec<(usize, &Arc<KeySlot>, Duration)> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| self.slot_eligible(slot))
            .map(|(idx, slot)| (idx, slot, slot.limiter.start_wait(self.lane)))
            .collect();
        let soonest = usable.iter().map(|(_, _, wait)| *wait).min()?;
        let current = caller.and_then(|c| c.key(&self.id));
        let mut best: Option<Score> = None;
        let mut kept: Option<usize> = None;
        for (idx, slot, wait) in usable {
            let snap = slot.limiter.snapshot();
            let waiting = snap.queued_control.saturating_add(snap.queued_bulk);
            // One count per key: the requests assigned to it (streaming or waiting), not the
            // assignment guard plus the limiter's permit count for the same requests.
            let in_flight = slot.in_flight.load(Ordering::Relaxed);
            let score = Score {
                idx,
                late: wait > soonest.saturating_add(KEY_WAIT_MARGIN),
                full: snap.in_use.saturating_add(waiting) >= slot.limiter.effective_concurrency(),
                paused_ms: snap.paused_ms,
                load: f64::from(in_flight) / f64::from(slot.weight),
                requests: snap.requests,
                tokens: snap.tokens_used,
                rr: (idx + n - cursor) % n,
            };
            if current.as_deref() == Some(slot.id.as_str()) && !score.late && !score.full && score.paused_ms == 0 {
                kept = Some(idx);
            }
            if best.as_ref().is_none_or(|b| score.cmp(b).is_lt()) {
                best = Some(score);
            }
        }
        let picked = kept.or(best.map(|b| b.idx))?;
        self.cursor.store((picked + 1) % n, Ordering::Relaxed);
        Some(picked)
    }

    /// The shortest remaining key cooldown, when any non-quarantined key is cooling down.
    fn min_cooldown(&self) -> Option<Duration> {
        self.slots.iter().filter(|s| !s.quarantined.load(Ordering::SeqCst)).filter_map(|s| s.cooling_for()).min()
    }

    fn has_usable(&self) -> bool {
        self.slots.iter().any(|s| self.slot_eligible(s))
    }

    fn has_ready_other(&self, skip: usize) -> bool {
        self.slots
            .iter()
            .enumerate()
            .any(|(i, s)| i != skip && self.slot_eligible(s) && s.limiter.snapshot().paused_ms == 0)
    }

    fn no_slot_error(&self, last_error: Option<ProviderError>) -> ProviderError {
        for slot in &self.slots {
            if !slot.quarantined.load(Ordering::SeqCst)
                && let Some(over) = self.budget.over_budget_for_account(&slot.billing_account)
            {
                return ProviderError::Unavailable(over.to_string());
            }
        }
        last_error.unwrap_or_else(|| ProviderError::Unavailable(format!("provider `{}` has no usable key", self.id)))
    }

    fn quarantine(&self, slot: &KeySlot, error: &ProviderError) {
        if !slot.quarantined.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                provider = %self.id,
                key = %slot.id,
                status = error.status(),
                "provider key was rejected: quarantined and skipped"
            );
        }
    }

    /// Why no key can take a request now.
    fn no_key_error(&self, last_error: Option<ProviderError>) -> ProviderError {
        match self.min_cooldown() {
            Some(wait) => ProviderError::Status {
                status: 429,
                message: format!("every key of provider `{}` is cooling down after a rate limit", self.id),
                retry_after: Some(wait),
            },
            None => self.no_slot_error(last_error),
        }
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
