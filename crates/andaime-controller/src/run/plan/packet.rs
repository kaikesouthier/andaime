//! What a planner reads first: the brief, the state of the run and the tasks there are.

mod flow;

use super::add::lease_entries;
use super::request::PlanRequest;
use super::session::own_specs;
use super::{PlanError, ReadTools};
use crate::brief::Brief;
use crate::run::control::{MAX_TITLE_CHARS, quote, task_line, written_aside};
use crate::run::lease::{Occupancy, blockers_note};
use crate::run::{RunCtx, RunSettings};
use andaime_agent::{Reach, Role, system_prompt};
use andaime_core::ToolSpec;
use andaime_store::{LeasePolicy, StoreError, TaskRow, TaskState, leases_overlap};
use std::collections::HashSet;
use std::fmt::Write as _;

/// Most tasks the packet lists.
const MAX_LISTED_TASKS: usize = 200;
/// The newest open tasks the packet keeps even when it must cut older ones.
const KEEP_TASKS: usize = 8;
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
/// So much of the owner's goal the plan master gets in its first message; a longer one keeps its
/// beginning and says the rest is left out. It is trimmed further when the packet is over budget.
const GOAL_CHARS: usize = 8_000;
/// Room kept below the least a route gives whole for the turns after the packet and the first
/// answer; the packet is message 0 and no shortening can shrink it.
const TURN_ROOM: usize = 4_000;

/// The owner's brief for the plan master: all of one that is not very long, or its start up to
/// `most` characters. With its beginning alone, tasks came out that the rest of it forbids.
fn whole_brief(brief: &Brief, most: usize) -> String {
    let text = brief.text.trim();
    let place = if brief.outside { "The rest is not in the repository." } else { "Read the rest in BRIEF.md." };
    let (shown, rest) = if most == 0 {
        let left_out = format!("(The brief is left out here. {place})");
        ("", format!("{left_out}\n\n"))
    } else {
        match text.char_indices().nth(most) {
            None => (text, String::new()),
            Some((at, _)) => {
                let head = text.get(..at).unwrap_or(text);
                let head = head.rfind('\n').and_then(|end| head.get(..end)).unwrap_or(head);
                (head, format!("(It goes on. {place})\n\n"))
            }
        }
    };
    format!(
        "## The owner's brief\n\n{}\n\n{rest}Every task you write keeps to it. When work comes back because it cannot be \
         done the way the brief says, do not plan another way that the brief rules out: plan for what the brief says \
         to do then, or leave it open and say so.\n\n",
        shown.trim_end()
    )
}

/// The bytes of the planner's fixed prompt and tools: the system prompt (charter, role card,
/// standards) and the specs of the read-only worker tools and its own controller tools.
fn fixed_bytes(ctx: &RunCtx, tools: &ReadTools) -> usize {
    let system = system_prompt(Role::Planner, ctx.settings.standards.as_ref());
    let tool_chars = |specs: &[ToolSpec]| -> usize {
        specs.iter().map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len()).sum()
    };
    system.len() + tool_chars(&tools.specs) + tool_chars(&own_specs())
}

/// The most bytes of a plan master's packet: the least a route gives a request whole, less the
/// fixed system prompt (charter, role card, standards), its tools and the turn room. Even the
/// smallest route reach therefore takes the first message, with room for the turns after it.
/// Counting bytes as the route reach does keeps a multi-byte letter from taking the packet over it.
///
/// # Errors
/// The fixed prompt and tools leave no room for both the packet and [`TURN_ROOM`]; the caller must
/// not send a packet that is already over the least route reach.
pub(super) fn budget(ctx: &RunCtx, tools: &ReadTools) -> Result<usize, PlanError> {
    let fixed = fixed_bytes(ctx, tools);
    let Some(room) = Reach::LEAST.checked_sub(fixed) else {
        return Err(PlanError::Packet(format!(
            "the planner's fixed prompt and tools take {fixed} bytes, more than the {}-byte least route reach; \
             shorten the project's playbook",
            Reach::LEAST
        )));
    };
    if room <= TURN_ROOM {
        return Err(PlanError::Packet(format!(
            "the planner's fixed prompt and tools take {fixed} bytes of the {}-byte least route reach, leaving \
             {room} bytes: not enough for the packet and its {TURN_ROOM}-byte turn room; shorten the project's playbook",
            Reach::LEAST
        )));
    }
    Ok(room - TURN_ROOM)
}

