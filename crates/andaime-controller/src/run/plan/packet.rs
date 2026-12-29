//! What a planner reads first: the brief, the state of the run and the tasks there are.

mod flow;

use super::ReadTools;
use super::add::lease_entries;
use super::request::PlanRequest;
use crate::brief::Brief;
use crate::run::control::{MAX_TITLE_CHARS, quote, task_line};
use crate::run::lease::{Occupancy, blockers_note};
use crate::run::{RunCtx, RunSettings};
use andaime_store::{LeasePolicy, StoreError, TaskRow, TaskState, leases_overlap};
use std::collections::HashSet;
use std::fmt::Write as _;

/// Most tasks the packet lists.
const MAX_LISTED_TASKS: usize = 200;
/// The packet lists the last merged tasks, this many at least. The list starts at a multiple of
/// the number and grows at its end, so that its start stays the same from plan to plan and the
/// provider's prompt cache holds.
const MERGED_LISTED: u32 = 60;
/// How many tasks merged before those are searched for the request's cluster and files.
const MERGED_SEARCHED: u32 = 500;
/// Most of them listed.
const MERGED_NEAR: usize = 40;

/// So much of the owner's brief the plan master gets in its first message; a longer one it reads on in the file.
const BRIEF_CHARS: usize = 24_000;

/// The owner's brief for the plan master: all of one that is not very long. With its beginning alone, tasks came out
/// that the rest of it forbids.
fn whole_brief(brief: &Brief) -> String {
    let text = brief.text.trim();
    let (shown, rest) = match text.char_indices().nth(BRIEF_CHARS) {
        None => (text, String::new()),
        Some((most, _)) => {
            let head = text.get(..most).unwrap_or(text);
            let head = head.rfind('\n').and_then(|end| head.get(..end)).unwrap_or(head);
            let place = if brief.outside { "The rest is not in the repository." } else { "Read the rest in BRIEF.md." };
            (head, format!("(It goes on. {place})\n\n"))
        }
    };
    format!(
        "## The owner's brief\n\n{}\n\n{rest}Every task you write keeps to it. When work comes back because it cannot be \
         done the way the brief says, do not plan another way that the brief rules out: plan for what the brief says \
         to do then, or leave it open and say so.\n\n",
        shown.trim_end()
    )
}

/// The plan master's first message: the goal, the clusters, what is merged, why it runs, and the
/// open tasks.
#[allow(dead_code, reason = "kept for tests and callers of the plain-reason packet")]
pub(crate) async fn packet(
    ctx: &RunCtx,
    tools: &ReadTools,
    reason: &str,
    working: &HashSet<String>,
) -> Result<String, StoreError> {
    let request = PlanRequest::overseer(reason);
    packet_for(ctx, tools, &request, working).await
}

/// [`packet`] for a structured request: adds the enforced budget to the reason and a flow
/// summary (per-cluster idle/runnable/gate/backlog and gate pressure) before the task list. What
/// stays the same from plan to plan comes first, for the provider's prompt cache.
pub(crate) async fn packet_for(
    ctx: &RunCtx,
    tools: &ReadTools,
    request: &PlanRequest,
    working: &HashSet<String>,
) -> Result<String, StoreError> {
    let s = &ctx.settings;
    let mut p = String::with_capacity(4096);
    p.push_str("# Plan\n\n");
    let brief = crate::brief::of(&ctx.store, &s.project).await?.filter(|brief| !brief.from_goal);
    p.push_str(&wanted(s, brief.as_ref()));
    p.push_str(&clusters(s));
    p.push_str(&lease_model(s.lease_policy));
    if let Some(ws) = &tools.workspace {
        let _ = write!(
            p,
            "\n## Repository\n\nThe repository is checked out at `{ws}`. Read it with the read-only tools.\n"
        );
    }
    if let Some(services) = ctx.hub.services().and_then(|all| all.told_short(&s.project)) {
        let _ = write!(p, "\n## Services the agents may use\n\n{services}");
    }
    let counts = ctx.store.task_counts(ctx.run_id).await?;
    let count = |state: TaskState| counts.iter().find(|(s, _)| s == state.as_str()).map_or(0, |(_, n)| *n);
    let (merged, replaced) = (count(TaskState::Merged), count(TaskState::Replaced));
    let tasks = ctx.store.open_tasks(ctx.run_id).await?;
    p.push_str(&merged_list(ctx, merged, request, &tasks).await?);
    let _ = write!(p, "\n## Why you run now\n\n{}\n", request.display_reason().trim());

    let agents = ctx.store.agents(ctx.run_id).await?;
    let occ = Occupancy::of(&tasks, &agents, working, s.lease_policy);
    p.push_str(&flow::now(ctx, &tasks, &agents, working).await);
    p.push_str(&open_list(&tasks, &occ, s.lease_policy, counts.is_empty()));
    if merged > 0 || replaced > 0 {
        let _ = writeln!(p, "\n{merged} task(s) are merged and {replaced} replaced so far.");
    }
    p.push_str("\nAdd tasks with `add_tasks`, then call `finish` with a short summary of the plan.\n");
    Ok(p)
}

