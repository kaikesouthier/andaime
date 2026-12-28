//! Helper task tracking: which open helper children cannot make progress, the digest line,
//! and the watch tick's escalation of stalled helpers.

use super::done::is_done;
use super::lease::Occupancy;
use super::{RunCtx, RunEvent, run_paused};
use andaime_store::lease::LeasePolicy;
use andaime_store::{AgentRow, AgentState, Level, NewEvent, TaskRow, TaskState};
use std::collections::{HashMap, HashSet};

/// An open helper child of an open parent that cannot make progress now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HelperStall {
    pub child: String,
    pub parent: String,
    pub state: TaskState,
    pub owner: Option<String>,
    pub why: String,
}

/// The agents of the run that are blocked at a helper barrier: they own a running task with at
/// least one open helper child and so cannot finish it until that child closes.
fn barrier_blocked(tasks: &[TaskRow], agents: &[AgentRow]) -> HashSet<String> {
    let open_children: HashSet<&str> =
        tasks.iter().filter(|t| t.state.is_open()).filter_map(|t| t.data.parent.as_deref()).collect();
    let running_parents: HashSet<&str> = tasks
        .iter()
        .filter(|t| t.state == TaskState::Running && open_children.contains(t.id.as_str()))
        .map(|t| t.id.as_str())
        .collect();
    agents
        .iter()
        .filter(|a| a.task_id.as_deref().is_some_and(|id| running_parents.contains(id)))
        .map(|a| a.id.clone())
        .collect()
}

/// Whether `agent` can take work now: an agent with no worker yet (unplaced) is not ruled out,
/// while one whose known worker is offline, draining or excluded is unavailable.
fn agent_worker_usable(agent: &AgentRow, online: &HashSet<String>) -> bool {
    agent.worker_id.as_deref().is_none_or(|w| online.contains(w))
}

/// Whether some agent of `cluster` other than the parent's owner is non-held, not blocked at a
/// helper barrier, on a usable worker, and so could take the child.
fn has_other_agent(
    cluster: &str,
    parent_owner: Option<&str>,
    agents: &[AgentRow],
    blocked: &HashSet<String>,
    online: &HashSet<String>,
) -> bool {
    agents.iter().any(|a| {
        a.cluster == cluster
            && Some(a.id.as_str()) != parent_owner
            && !matches!(a.state, AgentState::Paused | AgentState::Stopped)
            && !blocked.contains(&a.id)
            && agent_worker_usable(a, online)
    })
}

/// The agents of `cluster` that are not held, not barrier-blocked and not the parent's owner but
/// sit on a worker that is offline, draining or excluded.
fn agents_on_unusable_workers(
    cluster: &str,
    parent_owner: Option<&str>,
    agents: &[AgentRow],
    blocked: &HashSet<String>,
    online: &HashSet<String>,
) -> bool {
    agents.iter().any(|a| {
        a.cluster == cluster
            && Some(a.id.as_str()) != parent_owner
            && !matches!(a.state, AgentState::Paused | AgentState::Stopped)
            && !blocked.contains(&a.id)
            && !agent_worker_usable(a, online)
    })
}

/// Why an open child's recorded owner agent cannot serve it, if any.
fn owner_unavailable(owner: &str, agents: &[AgentRow], online: &HashSet<String>) -> Option<String> {
    match agents.iter().find(|a| a.id == owner) {
        None => Some(format!("its agent {owner} is not in this run")),
        Some(a) if matches!(a.state, AgentState::Paused | AgentState::Stopped) => {
            Some(format!("its agent {owner} is paused/stopped"))
        }
        Some(a) if !agent_worker_usable(a, online) => Some(format!("its agent {owner} is on an unavailable worker")),
        Some(_) => None,
    }
}

