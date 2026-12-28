//! The other ends of a task at `finish`: main does already what it asks, or it cannot be done as
//! it is written.
//!
//! "Already satisfied" is the agent's claim, never its proof: the controller brings the agent's
//! checkout to the current main and runs the task's done-test there itself. A done-test that
//! proves nothing about this task (none, a placeholder, or the project's own check) cannot close
//! it, so the overseer decides. A task that the machine made from what it saw on something finished has
//! no done-test: its agent looked, and says why nothing is to be done. Nor has a task that makes a step of
//! an outcome work: the machine tries the outcome on main itself, and that decides ([`tried_on_main`]).
//! "Blocked" hands the task back with the reason, for the planner or the overseer to repair.

use super::{
    FinishError, FinishTool, finish_barrier_error, finished, open_children_list, record_barrier_refusal, text,
};
use crate::git::{MAIN, full_sha};
use crate::run::control::quote;
use crate::run::gate::{counts, failure};
use crate::run::host::task_dir;
use crate::run::pages::named;
use crate::run::prove::ahead::FOUND_DONE;
use crate::run::repo::{self, DONE_TEST_TIMEOUT_SECS, first_line, short_commit};
use crate::run::{Caller, RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, Sandbox};
use andaime_store::{
    FinishOutcome, FinishTo, Level, NewEvent, NewExec, ProofResult, SessionCall, StoreError, TaskData, TaskRow,
    TestCounts, check_done_test,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use tokio_util::sync::CancellationToken;

/// How long the status and sync calls before the done-test may take, in seconds.
const REPO_SECS: u32 = 600;
/// The end of a done-test's output kept in the task's result and given to the agent, in bytes.
const OUTPUT_KEPT: usize = 4096;
/// How much of an agent's reason an escalation repeats, in characters.
const REASON_SHOWN: usize = 600;
/// How many of a task's latest events are read for what it was told already.
const EVENTS_READ: u32 = 100;
/// Nobody writes more new files than this for one piece of work.
const HEAP: usize = 1000;
/// How many folders of a heap are named.
const HEAPS_NAMED: usize = 5;
/// How many moves of main are looked back through for the one that brought a branch in.
const LOOK_BACK: usize = 500;

/// How an agent ends its task.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum End {
    /// Its work is in the checkout.
    Done,
    /// Main does already what the task asks; with why.
    Satisfied(String),
    /// The task cannot be done as it is written; with why.
    Blocked(String),
}

impl End {
    /// The end `args` ask for, or what is wrong with them.
    pub(super) fn of(args: &Value) -> Result<Self, String> {
        let reason = text(args, "reason").trim().to_owned();
        let end = match text(args, "outcome").trim() {
            "" | "done" => return Ok(Self::Done),
            "already_satisfied" => Self::Satisfied(reason.clone()),
            "blocked" => Self::Blocked(reason.clone()),
            other => {
                return Err(format!("`outcome` is `{other}`, but it is `done`, `already_satisfied` or `blocked`"));
            }
        };
        if reason.is_empty() {
            return Err("this `outcome` needs a `reason`: say what you found, with the files or commands that show \
                        it"
            .into());
        }
        Ok(end)
    }
}

/// The changed files a checkout's status names, for a sentence: ` (a.py, b.py and 3 more)`, or
/// nothing where it names none (an older worker).
fn changed_files(status: &Value) -> String {
    const SHOWN: usize = 8;
    let named: Vec<&str> =
        status.get("changed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if named.is_empty() {
        return String::new();
    }
    let count = status.get("changed_count").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
    let shown = named.iter().take(SHOWN).copied().collect::<Vec<_>>().join(", ");
    match count.unwrap_or(named.len()).saturating_sub(SHOWN.min(named.len())) {
        0 => format!(" ({shown})"),
        more => format!(" ({shown} and {more} more)"),
    }
}

/// Where an agent's calls run.
pub(super) struct AgentPlace {
    pub(super) worker: String,
    pub(super) sandbox: Option<Sandbox>,
}

/// The agent's worker and sandbox.
pub(super) async fn agent_place(ctx: &RunCtx, caller: &Caller) -> Result<AgentPlace, FinishError> {
    let agent = ctx.store.agent(&caller.agent).await?;
    let Some((worker, cluster)) = agent.and_then(|a| Some((a.worker_id?, a.cluster))) else {
        return Err(FinishError::State("you have no worker".into()));
    };
    let sandbox = ctx
        .settings
        .agent_sandbox(&caller.agent, &cluster)
        .map_err(|e| FinishError::State(format!("your sandbox cannot be made ({e}), so nothing was committed")))?;
    Ok(AgentPlace { worker, sandbox })
}

/// Closes `task_id` without the gate and announces it. Returns the answer that refuses it when a
/// helper is open or the commit leaves the task's lease.
pub(super) async fn close(
    ctx: &RunCtx,
    caller: &Caller,
    task_id: &str,
    data: &TaskData,
) -> Result<Option<HostResult>, FinishError> {
    let policy = ctx.settings.lease_policy;
    match ctx.store.finish_task(ctx.run_id, task_id, &caller.agent, data, FinishTo::Merged, policy).await {
        Ok(FinishOutcome::Done(ready)) => {
            for id in std::iter::once(task_id.to_owned()).chain(ready) {
                ctx.emit(RunEvent::Task { id });
            }
            Ok(None)
        }
        Ok(refused) => refusal(ctx, task_id, refused).await.map(Some),
        Err(StoreError::LeaseOutside { files }) => Ok(Some(outside_lease(&files))),
        Err(e) => Err(e.into()),
    }
}

/// The calls that tell whether an agent saw the pages it changed.
const PAGE_CALLS: &[&str] = &["look", "write", "edit", "apply_patch"];
/// Failed looks after which a task may be finished unseen: the audit then decides.
const LOOKS_TRIED: usize = 2;

/// What `finish` answers when the change shows on a page the agent has not looked at since it
/// last changed one. `None` when it has, when nothing shows, or when its worker cannot show it.
pub(super) async fn unseen(
    ctx: &RunCtx,
    caller: &Caller,
    caps: Option<&Capabilities>,
    changed: &[String],
) -> Result<Option<HostResult>, FinishError> {
    let pages = ctx.settings.pages.of(changed.iter().map(String::as_str));
    let can_look = caps.is_some_and(|c| c.sandbox.ready && c.tools.iter().any(|t| t == "look"));
    if pages.is_empty() || !can_look {
        return Ok(None);
    }
    let calls = ctx.store.session_calls(&caller.agent, caller.session, PAGE_CALLS).await?;
    // What it did to its pages last counts: a look before the latest change showed another page.
    let shows = |call: &SessionCall| {
        let text = call.input.to_string();
        pages.iter().any(|page| text.contains(page.as_str()))
    };
    let since = calls.iter().rposition(|c| c.tool != "look" && c.ok && shows(c)).map_or(0, |at| at + 1);
    let looks = || calls.iter().skip(since).filter(|c| c.tool == "look");
    let seen = looks().any(|c| c.ok && c.metadata.get("looked").and_then(Value::as_bool) == Some(true));
    if seen || looks().count() >= LOOKS_TRIED {
        return Ok(None);
    }
    Ok(Some(HostResult::error(format!(
        "Error: your change shows on a page ({}) and you have not looked at it since. The task is not finished. Call \
         `look` on the pages it changes, on a phone and on a desktop, fix what does not look right, then call \
         `finish` again. The merge gate looks at the same pages.",
        named(&pages)
    ))))
}

