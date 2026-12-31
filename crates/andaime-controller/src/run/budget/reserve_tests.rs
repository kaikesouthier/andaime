//! No request goes out that the day cannot pay.

use super::*;
use crate::config::Env;
use crate::run::SpendState;
use crate::run::budget::clock::{Clock, ManualClock};
use crate::run::budget::testkit::{NOON, config, costing};
use andaime_core::UsageRole;
use std::time::Duration;

#[test]
fn requests_are_admitted_while_spend_and_reservations_stay_under_the_cap() {
    let clock = ManualClock::new(NOON);
    let b = Arc::new(Budget::new(&config(""), &Env::default(), clock));
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(4.0));
    // 1M prompt tokens at $1 and 250k output at $2: $1.50 at most.
    let first = b.reserve("deepseek", 1_000_000, 250_000).unwrap();
    assert!((first.dollars() - 1.5).abs() < 1e-9, "{}", first.dollars());
    let over = OverBudget { budget: "deepseek".into() };
    assert_eq!(b.reserve("deepseek", 1, 1).unwrap_err(), over, "$4 spent and $1.50 in flight: full");
    assert_eq!(b.state("deepseek"), SpendState::Warn, "a reservation is not spend");
    assert!(b.reserve("bulk", u64::MAX, u64::MAX).is_ok(), "an unbudgeted provider is always admitted");
    // The request ends having cost less: the room comes back.
    drop(first);
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(0.5));
    let second = b.reserve("deepseek", 1, 1).unwrap();
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(0.5));
    assert_eq!(b.reserve("deepseek", 1, 1).unwrap_err(), over, "at the cap nothing starts");
    assert_eq!(b.state("deepseek"), SpendState::Capped);
    drop(second);
    let books = b.books();
    let a = &books.accounts["deepseek"];
    assert_eq!((a.in_flight, a.reserved), (0, 0.0), "every reservation is released, exactly");
}

#[test]
fn reservations_outlive_the_day_they_were_made_on() {
    let clock = ManualClock::new(NOON);
    let b = Arc::new(Budget::new(&config(""), &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>));
    b.record(UsageRole::Plan, "deepseek", "m", None, &costing(4.9));
    let late = b.reserve("deepseek", 0, 50_000).unwrap();
    clock.advance(Duration::from_secs(12 * 3600));
    assert_eq!(b.state("deepseek"), SpendState::Normal, "a new day");
    assert!((b.books().accounts["deepseek"].reserved - 0.1).abs() < 1e-9, "the request still runs");
    drop(late);
    assert_eq!(b.books().accounts["deepseek"].reserved, 0.0);
}

#[test]
fn every_provider_of_a_budgeted_account_spends_from_its_budget() {
    let extra = r#"
            [providers.deepseek-fast]
            base_url = "http://127.0.0.1:9"
            model = "deepseek-flash"
            account = "deepseek"
            [providers.deepseek-fast.prices]
            input_cache_hit = 0.0
            input_cache_miss = 0.5
            output = 1.0
        "#;
    let b = Budget::new(&config(extra), &Env::default(), ManualClock::new(NOON));
    assert!(b.is_budgeted("deepseek-fast") && !b.is_budgeted("bulk"));
    // At its own prices: 2M output tokens at $1.
    b.record(
        UsageRole::Plan,
        "deepseek-fast",
        "deepseek-flash",
        None,
        &Usage { output_tokens: 2_000_000, ..Usage::default() },
    );
    b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", None, &costing(3.0));
    let spend = b.spend();
    assert_eq!(spend.len(), 1, "one budget for the account");
    assert_eq!((spend[0].provider.as_str(), spend[0].state), ("deepseek", SpendState::Capped));
    assert!((spend[0].dollars - 5.0).abs() < 1e-9, "{}", spend[0].dollars);
    assert_eq!(b.state("deepseek-fast"), SpendState::Capped);
}
