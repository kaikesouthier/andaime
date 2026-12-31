//! The client of an account with a budget: every request holds what it can cost at most until it ends.

use crate::run::budget::{Budget, Reservation};
use andaime_core::ChatRequest;
use andaime_provider::{Ceiling, EventStream, Provider, ProviderError, ProviderLoad};
use async_trait::async_trait;
use futures::StreamExt;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The client of a provider on a budgeted account: every request is admitted by the budget
/// before it is sent, and holds a reservation of the most it can cost (its [`Ceiling`]) until its
/// stream ends (see the module `budget` for the worst case). Past the cap it is refused with
/// [`ProviderError::Unavailable`], so a session that started under the cap stops spending there.
/// A request without `max_tokens` is sent with the provider's, so its ceiling holds.
pub struct BudgetedProvider {
    pub(in crate::run) inner: Arc<dyn Provider>,
    pub(in crate::run) budget: Arc<Budget>,
    /// The provider's `max_tokens`: the answer size of a request that names none.
    pub(in crate::run) max_tokens: u32,
}

impl std::fmt::Debug for BudgetedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetedProvider").field("provider", &self.inner.id()).finish_non_exhaustive()
    }
}

#[async_trait]
impl Provider for BudgetedProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        self.inner.load()
    }

    fn pace(&self, model: &str) -> Option<Duration> {
        self.inner.pace(model)
    }

    fn sends_reasoning(&self) -> bool {
        self.inner.sends_reasoning()
    }

    fn stream_capacity(&self) -> Option<u32> {
        self.inner.stream_capacity()
    }

    async fn stream(&self, mut req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        req.max_tokens.get_or_insert(self.max_tokens);
        let ceiling = Ceiling::of_for(&req, self.inner.sends_reasoning());
        let reservation = self
            .budget
            .reserve(self.inner.id(), ceiling.prompt_tokens(), ceiling.output_tokens())
            .map_err(|over| ProviderError::Unavailable(over.to_string()))?;
        let events = self.inner.stream(req, cancel).await?;
        Ok(hold(events, reservation))
    }
}

/// Keeps `reservation` while the stream runs: until its last event (`Finish` or an error), or
/// until it is dropped.
pub(super) fn hold(events: EventStream, reservation: Reservation) -> EventStream {
    let mut inner = events;
    let mut reservation = Some(reservation);
    futures::stream::poll_fn(move |cx| {
        let item = inner.as_mut().poll_next(cx);
        if matches!(&item, Poll::Ready(None | Some(Err(_)))) {
            drop(reservation.take());
        }
        item
    })
    .fuse()
    .boxed()
}

#[cfg(test)]
#[path = "budgeted_tests.rs"]
mod tests;