/// The plan master's first message: the goal, the clusters, what is merged, why it runs, and the
/// open tasks.
#[allow(dead_code, reason = "kept for tests and callers of the plain-reason packet")]
pub(crate) async fn packet(
    ctx: &RunCtx,
    tools: &ReadTools,
    reason: &str,
    working: &HashSet<String>,
) -> Result<String, PlanError> {
    let request = PlanRequest::overseer(reason);
    packet_for(ctx, tools, &request, working).await
}

/// [`packet`] for a structured request: adds the enforced budget to the reason and a flow
/// summary (per-cluster idle/runnable/gate/backlog and gate pressure) before the task list. What
/// stays the same from plan to plan comes first, for the provider's prompt cache.
///
/// The whole packet stays within [`budget`]: first the lease detail of open-task lines is
/// shortened, then the oldest open tasks are dropped (the newest ones stay), then what is least
/// needed (the merged tasks near the request, the start of the brief, the start of the goal, older
/// merged tasks) is cut. If even the trimmed packet does not fit, this is an error rather than an
/// over-budget first message.
pub(crate) async fn packet_for(
    ctx: &RunCtx,
    tools: &ReadTools,
    request: &PlanRequest,
    working: &HashSet<String>,
) -> Result<String, PlanError> {
    let s = &ctx.settings;
    let budget = budget(ctx, tools)?;
    let brief = crate::brief::of(&ctx.store, &s.project).await?.filter(|brief| !brief.from_goal);
    let services = ctx.hub.services().and_then(|all| all.told_short(&s.project));
    let counts = ctx.store.task_counts(ctx.run_id).await?;
    let count = |state: TaskState| counts.iter().find(|(s, _)| s == state.as_str()).map_or(0, |(_, n)| *n);
    let (merged_count, replaced) = (count(TaskState::Merged), count(TaskState::Replaced));
    let tasks = ctx.store.open_tasks(ctx.run_id).await?;
    let merged = merged_list(ctx, merged_count, request, &tasks).await?;
    let agents = ctx.store.agents(ctx.run_id).await?;
    let occ = Occupancy::of(&tasks, &agents, working, s.lease_policy);
    let flow = flow::now(ctx, &tasks, &agents, working).await;
    let first = counts.is_empty();
    let reason = format!("\n## Why you run now\n\n{}\n", request.display_reason().trim());

    let render = |goal_chars: usize,
                  brief_chars: usize,
                  near: bool,
                  merged_listed: usize,
                  listed: usize,
                  lean: bool|
     -> String {
        let mut p = String::with_capacity(4096);
        p.push_str("# Plan\n\n");
        p.push_str(&wanted(s, brief.as_ref(), goal_chars, brief_chars));
        p.push_str(&clusters(s));
        p.push_str(&lease_model(s.lease_policy));
        if let Some(ws) = &tools.workspace {
            let _ = write!(
                p,
                "\n## Repository\n\nThe repository is checked out at `{ws}`. Read it with the read-only tools.\n"
            );
        }
        if let Some(services) = &services {
            let _ = write!(p, "\n## Services the agents may use\n\n{services}");
        }
        p.push_str(&merged.render(merged_listed, near));
        p.push_str(&reason);
        p.push_str(&flow);
        p.push_str(&open_list(&tasks, &occ, s.lease_policy, first, listed, lean));
        if merged_count > 0 || replaced > 0 {
            let _ = writeln!(p, "\n{merged_count} task(s) are merged and {replaced} replaced so far.");
        }
        p.push_str("\nAdd tasks with `add_tasks`, then call `finish` with a short summary of the plan.\n");
        p
    };

    let listed = tasks.len().min(MAX_LISTED_TASKS);
    let keep = tasks.len().min(KEEP_TASKS);
    let (mut goal_chars, mut brief_chars, mut near, mut merged_listed, mut tasks_listed, mut lean) =
        (s.goal.trim().chars().count().min(GOAL_CHARS), BRIEF_CHARS, true, merged.last.len(), listed, false);
    let mut p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    if p.len() <= budget {
        return Ok(p);
    }
    // 1. Shorten the lease detail of every listed task before losing any task.
    lean = true;
    p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    // 2. Drop the oldest open tasks, keeping the newest ones.
    if p.len() > budget && tasks_listed > keep {
        let mut fits = |n: usize| render(goal_chars, brief_chars, near, merged_listed, n, lean).len() <= budget;
        tasks_listed = largest_fitting(keep, tasks_listed, &mut fits);
        p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    }
    // 3. Drop the older merged tasks near the request.
    if p.len() > budget && near {
        near = false;
        p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    }
    // 4. Shorten the brief's start until the packet fits; the planner can read the rest in the file.
    if p.len() > budget && brief.as_ref().is_some_and(|b| !b.text.trim().is_empty()) && brief_chars > 0 {
        let mut fits = |n: usize| render(goal_chars, n, near, merged_listed, tasks_listed, lean).len() <= budget;
        brief_chars = largest_fitting(0, brief_chars, &mut fits);
        p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    }
    // 5. Shorten the goal's start until the packet fits. When the goal was shown whole and still
    // did not fit, trim from one character less: the form with the left-out note can be longer
    // than the whole goal.
    if p.len() > budget && goal_chars > 0 && goal_shown(s, brief.as_ref()) {
        let whole = s.goal.trim().chars().count();
        let high = if goal_chars >= whole { goal_chars - 1 } else { goal_chars };
        let mut fits = |n: usize| render(n, brief_chars, near, merged_listed, tasks_listed, lean).len() <= budget;
        goal_chars = if high > 0 { largest_fitting(0, high, &mut fits) } else { 0 };
        p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    }
    // 6. List fewer of the last merged tasks.
    if p.len() > budget && merged_listed > 0 {
        let mut fits = |n: usize| render(goal_chars, brief_chars, near, n, tasks_listed, lean).len() <= budget;
        merged_listed = largest_fitting(0, merged_listed, &mut fits);
        p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    }
    // 7. Last, keep only the newest open task.
    let newest = tasks.len().min(1);
    if p.len() > budget && tasks_listed > newest {
        let mut fits = |n: usize| render(goal_chars, brief_chars, near, merged_listed, n, lean).len() <= budget;
        tasks_listed = largest_fitting(newest, tasks_listed, &mut fits);
        p = render(goal_chars, brief_chars, near, merged_listed, tasks_listed, lean);
    }
    if p.len() > budget {
        return Err(PlanError::Packet(format!(
            "the planner packet needs {} bytes, over its {budget}-byte budget even with the goal, brief, merged \
             tasks and open tasks trimmed; shorten the project's playbook or fixed run details",
            p.len()
        )));
    }
    Ok(p)
}

