//! A provider account that has no money.
//!
//! A provider says so with HTTP 402, and only the owner can mend it. Until then every request to it is
//! lost, and whoever sent it takes another model a little later. So the account is left alone for
//! [`TRY_EVERY`] at a time, for every project, and the owner hears of it once until it answers again.

use super::budget::Budget;
use andaime_core::ChatRequest;
use andaime_provider::{EventStream, Provider, ProviderError, ProviderLoad};
use async_trait::async_trait;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// So long an account without money is left alone before a request tries it again.
pub(super) const TRY_EVERY: Duration = Duration::from_secs(3600);

/// Whether one account, or one key of a provider with several, pays.
pub(super) struct Purse {
    provider: String,
    key: Option<String>,
    budget: Arc<Budget>,
    /// Until when it is left alone. It stays set, past its time, until the account answers.
    empty_until: Mutex<Option<Instant>>,
}

impl Purse {
    pub(super) fn new(provider: &str, key: Option<&str>, budget: &Arc<Budget>) -> Arc<Self> {
        Arc::new(Self {
            provider: provider.to_owned(),
            key: key.map(str::to_owned),
            budget: Arc::clone(budget),
            empty_until: Mutex::new(None),
        })
    }

    fn empty_until(&self) -> MutexGuard<'_, Option<Instant>> {
        self.empty_until.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the account has no money and is left alone now.
    pub(super) fn is_empty(&self) -> bool {
        self.empty_until().is_some_and(|until| until > Instant::now())
    }

    /// Lets the next request try it: the owner may have paid.
    pub(super) fn try_again(&self) {
        if let Some(until) = self.empty_until().as_mut() {
            *until = Instant::now();
        }
    }

    fn answered(&self) {
        if self.empty_until().take().is_some() {
            tracing::info!(provider = %self.provider, key = ?self.key, "a provider account that had no money answers again");
        }
    }

    fn refused(&self, error: &ProviderError) {
        let known = self.empty_until().replace(Instant::now() + TRY_EVERY).is_some();
        if !known {
            self.budget.announce_unpaid(&self.provider, self.key.as_deref(), &error.to_string());
        }
    }
}

/// The client of an account, which leaves it alone while it has no money.
pub(super) struct Paying {
    pub(super) inner: Arc<dyn Provider>,
    pub(super) purse: Arc<Purse>,
}

#[async_trait]
impl Provider for Paying {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        self.inner.load()
    }

    fn pace(&self, model: &str) -> Option<Duration> {
        self.inner.pace(model)
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        if self.purse.is_empty() {
            return Err(ProviderError::Unavailable(format!("the account of provider `{}` has no money", self.id())));
        }
        let started = self.inner.stream(req, cancel).await;
        match &started {
            Ok(_) => self.purse.answered(),
            Err(error) if error.status() == Some(402) => self.purse.refused(error),
            Err(_) => {}
        }
        started
    }
}
