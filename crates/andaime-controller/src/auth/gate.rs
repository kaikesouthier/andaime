//! Sign-in throttles: the existing per-IP [`LoginGate`] plus a slower per-account budget keyed by
//! a hash of the normalized username (never the raw username in the table).

use crate::gate::LoginGate;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Failed password attempts allowed in a row for one account.
const ACCOUNT_BURST: f64 = 10.0;
/// One more failed attempt is allowed after this long.
const ACCOUNT_REFILL: Duration = Duration::from_secs(60);
/// Accounts remembered at once.
const MAX_ACCOUNTS: usize = 4096;

#[derive(Clone, Copy, Debug)]
struct AccountBudget {
    attempts: f64,
    at: Instant,
}

impl AccountBudget {
    fn now(self, now: Instant) -> f64 {
        let refilled = now.saturating_duration_since(self.at).as_secs_f64() / ACCOUNT_REFILL.as_secs_f64();
        (self.attempts + refilled).min(ACCOUNT_BURST)
    }
}

/// Both sign-in budgets: per client IP (the existing gate) and per account.
#[derive(Debug, Default)]
pub struct AuthGate {
    ip: LoginGate,
    accounts: Mutex<HashMap<String, AccountBudget>>,
}

fn account_key(username: &str) -> String {
    andaime_store::hash_secret(username.trim().to_ascii_lowercase().as_str())
}

impl AuthGate {
    /// Whether `ip` may try now; if not, how long until it may.
    ///
    /// # Errors
    /// The client used up its attempts; the wait until the next one.
    pub fn check(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        self.ip.check(ip, now)
    }

    /// Counts a failed attempt by `ip` if its budget allows one.
    ///
    /// # Errors
    /// The client used up its attempts; the wait until the next one.
    pub fn fail(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        self.ip.fail(ip, now)
    }

    /// Whether `username`'s account may try now; if not, how long until it may.
    ///
    /// # Errors
    /// The account used up its attempts; the wait until the next one.
    pub fn check_account(&self, username: &str, now: Instant) -> Result<(), Duration> {
        let key = account_key(username);
        let accounts = self.accounts.lock().unwrap_or_else(PoisonError::into_inner);
        match accounts.get(&key).map(|b| b.now(now)) {
            Some(left) if left < 1.0 => {
                let wait = ACCOUNT_REFILL.as_secs_f64() * (1.0 - left);
                Err(Duration::try_from_secs_f64(wait).unwrap_or(ACCOUNT_REFILL))
            }
            _ => Ok(()),
        }
    }

    /// Counts a failed attempt for `username`.
    pub fn failed_account(&self, username: &str, now: Instant) {
        let key = account_key(username);
        let mut accounts = self.accounts.lock().unwrap_or_else(PoisonError::into_inner);
        if !accounts.contains_key(&key) && accounts.len() >= MAX_ACCOUNTS {
            accounts.retain(|_, b| b.now(now) < ACCOUNT_BURST);
            if accounts.len() >= MAX_ACCOUNTS
                && let Some(idle) = accounts.iter().min_by_key(|(_, b)| b.at).map(|(k, _)| k.clone())
            {
                accounts.remove(&idle);
            }
        }
        let budget = accounts.entry(key).or_insert(AccountBudget { attempts: ACCOUNT_BURST, at: now });
        *budget = AccountBudget { attempts: (budget.now(now) - 1.0).max(0.0), at: now };
    }

    /// Forgets an account's failures after a successful login.
    pub fn reset_account(&self, username: &str) {
        let key = account_key(username);
        self.accounts.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn ip_budget_matches_the_original_five_attempts() {
        let gate = AuthGate::default();
        let now = Instant::now();
        for _ in 0..5 {
            assert!(gate.check(ip("203.0.113.7"), now).is_ok());
            let _ = gate.fail(ip("203.0.113.7"), now);
        }
        assert!(gate.check(ip("203.0.113.7"), now).is_err());
        assert!(gate.check(ip("203.0.113.8"), now).is_ok());
    }

    #[test]
    fn account_budget_is_slower_and_keyed_by_a_hash() {
        let gate = AuthGate::default();
        let now = Instant::now();
        for _ in 0..10 {
            assert!(gate.check_account("Alice", now).is_ok());
            gate.failed_account("alice", now);
        }
        assert!(gate.check_account("ALICE", now).is_err());
        assert!(gate.check_account("bob", now).is_ok(), "other accounts are unaffected");
        assert!(gate.check_account("alice", now + ACCOUNT_REFILL).is_ok());
        gate.reset_account("ALICE");
        assert!(gate.check_account("alice", now).is_ok());
    }
}
