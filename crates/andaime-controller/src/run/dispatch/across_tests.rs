//! Who goes over to a cluster that has nobody, and who stays.

use super::*;
use crate::run::dispatch::tests::{agent, set, task};
use andaime_store::TaskData;

/// A task for the cluster `study`, where the tests have nobody unless they say so.
fn study(id: &str, seq: i64, priority: &str) -> TaskRow {
    TaskRow { cluster: "study".into(), ..task(id, seq, priority, TaskState::Ready, &["docs/**"]) }
}

fn build(id: &str, seq: i64, priority: &str) -> TaskRow {
    task(id, seq, priority, TaskState::Ready, &[&format!("{id}/**")])
}

fn of_study(id: &str, state: AgentState) -> AgentRow {
    AgentRow { cluster: "study".into(), state, ..agent(id, "w-1") }
}

fn over(tasks: &[TaskRow], agents: &[AgentRow]) -> Option<(String, String)> {
    over_with(tasks, agents, &FlowLimits::default())
}

fn over_with(tasks: &[TaskRow], agents: &[AgentRow], limits: &FlowLimits) -> Option<(String, String)> {
    let (online, busy, working) = (set(&["w-1"]), set(&["b-busy"]), set(&[]));
    let now = Now { online: &online, busy: &busy, working: &working };
    let (agent, cluster) = goes_over(tasks, agents, now, LeasePolicy::Legacy, limits)?;
    Some((agent.id.clone(), cluster.to_owned()))
}

fn goes(id: &str) -> Option<(String, String)> {
    Some((id.to_owned(), "study".to_owned()))
}

/// Seen live: the mend of a test waited 78 minutes for a researcher, and all four had gone to build.
#[test]
fn work_where_nobody_is_gets_the_next_one_who_is_through() {
    let builders = [agent("b-1", "w-1"), agent("b-2", "w-1")];
    let small = [build("T-1", 1, "improve"), build("T-2", 2, "normal")];
    let mend = study("T-3", 3, "path");
    assert_eq!(over(&small, &builders), None, "nobody is missing anywhere");
    let all = [&small[..], std::slice::from_ref(&mend)].concat();
    assert_eq!(over(&all, &builders), goes("b-1"));

    // Somebody of its own cluster is there, at work or not.
    for state in [AgentState::Idle, AgentState::Thinking, AgentState::Tool] {
        let there = [&builders[..], &[of_study("s-1", state)]].concat();
        assert_eq!(over(&all, &there), None, "{state:?}");
    }
    for state in [AgentState::Paused, AgentState::Stopped] {
        let there = [&builders[..], &[of_study("s-1", state)]].concat();
        assert_eq!(over(&all, &there), goes("b-1"), "{state:?}");
    }
}

#[test]
fn who_has_something_before_it_to_do_stays() {
    let builders = [agent("b-1", "w-1"), agent("b-2", "w-1")];
    let first = [build("T-1", 1, "path"), study("T-3", 3, "path"), build("T-4", 4, "path")];
    assert_eq!(over(&first, &builders[..1]), None, "T-1 is older");
    assert_eq!(over(&first, &builders), goes("b-2"), "one is enough for T-1");
    let urgent = TaskRow { data: TaskData { mends: 2, ..build("T-9", 9, "path").data }, ..build("T-9", 9, "path") };
    assert_eq!(over(&[study("T-3", 3, "path"), urgent], &builders[..1]), None, "it repairs what worked");
    // Work that cannot begin now keeps nobody.
    let running = task("T-0", 0, "normal", TaskState::Running, &["T-1/**"]);
    assert_eq!(over(&[running, build("T-1", 1, "path"), study("T-3", 3, "path")], &builders[..1]), goes("b-1"));
    let full = FlowLimits { gate_wip_limit: 1, ..FlowLimits::default() };
    let running = task("T-0", 0, "normal", TaskState::Running, &["elsewhere/**"]);
    let mut read = study("T-3", 3, "path");
    read.kind = "research".into();
    assert_eq!(over_with(&[running, build("T-1", 1, "path"), read], &builders[..1], &full), goes("b-1"));
}

#[test]
fn who_may_not_take_it_or_is_awaited_elsewhere_stays() {
    let mend = |not_by: &[&str]| {
        let t = study("T-3", 3, "path");
        TaskRow { data: TaskData { not_by: not_by.iter().map(|a| (*a).to_owned()).collect(), ..t.data.clone() }, ..t }
    };
    let builders = [agent("b-1", "w-1"), agent("b-2", "w-1")];
    assert_eq!(over(&[mend(&["b-1"])], &builders), goes("b-2"));
    assert_eq!(over(&[mend(&["b-1", "b-2"])], &builders), None);
    let known = [&builders[..], &[of_study("s-1", AgentState::Idle)]].concat();
    assert_eq!(over(&[mend(&["s-1"])], &known), goes("b-1"), "the only one there built it");

    let mut back = task("T-5", 5, "normal", TaskState::SentBack, &["x/**"]);
    back.owner = Some("b-1".into());
    assert_eq!(over(&[mend(&[]), back], &builders), goes("b-2"), "b-1 goes on with what came back");
    let busy = [agent("b-busy", "w-1"), agent("b-away", "w-2")];
    assert_eq!(over(&[mend(&[])], &busy), None, "one runs a session, and the other's worker is gone");
}

#[test]
fn a_cluster_that_the_owner_paused_gets_nobody() {
    let paused = AgentRow { paused_reason: CLUSTER_PAUSED.into(), ..of_study("s-1", AgentState::Paused) };
    assert_eq!(over(&[study("T-3", 3, "path")], &[agent("b-1", "w-1"), paused]), None);
}

#[test]
fn an_owner_elsewhere_or_in_not_by_does_not_keep_work_waiting_there() {
    let now = andaime_store::now_ms();
    let mut back = study("T-3", 3, "path");
    back.state = TaskState::SentBack;
    back.owner = Some("s-1".into());
    back.updated_at = now;
    let builders = [agent("b-1", "w-1"), agent("b-2", "w-1")];
    // An owner in another cluster is not somebody there: another cluster's idle agent goes over.
    let away = AgentRow { cluster: "web".into(), ..agent("s-1", "w-1") };
    let agents = [&builders[..], std::slice::from_ref(&away)].concat();
    assert_eq!(over(&[back.clone()], &agents), goes("b-1"));
    // An owner of the cluster in not_by may not take it either.
    let mut excluded = back.clone();
    excluded.data.not_by = vec!["s-1".into()];
    let own = [&builders[..], &[of_study("s-1", AgentState::Idle)]].concat();
    assert_eq!(over(&[excluded], &own), goes("b-1"));
    // A fitting owner of the cluster still keeps the work there.
    assert_eq!(over(&[back], &own), None);
}
