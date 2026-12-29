//! What is wrong with the agents: most have nothing to do, or what is stored of one cannot be.

use super::GateNow;
use crate::overview::MINUTE_MS;
use crate::overview::inputs::{HealthInputs, PassedOver};
use crate::overview::issue::{HealthIssue, IssueSeverity, Remediation, health_issue, how_long_ms, sample_list};
use crate::overview::thresholds::{
    AGENT_IDLE_WITH_TASK_MS, AGENT_STALE_MS, IDLE_BEHIND_GATE_AFTER_MS, IDLE_BEHIND_GATE_MIN, IDLE_NO_WORK,
    IDLE_RUNNABLE_AFTER_MS,
};
use crate::run::seats::Seats;

/// More than half of the agents are free though there is something to do.
fn seats_issue(seats: &Seats, since: i64, now: i64) -> HealthIssue {
    health_issue(
        IDLE_NO_WORK,
        IssueSeverity::Warn,
        "agents",
        "there is something to do and most agents do nothing",
        "Most agents have nothing to do",
        format!(
            "{} of {} agents have been free for {}: {}.",
            seats.free,
            seats.total,
            how_long_ms(now.saturating_sub(since)),
            seats.why
        ),
        Some(since),
        vec![format!("free_agents={}", seats.free), format!("agents={}", seats.total)],
        Some(("Open agents", "/agents")),
        Some(Remediation::both(
            "find_what_holds_the_work_up",
            "the outcomes hand out the next work by themselves, and the critic goes on with what is finished.",
            "look for what holds it up: a paused cluster, a worker that is away, a task that hangs.",
        )),
    )
}

/// The agents that do nothing though there is work, or because there is none.
pub(super) fn idle_issues(inputs: &HealthInputs, now: &GateNow, issues: &mut Vec<HealthIssue>) {
    let gate = inputs.gate;
    let &GateNow { open_gate, ref oldest, ref rates, .. } = now;
    let PassedOver { tasks, agents, oldest_ms } = inputs.passed_over;
    if tasks > 0 && agents > 0 && oldest_ms >= IDLE_RUNNABLE_AFTER_MS {
        issues.push(health_issue(
            "idle_runnable",
            IssueSeverity::Warn,
            "agents",
            "ready tasks are not picked up by idle agents",
            "Idle agents are not taking ready work",
            format!(
                "{agents} idle agents while {tasks} ready tasks wait (oldest ready task untouched for {}).",
                how_long_ms(oldest_ms)
            ),
            inputs.now.checked_sub(oldest_ms),
            vec![
                format!("idle_agents={agents}"),
                format!("ready_tasks={tasks}"),
                format!("oldest_ready_wait_ms={oldest_ms}"),
            ],
            Some(("Open agents", "/agents")),
            Some(Remediation::both(
                "dispatch_ready_work",
                "the dispatcher retries placing ready work each tick and the watch auto-retries paused agents \
                 after their cooldown.",
                "check leases, excluded workers and paused builders on Agents and Tasks.",
            )),
        ));
    }
    let team = inputs.agents.total.saturating_sub(inputs.spare).max(1);
    let team_idle = inputs.agents.idle.saturating_sub(inputs.spare);
    let mostly_idle = team_idle >= IDLE_BEHIND_GATE_MIN && team_idle.saturating_mul(2) >= team;
    // A few entries in the gate do not hold up a crowd: then it is work that is missing.
    let held_up = inputs.gate_full || inputs.work.gate.saturating_mul(2) >= team_idle;
    if let Some((seats, since)) = &inputs.idle {
        issues.push(seats_issue(seats, *since, inputs.now));
    }
    let behind_gate = open_gate > 0 && gate.oldest_wait_ms >= IDLE_BEHIND_GATE_AFTER_MS;
    if behind_gate && mostly_idle && held_up && !inputs.steered {
        issues.push(health_issue(
            "idle_behind_gate",
            IssueSeverity::Warn,
            "agents",
            "the gate backlog leaves builders idle",
            "Most agents are idle behind the gate",
            format!(
                "{} of {} agents are idle while {} gate entries wait (oldest {oldest}); {rates}.",
                inputs.agents.idle, inputs.agents.total, open_gate
            ),
            inputs.gate_oldest_at,
            vec![
                format!("idle_agents={}", inputs.agents.idle),
                format!("agents={}", inputs.agents.total),
                format!("gate_open={open_gate}"),
                format!("oldest_wait_ms={}", gate.oldest_wait_ms),
            ],
            Some(("Open agents", "/agents")),
            Some(Remediation::both(
                "increase_gate_capacity",
                "what passed lands together, several tasks for one run of the checks, and no new build work \
                 starts over the gate's cap.",
                "if it stays like this for hours, add a gate-capable worker or make the project's checks faster: \
                 each task takes at least one run of them.",
            )),
        ));
    }
    if mostly_idle && !held_up && inputs.work.ready == 0 && !inputs.steered {
        issues.push(health_issue(
            IDLE_NO_WORK,
            IssueSeverity::Constrained,
            "agents",
            "no task is ready for the idle agents",
            "Most agents have no task",
            format!(
                "{} of {} agents are idle: no task is ready for them ({} running, {} in the gate, {} waiting for \
                 others).",
                inputs.agents.idle, inputs.agents.total, inputs.work.running, inputs.work.gate, inputs.work.waiting
            ),
            None,
            vec![format!("idle_agents={}", inputs.agents.idle), format!("agents={}", inputs.agents.total)],
            Some(("Open tasks", "/tasks")),
            Some(Remediation::both(
                "plan_more_work",
                "a planner looks every few minutes for work the goal still needs, and adds research only when a \
                 task or a decision asks for it.",
                "add tasks, widen the goal, or run fewer agents.",
            )),
        ));
    }
}

