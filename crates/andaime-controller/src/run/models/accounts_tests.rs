use super::{Account, KeyStatus, of, told};
use crate::run::models::KeyState;
use andaime_provider::{LimitTelemetry, Limiter, Limits};

fn account(name: &str, at_work: u32, places: u32, pools: &[&str]) -> Account {
    let waiting = 0;
    Account { name: name.into(), at_work, waiting, places, pools: pools.iter().map(|p| (*p).to_owned()).collect() }
}

#[allow(clippy::too_many_arguments)] // a test row with one parameter per column
fn key(
    provider: &str,
    id: &str,
    billing_account: &str,
    limiter: &str,
    max_concurrency: u32,
    in_use: u32,
    queued_control: u32,
    queued_bulk: u32,
) -> KeyStatus {
    let limits = Limits { max_concurrency, ..Limits::default() };
    let snapshot = Limiter::new(limiter, limits).unwrap().snapshot();
    KeyStatus {
        provider: provider.into(),
        id: id.into(),
        billing_account: billing_account.into(),
        in_use,
        quarantined: false,
        state: KeyState::default(),
        reason: None,
        since_ms: None,
        retry_at_ms: None,
        retry_in_ms: None,
        attempts: 0,
        limiter: andaime_provider::LimiterSnapshot { in_use, queued_control, queued_bulk, ..snapshot },
    }
}

fn telemetry(account: &str, max_concurrency: u32, effective_concurrency: u32) -> LimitTelemetry {
    LimitTelemetry {
        account: account.into(),
        max_concurrency,
        effective_concurrency,
        rate_limited_15m: 0,
        concurrency_limited_15m: 0,
        quota_limited_15m: 0,
        overloaded_15m: 0,
        last_limit_ago_ms: None,
    }
}

#[test]
fn keys_of_one_account_are_added_up() {
    let keys = [key("p", "k1", "a", "p/k1", 64, 10, 3, 1), key("p", "k2", "a", "p/k2", 64, 20, 0, 4)];
    let accounts = of(&keys, &[]);
    assert_eq!(
        accounts,
        [Account {
            name: "a".into(),
            at_work: 30,
            waiting: 8,
            places: 128,
            pools: ["p".to_owned()].into_iter().collect(),
        }],
        "two keys of 64 places give 30 in flight and 8 waiting of 128, not the first key's 64"
    );
    let text = told(&accounts);
    assert!(text.contains("`a` gives 30 of at most 128 answers at once, and 8 wait there"), "{text}");

    let smaller = [key("p", "k1", "a", "p/k1", 10, 0, 0, 0), key("p", "k2", "a", "p/k2", 20, 0, 0, 0)];
    let places: Vec<u32> = of(&smaller, &[]).into_iter().map(|a| a.places).collect();
    assert_eq!(places, [30], "each key's own limit is added");
}

#[test]
fn effective_concurrency_is_summed_per_key() {
    let keys = [key("p", "k1", "a", "p/k1", 64, 0, 0, 0), key("p", "k2", "a", "p/k2", 64, 0, 0, 0)];
    let limits = [telemetry("p/k1", 64, 40)];
    let places: Vec<u32> = of(&keys, &limits).into_iter().map(|a| a.places).collect();
    assert_eq!(places, [104], "the key's effective concurrency (40) plus the other key's configured 64");
}

#[test]
fn a_shared_limiter_is_counted_once() {
    let limits = Limits { max_concurrency: 64, ..Limits::default() };
    let snapshot = Limiter::new("shared", limits).unwrap().snapshot();
    let shared = andaime_provider::LimiterSnapshot { in_use: 5, queued_control: 1, queued_bulk: 1, ..snapshot };
    let status = |provider: &str, id: &str| KeyStatus {
        provider: provider.into(),
        id: id.into(),
        billing_account: "shared".into(),
        in_use: 5,
        quarantined: false,
        state: KeyState::default(),
        reason: None,
        since_ms: None,
        retry_at_ms: None,
        retry_in_ms: None,
        attempts: 0,
        limiter: shared.clone(),
    };
    let accounts = of(&[status("pa", "k1"), status("pb", "k1")], &[]);
    assert_eq!(accounts.len(), 1);
    let account = accounts.into_iter().next().unwrap();
    assert_eq!(
        (account.at_work, account.waiting, account.places),
        (5, 2, 64),
        "keys sharing one limiter are not counted twice"
    );
    assert_eq!(account.pools, ["pa".to_owned(), "pb".to_owned()].into_iter().collect());
}

/// Seen live: three pools of one account showed "0/30 streams in use", and the overseer asked the owner over and over
/// to move work onto the 60 places that were none.
#[test]
fn pools_that_share_an_account_are_told_as_one() {
    let both = ["bulk", "thinking"];
    let text = told(&[account("a-1", 15, 15, &both), account("a-2", 14, 15, &both), account("b", 0, 4, &["spare"])]);
    assert!(
        text.contains(
            "- Behind `bulk`, `thinking`: `a-1` gives 15 of at most 15 answers at once; `a-2` gives 14 of at most 15 \
             answers at once. These pools share that: a free stream in one of them is no free place"
        ),
        "{text}"
    );
    assert!(text.contains("- Behind `spare`: `b` gives 0 of at most 4 answers at once.\n"), "{text}");
    assert_eq!(text.matches("found from what it refuses").count(), 1, "{text}");
}

/// Seen live: "112/128 streams in use, 0 waiting" stood there while 116 requests waited at the account.
#[test]
fn who_waits_at_an_account_is_told() {
    let text = told(&[Account { waiting: 58, ..account("a-1", 15, 15, &["bulk"]) }]);
    assert!(text.contains("`a-1` gives 15 of at most 15 answers at once, and 58 wait there."), "{text}");
}

#[test]
fn without_accounts_nothing_is_said() {
    assert_eq!(told(&[]), "");
}