/// The largest `n` in `low..=high` for which `fits(n)`, or `low` when none does: `low` stands
/// for what the packet keeps no matter what, and the caller trims another part then.
fn largest_fitting(low: usize, high: usize, fits: &mut impl FnMut(usize) -> bool) -> usize {
    let (mut fits_low, mut no) = (low, high);
    if fits_low == no {
        return low;
    }
    while fits_low < no {
        let mid = fits_low + (no - fits_low).div_ceil(2);
        if fits(mid) {
            fits_low = mid;
        } else {
            no = mid - 1;
        }
    }
    fits_low
}

/// Whether the packet writes the owner's goal on its own: not when it is already where the brief
/// begins.
fn goal_shown(s: &RunSettings, brief: Option<&Brief>) -> bool {
    brief.is_none_or(|brief| crate::brief::goal(&brief.text) != s.goal.trim())
}

/// The owner's goal, at most `most` characters: all of a shorter one, or its start and a note
/// that the rest is left out; `0` leaves it out.
fn whole_goal(goal: &str, most: usize) -> Option<String> {
    let text = goal.trim();
    if text.is_empty() || most == 0 {
        return None;
    }
    let Some((at, _)) = text.char_indices().nth(most) else {
        return Some(text.to_owned());
    };
    let head = text.get(..at).unwrap_or(text).trim_end();
    Some(format!("{head}\n\n(The rest of the goal is left out.)"))
}

