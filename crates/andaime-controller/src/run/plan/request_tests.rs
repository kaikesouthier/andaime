//! The order of the requests, and which of them become one.

use super::*;
use crate::run::SpendState;
use crate::run::plan::queue::{Queued, enqueue, pick_pending};
use crate::run::testkit::Kit;
use std::collections::HashMap;

#[tokio::test]
async fn planner_priority_lowers_fill_and_unblock_below_audits_and_masters_move_to_improve() {
    let kit = Kit::new().await;
    let models = kit.ctx.models.as_ref();
    assert_eq!(planner_priority(models, &PlanKind::Initial), Priority::Control);
    assert_eq!(planner_priority(models, &PlanKind::Split { target: "T-001".into() }), Priority::Control);
    assert_eq!(planner_priority(models, &PlanKind::Fill { cluster: "core".into() }), Priority::Improve);
    assert_eq!(planner_priority(models, &PlanKind::Unblock { cluster: "core".into() }), Priority::Improve);
    kit.models.set_spend(SpendState::Capped);
    assert_eq!(planner_priority(models, &PlanKind::Initial), Priority::Improve);
    assert_eq!(planner_priority(models, &PlanKind::Fill { cluster: "core".into() }), Priority::Improve);
}

fn waits(queued: Queued) -> bool {
    matches!(queued, Queued::Waiting { .. } | Queued::Joined)
}

#[test]
fn plan_request_queue_coalesces_orders_and_never_drops_high_priority() {
    let limits = FlowLimits { plan_queue_max: 2, plan_max_planners: 2, ..FlowLimits::default() };
    let fill = |cluster: &str, now: i64| PlanRequest::fill(cluster, "fill", 2, 1, &limits, now);
    assert_eq!(PlanRequest::parse(&fill("core", 10).encode()), fill("core", 10));
    let plain = PlanRequest::parse("The overseer asks for a re-plan: more");
    assert_eq!(plain.kind, PlanKind::OverseerReplan);
    assert_eq!(plain.reason, "The overseer asks for a re-plan: more");

    let none = HashMap::new();
    let mut pending: Vec<PlanRequest> = Vec::new();
    assert!(waits(enqueue(&mut pending, &none, fill("a", 10), 20, &limits)));
    let newer = PlanRequest::fill("a", "newer fill", 3, 2, &limits, 30);
    assert!(waits(enqueue(&mut pending, &none, newer.clone(), 31, &limits)));
    let first_asked = PlanRequest { created_at: 10, ..newer };
    assert_eq!(pending, vec![first_asked], "a newer Fill for the same cluster takes the pending one's place");
    assert!(waits(enqueue(&mut pending, &none, fill("b", 10), 20, &limits)));
    assert!(!waits(enqueue(&mut pending, &none, fill("c", 10), 20, &limits)), "queue full: low-priority Fill dropped");
    let overseer = PlanRequest::overseer("overseer replan");
    assert!(
        waits(enqueue(&mut pending, &none, overseer.clone(), 20, &limits)),
        "high-priority request is never dropped"
    );
    assert!(pending.contains(&overseer), "{pending:?}");
    assert!(pending.iter().any(|p| p.is_fill() && p.cluster_name() == Some("b")), "a low-priority fill made room");
    let split = PlanRequest::split("T-009", "split");
    assert!(waits(enqueue(&mut pending, &none, split.clone(), 20, &limits)));
    assert!(pending.contains(&split) && pending.contains(&overseer));

    // Ordering: Initial/Split/OverseerReplan > Unblock > Fill.
    let mut pending =
        vec![fill("a", 10), PlanRequest::unblock("a", "unblock", &limits, 10), split.clone(), overseer.clone()];
    let busy = HashMap::new();
    let i = pick_pending(&mut pending, &busy, 20, &limits, true).unwrap();
    let picked = pending.remove(i);
    assert!(picked.kind.rank() == 0, "high-priority first: {picked:?}");
    let i = pick_pending(&mut pending, &busy, 20, &limits, true).unwrap();
    let picked = pending.remove(i);
    assert!(picked.kind.rank() <= 1, "unblock before fill: {picked:?}");

    // With two planners one Fill runs at a time: it hides pending Fills, not Unblock.
    let mut pending = vec![fill("a", 10), PlanRequest::unblock("b", "u", &limits, 10)];
    let busy = HashMap::from([("master-plan".to_owned(), fill("x", 10))]);
    let i = pick_pending(&mut pending, &busy, 20, &limits, true).unwrap();
    assert!(pending[i].is_unblock(), "a Fill is refused while another Fill runs");
    pending.remove(i);
    assert!(pick_pending(&mut pending, &busy, 20, &limits, true).is_none(), "no second concurrent Fill");
    assert!(pick_pending(&mut pending, &HashMap::new(), 20, &limits, false).is_none(), "capped provider refuses Fill");
    // A third planner lets another cluster's Fill run beside it, never the same cluster's, and
    // never on the last free planner.
    let three = FlowLimits { plan_max_planners: 3, ..limits };
    assert!(pick_pending(&mut pending, &busy, 20, &three, true).is_some_and(|i| pending[i].is_fill()));
    let same = HashMap::from([("master-plan".to_owned(), fill("a", 10))]);
    assert!(pick_pending(&mut pending, &same, 20, &three, true).is_none(), "one Fill per cluster");
    let two = HashMap::from([
        ("master-plan".to_owned(), fill("x", 10)),
        ("master-plan-2".to_owned(), PlanRequest::split("T-001", "b")),
    ]);
    assert!(pick_pending(&mut pending, &two, 20, &three, true).is_none(), "the last planner stays free");

    // Expired Fill requests are dropped; high-priority requests never expire.
    let mut pending = vec![fill("a", 10), overseer];
    let now = 10 + limits.plan_fill_expires_ms + 1;
    let i = pick_pending(&mut pending, &HashMap::new(), now, &limits, true).unwrap();
    assert_eq!(pending[i].kind, PlanKind::OverseerReplan);
    assert_eq!(pending.len(), 1, "the expired Fill was pruned");

    // Planner slot cap.
    let busy = HashMap::from([
        ("master-plan".to_owned(), PlanRequest::overseer("a")),
        ("master-plan-2".to_owned(), PlanRequest::split("T-001", "b")),
    ]);
    let mut pending = vec![PlanRequest::initial("initial")];
    assert!(pick_pending(&mut pending, &busy, 20, &limits, true).is_none(), "two planners already busy");
}

