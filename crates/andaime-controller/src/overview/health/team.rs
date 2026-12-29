//! The run's agents and tasks in numbers, and which of them do not get on.

use super::read::Read;
use super::{RunRows, count};
use crate::overview::inputs::{AgentStats, WorkStats};
use crate::overview::pressure::ProviderPressure;
use crate::overview::thresholds::{AGENT_IDLE_WITH_TASK_MS, AGENT_STALE_MS, TASK_ORPHANED_MS};
use crate::run::control::CONTROL_CLUSTER;
use andaime_store::{AgentRow, AgentState, TaskRow, TaskState};
use std::collections::HashSet;

/// How many of those that something is wrong with are named.
const SAMPLE: usize = 3;

/// How many there are, and the first of them by name.
pub(super) struct Named {
    n: u32,
    pub(super) sample: Vec<String>,
}

impl Named {
    fn of(named: impl Iterator<Item = String>) -> Self {
        let mut sample: Vec<String> = named.collect();
        let n = count(sample.len());
        sample.truncate(SAMPLE);
        Self { n, sample }
    }
}

/// The agents and tasks that do not get on.
pub(super) struct Halts {
    /// Stored as working, with no sign of it for long.
    pub(super) stale: Named,
    pub(super) stale_oldest_at: Option<i64>,
    /// A worker (not a control agent of `center`) stored working with no task is a ghost
    /// session: a live session left behind by a task-take or split race.
    pub(super) ghosts: Named,
    pub(super) idle_with_task: Named,
    /// Tasks that run, and that nobody holds.
    pub(super) orphaned: Named,
}

fn works(a: &AgentRow) -> bool {
    matches!(a.state, AgentState::Thinking | AgentState::Tool | AgentState::Queued)
}

impl Halts {
    pub(super) fn of(
        team: &[&AgentRow],
        rows: &RunRows<'_>,
        read: &Read,
        provider: &ProviderPressure,
        now: i64,
    ) -> Self {
        let age = |a: &AgentRow| now.saturating_sub(a.updated_at);
        // Some calls take an hour, such as the exam of a goal's test: one that runs is what the agent waits for. So
        // does an answer, when other projects have the bigger share.
        let waits = |a: &AgentRow| read.askers.contains(&a.id) || provider.in_line.contains_key(&a.id);
        // In a run that is paused each one rests with its task, whatever it was about to do.
        let goes_on = !rows.paused();
        let is_stale = |a: &AgentRow| goes_on && works(a) && age(a) >= AGENT_STALE_MS && !waits(a);
        let stale: Vec<&AgentRow> = team.iter().copied().filter(|a| is_stale(a)).collect();
        let ghosts = team.iter().filter(|a| works(a) && a.task_id.is_none() && a.cluster != CONTROL_CLUSTER);
        let rests = |a: &AgentRow| a.state == AgentState::Idle && age(a) >= AGENT_IDLE_WITH_TASK_MS;
        let idle_with_task = team.iter().filter(|a| goes_on && rests(a));
        Self {
            stale: Named::of(stale.iter().map(|a| a.id.clone())),
            stale_oldest_at: stale.iter().map(|a| a.updated_at).min(),
            ghosts: Named::of(ghosts.map(|a| a.id.clone())),
            idle_with_task: Named::of(
                idle_with_task.filter_map(|a| a.task_id.as_ref().map(|task| format!("{} ({task})", a.id))),
            ),
            orphaned: Named::of(orphaned(rows, now).map(|t| t.id.clone())),
        }
    }

    pub(super) fn stats(&self, team: &[&AgentRow]) -> AgentStats {
        let of = |state: AgentState| count(team.iter().filter(|a| a.state == state).count());
        AgentStats {
            total: count(team.len()),
            idle: of(AgentState::Idle),
            stopped: of(AgentState::Stopped),
            thinking: of(AgentState::Thinking),
            tool: of(AgentState::Tool),
            queued: of(AgentState::Queued),
            paused: of(AgentState::Paused),
            stale_working: self.stale.n,
            idle_with_task: self.idle_with_task.n,
            orphaned_running: self.orphaned.n,
            ghost_working: self.ghosts.n,
        }
    }
}

fn orphaned<'a>(rows: &RunRows<'a>, now: i64) -> impl Iterator<Item = &'a TaskRow> {
    let holders: HashSet<(&str, &str)> =
        rows.agents.iter().filter_map(|a| Some((a.id.as_str(), a.task_id.as_deref()?))).collect();
    // A paused or stopped owner still holds its task: it goes on with it when resumed.
    let held = move |t: &TaskRow| t.owner.as_deref().is_some_and(|id| holders.contains(&(id, t.id.as_str())));
    let old = move |t: &TaskRow| now.saturating_sub(t.updated_at) >= TASK_ORPHANED_MS;
    rows.open_tasks.iter().filter(move |t| t.state == TaskState::Running && old(t) && !held(t))
}

pub(super) fn work(tasks: &[TaskRow]) -> WorkStats {
    let of = |state: TaskState| count(tasks.iter().filter(|t| t.state == state).count());
    WorkStats {
        open_tasks: count(tasks.len()),
        ready: of(TaskState::Ready),
        running: of(TaskState::Running),
        gate: of(TaskState::Gate),
        sent_back: of(TaskState::SentBack),
        paused: of(TaskState::Paused),
        waiting: of(TaskState::Waiting),
    }
}

/// How long ago a task changed last.
pub(super) fn last_change_ms(tasks: &[TaskRow], now: i64) -> i64 {
    tasks.iter().map(|t| t.updated_at).max().map_or(0, |at| now.saturating_sub(at).max(0))
}
