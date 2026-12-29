//! What a request says.

use super::*;
use crate::run::feed::testkit::{config, empty_limits, idle_agents, snapshot_with};
use std::collections::HashSet;

#[test]
fn the_request_has_no_minimum_and_fits_the_role() {
    let limits = empty_limits();
    let agents = idle_agents("research", "researcher", 20);
    let s = snapshot_with(
        &[],
        &agents,
        &[config("research", "researcher", 20), config("build", "builder", 0)],
        &limits,
        &HashSet::new(),
        &[],
    );
    let c = &s.clusters["research"];
    let r = request("research", c, 8);
    assert!(r.contains("The research cluster has 20 idle researcher agents"), "{r}");
    assert!(r.contains("Add up to 8 new tasks for the research cluster"), "{r}");
    assert!(!r.contains("at least"), "no forced minimum: {r}");
    assert!(r.contains("only if genuinely needed"), "{r}");
    assert!(r.contains("if none are needed, finish without adding tasks and say why"), "{r}");
    assert!(r.contains("must say what it is for"), "{r}");
    assert!(r.contains("an open task"), "{r}");
    assert!(r.contains("Do not add tasks that only repeat"), "{r}");
    let b = request("build", &s.clusters["build"], 4);
    // build cluster has no agent rows here, so only check the role text.
    assert!(b.contains("do not wait on the open chain"), "{b}");
    assert!(!b.contains("at least"), "no forced minimum: {b}");
    let event = feed_event("master-plan".into(), "research", c, 8);
    assert_eq!(event.level, Level::Note);
    assert_eq!(event.title, "The feeder asked research to look into more", "it adds nothing to the gate");
    assert_eq!(
        feed_event("master-plan".into(), "build", &s.clusters["build"], 4).title,
        "The feeder asked for more build work"
    );
    assert!(event.detail.contains("asked for up to 8 tasks"), "{}", event.detail);
    let throttle = throttle_event("master-plan".into(), "research", "gate queue 2/2");
    assert_eq!(throttle.level, Level::Note);
    assert!(throttle.title.starts_with("Planning paused"));
    let esc = escalate_event("research", "gate_blocked", c);
    assert_eq!(esc.level, Level::Warn);
}