#[test]
fn plan_queue_coalesces_split_and_reissue_requests_and_bounds_high_priority_overflow() {
    let limits = FlowLimits { plan_queue_max: 2, plan_max_planners: 2, ..FlowLimits::default() };
    let none = HashMap::new();
    let mut pending: Vec<PlanRequest> = Vec::new();
    assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-001", "first split"), 10, &limits)));
    assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-001", "second split"), 11, &limits)));
    assert_eq!(pending.len(), 1, "a split for the same target coalesces");
    assert_eq!(pending[0].reason, "first split\n\nsecond split", "and keeps both instructions");
    assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-002", "other split"), 12, &limits)));
    assert_eq!(pending.len(), 2, "a different target is a separate request");
    // High-priority overflow is refused rather than exceeding the bound.
    assert!(!waits(enqueue(&mut pending, &none, PlanRequest::split("T-003", "third split"), 13, &limits)));
    assert_eq!(pending.len(), 2, "the queue never exceeds plan_queue_max");
    // A high-priority request still displaces a low-priority Fill when the queue is full.
    let one = FlowLimits { plan_queue_max: 1, plan_max_planners: 2, ..FlowLimits::default() };
    let mut pending = vec![PlanRequest::fill("core", "fill", 2, 1, &one, 10)];
    assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-001", "split"), 11, &one)));
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, PlanKind::Split { target: "T-001".into() });
    // Reissue coalesces per target set regardless of order.
    let mut pending: Vec<PlanRequest> = Vec::new();
    assert!(waits(enqueue(&mut pending, &none, PlanRequest::reissue(&["T-001", "T-002"], "repair a"), 10, &limits)));
    assert!(waits(enqueue(&mut pending, &none, PlanRequest::reissue(&["T-002", "T-001"], "repair b"), 11, &limits)));
    assert_eq!(pending.len(), 1, "the same target set coalesces");
    assert!(
        matches!(&pending[0].kind, PlanKind::Reissue { targets } if targets.iter().map(String::as_str).collect::<Vec<_>>() == ["T-001", "T-002"])
    );
    assert_eq!(PlanRequest::parse(&pending[0].encode()).kind, pending[0].kind);
    assert!(PlanRequest::parse(&PlanRequest::reissue(&["T-001"], "r").encode()).is_repair());
    assert_eq!(PlanRequest::split("T-001", "r").replace_targets(), vec!["T-001".to_owned()]);
}
