//! What is wrong with the models: bad answers, limits, and turns that wait.

use crate::overview::MINUTE_MS;
use crate::overview::inputs::HealthInputs;
use crate::overview::issue::{HealthIssue, IssueSeverity, Remediation, health_issue, how_long_ms};
use crate::overview::thresholds::{
    GATE_RATE_WINDOW_MS, PROVIDER_BAD_TURN_STORM, PROVIDER_CONCURRENCY_LIMITS, PROVIDER_QUEUE_STALL_MS,
    PROVIDER_RATE_LIMIT_STORM,
};

/// The models give answers nobody can use.
pub(super) fn answer_issues(inputs: &HealthInputs, issues: &mut Vec<HealthIssue>) {
    if inputs.lazy_turns_15m.saturating_add(inputs.truncated_turns_15m) >= PROVIDER_BAD_TURN_STORM {
        issues.push(health_issue(
            "bad_turn_storm",
            IssueSeverity::Warn,
            "agents",
            "repeated Lazy/Truncated model answers",
            "Models are producing repeated bad turns",
            format!(
                "{} lazy (text without a tool call) and {} cut-off bad turns across agents in the last {} \
                 minutes ({} bad turns in all).",
                inputs.lazy_turns_15m,
                inputs.truncated_turns_15m,
                GATE_RATE_WINDOW_MS / MINUTE_MS,
                inputs.bad_turns_15m
            ),
            None,
            vec![
                format!("lazy_turns_15m={}", inputs.lazy_turns_15m),
                format!("truncated_turns_15m={}", inputs.truncated_turns_15m),
                format!("bad_turns_15m={}", inputs.bad_turns_15m),
            ],
            Some(("Open providers", "/providers")),
            Some(Remediation::both(
                "session_route_failover",
                "sessions retry a lazy turn with a forced tool call, switch routes after three turns and park \
                 with a clear reason; watchdogs flag looping agents.",
                "check the bad-turn mix on Providers and move a role to a steadier model if it persists.",
            )),
        ));
    }
}

/// The provider limits what it takes.
pub(super) fn limit_issues(inputs: &HealthInputs, issues: &mut Vec<HealthIssue>) {
    let p = &inputs.provider;
    let mild_limit = p.rate_limited_window >= PROVIDER_RATE_LIMIT_STORM
        || p.concurrency_limited_window >= PROVIDER_CONCURRENCY_LIMITS
        || p.quota_limited_window > 0
        || p.overloaded_window >= PROVIDER_CONCURRENCY_LIMITS
        || !p.reduced_concurrency.is_empty();
    if mild_limit || !p.limited_accounts.is_empty() {
        // A provider that says "so many at once" is used to the full: what it turns away takes the next place that
        // gets free. That is the pace there is and no fault. Where nothing gets through at all, the line stalls.
        let severity = if p.quota_limited_window > 0 {
            IssueSeverity::Bad
        } else if p.overloaded_window >= PROVIDER_CONCURRENCY_LIMITS {
            IssueSeverity::Warn
        } else {
            IssueSeverity::Constrained
        };
        let mut parts = vec![format!(
            "{} rate-limit event(s) in the last {} minutes",
            p.rate_limited_window,
            GATE_RATE_WINDOW_MS / MINUTE_MS
        )];
        if p.concurrency_limited_window > 0 {
            parts.push(format!("{} concurrency", p.concurrency_limited_window));
        }
        if p.quota_limited_window > 0 {
            parts.push(format!("{} quota", p.quota_limited_window));
        }
        if p.overloaded_window > 0 {
            parts.push(format!("{} overloaded", p.overloaded_window));
        }
        if !p.reduced_concurrency.is_empty() {
            parts.push(format!("effective concurrency reduced for {}", p.reduced_concurrency.join(", ")));
        }
        if !p.limited_accounts.is_empty() {
            parts.push(format!("paused or rate-cut accounts: {}", p.limited_accounts.join(", ")));
        }
        if p.paused_ms > 0 {
            parts.push(format!("paused {}", how_long_ms(i64::try_from(p.paused_ms).unwrap_or(i64::MAX))));
        }
        let since = p.last_limit_ms_ago.and_then(|ago| inputs.now.checked_sub(i64::try_from(ago).unwrap_or(i64::MAX)));
        issues.push(health_issue(
            "provider_rate_limited",
            severity,
            "provider",
            "provider rate or concurrency limits (429/529)",
            "Provider accounts are being rate limited",
            format!("{}.", parts.join("; ")),
            since,
            vec![
                format!("rate_limited_15m={}", p.rate_limited_window),
                format!("concurrency_limited_15m={}", p.concurrency_limited_window),
                format!("quota_limited_15m={}", p.quota_limited_window),
                format!("overloaded_15m={}", p.overloaded_window),
                format!("paused_ms={}", p.paused_ms),
                format!("reduced_accounts={}", p.reduced_concurrency.join(",")),
                format!("limited_accounts={}", p.limited_accounts.join(",")),
                format!(
                    "last_limit_ms_ago={}",
                    p.last_limit_ms_ago.map_or_else(|| "none".to_owned(), |v| v.to_string())
                ),
            ],
            Some(("Open providers", "/providers")),
            Some(Remediation::both(
                "provider_adaptive_concurrency",
                "the limiter lowers each account's effective concurrency to the provider's stated limit, cools \
                 the route and fails sessions over to another route.",
                "check the provider's shared-account quota; lower the account's configured max_concurrency or move \
                 a role to another provider.",
            )),
        ));
    }
}

