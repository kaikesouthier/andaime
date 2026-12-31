//! Money is set aside before a request goes out, and given back when it is booked.

use super::{Budget, dollars};
use andaime_core::Usage;
use std::sync::Arc;

/// Why a request was refused: its account's day is at its cap.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the {budget} budget for today is used up")]
pub struct OverBudget {
    /// The budget's name (`[budget.<name>]`).
    pub budget: String,
}

impl Budget {
    /// Admits one request of `provider` that may read `prompt_tokens` and write `output_tokens`:
    /// what that costs at most (the prompt as uncached input) is reserved until the returned
    /// [`Reservation`] is dropped. A provider no budget covers is always admitted.
    ///
    /// # Errors
    /// The account's spend and reservations have reached its cap.
    pub fn reserve(
        self: &Arc<Self>,
        provider: &str,
        prompt_tokens: u64,
        output_tokens: u64,
    ) -> Result<Reservation, OverBudget> {
        let Some(p) = self.providers.get(provider) else { return Ok(Reservation::none()) };
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        let Some(a) = books.accounts.get_mut(&p.account) else { return Ok(Reservation::none()) };
        if !a.admits() {
            return Err(OverBudget { budget: a.name.clone() });
        }
        let most = Usage { input_tokens: prompt_tokens, output_tokens, ..Usage::default() };
        let held = dollars(&p.prices, &most);
        a.reserved += held;
        a.in_flight = a.in_flight.saturating_add(1);
        Ok(Reservation { budget: Some(Arc::clone(self)), account: p.account.clone(), dollars: held })
    }

    fn release(&self, account: &str, dollars: f64) {
        if let Some(a) = self.books().accounts.get_mut(account) {
            a.release(dollars);
        }
    }

    /// Admits one request of `provider` billing to `account`: reserves the most it can cost
    /// from that billing account's budget, if one covers it. The key pool uses this when keys
    /// of one provider may bill different accounts.
    ///
    /// # Errors
    /// The account's spend and reservations have reached its cap.
    pub fn reserve_account(
        self: &Arc<Self>,
        account: &str,
        provider: &str,
        prompt_tokens: u64,
        output_tokens: u64,
    ) -> Result<Reservation, OverBudget> {
        let Some(prices) = self.prices_for(provider, account) else { return Ok(Reservation::none()) };
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        let Some(a) = books.accounts.get_mut(account) else { return Ok(Reservation::none()) };
        if !a.admits() {
            return Err(OverBudget { budget: a.name.clone() });
        }
        let most = Usage { input_tokens: prompt_tokens, output_tokens, ..Usage::default() };
        let held = dollars(&prices, &most);
        a.reserved += held;
        a.in_flight = a.in_flight.saturating_add(1);
        Ok(Reservation { budget: Some(Arc::clone(self)), account: account.to_owned(), dollars: held })
    }
}

/// What one admitted request holds of its account's budget until it is dropped.
#[must_use = "the reservation is released when it is dropped"]
pub struct Reservation {
    budget: Option<Arc<Budget>>,
    account: String,
    dollars: f64,
}

impl Reservation {
    /// A reservation of nothing, for a provider no budget covers.
    fn none() -> Self {
        Self { budget: None, account: String::new(), dollars: 0.0 }
    }

    /// The dollars held.
    #[must_use]
    pub fn dollars(&self) -> f64 {
        self.dollars
    }
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation").field("account", &self.account).field("dollars", &self.dollars).finish()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(budget) = self.budget.take() {
            budget.release(&self.account, self.dollars);
        }
    }
}

#[cfg(test)]
#[path = "reserve_tests.rs"]
mod tests;
