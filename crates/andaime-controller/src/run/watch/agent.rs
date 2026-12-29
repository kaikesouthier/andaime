//! The look at one agent: does it work, is it stuck, does it hold a task for nothing.

mod check;

pub(super) use check::{Checked, check_agent};

use super::rules;
use super::rules::{Evidence, Flag, STALL};
use crate::overview::{HEALTH_CLEARED_PREFIX, HEALTH_EVENT_KIND};
use crate::run::RunCtx;
use crate::run::prove::write::TRY_TEST;
use andaime_agent::describe;
use andaime_core::ChatMessage;
use andaime_store::{AgentRow, AgentState, Level, NewEvent, RecentTurns, StoreError, TaskRow, TaskState, now_ms};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write as _;

/// Messages of a session the rules read.
const TURNS_READ: u32 = 200;

/// Calls in a watchdog's digest.
const DIGEST_CALLS: usize = 12;

/// An idle agent still holding a task this long is flagged by the health check.
const IDLE_WITH_TASK_MS: i64 = 5 * 60_000;
/// The tool that ends a task: what is handed in is built, tried and read before it answers.
pub(crate) const FINISH: &str = "finish";
/// A call that the machine works on is given this long without a word before it counts as stuck.
const MACHINE_AT_MOST_MS: i64 = 60 * 60_000;
/// Where the watch remembers which agent health conditions it already announced.
const AGENT_HEALTH_META: &str = "watch.health.";

pub(super) async fn all_agents(ctx: &RunCtx) -> Vec<String> {
    match ctx.store.agents(ctx.run_id).await {
        Ok(agents) => agents
            .into_iter()
            .filter(|a| {
                a.task_id.is_some() || matches!(a.state, AgentState::Thinking | AgentState::Tool | AgentState::Queued)
            })
            .map(|a| a.id)
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "listing agents failed");
            Vec::new()
        }
    }
}

/// The last stored activity of a working agent: its newest turn, or its row's `updated_at`.
fn last_activity_at(agent: &AgentRow, last_turn: Option<i64>) -> i64 {
    last_turn.map_or(agent.updated_at, |at| at.max(agent.updated_at))
}

/// Whether the agent's own call is with the machine: what it hands in, or tries before that, is built,
/// tried and read there, which takes its time. The agent has no turn meanwhile, and a pause would
/// throw all of it away.
#[must_use]
pub(in crate::run) fn machine_works(agent: &AgentRow, now: i64) -> bool {
    let call = agent.doing.split_once(':').map_or(agent.doing.as_str(), |(call, _)| call);
    agent.state == AgentState::Tool
        && [FINISH, TRY_TEST].contains(&call)
        && now.saturating_sub(agent.updated_at) < MACHINE_AT_MOST_MS
}

/// The stamp of an idle agent still holding a task past the threshold, if it is one.
fn idle_with_task_stamp(agent: &AgentRow, now: i64) -> Option<String> {
    if agent.state != AgentState::Idle
        || agent.task_id.is_none()
        || now.saturating_sub(agent.updated_at) < IDLE_WITH_TASK_MS
    {
        return None;
    }
    Some(format!("{}:{}:{}", agent.session, agent.updated_at, agent.task_id.as_deref().unwrap_or("")))
}

/// Records an agent-level health event once per `stamp` (kept in store meta so a restart does not
/// repeat it), subject `condition:<agent>` so the desk's rules resolve it from a matching clear.
#[allow(clippy::too_many_arguments)]
pub(super) async fn note_agent_condition(
    ctx: &RunCtx,
    agent: &AgentRow,
    condition: &str,
    stamp: &str,
    level: Level,
    title: String,
    detail: String,
) {
    let key = format!("{AGENT_HEALTH_META}{condition}.{}", agent.id);
    if ctx.store.meta(&key).await.ok().flatten().as_deref() == Some(stamp) {
        return;
    }
    let event = NewEvent {
        level,
        kind: HEALTH_EVENT_KIND,
        subject: format!("{condition}:{}", agent.id),
        title,
        detail,
        link: "agents",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, agent = %agent.id, "recording an agent health event failed");
        return;
    }
    if let Err(e) = ctx.store.set_meta(&key, stamp).await {
        tracing::warn!(error = %e, "recording an agent health stamp failed");
    }
}

/// Clears an agent-level health event the watch announced earlier, if it is still open.
pub(super) async fn clear_agent_condition(ctx: &RunCtx, agent_id: &str, condition: &str) {
    let key = format!("{AGENT_HEALTH_META}{condition}.{agent_id}");
    if ctx.store.meta(&key).await.ok().flatten().is_none_or(|v| v.is_empty()) {
        return;
    }
    let event = NewEvent {
        level: Level::Note,
        kind: HEALTH_EVENT_KIND,
        subject: format!("{condition}:{agent_id}"),
        title: format!("{HEALTH_CLEARED_PREFIX}{condition}:{agent_id}"),
        detail: String::new(),
        link: "agents",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, agent = %agent_id, "recording an agent health clear failed");
    }
    let _ = ctx.store.set_meta(&key, "").await;
}