/// Turns wait for the provider.
pub(super) fn queue_issues(inputs: &HealthInputs, issues: &mut Vec<HealthIssue>) {
    if inputs.provider.waiting > 0
        && (inputs.provider.streams == 0
            || inputs.provider.waiting >= inputs.provider.streams
            || inputs.provider.longest_wait_ms >= PROVIDER_QUEUE_STALL_MS)
    {
        let since = (inputs.provider.longest_wait_ms > 0)
            .then(|| inputs.now.saturating_sub(i64::try_from(inputs.provider.longest_wait_ms).unwrap_or(i64::MAX)));
        let moving = inputs.provider.in_use > 0 || inputs.provider.turns_per_min.is_some_and(|t| t > 0);
        let evidence = vec![
            format!("waiting={}", inputs.provider.waiting),
            format!("streams={}", inputs.provider.streams),
            format!("in_use={}", inputs.provider.in_use),
            format!("longest_wait_ms={}", inputs.provider.longest_wait_ms),
        ];
        if !moving && inputs.provider.longest_wait_ms >= PROVIDER_QUEUE_STALL_MS {
            issues.push(health_issue(
                "provider_stalled",
                IssueSeverity::Warn,
                "provider",
                "provider queue with no active requests",
                "The provider queue is stalled",
                format!(
                    "{} turns wait for the provider, none is in use and the longest wait is {} (turns/min {}).",
                    inputs.provider.waiting,
                    how_long_ms(i64::try_from(inputs.provider.longest_wait_ms).unwrap_or(i64::MAX)),
                    inputs.provider.turns_per_min.unwrap_or(0)
                ),
                since,
                evidence,
                Some(("Open providers", "/providers")),
                Some(Remediation::both(
                    "provider_check_queue",
                    "route selection skips cooled or paused routes and retries once the limiter pause ends.",
                    "open Providers and check the limiter pause, breaker and account quota.",
                )),
            ));
        } else {
            let rate = inputs.provider.turns_per_min.map_or_else(String::new, |t| format!(", {t} turns/min"));
            issues.push(health_issue(
                "provider_congested",
                IssueSeverity::Constrained,
                "provider",
                "all provider streams are busy",
                "The provider queue is waiting",
                format!(
                    "{} turns wait for provider capacity ({} of {} streams in use, longest wait {}{rate}).",
                    inputs.provider.waiting,
                    inputs.provider.in_use,
                    inputs.provider.streams,
                    how_long_ms(i64::try_from(inputs.provider.longest_wait_ms).unwrap_or(i64::MAX))
                ),
                since,
                evidence,
                Some(("Open providers", "/providers")),
                Some(Remediation::both(
                    "provider_wait",
                    "the scheduler queues turns by priority and ages waiting turns so none starves.",
                    "open Providers if waits keep growing; reduce agent concurrency or add streams.",
                )),
            ));
        }
    }
}