/// What `finish` answers, once, when the commit `sha` leaves a file empty that had content: a
/// `> file` from a command that failed does that, and no check need notice.
pub(super) async fn emptied(ctx: &RunCtx, task_id: &str, sha: &str) -> Result<Option<HostResult>, FinishError> {
    let project = &ctx.settings.project;
    let found = async {
        match ctx.repos.rev(project, MAIN).await? {
            Some(main) if full_sha(sha) && ctx.repos.has_commit(project, sha).await? => {
                ctx.repos.emptied(project, &main, sha).await
            }
            _ => Ok(Vec::new()),
        }
    };
    let files = found.await.unwrap_or_else(|e| {
        tracing::warn!(task = %task_id, error = %e, "could not look for emptied files");
        Vec::new()
    });
    if files.is_empty() {
        return Ok(None);
    }
    let listed: Vec<String> = files.iter().map(|(file, had)| format!("{file} (its content is in {had})")).collect();
    let (title, detail) = (format!("{task_id} left files empty that had content"), listed.join("; "));
    let told = ctx.store.subject_events(task_id, EVENTS_READ).await?;
    if told.iter().any(|e| e.title == title && e.detail == detail) {
        return Ok(None);
    }
    let event =
        NewEvent { level: Level::Info, kind: "task", subject: task_id.to_owned(), title, detail, link: "tasks" };
    ctx.store.add_event(event).await?;
    let back: Vec<String> = files
        .iter()
        .map(|(file, had)| format!("git show {} > {}", in_quotes(&format!("{had}:{file}")), in_quotes(file)))
        .collect();
    Ok(Some(HostResult::error(format!(
        "Error: your commit leaves these files empty, and they had content before: {}. A `> file` from a command that \
         failed does that. The task is not finished. Bring the content back:\n{}\nThen call `finish` again. Is a file \
         meant to be empty? Call `finish` again as it is.",
        files.iter().map(|(file, _)| file.as_str()).collect::<Vec<_>>().join(", "),
        back.join("\n")
    ))))
}

/// What `finish` answers, once, when `changed` of the commit `sha` brings more new files than anybody writes: a
/// test's database, or a download that was unpacked. Seen live: 8,400 of them landed, for the auditor sees
/// only the start of so long a list, and every checkout has had 340 MB since.
pub(super) async fn heap(
    ctx: &RunCtx,
    task_id: &str,
    sha: &str,
    changed: &[String],
) -> Result<Option<HostResult>, FinishError> {
    if changed.len() <= HEAP {
        return Ok(None);
    }
    let project = &ctx.settings.project;
    let found = async {
        match ctx.repos.rev(project, MAIN).await? {
            Some(main) if full_sha(sha) && ctx.repos.has_commit(project, sha).await? => {
                Ok((ctx.repos.names(project, &main, "").await?, ctx.repos.names(project, sha, "").await?))
            }
            _ => Ok((Vec::new(), Vec::new())),
        }
    };
    let (before, after) = found.await.unwrap_or_else(|e: crate::git::GitError| {
        tracing::warn!(task = %task_id, error = %e, "could not count a commit's new files");
        (Vec::new(), Vec::new())
    });
    let heaps = heaps(&before, &after);
    let new: usize = heaps.iter().map(|(_, files)| files).sum();
    if new <= HEAP {
        return Ok(None);
    }
    let listed: Vec<String> = heaps
        .iter()
        .take(HEAPS_NAMED)
        .map(|(folder, files)| format!("{} ({files})", if folder.is_empty() { "the top folder" } else { folder }))
        .collect();
    let more = heaps.len().saturating_sub(HEAPS_NAMED);
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    let title = format!("{task_id} brings more new files than anybody writes");
    let told = ctx.store.subject_events(task_id, EVENTS_READ).await?;
    if told.iter().any(|e| e.title == title && listed.iter().all(|folder| e.detail.contains(folder.as_str()))) {
        return Ok(None);
    }
    let detail = format!("{new} new files: {}{more}", listed.join(", "));
    let event =
        NewEvent { level: Level::Info, kind: "task", subject: task_id.to_owned(), title, detail, link: "tasks" };
    ctx.store.add_event(event).await?;
    Ok(Some(HostResult::error(format!(
        "Error: your commit brings {new} new files, most of them in {}{more}. Nobody writes so many: a test or a \
         command left them, or a download was unpacked there. The task is not finished. Take each such folder out with \
         `git rm -r -q --cached '<folder>'`, delete it, name it in `.gitignore`, and let what made it use a folder \
         outside the repository that it removes at the end. Then call `finish` again. Must all of them be in the \
         repository? Call `finish` again as it is.",
        listed.join(", ")
    ))))
}

/// Where the files are that `after` has and `before` does not, and how many: each in the highest folder that is
/// new as well, or else in its own. The fullest first.
fn heaps(before: &[String], after: &[String]) -> Vec<(String, usize)> {
    let above = |file: &str| file.match_indices('/').map(|(at, _)| at).collect::<Vec<_>>();
    let had: HashSet<&str> = before.iter().map(String::as_str).collect();
    let folders: HashSet<&str> =
        before.iter().flat_map(|f| above(f).into_iter().filter_map(|at| f.get(..at))).collect();
    let mut heaps: BTreeMap<&str, usize> = BTreeMap::new();
    for file in after.iter().filter(|f| !had.contains(f.as_str())) {
        let mut on_the_way = above(file).into_iter().filter_map(|at| file.get(..at));
        let new = on_the_way.clone().find(|folder| !folders.contains(folder));
        *heaps.entry(new.or_else(|| on_the_way.next_back()).unwrap_or_default()).or_default() += 1;
    }
    let mut heaps: Vec<(String, usize)> = heaps.into_iter().map(|(folder, n)| (folder.to_owned(), n)).collect();
    heaps.sort_by_key(|(_, files)| std::cmp::Reverse(*files));
    heaps
}