/// Pure: open children of open parents that cannot make progress now.
pub(crate) fn stalled_helpers(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> Vec<HelperStall> {
    let by_id: HashMap<&str, &TaskRow> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let blocked = barrier_blocked(tasks, agents);
    let occ = Occupancy::of(tasks, agents, working, policy);
    let mut out = Vec::new();
    for child in tasks {
        if !child.state.is_open() {
            continue;
        }
        let Some(parent_id) = child.data.parent.as_deref() else { continue };
        let Some(parent) = by_id.get(parent_id) else { continue };
        if !parent.state.is_open() {
            continue;
        }
        let lease_block =
            || occ.conflict(child).map(|holder| format!("its lease is blocked by {} ({})", holder.id, holder.state));
        let no_agent = || {
            if agents_on_unusable_workers(&child.cluster, parent.owner.as_deref(), agents, &blocked, online) {
                Some(format!(
                    "no other agent of cluster `{}` is available (its worker is unavailable: offline, draining or \
                     excluded)",
                    child.cluster
                ))
            } else {
                Some(format!("no other agent of cluster `{}` is available", child.cluster))
            }
        };
        let why = match child.state {
            TaskState::Paused => Some("paused (held by the gate or the overseer)".to_owned()),
            TaskState::Running => match child.owner.as_deref() {
                None => Some("it has no owner agent".to_owned()),
                Some(owner) => owner_unavailable(owner, agents, online),
            },
            TaskState::SentBack if child.owner.is_some() => {
                let owner = child.owner.as_deref().unwrap_or_default();
                owner_unavailable(owner, agents, online).or_else(lease_block)
            }
            TaskState::Ready | TaskState::SentBack => lease_block().or_else(|| {
                if has_other_agent(&child.cluster, parent.owner.as_deref(), agents, &blocked, online) {
                    None
                } else {
                    no_agent()
                }
            }),
            _ => None,
        };
        if let Some(why) = why {
            out.push(HelperStall {
                child: child.id.clone(),
                parent: parent_id.to_owned(),
                state: child.state,
                owner: child.owner.clone(),
                why,
            });
        }
    }
    out
}

/// Digest line for the run's helper tasks; empty when the run has no helper tasks.
pub(crate) fn helper_summary(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> String {
    let helpers: Vec<&TaskRow> = tasks.iter().filter(|t| t.data.parent.is_some()).collect();
    if helpers.is_empty() {
        return String::new();
    }
    let total = helpers.len();
    let open = helpers.iter().filter(|t| t.state.is_open()).count();
    let max_depth = helpers.iter().map(|t| t.data.spawn_depth).max().unwrap_or(0);
    let open_parents: HashSet<&str> =
        helpers.iter().filter(|t| t.state.is_open()).filter_map(|t| t.data.parent.as_deref()).collect();
    let parents: Vec<&TaskRow> =
        tasks.iter().filter(|t| t.state == TaskState::Running && open_parents.contains(t.id.as_str())).collect();
    let ids = if parents.is_empty() {
        "none".to_owned()
    } else {
        parents.iter().map(|t| t.id.as_str()).collect::<Vec<_>>().join(", ")
    };
    let stalled = stalled_helpers(tasks, agents, online, working, policy).len();
    format!(
        "- Helper tasks: {open} open of {total} ({max_depth} depth); parents waiting at finish: {} ({ids}); paused or \
         held helpers: {stalled}.",
        parents.len()
    )
}

/// The watch tick's stalled-helper escalation: one escalation per child signature; a standing
/// stall does not repeat every minute, while a changed owner/state or a new episode escalates
/// again.
pub(crate) async fn escalate_stalled_helpers(ctx: &RunCtx, marks: &mut HashMap<String, String>) {
    if run_paused(ctx).await || is_done(ctx).await {
        return;
    }
    let tasks = match ctx.store.tasks(ctx.run_id).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "listing tasks for stalled helper escalation failed");
            return;
        }
    };
    let agents = match ctx.store.agents(ctx.run_id).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(error = %e, "listing agents for stalled helper escalation failed");
            return;
        }
    };
    let online: HashSet<String> = ctx
        .hub
        .live_workers()
        .into_iter()
        .filter(|w| !w.draining && !ctx.settings.exclude_workers.contains(&w.id))
        .map(|w| w.id)
        .collect();
    let working = HashSet::new();
    let stalls = stalled_helpers(&tasks, &agents, &online, &working, ctx.settings.lease_policy);
    let parents: HashMap<&str, &TaskRow> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut current = HashMap::new();
    for stall in &stalls {
        let owner_state =
            stall.owner.as_deref().and_then(|owner| agents.iter().find(|a| a.id == owner).map(|a| a.state));
        let signature = format!("{}:{:?}:{}", stall.state, owner_state, stall.why);
        current.insert(stall.child.clone(), signature.clone());
        if marks.get(&stall.child) == Some(&signature) {
            continue;
        }
        marks.insert(stall.child.clone(), signature);
        let parent_owner = parents.get(stall.parent.as_str()).and_then(|p| p.owner.clone());
        let reason = format!(
            "helper {} of {} is {}: {}; {} cannot finish until {} merges or is replaced",
            stall.child, stall.parent, stall.state, stall.why, stall.parent, stall.child
        );
        tracing::warn!(
            helper = %stall.child,
            parent = %stall.parent,
            state = %stall.state,
            why = %stall.why,
            "stalled helper task"
        );
        ctx.emit(RunEvent::Escalation {
            agent: parent_owner.unwrap_or_else(|| "helper".into()),
            reason: reason.clone(),
        });
        let event = NewEvent {
            level: Level::Warn,
            kind: "watch",
            subject: stall.child.clone(),
            title: format!("Helper {} of {} is stalled", stall.child, stall.parent),
            detail: reason,
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a stalled helper escalation failed");
        }
    }
    marks.retain(|child, _| current.contains_key(child));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::plan::testkit::Kit;
    use andaime_store::{AgentOrigin, TaskData, TaskRow};
    use serde_json::json;

    fn task(id: &str, state: TaskState, owner: Option<&str>, parent: Option<&str>, cluster: &str) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: cluster.into(),
            title: id.into(),
            kind: "research".into(),
            priority: "normal".into(),
            state,
            owner: owner.map(str::to_owned),
            updated_at: 0,
            deps: Vec::new(),
            data: TaskData {
                parent: parent.map(str::to_owned),
                spawn_depth: if parent.is_some() { 1 } else { 0 },
                ..TaskData::default()
            },
        }
    }

    fn agent(id: &str, state: AgentState, cluster: &str, task: Option<&str>) -> AgentRow {
        AgentRow {
            id: id.into(),
            run_id: 1,
            cluster: cluster.into(),
            role: "builder".into(),
            state,
            updated_at: 0,
            worker_id: None,
            task_id: task.map(str::to_owned),
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: AgentOrigin::Configured,
        }
    }

    fn helper_stalls(tasks: &[TaskRow], agents: &[AgentRow]) -> Vec<HelperStall> {
        stalled_helpers(tasks, agents, &HashSet::new(), &HashSet::new(), LeasePolicy::Legacy)
    }

    #[test]
    fn stalled_helpers_classifies_paused_held_and_unserved_children() {
        let parent_running = task("T-001", TaskState::Running, Some("builder-01"), None, "core");
        let owner_busy = agent("builder-01", AgentState::Thinking, "core", Some("T-001"));
        let other_idle = agent("builder-02", AgentState::Idle, "core", None);
        let other_paused = agent("builder-02", AgentState::Paused, "core", None);

        // A paused child is stalled.
        let paused = task("T-002", TaskState::Paused, None, Some("T-001"), "core");
        let stalls = helper_stalls(&[parent_running.clone(), paused], &[owner_busy.clone(), other_idle.clone()]);
        assert_eq!(stalls.len(), 1);
        assert_eq!(stalls[0].child, "T-002");
        assert_eq!(stalls[0].parent, "T-001");
        assert!(stalls[0].why.contains("paused (held by the gate or the overseer)"), "{}", stalls[0].why);

        // A running child whose owner agent is paused is stalled; one with no owner (or an owner
        // missing from the run) is stalled too.
        let running = task("T-002", TaskState::Running, Some("builder-02"), Some("T-001"), "core");
        let stalls = helper_stalls(&[parent_running.clone(), running], &[owner_busy.clone(), other_paused.clone()]);
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].why.contains("its agent builder-02 is paused/stopped"), "{}", stalls[0].why);
        let unowned = task("T-002", TaskState::Running, None, Some("T-001"), "core");
        let stalls = helper_stalls(&[parent_running.clone(), unowned], std::slice::from_ref(&owner_busy));
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].why.contains("no owner agent"), "{}", stalls[0].why);
        let missing_owner = task("T-002", TaskState::Running, Some("ghost-01"), Some("T-001"), "core");
        let stalls = helper_stalls(&[parent_running.clone(), missing_owner], std::slice::from_ref(&owner_busy));
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].why.contains("not in this run"), "{}", stalls[0].why);

        // A sent-back child whose owner is stopped is stalled; with no owner it needs a free agent.
        let stopped_agent = agent("builder-02", AgentState::Stopped, "core", None);
        let sent_back = task("T-002", TaskState::SentBack, Some("builder-02"), Some("T-001"), "core");
        let stalls = helper_stalls(&[parent_running.clone(), sent_back], &[owner_busy.clone(), stopped_agent]);
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].why.contains("paused/stopped"), "{}", stalls[0].why);
        let no_owner = task("T-002", TaskState::SentBack, None, Some("T-001"), "core");
        let stalls =
            helper_stalls(&[parent_running.clone(), no_owner.clone()], &[owner_busy.clone(), other_paused.clone()]);
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].why.contains("no other agent of cluster `core` is available"), "{}", stalls[0].why);

        // A ready child with only the parent's owner or a held agent around is stalled; with an
        // idle agent of its cluster it is healthy.
        let ready = task("T-002", TaskState::Ready, None, Some("T-001"), "core");
        let stalls = helper_stalls(&[parent_running.clone(), ready.clone()], std::slice::from_ref(&owner_busy));
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].why.contains("no other agent"), "{}", stalls[0].why);
        let other_cluster = agent("research-01", AgentState::Idle, "study", None);
        let stalls = helper_stalls(&[parent_running.clone(), ready.clone()], &[owner_busy.clone(), other_cluster]);
        assert_eq!(stalls.len(), 1, "an agent of another cluster does not serve the child");
        assert!(
            helper_stalls(&[parent_running.clone(), ready], &[owner_busy.clone(), other_idle.clone()]).is_empty(),
            "a healthy child with an idle agent is not stalled"
        );

        // A closed parent or a helper-free run has no stalls.
        let merged_parent = task("T-001", TaskState::Merged, Some("builder-01"), None, "core");
        let paused = task("T-002", TaskState::Paused, None, Some("T-001"), "core");
        assert!(helper_stalls(&[merged_parent, paused], &[owner_busy.clone(), other_idle.clone()]).is_empty());
        assert!(
            helper_stalls(&[task("T-001", TaskState::Ready, None, None, "core")], std::slice::from_ref(&other_idle))
                .is_empty()
        );

        // P0-02: two running parents, each with an open ready child, block each other's agent,
        // so neither child is served.
        let p1 = task("T-001", TaskState::Running, Some("builder-01"), None, "core");
        let p2 = task("T-002", TaskState::Running, Some("builder-02"), None, "core");
        let h1 = task("T-003", TaskState::Ready, None, Some("T-001"), "core");
        let h2 = task("T-004", TaskState::Ready, None, Some("T-002"), "core");
        let a1 = agent("builder-01", AgentState::Thinking, "core", Some("T-001"));
        let a2 = agent("builder-02", AgentState::Thinking, "core", Some("T-002"));
        let stalls = helper_stalls(&[p1, p2, h1, h2], &[a1, a2]);
        assert_eq!(stalls.len(), 2, "{stalls:?}");
        assert!(stalls.iter().all(|s| s.why.contains("no other agent")), "{stalls:?}");
    }

    #[test]
    fn stalled_helpers_flags_unusable_workers_and_lease_blocked_ready_children() {
        let online: HashSet<String> = ["w-1".to_owned()].into();
        let none: HashSet<String> = HashSet::new();
        let mut parent = task("T-001", TaskState::Running, Some("builder-01"), None, "core");
        parent.data.files = vec!["src/a/**".into()];
        let owner_busy = agent("builder-01", AgentState::Thinking, "core", Some("T-001"));
        // The only other cluster agent sits on a worker that is offline, draining or excluded.
        let mut off = agent("builder-02", AgentState::Idle, "core", None);
        off.worker_id = Some("w-off".into());
        let mut ready = task("T-002", TaskState::Ready, None, Some("T-001"), "core");
        ready.data.files = vec!["docs/a.md".into()];
        let stalls = stalled_helpers(
            &[parent.clone(), ready.clone()],
            &[owner_busy.clone(), off.clone()],
            &online,
            &none,
            LeasePolicy::Legacy,
        );
        assert_eq!(stalls.len(), 1, "{stalls:?}");
        assert!(stalls[0].why.contains("no other agent") && stalls[0].why.contains("unavailable"), "{}", stalls[0].why);
        // The same agent is healthy once its worker is online.
        let mut off_online = off.clone();
        off_online.worker_id = Some("w-1".into());
        assert!(
            stalled_helpers(
                &[parent.clone(), ready.clone()],
                &[owner_busy.clone(), off_online],
                &online,
                &none,
                LeasePolicy::Legacy
            )
            .is_empty()
        );

        // A Ready child whose lease conflicts with another active holder is stalled even when a
        // free agent exists: dispatch cannot assign it until that holder releases the lease.
        let mut holder = task("T-009", TaskState::Running, Some("builder-09"), None, "core");
        holder.data.files = vec!["src/b/**".into()];
        let holder_agent = agent("builder-09", AgentState::Thinking, "core", Some("T-009"));
        let mut blocked = task("T-002", TaskState::Ready, None, Some("T-001"), "core");
        blocked.data.files = vec!["src/b/x.py".into()];
        let mut idle = agent("builder-02", AgentState::Idle, "core", None);
        idle.worker_id = Some("w-1".into());
        let stalls = stalled_helpers(
            &[parent.clone(), holder, blocked],
            &[owner_busy.clone(), holder_agent, idle.clone()],
            &online,
            &none,
            LeasePolicy::Legacy,
        );
        assert_eq!(stalls.len(), 1, "{stalls:?}");
        assert!(stalls[0].why.contains("blocked by T-009"), "{}", stalls[0].why);
    }

    #[test]
    fn stalled_helpers_flags_the_two_parent_two_helper_lease_deadlock() {
        // Represents rows the older store could create (two parents, two cross-leased helpers,
        // one idle agent); the detector must name the lease holders, not just "no agent".
        let online: HashSet<String> = ["w-1".to_owned()].into();
        let none: HashSet<String> = HashSet::new();
        let mut p1 = task("T-001", TaskState::Running, Some("builder-01"), None, "core");
        p1.data.files = vec!["src/a/**".into()];
        let mut p2 = task("T-002", TaskState::Running, Some("builder-02"), None, "core");
        p2.data.files = vec!["src/b/**".into()];
        let mut h1 = task("T-003", TaskState::Ready, None, Some("T-001"), "core");
        h1.data.files = vec!["src/b/x.py".into()];
        let mut h2 = task("T-004", TaskState::Ready, None, Some("T-002"), "core");
        h2.data.files = vec!["src/a/y.py".into()];
        let a1 = agent("builder-01", AgentState::Thinking, "core", Some("T-001"));
        let a2 = agent("builder-02", AgentState::Thinking, "core", Some("T-002"));
        let mut a3 = agent("builder-03", AgentState::Idle, "core", None);
        a3.worker_id = Some("w-1".into());
        let stalls = stalled_helpers(&[p1, p2, h1, h2], &[a1, a2, a3], &online, &none, LeasePolicy::Legacy);
        assert_eq!(stalls.len(), 2, "{stalls:?}");
        let why = |child: &str| stalls.iter().find(|s| s.child == child).map(|s| s.why.as_str()).unwrap_or_default();
        assert!(why("T-003").contains("blocked by T-002"), "{}", why("T-003"));
        assert!(why("T-004").contains("blocked by T-001"), "{}", why("T-004"));
    }

    #[tokio::test]
    async fn escalate_stalled_helpers_dedupes_standing_stalls_and_reexpands_changes() {
        let kit = Kit::new().await;
        kit.add_agent("builder-01").await;
        kit.add_agent("builder-02").await;
        let parent = kit.add_task("Parent").await;
        let data = kit.ctx.store.task(&parent).await.unwrap().unwrap().data;
        assert!(kit.ctx.store.claim_task(&parent, "builder-01", data).await.unwrap());
        kit.ctx.store.set_agent_work("builder-01", Some(&parent), None).await.unwrap();
        kit.ctx.store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
        let child_task = andaime_store::NewTask {
            key: String::new(),
            cluster: "core".into(),
            title: "Helper".into(),
            kind: "research".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { parent: Some(parent.clone()), spawn_depth: 1, ..TaskData::default() },
        };
        let _child = kit.ctx.store.add_tasks(kit.ctx.run_id, vec![child_task]).await.unwrap().unwrap().remove(0);
        kit.ctx.store.set_agent_hold("builder-02", AgentState::Paused, "held").await.unwrap();
        let mut events = kit.ctx.events.subscribe();
        let mut marks: HashMap<String, String> = HashMap::new();
        escalate_stalled_helpers(&kit.ctx, &mut marks).await;
        let first: Vec<RunEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(first.iter().filter(|e| matches!(e, RunEvent::Escalation { .. })).count(), 1, "{first:?}");
        assert!(
            first
                .iter()
                .any(|e| matches!(e, RunEvent::Escalation { agent, reason } if agent == "builder-01" && reason.contains("helper"))),
            "{first:?}"
        );
        let watches = |events: Vec<andaime_store::EventRow>| {
            events.into_iter().filter(|e| e.kind == "watch" && e.subject.starts_with("T-00")).count()
        };
        assert_eq!(watches(kit.ctx.store.recent_events(20).await.unwrap()), 1);

        // A standing stall does not escalate again.
        escalate_stalled_helpers(&kit.ctx, &mut marks).await;
        let second: Vec<RunEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(second.is_empty(), "{second:?}");
        assert_eq!(watches(kit.ctx.store.recent_events(20).await.unwrap()), 1);

        // The stall clears when builder-02 becomes available; marks are dropped...
        kit.ctx.store.set_agent_hold("builder-02", AgentState::Idle, "").await.unwrap();
        escalate_stalled_helpers(&kit.ctx, &mut marks).await;
        assert!(marks.is_empty(), "{marks:?}");
        // ...and a new episode escalates again.
        kit.ctx.store.set_agent_hold("builder-02", AgentState::Paused, "held").await.unwrap();
        escalate_stalled_helpers(&kit.ctx, &mut marks).await;
        let third: Vec<RunEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(third.iter().filter(|e| matches!(e, RunEvent::Escalation { .. })).count(), 1, "{third:?}");
        assert_eq!(watches(kit.ctx.store.recent_events(20).await.unwrap()), 2);
    }
}