/// What the owner wants, and the test that says when it is there.
fn wanted(s: &RunSettings, brief: Option<&Brief>) -> String {
    let mut p = String::new();
    // Of a long brief the goal is only the beginning.
    if brief.is_none_or(|brief| crate::brief::goal(&brief.text) != s.goal.trim()) {
        let _ = write!(p, "## Goal\n\n{}\n\n", s.goal.trim());
    }
    if let Some(brief) = brief {
        p.push_str(&whole_brief(brief));
    }
    match &s.done_test {
        Some(t) => {
            let _ = write!(p, "## The project's done-test\n\n`{t}`\n\n");
        }
        None => p.push_str("## The project's done-test\n\nNone is configured.\n\n"),
    }
    p
}

/// The clusters that work can go to.
fn clusters(s: &RunSettings) -> String {
    let mut p = String::from(
        "## Clusters\n\nEvery task goes to one cluster: build tasks to a builder cluster, research tasks to a \
         researcher cluster.\n\n",
    );
    for c in &s.clusters {
        let _ = writeln!(p, "- `{}`: {} agents, role {}", c.id, c.agents, c.role.label());
    }
    p
}

/// What a task's scopes do under the run's `policy`.
fn lease_model(policy: LeasePolicy) -> String {
    let mut p = String::from("\n## Lease model\n\n");
    match policy {
        LeasePolicy::Legacy => p.push_str(
            "The run policy is `legacy` (its kill switch): every task is enforced as `serial`, whatever its stored \
             `lease_mode` says.\n\nEvery task's `files` is a hard lease: overlapping tasks never run at the same time. \
             `exclusive` scopes are additional hard locks. `reads` never blocks.\n\n",
        ),
        LeasePolicy::Optimistic => p.push_str(
            "`files` is write intent: overlapping tasks run in their own task checkouts and the merge gate auto-merges \
             or sends the second back with the conflict files. Only `exclusive` scopes (path globs or \
             `resource:<name>`) serialize, and a serial task (`lease_mode: \"serial\"`) still waits for any overlapping \
             writer.\n\n",
        ),
    }
    p.push_str(
        "`files` (alias `writes`) is the task's declared write intent; `reads` is advisory and never blocks; \
         `exclusive` lists path globs or `resource:<name>` that serialize even in optimistic mode; `lease_mode` is \
         `serial` or `optimistic` (leave it unset to follow the run's model). `narrow_lease` and `release_lease` \
         edit a task's scopes monotonically using the `lease_rev` in its task line.\n\n",
    );
    p
}

/// The open tasks, each with what keeps it waiting. `first`: the run never had a task.
fn open_list(tasks: &[TaskRow], occ: &Occupancy<'_>, policy: LeasePolicy, first: bool) -> String {
    let mut p = String::from("\n## Open tasks\n\n");
    if tasks.is_empty() {
        p.push_str(if first { "None yet.\n" } else { "None.\n" });
    }
    // The newest when there are too many, so that they are never hidden behind the oldest rows.
    let older = tasks.len().saturating_sub(MAX_LISTED_TASKS);
    for t in tasks.iter().skip(older) {
        let _ = writeln!(p, "{}{}", task_line(t, policy), blockers_note(occ, t));
    }
    if older > 0 {
        let _ = writeln!(p, "- … and {older} older open task(s) not listed");
    }
    p
}

/// What the project has already, by the titles of merged tasks, so that a planner need not read
/// the repository to find out: the last ones, oldest first, and of those merged before them the
/// ones in the request's cluster or on the files of the tasks it repairs.
async fn merged_list(ctx: &RunCtx, merged: u32, request: &PlanRequest, open: &[TaskRow]) -> Result<String, StoreError> {
    if merged == 0 {
        return Ok(String::new());
    }
    let mut out = String::from("\n## Merged so far\n\n");
    let line = |out: &mut String, t: &TaskRow| {
        let _ = writeln!(out, "- {} ({}) {}", t.id, t.cluster, quote(&t.title, MAX_TITLE_CHARS));
    };
    let before = merged.saturating_sub(MERGED_LISTED) / MERGED_LISTED * MERGED_LISTED;
    let last = ctx.store.merged_tasks(ctx.run_id, 0, merged - before).await?;
    for t in last.iter().rev() {
        line(&mut out, t);
    }
    if before == 0 {
        return Ok(out);
    }
    let targets = request.replace_targets();
    let files: Vec<String> =
        open.iter().filter(|t| targets.contains(&t.id)).flat_map(|t| lease_entries(&t.data)).collect();
    let near = |t: &TaskRow| {
        request.cluster_name() == Some(t.cluster.as_str())
            || (!files.is_empty() && leases_overlap(&files, &lease_entries(&t.data)))
    };
    let older = ctx.store.merged_tasks(ctx.run_id, merged - before, MERGED_SEARCHED).await?;
    let near: Vec<&TaskRow> = older.iter().filter(|t| near(t)).take(MERGED_NEAR).collect();
    if !near.is_empty() {
        out.push_str("\nMerged before those, near this request, the last first:\n\n");
        for t in near {
            line(&mut out, t);
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "packet_tests.rs"]
mod tests;