/// What the owner wants, and the test that says when it is there. `goal_chars`: how much of the
/// goal to show at most; `brief_chars`: how much of the brief to show at most; 0 leaves either out.
fn wanted(s: &RunSettings, brief: Option<&Brief>, goal_chars: usize, brief_chars: usize) -> String {
    let mut p = String::new();
    // Of a long brief the goal is only the beginning.
    if goal_shown(s, brief)
        && let Some(goal) = whole_goal(&s.goal, goal_chars)
    {
        let _ = write!(p, "## Goal\n\n{goal}\n\n");
    }
    if let Some(brief) = brief {
        p.push_str(&whole_brief(brief, brief_chars));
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

/// The open tasks, each with what keeps it waiting. `first`: the run never had a task. `listed`:
/// how many of the newest tasks to list. `lean`: shorten their lease detail.
fn open_list(
    tasks: &[TaskRow],
    occ: &Occupancy<'_>,
    policy: LeasePolicy,
    first: bool,
    listed: usize,
    lean: bool,
) -> String {
    let mut p = String::from("\n## Open tasks\n\n");
    if tasks.is_empty() {
        p.push_str(if first { "None yet.\n" } else { "None.\n" });
    }
    // The newest when there are too many, so that they are never hidden behind the oldest rows.
    let listed = listed.min(MAX_LISTED_TASKS).min(tasks.len());
    let older = tasks.len() - listed;
    for t in tasks.iter().skip(older) {
        let line = if lean { short_task_line(t, policy) } else { task_line(t, policy) };
        let _ = writeln!(p, "{line}{}", blockers_note(occ, t));
    }
    if older > 0 {
        let _ = writeln!(p, "- … and {older} older open task(s) not listed");
    }
    p
}

/// A task line with its lease detail shortened: the id, state, cluster, kind, priority, title,
/// dependencies and owner, and only the first file it writes (and how many more), without the
/// long lists of reads, exclusive scopes, changed files or base commit.
fn short_task_line(t: &TaskRow, policy: LeasePolicy) -> String {
    let title = quote(&t.title, MAX_TITLE_CHARS);
    let mut line = format!("- {} [{}] {title} ({}, {}, {})", t.id, t.state, t.cluster, t.kind, t.priority);
    if !t.deps.is_empty() {
        let _ = write!(line, "; after {}", t.deps.join(", "));
    }
    if let Some(owner) = &t.owner {
        let _ = write!(line, "; owner {owner}");
    }
    let lease = andaime_store::Lease::of_data(&t.data, &t.kind, policy);
    if let Some(what) = written_aside(t) {
        let _ = write!(line, "; writes {what}");
    } else if lease.read_only {
        line.push_str("; read-only");
    } else if let Some(first) = t.data.files.first() {
        let _ = write!(line, "; writes {}", quote(first, 80));
        let more = t.data.files.len().saturating_sub(1);
        if more > 0 {
            let _ = write!(line, ", +{more} more");
        }
    } else if t.kind != "research" {
        line.push_str("; writes any file");
    }
    if t.data.lease_rev > 0 {
        let _ = write!(line, "; lease_rev {}", t.data.lease_rev);
    }
    line
}

/// What the project has already, by the titles of merged tasks, so that a planner need not read
/// the repository to find out: the last ones, oldest first, and of those merged before them the
/// ones in the request's cluster or on the files of the tasks it repairs.
struct Merged {
    /// The newest merged tasks, oldest first.
    last: Vec<String>,
    /// Older merged tasks near the request, the last first.
    near: Vec<String>,
}

impl Merged {
    /// The section, with the newest `listed` of [`Merged::last`] and, if `near`, the near block.
    fn render(&self, listed: usize, near: bool) -> String {
        if self.last.is_empty() && self.near.is_empty() {
            return String::new();
        }
        let mut out = String::from("\n## Merged so far\n\n");
        let kept = listed.min(self.last.len());
        let dropped = self.last.len() - kept;
        if dropped > 0 {
            let _ = writeln!(out, "- … and {dropped} older merged task(s) not listed");
        }
        for line in self.last.iter().skip(dropped) {
            out.push_str(line);
        }
        if near && !self.near.is_empty() {
            out.push_str("\nMerged before those, near this request, the last first:\n\n");
            for line in &self.near {
                out.push_str(line);
            }
        }
        out
    }
}

async fn merged_list(ctx: &RunCtx, merged: u32, request: &PlanRequest, open: &[TaskRow]) -> Result<Merged, StoreError> {
    if merged == 0 {
        return Ok(Merged { last: Vec::new(), near: Vec::new() });
    }
    let line = |t: &TaskRow| format!("- {} ({}) {}\n", t.id, t.cluster, quote(&t.title, MAX_TITLE_CHARS));
    let before = merged.saturating_sub(MERGED_LISTED) / MERGED_LISTED * MERGED_LISTED;
    let last = ctx.store.merged_tasks(ctx.run_id, 0, merged - before).await?;
    let last: Vec<String> = last.iter().rev().map(&line).collect();
    if before == 0 {
        return Ok(Merged { last, near: Vec::new() });
    }
    let targets = request.replace_targets();
    let files: Vec<String> =
        open.iter().filter(|t| targets.contains(&t.id)).flat_map(|t| lease_entries(&t.data)).collect();
    let near = |t: &TaskRow| {
        request.cluster_name() == Some(t.cluster.as_str())
            || (!files.is_empty() && leases_overlap(&files, &lease_entries(&t.data)))
    };
    let older = ctx.store.merged_tasks(ctx.run_id, merged - before, MERGED_SEARCHED).await?;
    let near: Vec<String> = older.iter().filter(|t| near(t)).take(MERGED_NEAR).map(&line).collect();
    Ok(Merged { last, near })
}

#[cfg(test)]
#[path = "packet_tests.rs"]
mod tests;
