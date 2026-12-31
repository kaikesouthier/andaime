//! What counts against a route.

use super::*;
use crate::breaker::BreakerConfig;

#[test]
fn a_stale_failure_entry_is_reset_not_revived() {
    let mut failure = RouteFailure { count: 5, turn: 2 };
    bump_failure(&mut failure, 3);
    assert_eq!((failure.count, failure.turn), (1, 3), "a failure next turn starts from one");
    bump_failure(&mut failure, 3);
    assert_eq!((failure.count, failure.turn), (2, 3), "failures in the same turn add up");
    bump_failure(&mut failure, 4);
    assert_eq!((failure.count, failure.turn), (1, 4));
}

#[test]
fn rate_limits_and_refusals_are_neutral_for_the_breaker() {
    let rate =
        ProviderError::Status { status: 429, message: "slow down".into(), retry_after: Some(Duration::from_secs(5)) };
    assert_eq!(breaker_outcome_for_start(&rate, BadKind::Failed), BreakerOutcome::Neutral);
    assert_eq!(route_cooldown(&rate), None, "a short 429 is paced by the limiter");
    let concurrency = ProviderError::Status {
        status: 429,
        message: "Temporarily limited to 1 request at a time".into(),
        retry_after: None,
    };
    assert_eq!(
        route_cooldown(&concurrency),
        Some(CONCURRENCY_ROUTE_COOLDOWN),
        "a concurrency-limited route cools down briefly so another route is tried"
    );
    assert_eq!(breaker_outcome_for_start(&concurrency, BadKind::Failed), BreakerOutcome::Neutral);
    let quota = ProviderError::Status {
        status: 429,
        message: "out of quota".into(),
        retry_after: Some(Duration::from_secs(3600)),
    };
    assert_eq!(route_cooldown(&quota), Some(MAX_ROUTE_COOLDOWN));
    let limited = ProviderError::ModelLimited {
        status: Some(429),
        message: "shared usage limit".into(),
        retry_after: Duration::from_secs(30),
    };
    assert_eq!(breaker_outcome_for_start(&limited, BadKind::ModelLimited), BreakerOutcome::Neutral);
    assert_eq!(route_cooldown(&limited), Some(Duration::from_secs(30)));
    let refused = ProviderError::Status { status: 400, message: "bad".into(), retry_after: None };
    assert_eq!(breaker_outcome_for_start(&refused, BadKind::Refused), BreakerOutcome::Neutral);
    let no_money = ProviderError::Status { status: 402, message: "no money".into(), retry_after: None };
    assert_eq!(breaker_outcome_for_start(&no_money, BadKind::Refused), BreakerOutcome::Neutral);
    let no_key = ProviderError::Unavailable(
        "provider `p` has no usable key: key `k1` is unpaid (HTTP 402: no money; next check in 1m); earliest retry in 1m"
            .into(),
    );
    assert_eq!(breaker_outcome_for_start(&no_key, BadKind::Unavailable), BreakerOutcome::Neutral);
    // A key pool running dry on unpaid/refused keys must not open the provider breaker: sessions
    // fall back through their role routes instead.
    let breaker = Breaker::new("p", BreakerConfig::default());
    for _ in 0..20 {
        breaker.record_outcome(breaker_outcome_for_start(&no_key, BadKind::Unavailable));
        breaker.record_outcome(breaker_outcome_for_start(&no_money, BadKind::Refused));
    }
    assert!(!breaker.snapshot().open, "a route outage is neutral for the breaker");
    let server = ProviderError::Status { status: 503, message: "busy".into(), retry_after: None };
    assert_eq!(breaker_outcome_for_start(&server, BadKind::Failed), BreakerOutcome::Fault);
}
