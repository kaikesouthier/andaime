//! The execution slot of a request: taken before its permit, given back while it waits.

use crate::trace::RequestTrace;
use crate::{EventStream, ProviderError, SlotGuard, SlotLease, SlotSource, active_slot, hold_guard};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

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
    pub(super) async fn withdrawn(&self) {
        match &self.source {
            Some(source) => source.withdrawn().await,
            None => std::future::pending().await,
        }
    }

    /// Tells the slot's source that the request goes out.
    pub(super) fn goes_out(&self) {
        if let Some(source) = &self.source {
            source.goes_out();
        }
    }

    /// Keeps the slot until `events` ends.
    pub(super) fn hold(mut self, events: EventStream) -> EventStream {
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

#[cfg(test)]
#[path = "slot_tests.rs"]
mod tests;