/// `word` as one word of a shell command.
fn in_quotes(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// What `finish` answers when the store did not end the task.
pub(super) async fn refusal(ctx: &RunCtx, task_id: &str, outcome: FinishOutcome) -> Result<HostResult, FinishError> {
    let FinishOutcome::ChildrenOpen(open) = outcome else { return Err(FinishError::NotYours(task_id.to_owned())) };
    let list = open_children_list(&open);
    record_barrier_refusal(ctx, task_id, &list).await;
    Ok(finish_barrier_error(task_id, &list))
}

/// What `finish` answers when the store found files outside the task's lease.
pub(super) fn outside_lease(files: &str) -> HostResult {
    HostResult::error(format!(
        "Error: the commit changes files outside this task's file lease: {files}. The task is not finished; revert or \
         move those changes, then call `finish` again."
    ))
}

/// The answer to a plain `finish` on a branch with nothing of its own: what the agent can do.
pub(super) fn empty_branch(branch: &str, head: &str) -> HostResult {
    HostResult::error(format!(
        "Error: no changes were committed on {branch}: main has its head ({head}) already, so there is nothing to \
         merge. Do one of these:\n\
         - Make the task's change, then call `finish` again.\n\
         - If main does already what the task asks, call `finish` with `outcome` = `already_satisfied` and a `reason`. \
         The machine runs the done-test on main and closes the task. Do not commit a file only to have a commit.\n\
         - If the task cannot be done as it is written, call `finish` with `outcome` = `blocked` and a `reason`."
    ))
}

/// Ends the session of an agent whose task is not its own any more: nothing it could call again
/// would work.
pub(super) async fn moved_on(ctx: &RunCtx, task_id: &str) -> HostResult {
    let now = match ctx.store.task(task_id).await {
        Ok(Some(t)) => {
            format!("it is {} and {}", t.state, t.owner.map_or("nobody has it".into(), |o| format!("{o} has it")))
        }
        Ok(None) => "it does not exist any more".into(),
        Err(_) => "it was taken off you".into(),
    };
    HostResult {
        content: format!(
            "Error: task {task_id} is not running under you now ({now}), so nothing was finished. This session ends here."
        ),
        is_error: true,
        end: true,
        images: Vec::new(),
    }
}

/// Whether main has `head` because the work on it landed: main took it in through a merge. A
/// branch cut from main that never got a commit is on main's own line instead, however far main
/// has moved since.
pub(super) async fn landed(ctx: &RunCtx, head: &str, main: &str) -> Result<bool, crate::git::GitError> {
    let project = &ctx.settings.project;
    let mut at = main.to_owned();
    for _ in 0..LOOK_BACK {
        if at == head {
            return Ok(false);
        }
        let Some(before) = ctx.repos.parents(project, &at).await?.into_iter().next() else { return Ok(false) };
        if !ctx.repos.is_ancestor(project, head, &before).await? {
            return Ok(true);
        }
        at = before;
    }
    // Too far back to tell: then it takes the done-test to close the task.
    Ok(false)
}

/// What the trials of an outcome on main say about a task that is to make a step of it work.
#[derive(Debug, PartialEq, Eq)]
enum Tried {
    /// The step works there, or main moved since the last trial. The task may end: should the step still
    /// fail when the outcome is tried again, a new piece of work begins by itself.
    Ends,
    /// It was tried on this very main, and the step does not work; with what its agent is told.
    NotYet(String),
}

/// Looks up how the outcome that `task` works on did on main. `None`: it works on none, or it was never
/// tried.
async fn tried_on_main(ctx: &RunCtx, task: &TaskRow) -> Result<Option<Tried>, FinishError> {
    let Some(id) = task.data.outcome.as_deref().filter(|_| task.writes_test().is_none()) else { return Ok(None) };
    let project = &ctx.settings.project;
    let Some(row) = ctx.store.outcomes(project).await?.into_iter().find(|r| r.id == id) else { return Ok(None) };
    let runs = ctx.store.proof_runs_on_main(project, id, row.mark_at).await?;
    let Some(last) = runs.iter().rfind(|r| r.run.result != ProofResult::Broken) else { return Ok(None) };
    let steps = u32::try_from(row.data.steps.len()).unwrap_or(u32::MAX);
    let wanted = task
        .title
        .strip_prefix(&format!("{id} step "))
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(step, _)| step.trim().parse::<u32>().ok())
        .map_or(steps, |step| step.min(steps));
    let main = ctx.repos.rev(project, MAIN).await.map_err(|e| unreadable(&e))?.unwrap_or_default();
    if last.run.green >= wanted || last.run.commit != main {
        return Ok(Some(Tried::Ends));
    }
    Ok(Some(Tried::NotYet(format!(
        "Error: main does not do it yet. The machine tried {id} on main at {}, which is main now, and step {} did not \
         work: {}\nFind out why the machine sees something else than you do, and mend that. If the test itself is \
         wrong, call `finish` with `outcome` = `blocked` and say what is wrong with it.",
        short_commit(&last.run.commit),
        last.run.green.saturating_add(1),
        quote(&last.run.detail, REASON_SHOWN)
    ))))
}

/// Why the done-test of `task` says nothing about this task, if it does not.
fn proves_nothing(ctx: &RunCtx, task: &TaskRow) -> Option<String> {
    let command = task.data.done_test.trim();
    if let Some(why) = failure::noop_done_test(command) {
        return Some(why.to_owned());
    }
    if let Some(problem) = check_done_test(&task.kind, command).problems.into_iter().next() {
        return Some(problem);
    }
    let settings = &ctx.settings;
    let general = settings.checks.iter().map(|c| c.command.as_str()).chain(settings.done_test.as_deref());
    general
        .map(str::trim)
        .any(|c| c == command)
        .then(|| "the done-test is the project's general check, which passes on any good main".to_owned())
}

/// Whether the done-test passed, as the gate judges it: it exited 0, and if it reports tests, at
/// least one ran and none failed. Otherwise why not.
fn judge(out: &ToolOutput, tests: Option<TestCounts>) -> Result<(), String> {
    let code = out.metadata.get("exit_code").and_then(Value::as_i64);
    if out.metadata.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return Err("it timed out".into());
    }
    match (code, tests) {
        (Some(0), _) if out.is_error => Err("it could not run".into()),
        (Some(0), Some(t)) if t.failed > 0 => Err(format!("{} test(s) failed", t.failed)),
        (Some(0), Some(t)) if t.passed == 0 => Err("it ran no test".into()),
        (Some(0), _) => Ok(()),
        (Some(code), _) => Err(format!("it exited with {code}")),
        (None, _) => Err("it did not run to its end".into()),
    }
}

/// The end of `text`, at most [`OUTPUT_KEPT`] bytes, on a character boundary.
fn tail(text: &str) -> &str {
    let text = text.trim_end();
    let mut at = text.len().saturating_sub(OUTPUT_KEPT);
    while !text.is_char_boundary(at) {
        at += 1;
    }
    text.get(at..).unwrap_or_default()
}

fn unreadable(e: &crate::git::GitError) -> FinishError {
    FinishError::State(format!("the repository could not be read: {e}"))
}

