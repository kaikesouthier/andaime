//! What one account spent today, and what is set aside for the requests that run.

use super::clock::day_number;
use crate::config::Prices;
use crate::run::SpendState;
use std::collections::BTreeMap;

/// A provider a budget covers: the account it bills to, and its prices.
#[derive(Clone, Debug)]
pub(super) struct Priced {
    pub(super) account: String,
    pub(super) prices: Prices,
}

/// One budgeted account's day.
#[derive(Debug)]
pub(super) struct Account {
    /// The budget's name: the provider `[budget.<name>]` names.
    pub(super) name: String,
    pub(super) target: f64,
    pub(super) cap: f64,
    /// Dollars booked today.
    pub(super) spent: f64,
    /// Dollars reserved by the requests in flight, and how many they are.
    pub(super) reserved: f64,
    pub(super) in_flight: u32,
    /// The account's balance at the last check: shared with other users, never Andaime's spend.
    pub(super) balance: Option<f64>,
    /// When the provider last answered a balance check, in Unix milliseconds.
    pub(super) balance_checked_at: Option<i64>,
    /// The day the balance was last asked for, in days since the epoch.
    pub(super) balance_day: Option<i64>,
    /// Below this balance Andaime warns; 0 for never.
    pub(super) floor: f64,
    /// Whether the last balance read was below the floor, so each fall below it is announced once.
    pub(super) below_floor: bool,
    /// The state last announced, so each change is announced once.
    pub(super) announced: SpendState,
}

impl Account {
    /// A new day starts from zero. Reservations stay: their requests are still running, and
    /// book on the new day.
    fn new_day(&mut self) {
        self.spent = 0.0;
        self.announced = SpendState::Normal;
    }

    pub(super) fn state(&self) -> SpendState {
        if self.spent >= self.cap {
            SpendState::Capped
        } else if self.spent > self.target {
            SpendState::Warn
        } else {
            SpendState::Normal
        }
    }

    /// Whether one more request may start: the spend and every reservation are below the cap.
    pub(super) fn admits(&self) -> bool {
        self.spent + self.reserved < self.cap
    }

    /// The floor, if it is set.
    pub(super) fn floor(&self) -> Option<f64> {
        (self.floor > 0.0).then_some(self.floor)
    }

    pub(super) fn release(&mut self, dollars: f64) {
        self.in_flight = self.in_flight.saturating_sub(1);
        // Exactly zero once nothing is in flight, so rounding never piles up.
        self.reserved = if self.in_flight == 0 { 0.0 } else { (self.reserved - dollars).max(0.0) };
    }
}

/// The day counted and every account's state in it, under one lock.
#[derive(Debug)]
pub(super) struct Books {
    /// The UTC day counted, in days since the epoch. It only moves forward.
    pub(super) day: i64,
    /// By account.
    pub(super) accounts: BTreeMap<String, Account>,
}

impl Books {
    /// Moves to the clock's day when it is later than the one counted, and returns the day
    /// counted. A clock reading of an earlier day counts on the current one.
    pub(super) fn roll(&mut self, now_ms: i64) -> i64 {
        let today = day_number(now_ms);
        if today > self.day {
            self.day = today;
            self.accounts.values_mut().for_each(Account::new_day);
        }
        self.day
    }
}
