//! One request over the keys of a provider: which key it tries next, and when it gives up.

use super::{MAX_KEY_COOLDOWN, PooledProvider};
use crate::run::models::key::{InFlight, KeySlot};
use crate::run::unpaid::MODEL_LIMIT_COOLDOWN;
use andaime_core::ChatRequest;
use andaime_provider::{
    Caller, EventStream, MAX_RETRY_PAUSE, ProviderError, RequestTrace, Slot, SlotSource, caller, retry_delay,
};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Retries of a request whose answers keep coming back empty, matching
/// [`LimitedProvider`](andaime_provider::LimitedProvider).
const MAX_EMPTY_RETRIES: u32 = 2;

/// What follows a failed try.
enum Next {
    /// The caller gets the error.
    GiveUp,
    /// The keys are looked at again right away.
    TryAgain,
    TryAfter(Duration),
}

/// The tries of one request so far.
#[derive(Default)]
struct Tries {
    made: u32,
    empty_replies: u32,
}

/// Waits before the next try, or ends the request if it is cancelled meanwhile.
async fn pause(wait: Duration, cancel: &CancellationToken) -> Result<(), ProviderError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        () = tokio::time::sleep(wait) => Ok(()),
    }
}

impl PooledProvider {
    /// Tries the request on one key after another until one answers, or nothing speaks for another try.
    pub(super) async fn attempts(
        &self,
        req: &ChatRequest,
        cancel: &CancellationToken,
        slots: Option<&Arc<dyn SlotSource>>,
        trace: &mut RequestTrace,
    ) -> Result<(EventStream, InFlight), ProviderError> {
        let caller = caller();
        let mut tries = Tries::default();
        let mut last_error: Option<ProviderError> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            if tries.made >= self.max_attempts {
                return Err(match last_error {
                    Some(error) => self.give_up_error(error),
                    None => self.no_key_error(None),
                });
            }
            // Nothing to wait for a stream for.
            if !self.has_usable() {
                return Err(self.no_key_error(last_error));
            }
            // The stream first, then the key: the choice is made when the request can go out.
            let stream_slot = Slot::take(slots, cancel, trace).await?;
            let Some((idx, slot)) = self.pick(caller.as_deref()) else {
                return Err(self.no_key_error(last_error));
            };
            if let Some(caller) = &caller {
                caller.set_key(&self.id, Some(&slot.id));
            }
            tries.made += 1;
            let guard = InFlight::new(Arc::clone(&slot));
            let error = match slot.client.attempt(req, cancel, stream_slot, trace).await {
                Ok(stream) => return Ok((stream, guard)),
                Err(error) => error,
            };
            drop(guard);
            // Whatever it was, the retry is free to take another key.
            if let Some(caller) = &caller {
                caller.set_key(&self.id, None);
            }
            match self.after(&error, idx, &slot, &mut tries) {
                Next::GiveUp => return Err(self.give_up_error(error)),
                Next::TryAgain => {}
                Next::TryAfter(wait) => pause(wait, cancel).await?,
            }
            last_error = Some(error);
        }
    }

    /// The key for the next try, with its place among the keys.
    fn pick(&self, caller: Option<&Caller>) -> Option<(usize, Arc<KeySlot>)> {
        let idx = self.select(caller)?;
        Some((idx, self.slots.get(idx).cloned()?))
    }

    /// Whether another try is worth it after `error` on the key `slot`; does to the key what the error
    /// calls for.
    fn after(&self, error: &ProviderError, idx: usize, slot: &KeySlot, tries: &mut Tries) -> Next {
        if matches!(error, ProviderError::Cancelled) {
            return Next::GiveUp;
        }
        // A model-scoped limit cools only the key that hit it; another eligible key may serve.
        if error.is_model_limited() {
            let wait = error.retry_after().unwrap_or(MODEL_LIMIT_COOLDOWN);
            slot.purse.cool_down(wait, error);
            tracing::warn!(
                provider = %self.id,
                key = %slot.id,
                wait_ms = wait.min(MAX_KEY_COOLDOWN).as_millis(),
                error = %error,
                "a provider key hit a model-scoped usage limit: cooling it and trying another key"
            );
            return self.with_another_key(tries);
        }
        if let Some(status @ 401..=403) = error.status() {
            if status != 402 {
                Self::quarantine(slot, error);
            }
            return self.with_another_key(tries);
        }
        if matches!(error, ProviderError::Unavailable(_)) {
            return self.with_another_key(tries);
        }
        if error.is_rate_limited() {
            return self.after_rate_limit(error, idx, slot, tries);
        }
        if !error.is_retryable()
            || tries.made >= self.max_attempts
            || error.retry_after().is_some_and(|wait| wait > MAX_RETRY_PAUSE)
        {
            return Next::GiveUp;
        }
        if matches!(error, ProviderError::EmptyReply) {
            return self.after_empty_reply(error, slot, tries);
        }
        let wait = retry_delay(error, tries.made);
        tracing::warn!(
            provider = %self.id,
            key = %slot.id,
            attempt = tries.made,
            max_attempts = self.max_attempts,
            wait_ms = wait.as_millis(),
            error = %error,
            "retrying a model request"
        );
        if wait.is_zero() { Next::TryAgain } else { Next::TryAfter(wait) }
    }

    /// This key is of no use now: another try, if there is a usable one.
    fn with_another_key(&self, tries: &Tries) -> Next {
        if tries.made < self.max_attempts && self.has_usable() { Next::TryAgain } else { Next::GiveUp }
    }

    fn after_rate_limit(&self, error: &ProviderError, idx: usize, slot: &KeySlot, tries: &Tries) -> Next {
        slot.log_rate_limit(&self.id, error);
        let long = error.retry_after().is_some_and(|wait| wait > MAX_RETRY_PAUSE);
        if long {
            // Out of quota on this key: cool it down for the wait so other
            // sessions skip it, try another healthy key once, else tell the
            // caller now instead of waiting the whole Retry-After.
            let wait = error.retry_after().unwrap_or(MAX_RETRY_PAUSE);
            slot.purse.cool_down(wait, error);
            let other = tries.made < self.max_attempts && self.has_ready_other(idx);
            return if other { Next::TryAgain } else { Next::GiveUp };
        }
        // The failing key's limiter is paused; select again right away so a
        // healthy key takes over, or wait for the earliest paused one.
        if tries.made >= self.max_attempts { Next::GiveUp } else { Next::TryAgain }
    }

    fn after_empty_reply(&self, error: &ProviderError, slot: &KeySlot, tries: &mut Tries) -> Next {
        tries.empty_replies += 1;
        if tries.empty_replies > MAX_EMPTY_RETRIES {
            return Next::GiveUp;
        }
        tracing::warn!(
            provider = %self.id,
            key = %slot.id,
            attempt = tries.made,
            max_attempts = self.max_attempts,
            error = %error,
            "retrying an empty model reply"
        );
        Next::TryAgain
    }
}
