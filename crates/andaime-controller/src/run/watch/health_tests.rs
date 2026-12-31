//! A fault that lasts is told once.

use super::*;
use crate::run::plan::testkit::Kit;

fn health_issue(id: &str, severity: IssueSeverity) -> HealthIssue {
    HealthIssue {
        id: id.into(),
        severity,
        subsystem: "gate",
        cause: "no active attempt".into(),
        title: "The merge gate is stalled".into(),
        detail: "2 queued, 0 of 2 attempts active, oldest wait 6m".into(),
        since_ms: None,
        evidence: vec!["queued=2".into()],
        links: Vec::new(),
        remediation: Some(crate::overview::Remediation::automatic("test_release", "retry claims")),
    }
}

#[tokio::test]
async fn health_episodes_are_recorded_once_escalated_and_cleared() {
    let kit = Kit::new().await;
    let mut rx = kit.ctx.events.subscribe();
    let mut active = BTreeMap::new();
    let warn = RunHealth {
        overall: crate::overview::HealthOverall::Warn,
        issues: vec![health_issue("gate_starved", IssueSeverity::Warn)],
        ..RunHealth::default()
    };
    let (entered, cleared) = record_health_episodes(&kit.ctx, &mut active, &warn, 0).await;
    assert_eq!((entered.as_slice(), cleared.as_slice()), (["gate_starved".to_owned()].as_slice(), [].as_slice()));
    let events = kit.ctx.store.recent_events(10).await.unwrap();
    assert_eq!(
        events.iter().filter(|e| e.kind == HEALTH_EVENT_KIND && e.subject == "gate_starved").count(),
        1,
        "one enter event: {events:?}"
    );
    assert!(
        matches!(rx.try_recv(), Ok(RunEvent::Escalation { agent, reason }) if agent == HEALTH_AGENT && reason.contains("stalled")),
        "a warning health issue escalates once"
    );

    // The same assessment again is not a new episode.
    let (again, _) = record_health_episodes(&kit.ctx, &mut active, &warn, 0).await;
    assert!(again.is_empty());
    assert!(rx.try_recv().is_err(), "no repeat escalation");
    assert_eq!(
        kit.ctx.store.recent_events(10).await.unwrap().iter().filter(|e| e.kind == HEALTH_EVENT_KIND).count(),
        1
    );

    // Constrained capacity issues do not trigger an escalation, only a note.
    let mut constrained = warn.clone();
    constrained.overall = crate::overview::HealthOverall::Constrained;
    constrained.issues = vec![
        health_issue("gate_starved", IssueSeverity::Warn),
        health_issue("provider_congested", IssueSeverity::Constrained),
    ];
    let (entered, _) = record_health_episodes(&kit.ctx, &mut active, &constrained, 0).await;
    assert_eq!(entered, ["provider_congested".to_owned()]);
    assert!(rx.try_recv().is_err(), "provider congestion is not an escalation");
    let events = kit.ctx.store.recent_events(10).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == HEALTH_EVENT_KIND && e.subject == "provider_congested" && e.level == Level::Note)
    );

    // Everything clears: clear events resolve the enter events in the desk's rules.
    let ok = RunHealth::default();
    let (_, cleared) = record_health_episodes(&kit.ctx, &mut active, &ok, OVER_AFTER_MS).await;
    assert_eq!(cleared.len(), 2);
    assert!(active.is_empty());
    let events = kit.ctx.store.recent_events(20).await.unwrap();
    let clears: Vec<_> =
        events.iter().filter(|e| e.kind == HEALTH_EVENT_KIND && e.title.starts_with(HEALTH_CLEARED_PREFIX)).collect();
    assert_eq!(clears.len(), 2, "{events:?}");
    let triage = crate::run::desk::rules::triage(events, &crate::run::desk::rules::Facts::default());
    assert!(
        triage.machine.iter().all(|i| i.event.kind != HEALTH_EVENT_KIND),
        "cleared health events leave the machine's open items: {:?}",
        triage.machine
    );

    // A later episode is announced again.
    let (reentered, _) = record_health_episodes(&kit.ctx, &mut active, &warn, 0).await;
    assert_eq!(reentered, ["gate_starved".to_owned()]);
    let events = kit.ctx.store.recent_events(20).await.unwrap();
    let triage = crate::run::desk::rules::triage(events, &crate::run::desk::rules::Facts::default());
    assert!(
        triage.machine.iter().any(|i| i.event.kind == HEALTH_EVENT_KIND && i.event.subject == "gate_starved"),
        "a new enter after a clear stays open: {:?}",
        triage.machine
    );
}

/// A number that moves around a limit is one fault, not a new one at each turn.
#[tokio::test]
async fn an_issue_that_comes_and_goes_is_told_once() {
    let kit = Kit::new().await;
    let mut active = Episodes::new();
    let now = |minute: i64| minute * 60_000;
    let of = |severity: Option<IssueSeverity>| RunHealth {
        issues: severity.map(|s| health_issue("worker_disk_low", s)).into_iter().collect(),
        ..RunHealth::default()
    };
    let (warn, bad) = (Some(IssueSeverity::Warn), Some(IssueSeverity::Bad));
    for (minute, severity, told, over) in [
        (0, warn, true, false),
        (1, None, false, false),
        (9, warn, false, false),
        (15, None, false, false),
        (16, bad, true, false),
        (17, warn, false, false),
        (18, bad, false, false),
        (27, None, false, false),
        (28, None, false, true),
        (29, warn, true, false),
    ] {
        let (entered, cleared) = record_health_episodes(&kit.ctx, &mut active, &of(severity), now(minute)).await;
        assert_eq!((entered.len(), cleared.len()), (usize::from(told), usize::from(over)), "minute {minute}");
    }
}

/// Builders that waited for the gate to drain were escalated as a fault, and the overseer
/// planned more work for them.
#[tokio::test]
async fn idle_agents_are_escalated_only_while_the_gate_has_room() {
    let kit = Kit::new().await;
    let mut rx = kit.ctx.events.subscribe();
    let limit = FlowLimits::for_settings(&kit.ctx.settings).queue_limit();
    for (queued, escalated) in [(limit, false), (limit - 1, true)] {
        for id in ["idle_behind_gate", "idle_runnable"] {
            let health = RunHealth {
                issues: vec![health_issue(id, IssueSeverity::Warn)],
                gate: crate::overview::GateStats { queued, ..crate::overview::GateStats::default() },
                ..RunHealth::default()
            };
            let (entered, _) = record_health_episodes(&kit.ctx, &mut Episodes::new(), &health, 0).await;
            assert_eq!(entered, [id.to_owned()], "the panel shows it either way");
            assert_eq!(matches!(rx.try_recv(), Ok(RunEvent::Escalation { .. })), escalated, "{id}, {queued} queued");
        }
    }
}