/// Whether the agent that has this running task moves it on, by the stall rule's measure: the
/// overseer does not take such a task off its agent.
///
/// # Errors
/// A read failed.
pub(in crate::run) async fn owner_makes_progress(ctx: &RunCtx, task: &TaskRow) -> Result<bool, StoreError> {
    let Some(owner) = task.owner.as_deref().filter(|_| task.state == TaskState::Running) else { return Ok(false) };
    let Some(agent) = ctx.store.agent(owner).await? else { return Ok(false) };
    let working = matches!(agent.state, AgentState::Queued | AgentState::Thinking | AgentState::Tool);
    if !working || agent.task_id.as_deref() != Some(task.id.as_str()) {
        return Ok(false);
    }
    let now = now_ms();
    let Some(recent) = ctx.store.recent_turns(owner, agent.session, TURNS_READ).await? else {
        // The session is only starting: it has no turn to judge yet.
        let stall = i64::try_from(STALL.as_millis()).unwrap_or(i64::MAX);
        return Ok(now.saturating_sub(agent.updated_at) < stall);
    };
    let failed: HashSet<String> = ctx.store.failed_execs(owner, agent.session).await?.into_iter().collect();
    Ok(rules::makes_progress(&evidence(owner, agent.session, &recent, &failed), now))
}

/// How long the agent that has `task` worked on it until `now`, in milliseconds: without the time its session waited in
/// line for answers, which says nothing about the work.
///
/// # Errors
/// A read failed.
pub(in crate::run) async fn worked_on(ctx: &RunCtx, task: &TaskRow, now: i64) -> Result<i64, StoreError> {
    let all = now.saturating_sub(task.updated_at);
    let Some(owner) = task.owner.as_deref() else { return Ok(all) };
    let Some(agent) = ctx.store.agent(owner).await? else { return Ok(all) };
    if agent.task_id.as_deref() != Some(task.id.as_str()) {
        return Ok(all);
    }
    let Some(recent) = ctx.store.recent_turns(owner, agent.session, TURNS_READ).await? else { return Ok(all) };
    Ok(evidence(owner, agent.session, &recent, &HashSet::new()).worked(task.updated_at, now).0)
}

/// The stored turns of a session, as the rules read them.
fn evidence(agent: &str, session: u32, recent: &RecentTurns, failed_execs: &HashSet<String>) -> Evidence {
    let messages: Vec<(u64, i64, ChatMessage)> =
        recent.turns.iter().filter_map(|t| serde_json::from_str(&t.message).ok().map(|m| (t.seq, t.at, m))).collect();
    Evidence::from_messages(agent, session, recent.started_at, &messages, failed_execs)
}

/// A short human duration such as `45s` or `3m20s`.
fn how_long(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 { format!("{secs}s") } else { format!("{}m{:02}s", secs / 60, secs % 60) }
}

/// What each watchdog reads: the task, the flag, the status line, the stored state and the
/// latest calls.
fn digest(agent: &AgentRow, task: &str, flag: &Flag, ev: &Evidence, now: i64) -> String {
    let mut d = format!(
        "# Agent {} on {task}\n\n## Flagged by the rules\n\n{}: {}\n\n## Status\n\n",
        agent.id,
        flag.rule.label(),
        flag.detail
    );
    match agent.told() {
        Some(Value::String(s)) => d.push_str(s),
        Some(other) => d.push_str(&other.to_string()),
        None => d.push_str(if agent.doing.is_empty() { "No status yet." } else { &agent.doing }),
    }
    let _ = write!(d, "\n\n## Stored state\n\n{}", agent.state);
    if let Some(t) = &agent.task_id {
        let _ = write!(d, " on {t}");
    }
    let _ = write!(
        d,
        "; doing {}; last stored activity {} ago",
        if agent.doing.is_empty() { "nothing recorded".to_owned() } else { agent.doing.clone() },
        how_long(now.saturating_sub(agent.updated_at))
    );
    d.push_str("\n\n## Recent calls, oldest first\n\n");
    let skip = ev.calls.len().saturating_sub(DIGEST_CALLS);
    for c in ev.calls.iter().skip(skip) {
        let outcome = if c.failed { "failed" } else { "ok" };
        let first: String = c.result.lines().next().unwrap_or_default().chars().take(160).collect();
        let _ = writeln!(d, "- #{} {} -> {outcome}: {first}", c.seq, describe(&c.name, &c.args));
    }
    d
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