/// The agents whose stored state does not fit what they hold or do.
pub(super) fn state_issues(inputs: &HealthInputs, issues: &mut Vec<HealthIssue>) {
    if inputs.agents.stale_working > 0 {
        issues.push(stale_issue(inputs));
    }
    if inputs.agents.idle_with_task > 0 {
        issues.push(idle_holder_issue(inputs));
    }
    if inputs.agents.orphaned_running > 0 {
        issues.push(orphaned_issue(inputs));
    }
    if inputs.agents.ghost_working > 0 {
        issues.push(ghost_issue(inputs));
    }
}

/// Agents stored as working of whom nothing was heard for long.
fn stale_issue(inputs: &HealthInputs) -> HealthIssue {
    let who = if inputs.stale_sample.is_empty() {
        String::new()
    } else {
        format!(" ({})", sample_list(&inputs.stale_sample, 3))
    };
    health_issue(
        "agent_stale",
        IssueSeverity::Warn,
        "agents",
        "stored working with no stored activity",
        format!("{} agents are stored working with no activity", inputs.agents.stale_working),
        format!(
            "{} agent(s) are stored as thinking, on a tool or queued but have had no turn or activity for \
             over {} minutes{who}.",
            inputs.agents.stale_working,
            AGENT_STALE_MS / MINUTE_MS
        ),
        inputs.stale_oldest_at,
        vec![format!("stale_working={}", inputs.agents.stale_working), format!("threshold_ms={AGENT_STALE_MS}")],
        Some(("Open agents", "/agents")),
        Some(Remediation::both(
            "watch_stale_agent",
            "the watch flags the agent and auto-retries a paused session after its cooldown; repeated \
             identical tool errors park it.",
            "stop or message the agent on Agents if it stays stale.",
        )),
    )
}

/// Agents that are idle and still hold a task.
fn idle_holder_issue(inputs: &HealthInputs) -> HealthIssue {
    let who = if inputs.idle_with_task_sample.is_empty() {
        String::new()
    } else {
        format!(": {}", sample_list(&inputs.idle_with_task_sample, 3))
    };
    health_issue(
        "agent_idle_with_task",
        IssueSeverity::Warn,
        "agents",
        "an idle agent still holds a task",
        format!("{} idle agents still hold a task", inputs.agents.idle_with_task),
        format!(
            "{} agent(s) are idle while still holding a task for over {} minutes{who}.",
            inputs.agents.idle_with_task,
            AGENT_IDLE_WITH_TASK_MS / MINUTE_MS
        ),
        None,
        vec![
            format!("idle_with_task={}", inputs.agents.idle_with_task),
            format!("threshold_ms={AGENT_IDLE_WITH_TASK_MS}"),
        ],
        Some(("Open agents", "/agents")),
        Some(Remediation::owner(
            "agent_release_idle_holder",
            "release or stop the idle holder on Agents so the task returns to the queue.",
        )),
    )
}

/// Running tasks that no agent works on.
fn orphaned_issue(inputs: &HealthInputs) -> HealthIssue {
    let who = if inputs.orphaned_sample.is_empty() {
        String::new()
    } else {
        format!(": {}", sample_list(&inputs.orphaned_sample, 3))
    };
    health_issue(
        "task_orphaned",
        IssueSeverity::Warn,
        "agents",
        "no agent holds a running task",
        format!("{} running tasks have no active owner", inputs.agents.orphaned_running),
        format!(
            "{} running task(s) have no agent, or one that works on another task{who}.",
            inputs.agents.orphaned_running
        ),
        None,
        vec![format!("orphaned_running={}", inputs.agents.orphaned_running)],
        Some(("Open tasks", "/tasks")),
        Some(Remediation::owner(
            "task_reassign_orphaned",
            "reassign the orphaned task on Tasks or return it to ready.",
        )),
    )
}

/// Agents of a worker cluster stored as working without a task.
fn ghost_issue(inputs: &HealthInputs) -> HealthIssue {
    let who = if inputs.ghost_sample.is_empty() {
        String::new()
    } else {
        format!(": {}", sample_list(&inputs.ghost_sample, 3))
    };
    health_issue(
        "agent_ghost",
        IssueSeverity::Warn,
        "agents",
        "a worker agent is stored working with no task (ghost session)",
        format!("{} worker agents are working with no task", inputs.agents.ghost_working),
        format!(
            "{} worker agent(s) are stored as thinking, on a tool or queued without holding a task{who}.",
            inputs.agents.ghost_working
        ),
        None,
        vec![format!("ghost_working={}", inputs.agents.ghost_working)],
        Some(("Open agents", "/agents")),
        Some(Remediation::both(
            "watch_ghost_session",
            "the watch flags the ghost session and the session parks after repeated identical tool errors.",
            "stop the agent on Agents if it stays alive without a task.",
        )),
    )
}
