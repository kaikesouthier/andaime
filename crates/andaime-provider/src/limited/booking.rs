//! For whom a request is made, and who is told what a failed one cost.

use andaime_core::{Usage, UsageRole};

/// Where a [`LimitedProvider`] books the usage of attempts its caller never sees: those that
/// failed before their output, retried or returned as the error, and those the caller dropped
/// while they were out.
pub trait UsageSink: Send + Sync {
    /// One attempt of `provider` and `model`, started for `role` on the selected `key` (its
    /// configured id; `None` for a legacy provider without explicit keys), used `usage`.
    fn book(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage);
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

#[cfg(test)]
#[path = "booking_tests.rs"]
mod tests;
