//! One check of one agent: what does not fit in what is stored of it, and what the rules say of its turns.

use super::{
    TURNS_READ, clear_agent_condition, digest, evidence, idle_with_task_stamp, last_activity_at, machine_works,
    note_agent_condition,
};
use crate::overview::in_line;
use crate::run::control::CONTROL_CLUSTER;
use crate::run::watch::Mark;
use crate::run::watch::rules::{Flag, STALL, check_rules};
use crate::run::{RunCtx, run_paused};
use andaime_store::lease::Lease;
use andaime_store::{AgentRow, AgentState, Level, RecentTurns, StoreError, now_ms};
use std::collections::HashSet;

/// What a check of one agent found.
#[derive(Debug)]
pub(in crate::run::watch) enum Checked {
    /// Not working: idle, paused, stopped or held.
    Away,
    /// Working again after it was away: the rules count only from here, so the time it was held
    /// is not taken for a stall.
    Back(Mark),
    /// Nothing to flag.
    Quiet,
    /// A rule flagged it: the flag, the new mark and the watchdogs' digest.
    Flagged(Box<(AgentRow, Flag, Mark, String)>),
}

/// Reads an agent's session and checks the rules. `was_away`: the last check found it not
/// working. Stored-working-with-no-activity and idle-with-a-task are promoted to health events
/// once per episode; they never pause an agent by themselves.
pub(in crate::run::watch) async fn check_agent(
    ctx: &RunCtx,
    id: &str,
    mark: Option<Mark>,
    was_away: bool,
) -> Result<Checked, StoreError> {
    let Some(agent) = ctx.store.agent(id).await? else { return Ok(Checked::Quiet) };
    if agent.run_id != ctx.run_id {
        return Ok(Checked::Quiet);
    }
    let look = Look::at(ctx, agent).await;
    let working = matches!(look.agent.state, AgentState::Queued | AgentState::Thinking | AgentState::Tool);
    let Some(task_id) = look.agent.task_id.clone().filter(|_| working) else {
        look.clear("stale_working").await;
        look.note_ghost(working).await;
        look.note_idle_holder().await;
        return Ok(Checked::Away);
    };
    look.clear("idle_with_task").await;
    look.clear("ghost").await;
    let Some(recent) = ctx.store.recent_turns(id, look.agent.session, TURNS_READ).await? else {
        look.note_silence(&task_id, look.agent.updated_at, "a stored turn", false).await;
        return Ok(Checked::Quiet);
    };
    if was_away {
        let seq = recent.turns.last().map_or(0, |t| t.seq);
        return Ok(Checked::Back(Mark { session: look.agent.session, seq, at: look.now }));
    }
    let last_activity = last_activity_at(&look.agent, recent.turns.last().map(|t| t.at));
    let with_machine = machine_works(&look.agent, look.now);
    look.note_silence(&task_id, last_activity, "activity", with_machine).await;
    look.ask_rules(task_id, &recent, mark).await
}

/// An agent as it stands at one moment.
struct Look<'a> {
    ctx: &'a RunCtx,
    agent: AgentRow,
    now: i64,
    /// Without a turn or activity for this long, a working agent counts as stale.
    stale_ms: i64,
    /// Whether the run is paused; asked only of an agent that was quiet for long.
    paused: bool,
}

impl<'a> Look<'a> {
    async fn at(ctx: &'a RunCtx, agent: AgentRow) -> Self {
        let now = now_ms();
        let stale_ms = i64::try_from(STALL.as_millis()).unwrap_or(i64::MAX);
        let quiet = idle_with_task_stamp(&agent, now).is_some() || now.saturating_sub(agent.updated_at) >= stale_ms;
        // In a run that is paused each one rests with its task, whatever it was about to do.
        let paused = quiet && run_paused(ctx).await;
        Self { ctx, agent, now, stale_ms, paused }
    }

    /// Warns of `condition`, once per `stamp`.
    async fn note(&self, condition: &str, stamp: &str, title: String, detail: String) {
        note_agent_condition(self.ctx, &self.agent, condition, stamp, Level::Warn, title, detail).await;
    }

