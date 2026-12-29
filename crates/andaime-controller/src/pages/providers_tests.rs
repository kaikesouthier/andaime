use super::*;
use andaime_agent::{Routes, Waiting};
use andaime_core::{Usage, UsageRole};
use andaime_provider::Limiter;

#[test]
fn a_burst_of_zero_is_the_rate_rounded_up() {
    let limits = |burst, max_rps| Limits { burst, max_rps, ..Limits::default() };
    assert_eq!(burst(&limits(3, 2.0)), 3);
    assert_eq!(burst(&limits(0, 2.5)), 3);
    assert_eq!(burst(&limits(0, 0.25)), 1);
}

#[test]
fn a_pool_counts_its_waiting_turns_by_priority() {
    let wait = |priority, waited_ms| Waiting { agent: "a".into(), what: "x".into(), priority, unblocks: 0, waited_ms };
    let s = SchedulerSnapshot {
        pool: "driftwood".into(),
        in_use: 24,
        total: 24,
        waiting: vec![wait(Priority::Control, 10), wait(Priority::Normal, 900), wait(Priority::Normal, 40)],
    };
    let v = pool_view(&s);
    assert_eq!(v.waiting, WaitingCounts { control: 1, path: 0, normal: 2, improve: 0 });
    assert_eq!((v.in_use, v.total, v.longest_wait_ms), (24, 24, 900));
    let idle = SchedulerSnapshot { waiting: Vec::new(), ..s };
    assert_eq!(pool_view(&idle).longest_wait_ms, 0);
}

#[test]
fn bad_turns_are_added_up_by_label() {
    let c = |kind: &str, resolution: &str, n| andaime_store::BadTurnCount {
        kind: kind.into(),
        resolution: resolution.into(),
        n,
    };
    let b = bad_turns(&[c("lazy", "retry", 3), c("lazy", "parked", 1), c("some_new_kind", "retry", 5)]);
    assert_eq!((b.today, b.fixed, b.parked), (9, 8, 1));
    assert_eq!(b.kinds.iter().map(|k| (k.label.as_str(), k.n)).collect::<Vec<_>>()[0], ("some new kind", 5));
    assert_eq!(b.kinds.len(), 2);
}

/// Models whose master is past its cap.
struct Capped;

impl Models for Capped {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(match role {
            ModelRole::Overseer => Unavailable::OverBudget { provider: "deepseek".into() },
            other => Unavailable::NotConfigured(other),
        })
    }
    fn usage(&self, _: UsageRole, _: &str, _: &str, _: &Usage) {}
    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

#[test]
fn an_account_aggregates_its_key_limiters_and_pools() {
    let limiter = |provider: &str, rps: f64, requests: u64, rate_limited: u64, paused_ms: u64| {
        let l = Limiter::new(provider, Limits::default()).unwrap();
        LimiterSnapshot { provider: provider.into(), rps, requests, rate_limited, paused_ms, ..l.snapshot() }
    };
    let a = limiter("driftwood/k1", 1.8, 10, 3, 500);
    let b = limiter("driftwood/k2", 2.0, 4, 0, 0);
    let worst = worst_limiter("driftwood", &[&a, &b]).unwrap();
    assert_eq!(
        (worst.provider.as_str(), worst.rps, worst.rate_limited, worst.paused_ms),
        ("driftwood", 1.8, 3, 500),
        "the worst key's snapshot is relabelled to the account"
    );
    assert!(worst_limiter("driftwood", &[]).is_none());
    let s1 = SchedulerSnapshot { pool: "driftwood".into(), in_use: 2, total: 24, waiting: Vec::new() };
    let s2 = SchedulerSnapshot { pool: "driftwood2".into(), in_use: 1, total: 8, waiting: Vec::new() };
    let merged = aggregate_pool(&[&s1, &s2]).unwrap();
    assert_eq!((merged.in_use, merged.total), (3, 32));
    assert!(aggregate_pool(&[]).is_none());
}

#[test]
fn a_role_says_why_it_cannot_run() {
    assert_eq!(role_state(&Capped, ModelRole::Overseer), RoleState::OverBudget);
    assert_eq!(role_state(&Capped, ModelRole::Worker), RoleState::NotConfigured);
}