impl FinishTool {
    /// Runs one repo call of the agent's and reads its answer.
    pub(super) async fn ask(&self, exec: NewExec, place: &AgentPlace, what: &str) -> Result<Value, FinishError> {
        let out = repo::run(self.link.as_ref(), exec, place.sandbox.clone(), &CancellationToken::new())
            .await
            .map_err(|e| FinishError::State(format!("{what} failed: {}", first_line(&e.to_string()))))?;
        repo::repo_answer(what, &out).map_err(FinishError::State)
    }

    /// Ends a task its agent says is done on main already: runs the done-test there and closes
    /// the task without the gate when it passes.
    pub(super) async fn satisfied(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
        mut data: TaskData,
        reason: &str,
    ) -> Result<HostResult, FinishError> {
        let tried = tried_on_main(ctx, task).await?;
        if let Some(Tried::NotYet(told)) = &tried {
            return Ok(HostResult::error(told.clone()));
        }
        let suggested = task.suggested() || tried.is_some();
        if let Some(why) = proves_nothing(ctx, task).filter(|_| !suggested) {
            let reason = format!(
                "{} says main does this already: {reason}\nIts done-test cannot show that: {why}.",
                caller.agent
            );
            let ask = "check main, then retire the task or give it a done-test of its own";
            return self.hand_back(ctx, caller, exec_id, task, &data, (FOUND_DONE, &reason, ask)).await;
        }
        let project = &ctx.settings.project;
        let place = agent_place(ctx, caller).await?;
        let dir = task_dir(&caller.agent, &task.id);
        let branch = repo::task_branch(task);

        // What is not on main is work for the gate, which this end would lose.
        let input = repo::checkout_status_input(&dir);
        let exec = repo::repo_exec(format!("{exec_id}.status"), &place.worker, input, REPO_SECS, &caller.agent);
        let status = self.ask(exec, &place, "the look at your checkout").await?;
        let main = ctx.repos.rev(project, MAIN).await.map_err(|e| unreadable(&e))?.unwrap_or_default();
        let pushed = ctx.repos.rev(project, &branch).await.map_err(|e| unreadable(&e))?;
        let head = text(&status, "head").to_owned();
        let mut own = None;
        if status.get("clean").and_then(Value::as_bool) != Some(true) {
            own = Some(format!("uncommitted changes{}", changed_files(&status)));
        }
        for sha in std::iter::once(&head).chain(&pushed) {
            if own.is_none() && !self.on_main(ctx, sha, &main).await? {
                own = Some("commits that main does not have".to_owned());
            }
        }
        if let Some(what) = own {
            return Ok(HostResult::error(format!(
                "Error: your checkout or {branch} has {what}, so this is not only what main does already. If the task \
                 needs them, call `finish` without `outcome`: they go to the merge gate. If it does not, undo them \
                 first."
            )));
        }

        // The branch has nothing of its own, so this only moves it forward to main.
        let exec = repo::sync_exec(format!("{exec_id}.main"), &place.worker, &dir, MAIN, &caller.agent);
        let synced = self.ask(exec, &place, "bringing your checkout to main").await?;
        let tested = text(&synced, "head").to_owned();
        let main = ctx.repos.rev(project, MAIN).await.map_err(|e| unreadable(&e))?.unwrap_or_default();
        if synced.get("clean").and_then(Value::as_bool) != Some(true) || !self.on_main(ctx, &tested, &main).await? {
            return Err(FinishError::State("your checkout could not be brought to main".into()));
        }

        if suggested {
            return self.nothing_to_do(ctx, caller, task, data, (reason, &tested, pushed.is_some())).await;
        }
        let command = task.data.done_test.trim().to_owned();
        let (input, time) = repo::shell_input(&command, DONE_TEST_TIMEOUT_SECS);
        let exec = NewExec {
            id: Some(format!("{exec_id}.donetest")),
            worker_id: place.worker.clone(),
            tool: "shell".into(),
            input,
            cwd: Some(dir),
            timeout_secs: u32::try_from(time.as_secs()).unwrap_or(DONE_TEST_TIMEOUT_SECS),
            requested_by: caller.agent.clone(),
        };
        let out = self
            .link
            .run(exec, place.sandbox, &CancellationToken::new())
            .await
            .map_err(|e| FinishError::State(format!("the done-test got no result: {e}")))?;
        let tests = counts::parse(&out.content);
        let at = short_commit(&tested).to_owned();
        if let Err(why) = judge(&out, tests) {
            return Ok(HostResult::error(format!(
                "Error: {} is not satisfied on main ({at}): the machine ran `{command}` there and {why}.\n{}\nDo the \
                 task's work, then call `finish` again; or, if it cannot be done as it is written, call `finish` with \
                 `outcome` = `blocked` and a `reason`.",
                task.id,
                tail(&out.content)
            )));
        }

        data.tests = tests.or(data.tests);
        data.actual_files.clear();
        if let Some(result) = data.result.as_mut().and_then(Value::as_object_mut) {
            result.insert("outcome".into(), json!("already_satisfied"));
            result.insert("commit".into(), json!(tested));
            result.insert("command".into(), json!(command));
            result.insert("output".into(), json!(tail(&out.content)));
        }
        if let Some(refused) = close(ctx, caller, &task.id, &data).await? {
            return Ok(refused);
        }
        if pushed.is_some()
            && let Err(e) = ctx.repos.delete_branch(project, &branch).await
        {
            tracing::warn!(branch = %branch, error = %e, "could not delete the branch of a satisfied task");
        }
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: task.id.clone(),
            title: format!("{} closed without the gate: main satisfies it already ({at})", task.id),
            detail: format!("The done-test `{command}` passed on main. {}'s reason: {reason}", caller.agent),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(task = %task.id, error = %e, "could not record a satisfied task");
        }
        Ok(finished(format!("Finished: the done-test passes on main ({at}), so {} is closed.", task.id)))
    }

    /// Closes a task of the machine's own whose agent looked and found nothing to do. `end`: why, the main
    /// it looked at, and whether its branch was pushed.
    async fn nothing_to_do(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        task: &TaskRow,
        mut data: TaskData,
        end: (&str, &str, bool),
    ) -> Result<HostResult, FinishError> {
        let (reason, main, pushed) = end;
        data.actual_files.clear();
        if let Some(result) = data.result.as_mut().and_then(Value::as_object_mut) {
            result.insert("outcome".into(), json!("already_satisfied"));
            result.insert("commit".into(), json!(main));
        }
        if let Some(refused) = close(ctx, caller, &task.id, &data).await? {
            return Ok(refused);
        }
        let branch = repo::task_branch(task);
        if pushed && let Err(e) = ctx.repos.delete_branch(&ctx.settings.project, &branch).await {
            tracing::warn!(%branch, error = %e, "could not delete the branch of a task without a change");
        }
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: task.id.clone(),
            title: format!("{} closed without a change: nothing had to be mended", task.id),
            detail: format!("{}'s reason: {reason}", caller.agent),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(task = %task.id, error = %e, "could not record a task without a change");
        }
        Ok(finished(format!("Finished: {} is closed without a change.", task.id)))
    }

    /// Whether main has the commit `sha`.
    async fn on_main(&self, ctx: &RunCtx, sha: &str, main: &str) -> Result<bool, FinishError> {
        let project = &ctx.settings.project;
        if !full_sha(sha) || !full_sha(main) {
            return Ok(false);
        }
        let known = ctx.repos.has_commit(project, sha).await.map_err(|e| unreadable(&e))?;
        Ok(known && ctx.repos.is_ancestor(project, sha, main).await.map_err(|e| unreadable(&e))?)
    }

    /// Takes the task off its agent and asks the overseer to decide about it. `why` is the cause
    /// kept with the task, the reason, and what the overseer is asked to do.
    pub(super) async fn hand_back(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
        data: &TaskData,
        why: (&str, &str, &str),
    ) -> Result<HostResult, FinishError> {
        let (cause, reason, ask) = why;
        self.keep_work(ctx, caller, exec_id, task).await;
        let result = data.result.clone().unwrap_or_default();
        match ctx.store.hand_back_task(ctx.run_id, &task.id, &caller.agent, &result, cause, reason).await? {
            FinishOutcome::Done(_) => {}
            refused => return refusal(ctx, &task.id, refused).await,
        }
        // The prover follows up on its own pieces of work, and the critic on what it found.
        let own = task.own_piece() || task.builds_slice() || task.suggested();
        let event = NewEvent {
            level: if own { Level::Info } else { Level::Warn },
            kind: "task",
            subject: task.id.clone(),
            title: format!("{} was handed back by {}", task.id, caller.agent),
            detail: reason.to_owned(),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(task = %task.id, error = %e, "could not record a task handed back");
        }
        ctx.emit(RunEvent::Task { id: task.id.clone() });
        if own {
            let done = "Finished: the next one on this reads your reason and your work, and goes on from there.";
            return Ok(finished(done));
        }
        ctx.emit(RunEvent::Escalation {
            agent: caller.agent.clone(),
            reason: format!("handed {} back, which is paused now: {}. {ask}", task.id, quote(reason, REASON_SHOWN)),
        });
        Ok(finished(format!("Finished: {} is handed back with your reason; the overseer decides about it.", task.id)))
    }

    /// Commits and pushes what the agent has so far, so whoever gets the task next starts from
    /// it. The hand-back does not depend on it.
    async fn keep_work(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, task: &TaskRow) {
        let kept = async {
            let place = agent_place(ctx, caller).await?;
            let exec = repo::commit_exec(
                format!("{exec_id}.keep"),
                &place.worker,
                &task_dir(&caller.agent, &task.id),
                &repo::task_branch(task),
                &format!("{}: work so far, handed back", task.id),
                &caller.agent,
                &caller.agent,
            );
            self.ask(exec, &place, "commit").await
        };
        if let Err(e) = kept.await {
            tracing::info!(task = %task.id, error = %e, "the work on a task handed back was not kept");
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::testgit::TestGit;
    use super::*;
    use crate::run::ControllerTool;
    use crate::run::host::{LinkError, WorkerLink};
    use crate::run::plan::testkit::Kit;
    use andaime_store::lease::LeasePolicy;
    use andaime_store::{NewTask, TaskState};
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// A worker that gives each repo action, and the shell, a fixed answer.
    #[derive(Default)]
    pub(in crate::run::tools) struct Answers {
        by_action: Mutex<HashMap<String, ToolOutput>>,
        asked: Mutex<Vec<String>>,
        /// Whether the worker can show pages.
        look: std::sync::atomic::AtomicBool,
    }

    impl Answers {
        pub(in crate::run::tools) fn set(&self, action: &str, answer: &Value) {
            self.by_action.lock().unwrap().insert(action.into(), ToolOutput::ok(answer.to_string()));
        }

        fn shell(&self, content: &str, exit_code: i64) {
            let out = ToolOutput { metadata: json!({"exit_code": exit_code}), ..ToolOutput::ok(content) };
            self.by_action.lock().unwrap().insert("shell".into(), out);
        }

        pub(in crate::run::tools) fn asked(&self) -> Vec<String> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
    }

    #[async_trait]
    impl WorkerLink for Answers {
        fn online(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        fn worker_caps(&self, _worker: &str) -> Option<Capabilities> {
            let look = self.look.load(std::sync::atomic::Ordering::SeqCst);
            let sandbox = andaime_proto::SandboxCaps { ready: look, ..Default::default() };
            Some(Capabilities { tools: vec!["repo".into(), "look".into()], sandbox, ..Capabilities::default() })
        }

        async fn run(
            &self,
            exec: NewExec,
            _sandbox: Option<Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            let action = exec.input.get("action").and_then(Value::as_str).unwrap_or(&exec.tool).to_owned();
            self.asked.lock().unwrap().push(action.clone());
            let answer = self.by_action.lock().unwrap().get(&action).cloned();
            Ok(answer.unwrap_or_else(|| ToolOutput::error(format!("no answer for {action}"))))
        }

        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    pub(in crate::run::tools) struct World {
        pub(in crate::run::tools) kit: Kit,
        pub(in crate::run::tools) git: TestGit,
        pub(in crate::run::tools) link: Arc<Answers>,
        tool: FinishTool,
        /// Who makes its tasks.
        by: &'static str,
        /// The outcome they work on.
        of: Option<&'static str>,
    }

    impl World {
        pub(in crate::run::tools) async fn new() -> Self {
            let kit = Kit::new().await;
            let git = TestGit::new(&kit).await;
            kit.add_agent("builder-01").await;
            let link = Arc::new(Answers::default());
            let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
            Self { kit, git, link, tool, by: "", of: None }
        }

        /// A task running under builder-01, whose checkout is clean at `head`.
        pub(in crate::run::tools) async fn task(
            &self,
            kind: &str,
            done_test: &str,
            files: &[&str],
            head: &str,
        ) -> (String, Caller) {
            let ctx = &self.kit.ctx;
            ctx.store.set_agent_work("builder-01", None, None).await.unwrap();
            let data = TaskData {
                done_test: done_test.into(),
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                created_by: self.by.into(),
                outcome: self.of.map(str::to_owned),
                ..TaskData::default()
            };
            let task = NewTask {
                key: "k".into(),
                cluster: "core".into(),
                title: "Do it".into(),
                kind: kind.into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: data.clone(),
            };
            let id = ctx.store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
            assert!(ctx.store.dispatch_task(&id, "builder-01", "w-1", data).await.unwrap());
            self.link.set("checkout_status", &json!({"head": head, "clean": true}));
            self.link.set("commit", &json!({"commit": head, "committed": false, "files": []}));
            let role = andaime_agent::Role::Builder;
            (id.clone(), Caller { agent: "builder-01".into(), session: 1, role, task: Some(id) })
        }

        pub(in crate::run::tools) async fn finish(&self, caller: &Caller, exec: &str, more: Value) -> HostResult {
            let mut args = json!({"summary": "s", "done": "d", "confidence": "high", "tests": ""});
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            self.tool.call(&self.kit.ctx, caller, exec, &args).await
        }

        pub(in crate::run::tools) async fn row(&self, id: &str) -> TaskRow {
            self.kit.ctx.store.task(id).await.unwrap().unwrap()
        }

        async fn gate_is_empty(&self) -> bool {
            self.kit.ctx.store.gate_rows(self.kit.ctx.run_id, 10).await.unwrap().is_empty()
        }
    }

    const SATISFIED: &str = "already_satisfied";

    #[tokio::test]
    async fn an_empty_branch_gets_the_same_answer_whether_main_moved_or_not() {
        let w = World::new().await;
        let cut = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &cut).await;
        w.git.push(&cut, &format!("task/{id}"));
        for exec in ["c1", "c2"] {
            let r = w.finish(&caller, exec, json!({})).await;
            assert!(r.is_error && !r.end, "{}", r.content);
            for named in ["no changes were committed", SATISFIED, "blocked"] {
                assert!(r.content.contains(named), "{named}: {}", r.content);
            }
            assert_eq!(w.row(&id).await.state, TaskState::Running);
            // The second time main moved on, twice, since the branch was cut.
            w.git.land("src/b.rs", exec).await;
            w.git.land("src/c.rs", exec).await;
        }
        assert!(w.gate_is_empty().await);
    }

    #[tokio::test]
    async fn numbers_the_owner_could_not_be_shown_do_not_end_a_task() {
        let w = World::new().await;
        let main = w.git.rev("main").unwrap();
        let file = crate::run::results::PROGRESS;
        let good = r#"{"version": 1, "title": "Cases", "measured": "2026-12-01", "numbers": [{"label": "Ready", "value": 4}]}"#;
        let (id, caller) = w.task("build", "pytest tests/a.py", &["docs/**"], &main).await;
        let try_with = async |exec: &str, text: &str| {
            let head = w.git.commit_on(&main, &format!("task/{id}"), file, text);
            w.link.set("checkout_status", &json!({"head": head, "clean": true}));
            w.link.set("commit", &json!({"commit": head, "committed": false, "files": [file]}));
            w.finish(&caller, exec, json!({})).await
        };
        let refused = try_with("c1", r#"{"version": 1, "titel": "Cases"}"#).await;
        assert!(refused.is_error && !refused.end, "{}", refused.content);
        for named in [file, "unknown field `titel`", "read_skill", "`results`"] {
            assert!(refused.content.contains(named), "{named}: {}", refused.content);
        }
        assert_eq!(w.row(&id).await.state, TaskState::Running);
        let taken = try_with("c2", good).await;
        assert!(!taken.content.contains("cannot be shown"), "{}", taken.content);
    }

    #[tokio::test]
    async fn a_change_to_a_page_is_finished_only_by_an_agent_that_saw_it() {
        let w = World::new().await;
        let (_, caller) = w.task("build", "pytest tests/test_a.py", &["site/**"], &"a".repeat(40)).await;
        w.link.look.store(true, std::sync::atomic::Ordering::SeqCst);
        let ctx = &w.kit.ctx;
        let worker = crate::hub::testing::enroll(&ctx.store).await;
        let caps = || w.link.worker_caps("w-1");
        let css = vec!["site/chrome.css".to_owned()];
        let asked = async |changed: &[String]| unseen(ctx, &caller, caps().as_ref(), changed).await.unwrap();
        let mut turn = 0;
        let mut called = async |tool: &str, input: Value, out: ToolOutput| {
            turn += 1;
            let id = format!("builder-01.1.{turn}.0");
            let new = NewExec {
                id: Some(id.clone()),
                worker_id: worker.clone(),
                tool: tool.into(),
                input,
                cwd: None,
                timeout_secs: 60,
                requested_by: "builder-01".into(),
            };
            ctx.store.create_exec(new).await.unwrap();
            ctx.store.finish_exec(&id, &out, 1).await.unwrap();
        };
        let seen = || ToolOutput::ok("two views").with_metadata(json!({"looked": true}));

        assert!(asked(&["src/main.rs".to_owned()]).await.is_none(), "nothing of it shows on a page");
        let refused = asked(&css).await.unwrap();
        assert!(refused.is_error && !refused.end && refused.content.contains("site/chrome.css"), "{refused:?}");

        called("edit", json!({"path": "site/chrome.css"}), ToolOutput::ok("ok")).await;
        called("look", json!({"pages": ["/"]}), seen()).await;
        called("edit", json!({"path": "README.md"}), ToolOutput::ok("ok")).await;
        assert!(asked(&css).await.is_none(), "it looked after its last change to the page");
        called("edit", json!({"path": "/work/T-1/site/chrome.css"}), ToolOutput::ok("ok")).await;
        assert!(asked(&css).await.is_some(), "the page changed since");

        // A page that cannot be shown does not hold the agent for ever: the audit decides.
        called("look", json!({}), ToolOutput::error("the build failed")).await;
        assert!(asked(&css).await.is_some());
        called("look", json!({}), ToolOutput::error("the build failed")).await;
        assert!(asked(&css).await.is_none());

        w.link.look.store(false, std::sync::atomic::Ordering::SeqCst);
        called("edit", json!({"path": "site/chrome.css"}), ToolOutput::ok("ok")).await;
        assert!(asked(&css).await.is_none(), "a worker without `look` cannot be asked for it");
    }

    #[tokio::test]
    async fn a_satisfied_task_closes_when_its_done_test_passes_on_main() {
        let w = World::new().await;
        let cut = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &cut).await;
        w.git.push(&cut, &format!("task/{id}"));
        let main = w.git.land("src/b.rs", "y = 2\n").await;
        w.link.set("sync", &json!({"merged": true, "head": main, "clean": true, "conflicts": []}));

        // A reason is needed, and the done-test must pass: neither ends the task.
        let r = w.finish(&caller, "c1", json!({"outcome": SATISFIED})).await;
        assert!(r.is_error && r.content.contains("reason"), "{}", r.content);
        let claim = json!({"outcome": SATISFIED, "reason": "T-9 did it in src/b.rs"});
        for (output, code, why) in [
            ("test result: FAILED. 1 passed; 2 failed;", 1, "exited with 1"),
            ("test result: ok. 0 passed; 0 failed;", 0, "ran no test"),
        ] {
            w.link.shell(output, code);
            let r = w.finish(&caller, "c2", claim.clone()).await;
            assert!(r.is_error && !r.end && r.content.contains(why), "{}", r.content);
            assert_eq!(w.row(&id).await.state, TaskState::Running);
        }

        w.link.asked();
        w.link.shell("3 passed", 0);
        let r = w.finish(&caller, "c3", claim).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        assert_eq!(w.link.asked(), ["checkout_status", "sync", "shell"], "it commits nothing");
        let row = w.row(&id).await;
        assert_eq!(row.state, TaskState::Merged);
        let result = row.data.result.unwrap();
        assert_eq!(result["outcome"], SATISFIED);
        assert_eq!((result["commit"].as_str(), result["output"].as_str()), (Some(main.as_str()), Some("3 passed")));
        assert!(w.gate_is_empty().await && w.git.rev(&format!("task/{id}")).is_none());
        let events = w.kit.ctx.store.recent_events(10).await.unwrap();
        assert!(events.iter().any(|e| e.title.contains("closed without the gate")), "{events:?}");
    }

    /// What the critic named was no fault: its task has no done-test, and nobody has to decide about it.
    #[tokio::test]
    async fn a_suggested_task_may_end_without_a_change() {
        let w = World { by: andaime_store::FOR_LOOKS, ..World::new().await };
        let main = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "", &[], &main).await;
        w.link.set("sync", &json!({"merged": true, "head": main, "clean": true, "conflicts": []}));
        w.link.asked();
        let claim = json!({"outcome": SATISFIED, "reason": "the order is read by its customer, src/pay.rs:9"});
        let r = w.finish(&caller, "c1", claim.clone()).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        assert_eq!(w.link.asked(), ["checkout_status", "sync"], "there is no test to run");
        assert_eq!(w.row(&id).await.state, TaskState::Merged);
        assert!(w.gate_is_empty().await);
        let events = w.kit.ctx.store.recent_events(10).await.unwrap();
        assert!(events.iter().any(|e| e.detail.contains("read by its customer")), "{events:?}");

        // One that changed something has to say so.
        let (id, caller) = w.task("build", "", &[], &main).await;
        w.link.set("checkout_status", &json!({"head": main, "clean": false}));
        let r = w.finish(&caller, "c2", claim).await;
        assert!(r.is_error && r.content.contains("uncommitted changes"), "{}", r.content);

        // Handed back, it waits for the critic and not for the overseer.
        let mut told = w.kit.ctx.events.subscribe();
        let r = w.finish(&caller, "c3", json!({"outcome": "blocked", "reason": "it needs a decision"})).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        assert_eq!(w.row(&id).await.state, TaskState::Paused);
        while let Ok(event) = told.try_recv() {
            assert!(!matches!(event, RunEvent::Escalation { .. }), "{event:?}");
        }
    }

    /// The machine tries an outcome on main itself. That says whether a step works there already, and
    /// nobody has to be asked.
    #[tokio::test]
    async fn a_task_of_an_outcome_ends_by_what_its_trial_on_main_found() {
        let w = World { of: Some("RUN"), ..World::new().await };
        let store = w.kit.ctx.store.clone();
        let step = |says: &str| andaime_store::OutcomeStep { says: says.into(), ..Default::default() };
        let data = andaime_store::OutcomeData {
            says: "It tells me what is broken".into(),
            steps: vec![step("I start it"), step("It prints what is broken"), step("It ends")],
            ..Default::default()
        };
        store.put_outcome("demo", "RUN", 1, data).await.unwrap();
        let main = w.git.rev("main").unwrap();
        w.link.set("sync", &json!({"merged": true, "head": main, "clean": true, "conflicts": []}));
        let tried = async |green: u32, result: ProofResult, commit: &str| {
            let run = andaime_store::NewProofRun {
                project: "demo".into(),
                outcome: "RUN".into(),
                proof: 1,
                recipe: 1,
                commit: commit.into(),
                worker: "w-1".into(),
                task: None,
                result,
                green,
                detail: "it printed nothing".into(),
                log: String::new(),
                began: 1,
                ms: 1,
            };
            store.add_proof_run(run).await.unwrap();
        };
        let (id, caller) = w.task("build", "", &[], &main).await;
        let row = w.row(&id).await;
        let ends = async |title: &str| {
            tried_on_main(&w.kit.ctx, &TaskRow { title: title.to_owned(), ..row.clone() }).await.unwrap()
        };
        assert_eq!(ends("RUN step 2: It prints").await, None, "it was never tried");

        tried(1, ProofResult::Wrong, &main).await;
        let Some(Tried::NotYet(told)) = ends("RUN step 2: It prints").await else { panic!("step 2 is broken") };
        assert!(told.contains("step 2 did not work") && told.contains("it printed nothing"), "{told}");
        assert_eq!(ends("RUN step 1: I start it").await, Some(Tried::Ends));
        assert!(matches!(ends("RUN goes back").await, Some(Tried::NotYet(_))), "all of it counts then");
        tried(2, ProofResult::Wrong, &main).await;
        tried(0, ProofResult::Broken, &main).await;
        assert_eq!(ends("RUN step 2: It prints").await, Some(Tried::Ends), "a broken test says nothing");
        assert!(matches!(ends("RUN step 3: It ends").await, Some(Tried::NotYet(_))));
        let elsewhere = "a".repeat(40);
        tried(2, ProofResult::Wrong, &elsewhere).await;
        assert_eq!(ends("RUN step 3: It ends").await, Some(Tried::Ends), "main moved since it was tried");

        // The whole way: refused while main does not do it, closed without a change once it does.
        tried(2, ProofResult::Wrong, &main).await;
        let claim = json!({"outcome": SATISFIED, "reason": "main prints it"});
        let r = w.finish(&caller, "c1", claim.clone()).await;
        assert!(r.is_error && !r.end && r.content.contains("main does not do it yet"), "{}", r.content);
        assert_eq!(w.row(&id).await.state, TaskState::Running);
        tried(3, ProofResult::Green, &main).await;
        w.link.asked();
        let r = w.finish(&caller, "c2", claim).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        assert_eq!(w.link.asked(), ["checkout_status", "sync"], "there is no test to run");
        assert_eq!(w.row(&id).await.state, TaskState::Merged);
    }

    #[tokio::test]
    async fn work_of_its_own_is_not_closed_as_satisfied() {
        let w = World::new().await;
        let cut = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &cut).await;
        let claim = json!({"outcome": SATISFIED, "reason": "it is there"});
        w.link.set("checkout_status", &json!({"head": cut, "clean": false}));
        let r = w.finish(&caller, "c1", claim.clone()).await;
        assert!(r.is_error && r.content.contains("has uncommitted changes, so"), "{}", r.content);
        let files: Vec<String> = (0..10).map(|n| format!("src/{n}.rs")).collect();
        w.link.set("checkout_status", &json!({"head": cut, "clean": false, "changed": files, "changed_count": 31}));
        let r = w.finish(&caller, "c1b", claim.clone()).await;
        assert!(r.content.contains("uncommitted changes (src/0.rs, src/1.rs,"), "{}", r.content);
        assert!(r.content.contains("src/7.rs and 23 more), so"), "{}", r.content);

        let own = w.git.commit_on(&cut, &format!("task/{id}"), "src/b.rs", "y = 2\n");
        for head in [&own, &cut] {
            // In the checkout, or only pushed from an earlier one.
            w.link.set("checkout_status", &json!({"head": head, "clean": true}));
            let r = w.finish(&caller, "c2", claim.clone()).await;
            assert!(r.is_error && r.content.contains("commits that main does not have"), "{}", r.content);
        }
        assert_eq!(w.row(&id).await.state, TaskState::Running);
    }

    #[tokio::test]
    async fn a_done_test_that_proves_nothing_hands_the_task_to_the_overseer() {
        let w = World::new().await;
        let main = w.git.rev("main").unwrap();
        // None, a placeholder, and the project's own done-test (`pytest` in the kit).
        for done_test in ["", "true", " pytest "] {
            let (id, caller) = w.task("build", done_test, &["src/**"], &main).await;
            let mut events = w.kit.ctx.events.subscribe();
            w.link.asked();
            let r =
                w.finish(&caller, &format!("{id}.c"), json!({"outcome": SATISFIED, "reason": "see src/a.rs"})).await;
            assert!(!r.is_error && r.end, "{done_test:?}: {}", r.content);
            assert!(!w.link.asked().contains(&"shell".to_owned()), "{done_test:?}: a pass would say nothing");
            let row = w.row(&id).await;
            assert_eq!((row.state, row.owner.as_deref()), (TaskState::Paused, None), "{done_test:?}");
            let failure = row.data.last_failure.unwrap();
            assert!(failure.reason.contains("see src/a.rs"), "{failure:?}");
            let mut asked = String::new();
            while let Ok(event) = events.try_recv() {
                if let RunEvent::Escalation { reason, .. } = event {
                    asked = reason;
                }
            }
            assert!(asked.contains(&id) && asked.contains("retire"), "{asked}");
        }
    }

    #[tokio::test]
    async fn a_blocked_task_goes_back_with_its_reason_and_its_work() {
        let w = World::new().await;
        let main = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &main).await;
        w.link.asked();
        let r = w.finish(&caller, "c1", json!({"outcome": "blocked", "reason": "the API it names is gone"})).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        assert_eq!(w.link.asked(), ["checkout_status", "commit"], "what there is so far is pushed");
        let row = w.row(&id).await;
        assert_eq!((row.state, row.owner.as_deref()), (TaskState::Paused, None));
        let failure = row.data.last_failure.unwrap();
        assert_eq!((failure.cause.as_str(), failure.reason.as_str()), ("blocked", "the API it names is gone"));
        let r = w.finish(&caller, "c2", json!({"outcome": "stuck", "reason": "x"})).await;
        assert!(r.end, "the task is not its own any more: {}", r.content);
    }

    #[tokio::test]
    async fn finish_ends_the_session_of_a_task_that_was_taken_away() {
        let w = World::new().await;
        let main = w.git.rev("main").unwrap();
        let (id, caller) = w.task("build", "pytest tests/a.py", &["src/**"], &main).await;
        w.kit.ctx.store.set_task_state(&id, TaskState::Ready, None).await.unwrap();
        let r = w.finish(&caller, "c1", json!({})).await;
        assert!(r.is_error && r.end, "{}", r.content);
        assert!(r.content.contains("not running under you") && !r.content.contains("again"), "{}", r.content);
        assert_eq!(w.row(&id).await.state, TaskState::Ready);
    }

    #[tokio::test]
    async fn research_documents_wait_for_their_landing_and_anything_else_goes_to_the_gate() {
        for policy in [LeasePolicy::Legacy, LeasePolicy::Optimistic] {
            research_lands_or_goes_to_the_gate(policy).await;
        }
    }

    async fn research_lands_or_goes_to_the_gate(policy: LeasePolicy) {
        let mut w = World::new().await;
        let mut settings = (*w.kit.ctx.settings).clone();
        settings.lease_policy = policy;
        w.kit.ctx.settings = Arc::new(settings);
        let main = w.git.rev("main").unwrap();
        let commit = |id: &str, file: &str| {
            let head = w.git.commit_on(&main, &format!("task/{id}"), file, "# Found\n");
            w.link.set("commit", &json!({"commit": head, "committed": true, "files": [file]}));
            head
        };
        let patch = |added: &str| {
            let patch = format!(
                "diff --git a/x b/x\nnew file mode 100644\n--- /dev/null\n+++ b/docs/a.md\n@@ -0,0 +1 @@\n+{added}\n"
            );
            json!({"patch": patch, "truncated": false})
        };

        let (id, caller) = w.task("research", "", &["docs/**"], &main).await;
        let head = commit(&id, "docs/a.md");
        w.link.set("diff", &patch("the token is ghp_0123456789abcdefghijABCDEFGHIJ012345"));
        let r = w.finish(&caller, "c1", json!({})).await;
        assert!(r.is_error && !r.end && r.content.contains("docs/a.md line 1"), "{}", r.content);
        assert!(!r.content.contains("ghp_"), "the answer does not repeat it: {}", r.content);
        w.link.set("diff", &patch("# Found"));
        let r = w.finish(&caller, "c2", json!({})).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        let row = w.row(&id).await;
        assert_eq!((row.state, row.data.actual_files.as_slice()), (TaskState::Gate, &["docs/a.md".to_owned()][..]));
        assert_eq!(row.data.result.unwrap()["commit"].as_str(), Some(head.as_str()));
        let waiting = w.kit.ctx.store.research_waiting(w.kit.ctx.run_id).await.unwrap();
        assert_eq!(waiting.iter().map(|(id, _)| id).collect::<Vec<_>>(), [&id]);
        assert!(w.gate_is_empty().await);
        let events = w.kit.ctx.store.recent_events(20).await.unwrap();
        assert!(events.iter().all(|e| e.kind != "lease"), "it wrote what it declared: {events:?}");

        // A file that is no document takes the usual way.
        let (id, caller) = w.task("research", "", &["tools/**"], &main).await;
        commit(&id, "tools/probe.py");
        let r = w.finish(&caller, "c3", json!({})).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        assert_eq!(w.kit.ctx.store.gate_rows(w.kit.ctx.run_id, 10).await.unwrap().len(), 1);
        assert_eq!(w.row(&id).await.state, TaskState::Gate);

        // Notes only: nothing to commit, nothing to wait for.
        let (id, caller) = w.task("research", "", &[], &main).await;
        w.link.asked();
        assert!(w.finish(&caller, "c4", json!({})).await.end);
        assert!(w.link.asked().is_empty());
        assert_eq!(w.row(&id).await.state, TaskState::Merged);
    }
}