    async fn clear(&self, condition: &str) {
        clear_agent_condition(self.ctx, &self.agent.id, condition).await;
    }

    fn doing(&self) -> String {
        if self.agent.doing.is_empty() { "nothing recorded".to_owned() } else { self.agent.doing.clone() }
    }

    /// A worker of a cluster stored working with no task is a ghost session left behind by
    /// a task-take or split race. Control agents (`center`) work without tasks by design.
    async fn note_ghost(&self, working: bool) {
        let agent = &self.agent;
        if !working || agent.cluster == CONTROL_CLUSTER {
            return self.clear("ghost").await;
        }
        self.note(
            "ghost",
            &format!("{}:none", agent.session),
            format!("{} is working with no task (ghost session)", agent.id),
            format!("state {}; doing {}; session {}", agent.state, self.doing(), agent.session),
        )
        .await;
    }

    /// An agent that has been idle for long though it holds a task, unless the run is paused.
    async fn note_idle_holder(&self) {
        let agent = &self.agent;
        let stamp = idle_with_task_stamp(agent, self.now);
        let Some(stamp) = stamp.filter(|_| !self.paused) else {
            return self.clear("idle_with_task").await;
        };
        let task = agent.task_id.as_deref().unwrap_or("?");
        self.note(
            "idle_with_task",
            &stamp,
            format!("{} is idle but still holds {task}", agent.id),
            format!(
                "stored idle for {} minutes with task {task} assigned; no agent is working it",
                self.now.saturating_sub(agent.updated_at) / 60_000
            ),
        )
        .await;
    }

    /// A stored working state with nothing heard since `last` is promoted to a health event once
    /// per episode; it is never a pause by itself. `without` says what the agent has not had since, and
    /// `with_machine` that the machine works on its call meanwhile.
    async fn note_silence(&self, task_id: &str, last: i64, without: &str, with_machine: bool) {
        let agent = &self.agent;
        let idle = self.now.saturating_sub(last);
        if idle < self.stale_ms || self.paused || with_machine || self.waits_in_line() {
            return self.clear("stale_working").await;
        }
        tracing::warn!(
            agent = %agent.id,
            state = %agent.state,
            doing = %agent.doing,
            idle_secs = idle / 1000,
            "the agent's stored state is working but it has had no stored turn or activity for a long time"
        );
        self.note(
            "stale_working",
            &format!("{}:{last}", agent.session),
            format!("{} is stored as working without {without} for {} minutes", agent.id, idle / 60_000),
            format!("state {}; doing {}; task {task_id}", agent.state, self.doing()),
        )
        .await;
    }

    /// Whoever waits in line for an answer has no activity either, and nothing is wrong with it.
    fn waits_in_line(&self) -> bool {
        in_line(&self.ctx.models.schedulers()).contains_key(&self.agent.id)
    }

    /// What the rules say of the turns after `mark`.
    async fn ask_rules(self, task_id: String, recent: &RecentTurns, mark: Option<Mark>) -> Result<Checked, StoreError> {
        let Self { ctx, agent, now, .. } = self;
        let failed: HashSet<String> = ctx.store.failed_execs(&agent.id, agent.session).await?.into_iter().collect();
        let task = ctx.store.task(&task_id).await?;
        let lease =
            task.as_ref().map(|t| Lease::of_task(t, ctx.settings.lease_policy).enforced_globs()).unwrap_or_default();
        let ev = evidence(&agent.id, agent.session, recent, &failed);
        let (after, floor) =
            mark.filter(|m| m.session == agent.session).map_or((0, recent.started_at), |m| (m.seq, m.at));
        let Some(flag) = check_rules(&ev, &lease, after, floor, now) else { return Ok(Checked::Quiet) };
        let last = recent.turns.last().map_or(after, |t| t.seq);
        let title = task.map(|t| format!("{task_id}: {}", t.title)).unwrap_or(task_id);
        let digest = digest(&agent, &title, &flag, &ev, now);
        let mark = Mark { session: agent.session, seq: last, at: now };
        Ok(Checked::Flagged(Box::new((agent, flag, mark, digest))))
    }
}
