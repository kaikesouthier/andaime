//! The controller tools of builders and researchers: `report`, `note`, `finish` and
//! `release_lease`.
//!
//! Each call carries a stable exec id, so one asked again after a restart does not act twice:
//! `note` adds a note once, `finish` commits with an exec id derived from its own and does not
//! enter the gate a second time.

mod closing;
mod newer;
mod ready;
#[cfg(test)]
pub(super) mod testgit;
mod too_big;

use self::closing::{End, agent_place, close, empty_branch, landed, moved_on, outside_lease, refusal};
use super::dispatch::landing;
use super::host::{WorkerLink, task_dir};
use super::lease_tools::ReleaseLease;
use super::plan::{TaskArg, normalize_title, store_failed};
use super::preflight;
use super::prove::claim;
use super::prove::tool::{ProveTool, Tried, at_finish};
use super::prove::wave;
use super::prove::write::{self, HandIn, TryTestTool};
use super::skills::ReadSkill;
use super::{Caller, ControllerTool, RunCtx, RunEvent, repo, results};
use crate::git::{MAIN, full_sha};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::lease::Lease;
use andaime_store::{
    CheckCacheEntry, FinishOutcome, FinishTo, LeaseMode, Level, NewEvent, NewExec, NewNote, NewTask, StoreError,
    TaskData, TaskRow, TaskState, TestCounts,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The longest note title and body kept, in characters.
const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 4000;
/// How long a commit and push may take on the worker, in seconds.
const COMMIT_TIMEOUT_SECS: u32 = 600;
/// How long files laid beside its work may take.
const LAY_SECS: u32 = 60;

/// The status block's fields, shared by `report` and `finish`.
fn status_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "summary": {"type": "string", "description": "The goal in one line"},
            "done": {"type": "string"},
            "next": {"type": "string"},
            "blockers": {"type": "string"},
            "confidence": {"type": "string", "enum": ["high", "medium", "low"]},
            "tests": {"type": "string", "description": "The done-test: `12 passed, 0 failed`"}
        },
        "required": ["summary", "done", "confidence", "tests"]
    })
}

/// The status block of a call: its object, or an object holding what was given.
fn status_of(args: &Value) -> Value {
    if args.is_object() { args.clone() } else { json!({"summary": args.to_string()}) }
}

fn text<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Test counts in a line such as `12 passed, 1 failed`.
#[must_use]
pub fn parse_counts(line: &str) -> Option<TestCounts> {
    let words: Vec<&str> =
        line.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|w| !w.is_empty()).collect();
    let count = |label: &str| -> Option<u32> {
        words.windows(2).find(|w| w.get(1).is_some_and(|l| l.starts_with(label))).and_then(|w| w.first()?.parse().ok())
    };
    let (passed, failed) = (count("passed"), count("failed"));
    if passed.is_none() && failed.is_none() {
        return None;
    }
    Some(TestCounts { passed: passed.unwrap_or(0), failed: failed.unwrap_or(0) })
}

/// The tools builders and researchers get on top of the worker tools.
#[must_use]
pub fn agent_tools(link: Arc<dyn WorkerLink>) -> Vec<Arc<dyn ControllerTool>> {
    vec![
        Arc::new(ReportTool),
        Arc::new(NoteTool),
        Arc::new(NoteSearchTool),
        Arc::new(ReadSkill),
        Arc::new(TodoTool),
        Arc::new(ProveTool::new(Arc::clone(&link))),
        Arc::new(TryTestTool::new(Arc::clone(&link))),
        Arc::new(FinishTool { link }),
        Arc::new(ReleaseLease),
        Arc::new(SpawnHelper),
    ]
}

/// `report`: the agent's status block, stored on the agent and shown in the panel.
pub struct ReportTool;

#[async_trait]
impl ControllerTool for ReportTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "report".into(),
            description: "Tell those who watch the run how it goes, without finishing: when you learned something \
                          important or changed your plan."
                .into(),
            parameters: status_schema(),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        match ctx.store.set_agent_data(&caller.agent, "status", &status_of(args)).await {
            Ok(()) => {
                ctx.emit(RunEvent::Agent { id: caller.agent.clone() });
                HostResult::ok("Status saved. Go on with your task.")
            }
            Err(e) => {
                tracing::warn!(agent = %caller.agent, error = %e, "could not store a status block");
                HostResult::error("Error: the status could not be saved; go on with your task.")
            }
        }
    }
}

/// The name of the tool that leaves a note.
pub(crate) const NOTE: &str = "note";

/// `note`: a short fact in the shared memory, found again for later tasks.
pub struct NoteTool;

#[async_trait]
impl ControllerTool for NoteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NOTE.into(),
            description: "Leave a short fact for the agents of later tasks, who find it by its words: an API you \
                          defined, a decision, a pitfall. Give names, paths and what to do about it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "body": {"type": "string"}
                },
                "required": ["title", "body"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let (title, body) = (text(args, "title").trim(), text(args, "body").trim());
        if title.is_empty() || body.is_empty() {
            return HostResult::error("Error: a note needs a `title` and a `body`.");
        }
        // Whoever builds the outcome reads these notes, and never hears what its test asks.
        if let Some(id) = &caller.task
            && ctx.store.task(id).await.ok().flatten().is_some_and(|task| task.aside())
        {
            return HostResult::error(
                "Error: who writes a test leaves no notes, for the builders would read them. Say it in the summary of \
                 `finish`: the machine keeps it with the test.",
            );
        }
        let note = NewNote {
            run_id: ctx.run_id,
            agent_id: caller.agent.clone(),
            task_id: caller.task.clone(),
            title: title.chars().take(MAX_TITLE_CHARS).collect(),
            body: body.chars().take(MAX_BODY_CHARS).collect(),
        };
        match ctx.store.add_note(note).await {
            Ok(true) => HostResult::ok("Noted."),
            Ok(false) => HostResult::ok("Already noted."),
            Err(e) => {
                tracing::warn!(agent = %caller.agent, error = %e, "could not store a note");
                HostResult::error("Error: the note could not be stored; try again later.")
            }
        }
    }
}

/// `note_search`: find the shared notes other agents left for this run.
pub struct NoteSearchTool;

/// The longest query kept, the most results one search returns, and the body length shown per note.
const MAX_NOTE_QUERY_CHARS: usize = 200;
const MAX_NOTE_RESULTS: u32 = 10;
const MAX_NOTE_BODY_CHARS: usize = 1200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteSearchArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

fn take_chars(text: &str, max: usize) -> (String, bool) {
    let mut out = String::new();
    for (i, c) in text.chars().enumerate() {
        if i >= max {
            return (out, true);
        }
        out.push(c);
    }
    (out, false)
}

#[async_trait]
impl ControllerTool for NoteSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "note_search".into(),
            description: "Search the notes other agents left, before you work out what one of them may have \
                          written down. Without `query` you get the newest."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Words that must all appear"},
                    "limit": {"type": "integer", "description": format!("Default 5, at most {MAX_NOTE_RESULTS}")}
                }
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &RunCtx, _caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let args: NoteSearchArgs = match serde_json::from_value(args.clone()) {
            Ok(args) => args,
            Err(e) => return HostResult::error(format!("Error: invalid input: {e}")),
        };
        let limit = args.limit.unwrap_or(5);
        if !(1..=MAX_NOTE_RESULTS).contains(&limit) {
            return HostResult::error(format!("Error: limit must be between 1 and {MAX_NOTE_RESULTS}."));
        }
        let query: String = args.query.unwrap_or_default().trim().chars().take(MAX_NOTE_QUERY_CHARS).collect();
        match ctx.store.notes_matching(ctx.run_id, &query, limit).await {
            Ok(notes) if notes.is_empty() => HostResult::ok(if query.is_empty() {
                "No notes have been left for this run yet.".to_owned()
            } else {
                format!("No notes match `{query}`.")
            }),
            Ok(notes) => {
                let mut out = if query.is_empty() {
                    format!(
                        "Latest {}:",
                        if notes.len() == 1 { "note".to_owned() } else { format!("{} notes", notes.len()) }
                    )
                } else {
                    format!(
                        "Found {} for `{query}`:",
                        if notes.len() == 1 { "1 note".to_owned() } else { format!("{} notes", notes.len()) }
                    )
                };
                for note in notes {
                    out.push_str(&format!("\n\n## [{}] {}", note.id, note.title));
                    out.push_str(&format!("\nfrom {}", note.agent_id));
                    if let Some(task) = &note.task_id {
                        out.push_str(&format!(", task {task}"));
                    }
                    out.push('\n');
                    let (body, cut) = take_chars(note.body.trim(), MAX_NOTE_BODY_CHARS);
                    out.push_str(body.trim_end());
                    if cut {
                        out.push_str("\n[note cut; the rest is not shown]");
                    }
                }
                HostResult::ok(out)
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not search the notes");
                HostResult::error("Error: the notes could not be searched; try again later.")
            }
        }
    }
}

/// `todo`: a bounded, task-scoped checklist stored on the agent row and shown in the panel.
pub struct TodoTool;

const MAX_TODO_ITEMS: usize = 40;
const MAX_TODO_TEXT_CHARS: usize = 200;
const MAX_TODO_TOTAL_CHARS: usize = 6000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoArgs {
    items: Vec<TodoItemArg>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoItemArg {
    text: String,
    #[serde(default)]
    done: bool,
}

#[async_trait]
impl ControllerTool for TodoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo".into(),
            description: "Write your checklist for a task of several steps, and keep it up to date. Each call \
                          replaces it, so send all of it, in one reply with your next step."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "text": {"type": "string", "description": "At most 200 characters"},
                                "done": {"type": "boolean"}
                            },
                            "required": ["text"]
                        }
                    }
                },
                "required": ["items"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let args: TodoArgs = match serde_json::from_value(args.clone()) {
            Ok(args) => args,
            Err(e) => return HostResult::error(format!("Error: invalid input: {e}")),
        };
        if args.items.len() > MAX_TODO_ITEMS {
            return HostResult::error(format!("Error: the checklist has more than {MAX_TODO_ITEMS} items."));
        }
        let mut clean = Vec::with_capacity(args.items.len());
        let mut total = 0usize;
        for (i, item) in args.items.iter().enumerate() {
            let text = item.text.trim();
            let n = i + 1;
            if text.is_empty() {
                return HostResult::error(format!("Error: item {n} is empty."));
            }
            let (text, cut) = take_chars(text, MAX_TODO_TEXT_CHARS);
            if cut {
                return HostResult::error(format!("Error: item {n} is longer than {MAX_TODO_TEXT_CHARS} characters."));
            }
            total = total.saturating_add(text.chars().count());
            if total > MAX_TODO_TOTAL_CHARS {
                return HostResult::error(format!(
                    "Error: the checklist is longer than {MAX_TODO_TOTAL_CHARS} characters in all; shorten it."
                ));
            }
            clean.push(json!({"text": text, "done": item.done}));
        }
        let done = args.items.iter().filter(|item| item.done).count();
        let total_items = args.items.len();
        let stored = json!({"items": clean});
        if let Err(e) = ctx.store.set_agent_data(&caller.agent, "todo", &stored).await {
            tracing::warn!(agent = %caller.agent, error = %e, "could not store a todo list");
            return HostResult::error("Error: the checklist could not be saved; try again later.");
        }
        if total_items == 0 {
            return HostResult::ok("Checklist cleared.");
        }
        let mut out = format!("Checklist saved ({done} of {total_items} done):");
        for (i, item) in args.items.iter().enumerate() {
            out.push_str(&format!("\n{} {}. {}", if item.done { "[x]" } else { "[ ]" }, i + 1, item.text.trim()));
        }
        HostResult::ok(out)
    }
}

/// The fields of `finish`: the status block, and how the task ends when not with its work.
fn finish_schema() -> Value {
    let mut schema = status_schema();
    if let Some(fields) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        fields.insert(
            "outcome".into(),
            json!({
                "type": "string",
                "enum": ["done", "already_satisfied", "blocked"],
                "description": "Leave it out when you did the work. `already_satisfied`: main does already what the \
                                task asks and you changed nothing. `blocked`: it cannot be done as it is written"
            }),
        );
        fields.insert(
            "reason".into(),
            json!({
                "type": "string",
                "description": "For those two: what you found, with the files or commands that show it"
            }),
        );
    }
    schema
}

/// `finish`: ends the task. A build task's work is committed and pushed on `task/<id>` and
/// enters the merge gate; a research task is done with its notes, and the documents it wrote go
/// to main (see [`landing`]). A task main satisfies already, or that cannot be done, ends as
/// [`closing`] says.
pub struct FinishTool {
    link: Arc<dyn WorkerLink>,
}

impl FinishTool {
    #[must_use]
    pub fn new(link: Arc<dyn WorkerLink>) -> Self {
        Self { link }
    }
}

/// The commit and push of what the agent's checkout of `task` holds. It is the agent's call too:
/// it runs in the agent's sandbox, or not at all.
fn commit_exec(caller: &Caller, exec_id: &str, task: &TaskRow, worker: &str, summary: &str) -> NewExec {
    let id = &task.id;
    let message =
        if summary.is_empty() { format!("{id}: {}", task.title) } else { format!("{id}: {}\n\n{summary}", task.title) };
    let input = repo::commit_input(&task_dir(&caller.agent, id), &repo::task_branch(task), &message, &caller.agent);
    repo::repo_exec(format!("{exec_id}.commit"), worker, input, COMMIT_TIMEOUT_SECS, &caller.agent)
}

/// An agent's work as it was committed and pushed.
pub(crate) struct Committed {
    pub(crate) sha: String,
    pub(crate) worker: String,
    /// What the agent is told with whatever comes of it: the files it has and the commit has not.
    pub(crate) note: String,
}

/// Commits and pushes the agent's work as it is now, without ending its task.
///
/// # Errors
/// What the agent is told: what stands in the way of a commit, or what was left out of it.
pub(crate) async fn commit_work(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    caller: &Caller,
    exec_id: &str,
    task: &TaskRow,
    summary: &str,
) -> Result<Committed, String> {
    let place = agent_place(ctx, caller).await.map_err(|e| e.to_string())?;
    let exec = commit_exec(caller, exec_id, task, &place.worker, summary);
    let out = link
        .run(exec, place.sandbox, &CancellationToken::new())
        .await
        .map_err(|e| format!("the commit got no result: {e}"))?;
    if out.is_error {
        return Err(format!("your work could not be committed:\n{}", out.content));
    }
    let answer: Value = serde_json::from_str(&out.content).unwrap_or(Value::Null);
    let note = too_big::told(ctx, caller, &task.id, &answer).await.map_err(|e| e.to_string())??;
    match text(&answer, "commit") {
        sha if full_sha(sha) => Ok(Committed { sha: sha.to_owned(), worker: place.worker, note }),
        _ => Err("the commit named no commit".to_owned()),
    }
}

/// Runs `command` in the agent's checkout, to lay something there beside its work.
///
/// # Errors
/// Why it could not.
pub(crate) async fn lay_beside(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    caller: &Caller,
    exec_id: &str,
    (task, command): (&TaskRow, &str),
) -> Result<(), String> {
    let place = agent_place(ctx, caller).await.map_err(|e| e.to_string())?;
    let (input, timeout) = repo::shell_input(command, LAY_SECS);
    let exec = NewExec {
        id: Some(format!("{exec_id}.lay")),
        worker_id: place.worker,
        tool: "shell".into(),
        input,
        cwd: Some(task_dir(&caller.agent, &task.id)),
        timeout_secs: u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX),
        requested_by: caller.agent.clone(),
    };
    let out = link.run(exec, place.sandbox, &CancellationToken::new()).await.map_err(|e| e.to_string())?;
    let failed = out.is_error || out.metadata.get("exit_code").and_then(Value::as_i64).is_some_and(|code| code != 0);
    if failed { Err(repo::first_line(&out.content)) } else { Ok(()) }
}

/// The answer that ends the session.
fn finished(content: impl Into<String>) -> HostResult {
    HostResult::ending(content)
}

#[async_trait]
impl ControllerTool for FinishTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "finish".into(),
            description: "End your task, only once its done-test passes in your workspace: your work is then \
                          committed and sent to be merged. When there is nothing to do or it cannot be done, say so \
                          in `outcome`."
                .into(),
            parameters: finish_schema(),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        let mut note = String::new();
        match Box::pin(self.finish(ctx, caller, exec_id, args, &mut note)).await {
            Ok(mut r) => {
                r.content.push_str(&note);
                r
            }
            Err(FinishError::NotYours(task)) => {
                tracing::info!(agent = %caller.agent, %task, "finish ended the session of a task that moved on");
                moved_on(ctx, &task).await
            }
            Err(e) => {
                tracing::warn!(agent = %caller.agent, error = %e, "finish failed");
                HostResult::error(format!("Error: the task could not be finished: {e}. Try `finish` again."))
            }
        }
    }
}

/// What stops `finish` that the model cannot fix.
#[derive(Debug, thiserror::Error)]
enum FinishError {
    #[error(transparent)]
    Store(#[from] andaime_store::StoreError),
    /// The task was taken off the agent: calling again cannot help.
    #[error("task {0} is not running under you")]
    NotYours(String),
    #[error("{0}")]
    State(String),
}

fn not_yours(task: &str) -> FinishError {
    FinishError::NotYours(task.to_owned())
}

/// The open helper children as `T-005 (running), T-006 (gate)`.
fn open_children_list(open: &[(String, TaskState)]) -> String {
    open.iter().map(|(id, state)| format!("{id} ({state})")).collect::<Vec<_>>().join(", ")
}

/// What `finish` answers while helper children are open: an error the session continues after.
fn finish_barrier_error(task_id: &str, list: &str) -> HostResult {
    HostResult::error(format!(
        "Error: you cannot finish {task_id} while its helper tasks are open: {list}. Keep working on your own \
         task; `finish` works once every helper has merged, and the machine tells you when one finishes."
    ))
}

async fn record_barrier_refusal(ctx: &RunCtx, task_id: &str, list: &str) {
    let event = NewEvent {
        level: Level::Info,
        kind: "task",
        subject: task_id.to_owned(),
        title: format!("{task_id} finish refused: helper tasks are open"),
        detail: list.to_owned(),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(task = %task_id, error = %e, "could not record a finish barrier refusal");
    }
}

impl FinishTool {
    /// `note`: what is added to the answer, whichever it is.
    async fn finish(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        args: &Value,
        note: &mut String,
    ) -> Result<HostResult, FinishError> {
        let Some(task_id) = caller.task.as_deref() else {
            return Err(FinishError::State("you have no task".into()));
        };
        let Some(task) = ctx.store.task(task_id).await? else { return Err(not_yours(task_id)) };
        // A repeat after a restart: the first call got this far already.
        if matches!(task.state, TaskState::Gate | TaskState::Merged) && task.owner.as_deref() == Some(&caller.agent) {
            return Ok(finished("Finished: the task is already in the merge gate."));
        }
        if task.owner.as_deref() != Some(&caller.agent) || task.state != TaskState::Running {
            return Err(not_yours(task_id));
        }
        // The parent finish barrier, before any status write or commit exec: no finish while a
        // helper child is open. The store re-checks in the finish transaction.
        let open_children: Vec<TaskRow> =
            ctx.store.children(ctx.run_id, task_id).await?.into_iter().filter(|c| c.state.is_open()).collect();
        if !open_children.is_empty() {
            let list = open_children.iter().map(|c| format!("{} ({})", c.id, c.state)).collect::<Vec<_>>().join(", ");
            record_barrier_refusal(ctx, task_id, &list).await;
            return Ok(finish_barrier_error(task_id, &list));
        }
        let end = match End::of(args) {
            Ok(end) => end,
            Err(problem) => return Ok(HostResult::error(format!("Error: {problem}."))),
        };
        let status = status_of(args);
        let mut data = task.data.clone();
        data.tests = parse_counts(text(&status, "tests")).or(data.tests);
        data.result = Some(status.clone());
        ctx.store.set_agent_data(&caller.agent, "status", &status).await?;

        if task.aside() {
            return self.finish_test(ctx, caller, exec_id, TaskRow { data, ..task }, end).await;
        }
        let research = task.kind == "research";
        if task.plans()
            && let End::Blocked(reason) = &end
            && let HandIn::Ended(text) = wave::blocked(ctx, caller, &task, reason).await?
        {
            return Ok(finished(text));
        }
        match end {
            End::Blocked(reason) => {
                if let Some(told) = self.owner_changed(ctx, caller, exec_id, &task).await {
                    return Ok(told);
                }
                let claim = Box::pin(claim::answer(ctx, &self.link, (caller, exec_id), &task, &reason)).await?;
                if let Some(told) = claim {
                    return Ok(HostResult::ok(told));
                }
                let ask = "Repair, split or retire it";
                return self.hand_back(ctx, caller, exec_id, &task, &data, ("blocked", &reason, ask)).await;
            }
            End::Satisfied(reason) if !research => {
                return self.satisfied(ctx, caller, exec_id, &task, data, &reason).await;
            }
            End::Done | End::Satisfied(_) => {}
        }

        // Research that declares no file leaves notes only: there is nothing to commit.
        if research && data.files.is_empty() {
            let refused = close(ctx, caller, task_id, &data).await?;
            return Ok(refused.unwrap_or_else(|| finished("Finished: your notes are in the shared memory.")));
        }

        let place = agent_place(ctx, caller).await?;
        let worker = place.worker.clone();
        let branch = if data.branch.is_empty() { format!("task/{task_id}") } else { data.branch.clone() };
        let exec = commit_exec(caller, exec_id, &task, &worker, text(&status, "summary"));
        let out = match self.link.run(exec, place.sandbox.clone(), &CancellationToken::new()).await {
            Ok(out) => out,
            Err(e) => return Err(FinishError::State(format!("the commit got no result: {e}"))),
        };
        if out.is_error {
            // Conflict markers and the like: the model can fix those.
            return Ok(HostResult::error(format!(
                "Error: your work could not be committed, so the task is not finished:\n{}\nFix this, then call \
                 `finish` again.",
                out.content
            )));
        }
        let commit: Value = serde_json::from_str(&out.content).unwrap_or(Value::Null);
        let sha = commit.get("commit").and_then(Value::as_str).unwrap_or_default().to_owned();
        // The worker's commit reports what really changed on the branch (including files written
        // through the shell or left untracked). Re-read the task row: a lease narrowed or
        // released while the commit ran is the effective lease. A serial task may not commit
        // outside its write intent (`files` plus `exclusive` paths); an optimistic task warns
        // and leaves overlap to the merge gate.
        let current = ctx.store.task(task_id).await?.ok_or_else(|| not_yours(task_id))?;
        if current.owner.as_deref() != Some(&caller.agent) || current.state != TaskState::Running {
            return Err(not_yours(task_id));
        }
        match too_big::told(ctx, caller, task_id, &commit).await? {
            Ok(left_out) => *note = left_out,
            Err(news) => return Ok(HostResult::error(format!("Error: the task is not finished: {news}"))),
        }
        let lease = Lease::of_data(&current.data, &current.kind, ctx.settings.lease_policy);
        let reported: Vec<String> = commit
            .get("files")
            .and_then(Value::as_array)
            .map(|files| files.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        // A compromised or buggy worker could omit changed files to slip past the serial lease
        // check; when the controller's repository holds the pushed commit, its own diff is the
        // authoritative list. Fakes without the commit fall back to the worker's answer.
        let changed = changed_files(ctx, &sha, reported).await;
        let declared = |file: &str| Lease::declares_file(&current.data, &current.kind, ctx.settings.lease_policy, file);
        let outside: Vec<&str> = changed.iter().map(String::as_str).filter(|file| !declared(file)).collect();
        if lease.mode == LeaseMode::Serial && !outside.is_empty() {
            return Ok(HostResult::error(format!(
                "Error: the commit changes files outside this task's file lease ({lease}): {files}. The task is \
                 not finished; revert or move those changes, then call `finish` again.",
                lease = lease_scope_text(&current.data),
                files = outside.join(", "),
            )));
        }
        if let Some(why) = super::reads::more_than_answers(&ctx.settings, &changed) {
            return Ok(HostResult::error(format!("Error: the task is not finished: {why}, then call `finish` again.")));
        }
        let (project, kept) = (&ctx.settings.project, &ctx.settings.gate.owned);
        if let Some(why) = crate::brief::keeps_out(&ctx.store, project, kept, &changed).await? {
            return Ok(HostResult::error(format!("Error: the task is not finished: {why}. Then call `finish` again.")));
        }
        if let Some(why) = owners_page(ctx, &sha, &changed).await {
            return Ok(HostResult::error(format!(
                "Error: the task is not finished: {why}. Write it with the project's own command, in the form that \
                 `read_skill` tells under the name `results`, or give the file another name if it is something else. \
                 Then call `finish` again."
            )));
        }
        if let Some(refused) = closing::emptied(ctx, task_id, &sha).await? {
            return Ok(refused);
        }
        if let Some(refused) = closing::heap(ctx, task_id, &sha, &changed).await? {
            return Ok(refused);
        }
        if let Some(refused) = super::shape::stopped(ctx, task_id, &sha, lease.mode != LeaseMode::Serial).await? {
            return Ok(refused);
        }
        let mut aside = String::new();
        let left_out: Vec<&str> = commit
            .get("left_out")
            .and_then(Value::as_array)
            .map(|files| files.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !left_out.is_empty() {
            aside = format!(
                " Note: a program crashed here and left a dump of its memory, which is not committed: {}.",
                left_out.join(", ")
            );
        }
        if lease.mode == LeaseMode::Optimistic && !outside.is_empty() {
            let event = NewEvent {
                level: Level::Info,
                kind: "lease",
                subject: task_id.to_owned(),
                title: format!("{task_id} changed files outside its declared writes"),
                detail: format!("{}; the merge gate will resolve overlaps with other work.", outside.join(", ")),
                link: "tasks",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(task = %task_id, error = %e, "could not record a task's undeclared files");
            }
            let _ = write!(
                aside,
                " Note: changed files outside its declared writes ({}); the merge gate will resolve overlaps with \
                 other work.",
                outside.join(", ")
            );
        }
        if task.plans()
            && let Err(why) = Box::pin(wave::check(&self.link, ctx, (caller, exec_id), &task, (&sha, &worker))).await?
        {
            return Ok(HostResult::error(format!("Error: the task is not finished: {why}")));
        }
        if research && changed.is_empty() {
            let refused = close(ctx, caller, task_id, &data).await?;
            return Ok(refused.unwrap_or_else(|| {
                finished("Finished: your notes are in the shared memory; you wrote no file to put on main.")
            }));
        }
        if research && outside.is_empty() && landing::documents_only(&changed) {
            match self.inspect(ctx, caller, exec_id, &task, &place, &sha).await? {
                landing::Finding::Plain => {
                    // They land without the gate, but not without its quick checks: what these
                    // find would come back much later, from a check of many tasks' files.
                    let commit = [sha.as_str(), &worker, &branch];
                    if let Err(failed) = self.quick_checks(ctx, caller, task_id, exec_id, &mut data, commit).await {
                        return Ok(failed);
                    }
                    let mut result = status.clone();
                    if let Some(fields) = result.as_object_mut() {
                        fields.insert(landing::COMMIT.into(), json!(sha));
                    }
                    match ctx.store.hold_research(ctx.run_id, task_id, &caller.agent, &result, &changed).await? {
                        FinishOutcome::Done(_) => {}
                        refused => return refusal(ctx, task_id, refused).await,
                    }
                    ctx.emit(RunEvent::Task { id: task_id.to_owned() });
                    return Ok(finished(format!(
                        "Finished: your notes are in the shared memory, and the {} file(s) you wrote go to main soon.",
                        changed.len()
                    )));
                }
                landing::Finding::Secret(place) => {
                    return Ok(HostResult::error(format!(
                        "Error: {place} looks like it holds a key, token or password, so the task is not finished. \
                         Take it out (write `<token>` in its place), then call `finish` again."
                    )));
                }
                landing::Finding::Unfit(why) => {
                    tracing::info!(task = %task_id, %why, "research files go through the merge gate");
                }
            }
        }
        if let Some(refused) = closing::unseen(ctx, caller, self.link.worker_caps(&worker).as_ref(), &changed).await? {
            return Ok(refused);
        }
        data.actual_files = changed;
        // A branch with nothing of its own is refused, for the model to say what it means by it,
        // without opening a gate entry: whether main moved since the branch was cut makes no
        // difference. A branch main took in already is finalized books-only as merged.
        let project = &ctx.settings.project;
        let branch_head = ctx.repos.rev(project, &branch).await.ok().flatten();
        let main_head = ctx.repos.rev(project, MAIN).await.ok().flatten();
        if let (Some(head), Some(main)) = (branch_head.as_deref(), main_head.as_deref())
            && full_sha(head)
            && full_sha(main)
            && ctx.repos.has_commit(project, head).await.unwrap_or(false)
        {
            let short: String = head.chars().take(10).collect();
            if ctx.repos.is_ancestor(project, head, main).await.unwrap_or(false) {
                if !landed(ctx, head, main).await.unwrap_or(false) {
                    return Ok(empty_branch(&branch, &short));
                }
                if let Some(refused) = close(ctx, caller, task_id, &data).await? {
                    return Ok(refused);
                }
                if let Err(e) = ctx.repos.delete_branch(project, &branch).await {
                    tracing::warn!(branch = %branch, error = %e, "could not delete an already-merged task branch");
                }
                let event = NewEvent {
                    level: Level::Info,
                    kind: "gate",
                    subject: task_id.to_owned(),
                    title: format!("{task_id} already merged: branch head {short} is in main"),
                    detail: format!(
                        "The task branch {branch} is already contained in main; no gate attempt was needed."
                    ),
                    link: "tasks",
                };
                if let Err(e) = ctx.store.add_event(event).await {
                    tracing::warn!(task = %task_id, error = %e, "could not record the already-merged event");
                }
                return Ok(finished(format!("Finished: {task_id} is already merged in main ({short}).")));
            }
        }
        let sha = match self.on_new_main(ctx, caller, exec_id, &task, &place, &sha).await? {
            Ok(sha) => sha,
            Err(refused) => return Ok(refused),
        };
        // The machine tries what the work is for before anything else is spent on it.
        match at_finish(ctx, &self.link, (caller, exec_id), &task, (&sha, &worker)).await? {
            Tried::Further => {}
            Tried::NoFurther(told) => return Ok(HostResult::error(told)),
            Tried::GivenUp(why) => {
                return self.hand_back(ctx, caller, exec_id, &task, &data, ("no_further", &why, "")).await;
            }
        }
        let cache_writes =
            match self.quick_checks(ctx, caller, task_id, exec_id, &mut data, [&sha, &worker, &branch]).await {
                Ok(writes) => writes,
                Err(failed) => return Ok(failed),
            };
        // The task may have moved on while the commit ran: it enters the gate only if it is
        // still this agent's, in the same transaction that checks.
        match ctx
            .store
            .finish_task(ctx.run_id, task_id, &caller.agent, &data, FinishTo::Gate, ctx.settings.lease_policy)
            .await
        {
            Ok(FinishOutcome::Done(_)) => {}
            // Defensive: the pre-check ran before the commit. Nothing enters the gate; the
            // pushed commit is harmless and idempotent on the next `finish`.
            Ok(refused) => return refusal(ctx, task_id, refused).await,
            Err(StoreError::LeaseOutside { files }) => return Ok(outside_lease(&files)),
            Err(e) => return Err(FinishError::Store(e)),
        }
        for entry in &cache_writes {
            if let Err(e) = ctx.store.gate_cache_put(entry).await {
                tracing::warn!(task = %task_id, slot = %entry.slot, error = %e, "could not store a preflight cache entry");
            } else {
                tracing::debug!(task = %task_id, slot = %entry.slot, "gate cache put");
            }
        }
        ctx.emit(RunEvent::Task { id: task_id.to_owned() });
        ctx.emit(RunEvent::Gate);
        let short: String = sha.chars().take(10).collect();
        Ok(finished(format!("Finished: your work is committed ({short}) and waits in the merge gate.{aside}")))
    }

    /// Ends a task that writes the test of an outcome, or the list of them: that is kept in the
    /// store, and nothing of it reaches the gate or main.
    async fn finish_test(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: TaskRow,
        end: End,
    ) -> Result<HostResult, FinishError> {
        let blocked = match &end {
            End::Blocked(reason) => Some(reason.as_str()),
            End::Done | End::Satisfied(_) => None,
        };
        let text = match write::hand_in(&self.link, ctx, (caller, exec_id), &task, blocked).await? {
            HandIn::Refused(why) => {
                return Ok(HostResult::error(format!("Error: the task is not finished: {why}")));
            }
            HandIn::Ended(text) => return Ok(finished(text)),
            HandIn::Kept(text) => text,
        };
        if let Some(refused) = close(ctx, caller, &task.id, &task.data).await? {
            return Ok(refused);
        }
        // No builder is to find it there.
        if let Err(error) = ctx.repos.delete_branch(&ctx.settings.project, &repo::task_branch(&task)).await {
            tracing::warn!(task = %task.id, %error, "could not delete the branch of a test or a list");
        }
        Ok(finished(text))
    }

    /// Runs the checks the project wants at `finish` ([`preflight`], opt-in) on a commit, given as
    /// its id, its worker and its branch. What they found goes into `data`. Infrastructure
    /// problems count as nothing found: the merge gate looks again. The cache entries are for
    /// the caller to store once the task enters the gate.
    ///
    /// # Errors
    /// The answer to the model when a check really failed: the task stays its own.
    async fn quick_checks(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        task_id: &str,
        exec_id: &str,
        data: &mut TaskData,
        [sha, worker, branch]: [&str; 3],
    ) -> Result<Vec<CheckCacheEntry>, HostResult> {
        let gate = &ctx.settings.gate;
        let done_test_opted = preflight::runs_done_test(&ctx.settings, &data.done_test);
        let some = !gate.at_finish.is_empty() || ctx.settings.checks.iter().any(|c| c.pre_gate) || done_test_opted;
        if !gate.pre_gate || !some {
            return Ok(Vec::new());
        }
        let outcome = preflight::run(ctx, &self.link, caller, task_id, exec_id, data, sha, worker, branch).await;
        let cached = outcome.preflight().checks.iter().filter(|c| c.cached).count();
        tracing::info!(
            task = %task_id, state = outcome.state(), checks = outcome.preflight().checks.len(), cached,
            budget_ms = gate.pre_gate_timeout_secs.saturating_mul(1000), "finish preflight"
        );
        let (preflight, writes, tests) = match outcome {
            preflight::Outcome::Passed { preflight, writes, tests } => (preflight, writes, tests),
            preflight::Outcome::Unknown { preflight, tests } => (preflight, Vec::new(), tests),
            preflight::Outcome::Failed { preflight, error } => {
                if let Err(e) = ctx.store.record_preflight(task_id, &caller.agent, &preflight).await {
                    tracing::warn!(task = %task_id, error = %e, "could not record a failed preflight");
                }
                ctx.emit(RunEvent::Task { id: task_id.to_owned() });
                return Err(HostResult::error(error));
            }
        };
        data.tests = tests.or(data.tests);
        data.preflight = Some(preflight);
        Ok(writes)
    }

    /// Looks through the documents a research task wrote, before they may go to main without the
    /// gate.
    async fn inspect(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        task: &TaskRow,
        place: &closing::AgentPlace,
        sha: &str,
    ) -> Result<landing::Finding, FinishError> {
        let project = &ctx.settings.project;
        let unread = |e: crate::git::GitError| FinishError::State(format!("the repository could not be read: {e}"));
        let base = match ctx.repos.rev(project, MAIN).await.map_err(unread)? {
            Some(main) if full_sha(sha) && ctx.repos.has_commit(project, sha).await.map_err(unread)? => {
                ctx.repos.merge_base(project, &main, sha).await.map_err(unread)?
            }
            _ => None,
        };
        let Some(base) = base else {
            return Ok(landing::Finding::Unfit("the controller's repository does not have the commit".into()));
        };
        let input = repo::diff_input(&task_dir(&caller.agent, &task.id), &base, sha, landing::MAX_PATCH_BYTES);
        let exec = repo::repo_exec(format!("{exec_id}.diff"), &place.worker, input, COMMIT_TIMEOUT_SECS, &caller.agent);
        let answer = self.ask(exec, place, "the look at your files").await?;
        Ok(landing::inspect(&answer))
    }
}

/// `spawn_helper`: delegate one independent research slice to another agent as a child task.
pub struct SpawnHelper;

/// The arguments of `spawn_helper`. `deny_unknown_fields` makes deps, replaces, cluster and
/// priority parse errors, so those rules are visible to the model.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnHelperArgs {
    title: String,
    description: String,
    kind: String,
    #[serde(default)]
    done_test: String,
    #[serde(default)]
    files: Vec<String>,
}

/// What `spawn_helper` answers when it adds (or already added) a helper.
fn spawned_text(id: &str, title: &str) -> String {
    format!(
        "Helper {id} started: \"{title}\". It runs as an ordinary research task in your cluster. Keep working; the \
         machine messages you when it finishes, and `finish` waits until every helper has merged."
    )
}

/// The parent's priority, never higher for a helper: `path` -> `path`, `improve` -> `improve`,
/// anything else -> `normal`.
fn helper_priority(parent: &str) -> &'static str {
    match parent {
        "path" => "path",
        "improve" => "improve",
        _ => "normal",
    }
}

/// The answer to a `spawn_helper` call repeated after a restart, from its marker (the JSON id
/// list it wrote) and the call's title. A marker in another shape holds the answer itself.
fn helper_replayed(marker: &str, args: Option<&SpawnHelperArgs>) -> HostResult {
    match serde_json::from_str::<Vec<String>>(marker) {
        Ok(ids) => match ids.into_iter().next().filter(|id| !id.is_empty()) {
            Some(id) => {
                let title = args.map(|a| a.title.trim()).unwrap_or_default();
                HostResult::ok(spawned_text(&id, title))
            }
            None => HostResult::error("Error: the helper marker is empty; nothing was added."),
        },
        Err(_) if !marker.trim().is_empty() => HostResult::ok(marker.to_owned()),
        Err(_) => HostResult::error("Error: the helper marker is empty; nothing was added."),
    }
}

#[async_trait]
impl ControllerTool for SpawnHelper {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn_helper".into(),
            description: "Give another agent a question to research while you go on; its answer comes as a message. \
                          You cannot finish before it does, so ask only what you need and cannot find out within \
                          your task."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "At most 120 characters"},
                    "description": {"type": "string", "description": "Exactly what to find out and report"},
                    "kind": {"type": "string", "enum": ["research"]},
                    "files": {"type": "array", "items": {"type": "string"}, "description": "Globs it may write, none of yours"}
                },
                "required": ["title", "description", "kind"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        if !ctx.settings.helpers.enabled {
            return HostResult::error("Error: helper tasks are off for this run (project.helper_tasks = false).");
        }
        let Some(task_id) = caller.task.as_deref() else {
            return HostResult::error("Error: you have no task to delegate from.");
        };
        if !matches!(caller.role, andaime_agent::Role::Builder | andaime_agent::Role::Researcher) {
            return HostResult::error("Error: only builder and researcher agents can spawn helpers.");
        }
        let marker = format!("exec:{exec_id}");
        let parsed: Result<SpawnHelperArgs, _> = serde_json::from_value(args.clone());
        match ctx.store.meta(&marker).await {
            Ok(Some(done)) => return helper_replayed(&done, parsed.as_ref().ok()),
            Ok(None) => {}
            Err(e) => return store_failed(&e),
        }
        let parsed = match parsed {
            Ok(a) => a,
            Err(e) => return HostResult::error(format!("Error: the arguments do not fit spawn_helper: {e}")),
        };
        let parent = match ctx.store.task(task_id).await {
            Ok(Some(t)) if t.run_id == ctx.run_id => t,
            Ok(_) => {
                return HostResult::error(format!(
                    "Error: task {task_id} is not running under you; helpers can only be added while you work on it."
                ));
            }
            Err(e) => return store_failed(&e),
        };
        if parent.state != TaskState::Running || parent.owner.as_deref() != Some(caller.agent.as_str()) {
            return HostResult::error(format!(
                "Error: task {task_id} is not running under you; helpers can only be added while you work on it."
            ));
        }
        let mut problems = Vec::new();
        let arg = TaskArg {
            key: String::new(),
            title: parsed.title.clone(),
            description: parsed.description.clone(),
            kind: parsed.kind.clone(),
            cluster: parent.cluster.clone(),
            priority: None,
            deps: Vec::new(),
            contract: String::new(),
            done_test: parsed.done_test.clone(),
            files: parsed.files.clone(),
            reads: Vec::new(),
            exclusive: Vec::new(),
            lease_mode: None,
        };
        arg.check_fields("helper", &mut problems);
        if parsed.description.trim().is_empty() {
            problems
                .push("helper: `description` is empty; say concretely what to find out and what to report".to_owned());
        }
        if parsed.kind != "research" {
            problems.push("helper: `kind` must be `research`: only research helpers can be delegated now".to_owned());
        }
        if !parsed.done_test.trim().is_empty() {
            problems.push(
                "helper: a helper does not take a `done_test`; leave it empty (research helpers only leave notes)"
                    .to_owned(),
            );
        }
        let title = parsed.title.trim().to_owned();
        let existing = match ctx.store.tasks(ctx.run_id).await {
            Ok(t) => t,
            Err(e) => return store_failed(&e),
        };
        let norm = normalize_title(&title);
        if !norm.is_empty()
            && let Some(dup) = existing.iter().find(|t| {
                t.state != TaskState::Replaced && t.cluster == parent.cluster && normalize_title(&t.title) == norm
            })
        {
            problems.push(format!(
                "helper: title duplicates existing {} in cluster `{}`; skip it or use a distinct title",
                dup.id, parent.cluster
            ));
        }
        if !problems.is_empty() {
            return HostResult::error(format!(
                "Error: nothing was added. Fix these and call `spawn_helper` again:\n- {}",
                problems.join("\n- ")
            ));
        }
        let new_task = NewTask {
            key: String::new(),
            cluster: parent.cluster.clone(),
            title: title.clone(),
            kind: "research".into(),
            priority: helper_priority(&parent.priority).into(),
            deps: Vec::new(),
            data: TaskData {
                description: parsed.description,
                done_test: String::new(),
                files: parsed.files,
                lease_mode: LeaseMode::Serial,
                created_by: caller.agent.clone(),
                parent: Some(task_id.to_owned()),
                spawn_depth: parent.data.spawn_depth.saturating_add(1),
                ..TaskData::default()
            },
        };
        match ctx
            .store
            .add_helper_task(ctx.run_id, task_id, &caller.agent, new_task, ctx.settings.helpers, &marker)
            .await
        {
            Ok(Ok(id)) => {
                tracing::info!(
                    agent = %caller.agent,
                    parent = %task_id,
                    helper = %id,
                    cluster = %parent.cluster,
                    "helper task added"
                );
                let event = NewEvent {
                    level: Level::Info,
                    kind: "task",
                    subject: task_id.to_owned(),
                    title: format!("{task_id} delegated helper {id}"),
                    detail: title.clone(),
                    link: "tasks",
                };
                if let Err(e) = ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording a helper spawn failed");
                }
                ctx.emit(RunEvent::Task { id: id.clone() });
                ctx.emit(RunEvent::Plan);
                HostResult::ok(spawned_text(&id, &title))
            }
            Ok(Err(problem)) => {
                let event = NewEvent {
                    level: Level::Info,
                    kind: "task",
                    subject: task_id.to_owned(),
                    title: format!("{task_id} helper refused"),
                    detail: problem.to_string(),
                    link: "tasks",
                };
                if let Err(e) = ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording a helper refusal failed");
                }
                HostResult::error(format!(
                    "Error: the helper was not added: {problem}. Fix it and call `spawn_helper` again."
                ))
            }
            Err(e) => store_failed(&e),
        }
    }
}

/// Why the files that a commit `changed` for the owner's page cannot be read. Git that cannot say is
/// no reason to hold the task: the page tells it too.
async fn owners_page(ctx: &RunCtx, sha: &str, changed: &[String]) -> Option<String> {
    let project = &ctx.settings.project;
    if !full_sha(sha) || !matches!(ctx.repos.has_commit(project, sha).await, Ok(true)) {
        return None;
    }
    results::unreadable(&ctx.repos, project, sha, changed).await.unwrap_or_else(|e| {
        tracing::warn!(commit = %sha, error = %e, "could not read the files for the owner's page");
        None
    })
}

/// The files a commit changed and main does not have so already: the controller's own diff of the pushed commit
/// (base main to head) when it holds that commit, otherwise the worker's reported list (fake links and
/// repository-less fixtures).
async fn changed_files(ctx: &RunCtx, sha: &str, reported: Vec<String>) -> Vec<String> {
    if sha.is_empty() || !full_sha(sha) {
        return reported;
    }
    let project = &ctx.settings.project;
    match ctx.repos.has_commit(project, sha).await {
        Ok(true) => {}
        Ok(false) => return reported,
        Err(e) => {
            tracing::warn!(commit = %sha, error = %e, "could not check the commit in the repository; using the worker's file list");
            return reported;
        }
    }
    let main = match ctx.repos.rev(project, MAIN).await {
        Ok(Some(main)) => main,
        Ok(None) => return reported,
        Err(e) => {
            tracing::warn!(commit = %sha, error = %e, "could not read main; using the worker's file list");
            return reported;
        }
    };
    match ctx.repos.new_to(project, &main, sha).await {
        Ok(files) => files,
        Err(e) => {
            tracing::warn!(commit = %sha, error = %e, "could not diff the commit; using the worker's file list");
            reported
        }
    }
}

/// The effective scope named in the serial finish refusal: `files` (or `any file`) plus the
/// declared `exclusive` entries.
fn lease_scope_text(data: &TaskData) -> String {
    let files = if data.files.is_empty() { "any file".to_owned() } else { data.files.join(", ") };
    if data.exclusive.is_empty() { files } else { format!("{files}; exclusive [{}]", data.exclusive.join(", ")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::host::LinkError;
    use crate::run::plan::testkit::Kit;
    use andaime_agent::Role;
    use andaime_core::ToolOutput;
    use andaime_store::lease::LeasePolicy;
    use andaime_store::{HelperLimits, NewAgent, NewTask};
    use futures::stream::BoxStream;
    use std::sync::Mutex;

    /// A worker that reports the given committed files and changed files.
    struct CommitLink {
        files: Mutex<Vec<String>>,
        left_out: Mutex<Vec<String>>,
        too_big: Mutex<Value>,
        commit: String,
        execs: Mutex<Vec<NewExec>>,
    }

    impl CommitLink {
        fn new(files: &[&str]) -> Arc<Self> {
            Self::with_sha(files, "abc1234567890")
        }

        fn with_sha(files: &[&str], commit: &str) -> Arc<Self> {
            Arc::new(Self {
                files: Mutex::new(files.iter().map(|f| (*f).to_owned()).collect()),
                left_out: Mutex::default(),
                too_big: Mutex::new(json!([])),
                commit: commit.to_owned(),
                execs: Mutex::new(Vec::new()),
            })
        }

        fn set(&self, files: &[&str]) {
            *self.files.lock().unwrap() = files.iter().map(|f| (*f).to_owned()).collect();
        }

        fn execs(&self) -> Vec<NewExec> {
            self.execs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkerLink for CommitLink {
        fn online(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        async fn run(
            &self,
            exec: NewExec,
            _sandbox: Option<andaime_proto::Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            self.execs.lock().unwrap().push(exec);
            let files = self.files.lock().unwrap().clone();
            let left_out = self.left_out.lock().unwrap().clone();
            let too_big = self.too_big.lock().unwrap().clone();
            let done = json!({"commit": self.commit, "committed": true, "files": files, "left_out": left_out,
                              "too_big": too_big, "max_file_bytes": 20 << 20});
            Ok(ToolOutput::ok(done.to_string()))
        }

        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    async fn claimed_task(kit: &Kit, files: &[&str], exclusive: &[&str], mode: LeaseMode) -> String {
        let task = NewTask {
            key: "a".into(),
            cluster: "core".into(),
            title: "Build it".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                done_test: "pytest".into(),
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                exclusive: exclusive.iter().map(|f| (*f).to_owned()).collect(),
                lease_mode: mode,
                ..TaskData::default()
            },
        };
        let id = kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
        kit.ctx
            .store
            .upsert_agent(NewAgent {
                id: "builder-01".into(),
                run_id: kit.ctx.run_id,
                cluster: "core".into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
        kit.ctx.store.set_agent_work("builder-01", None, None).await.unwrap();
        kit.ctx.store.set_agent_activity("builder-01", andaime_store::AgentState::Idle, "").await.unwrap();
        let data = TaskData {
            branch: format!("task/{id}"),
            worker: Some("w-1".into()),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            exclusive: exclusive.iter().map(|f| (*f).to_owned()).collect(),
            lease_mode: mode,
            ..TaskData::default()
        };
        assert!(kit.ctx.store.dispatch_task(&id, "builder-01", "w-1", data).await.unwrap());
        id
    }

    fn builder_caller(task: &str) -> Caller {
        Caller { agent: "builder-01".into(), session: 1, role: andaime_agent::Role::Builder, task: Some(task.into()) }
    }

    fn finish_args() -> Value {
        json!({"summary": "done", "done": "it", "confidence": "high", "tests": "1 passed, 0 failed"})
    }

    #[tokio::test]
    async fn serial_finish_rejects_outside_files_and_allows_exclusive_paths() {
        let kit = Kit::new().await;
        let id = claimed_task(&kit, &["src/**"], &["migrations/**", "resource:db"], LeaseMode::Serial).await;
        let link = CommitLink::new(&["docs/outside.md"]);
        let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
        let r = tool.call(&kit.ctx, &builder_caller(&id), "c1", &finish_args()).await;
        assert!(r.is_error, "{}", r.content);
        assert!(r.content.contains("docs/outside.md") && r.content.contains("migrations/**"), "{}", r.content);
        let task = kit.ctx.store.task(&id).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Running);
        assert!(task.data.actual_files.is_empty());
        assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty());

        // A commit inside `files` and an `exclusive` path passes; a resource names no path.
        link.set(&["src/a.rs", "migrations/001.sql"]);
        let r = tool.call(&kit.ctx, &builder_caller(&id), "c2", &finish_args()).await;
        assert!(!r.is_error, "{}", r.content);
        let task = kit.ctx.store.task(&id).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Gate);
        assert_eq!(task.data.actual_files, ["src/a.rs", "migrations/001.sql"]);
        assert_eq!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().len(), 1);

        // A resource-only exclusive does not allow an unrelated path. The first task's gate
        // reservation would overlap this one's src/** lease, so finish it first.
        kit.ctx.store.set_task_state(&id, TaskState::Merged, None).await.unwrap();
        let id = claimed_task(&kit, &["src/**"], &["resource:db"], LeaseMode::Serial).await;
        let link = CommitLink::new(&["other/x.rs"]);
        let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
        let r = tool.call(&kit.ctx, &builder_caller(&id), "c3", &finish_args()).await;
        assert!(r.is_error && r.content.contains("other/x.rs"), "{}", r.content);
    }

    #[tokio::test]
    async fn serial_finish_cross_checks_a_worker_that_omits_changed_files() {
        let kit = Kit::new().await;
        let dir = tempfile::tempdir().unwrap();
        let (work, home) = (dir.path().join("work"), dir.path().join("home"));
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&work)
                .env("HOME", &home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .args(["-c", "init.defaultBranch=main"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "--quiet"]);
        std::fs::write(work.join("src/a.rs"), "x = 1\n").unwrap();
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "base"]);
        let bare = kit.ctx.repos.init("demo").await.unwrap();
        kit.ctx.repos.import("demo", &work).await.unwrap();
        git(&["checkout", "--quiet", "-b", "task/T-001"]);
        std::fs::create_dir_all(work.join("docs")).unwrap();
        std::fs::write(work.join("docs/outside.md"), "outside\n").unwrap();
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "outside"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&["push", "--quiet", bare.to_str().unwrap(), "HEAD:refs/heads/task/T-001"]);

        // The worker reports no changed files; the controller's own diff sees docs/outside.md.
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        let link = CommitLink::with_sha(&[], &head);
        let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
        let r = tool.call(&kit.ctx, &builder_caller(&id), "c1", &finish_args()).await;
        assert!(r.is_error && r.content.contains("docs/outside.md"), "{}", r.content);
        assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
        assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn finish_asks_once_about_more_new_files_than_anybody_writes() {
        let kit = Kit::new().await;
        let git = testgit::TestGit::new(&kit).await;
        let main = git.rev("main").unwrap();
        let id = claimed_task(&kit, &["src/**", "db_test_x/**"], &[], LeaseMode::Serial).await;
        let left: Vec<(String, &str)> = (0..1001).map(|n| (format!("db_test_x/data/{}/{n}", n % 7), "x\n")).collect();
        let mut files: Vec<(&str, &str)> = left.iter().map(|(path, text)| (path.as_str(), *text)).collect();
        files.push(("src/new.rs", "y\n"));
        let head = git.commit_all_on(&main, &format!("task/{id}"), &files);
        let tool = FinishTool::new(CommitLink::with_sha(&[], &head) as Arc<dyn WorkerLink>);
        let r = tool.call(&kit.ctx, &builder_caller(&id), "c1", &finish_args()).await;
        assert!(
            r.is_error && r.content.contains("1002 new files, most of them in db_test_x (1001), src"),
            "{}",
            r.content
        );
        assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
        let r = tool.call(&kit.ctx, &builder_caller(&id), "c2", &finish_args()).await;
        assert!(!r.is_error, "it is asked once: {}", r.content);
    }

    #[tokio::test]
    async fn finish_refuses_an_empty_branch_and_finalizes_an_already_merged_one() {
        let kit = Kit::new().await;
        let git = testgit::TestGit::new(&kit).await;
        let main = git.rev("main").unwrap();

        // An empty branch (at main) is refused for the model to fix: no gate entry, still running.
        let empty_id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        git.push(&main, &format!("task/{empty_id}"));
        let link = CommitLink::with_sha(&[], &main);
        let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
        let r = tool.call(&kit.ctx, &builder_caller(&empty_id), "c1", &finish_args()).await;
        assert!(r.is_error && r.content.contains("no changes were committed"), "{}", r.content);
        assert_eq!(kit.ctx.store.task(&empty_id).await.unwrap().unwrap().state, TaskState::Running);
        assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty());

        // Work main already contains is finalized books-only as merged; no gate entry is opened.
        let merged_id = claimed_task(&kit, &["lib/**"], &[], LeaseMode::Serial).await;
        // Main takes it in as a gate landing does, through a merge.
        let head = git.commit_on(&main, &format!("task/{merged_id}"), "lib/b.rs", "y = 2\n");
        let [_, _, advanced] = git.merge(&format!("task/{merged_id}"), "main", "gate/landing").unwrap();
        git.move_main(&advanced).await;
        let link = CommitLink::with_sha(&["lib/b.rs"], &head);
        let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
        let r = tool.call(&kit.ctx, &builder_caller(&merged_id), "c2", &finish_args()).await;
        assert!(!r.is_error && r.content.contains("already merged"), "{}", r.content);
        let task = kit.ctx.store.task(&merged_id).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Merged);
        assert!(kit.ctx.store.gate_rows(kit.ctx.run_id, 10).await.unwrap().is_empty(), "no gate row for a no-op");
        assert!(git.rev(&format!("task/{merged_id}")).is_none(), "the already-merged task branch is deleted");
        let events: Vec<_> = kit
            .ctx
            .store
            .recent_events(20)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.title.contains("already merged"))
            .collect();
        assert_eq!(events.len(), 1, "{events:?}");
    }

    #[tokio::test]
    async fn optimistic_finish_records_undeclared_files_which_are_no_fault() {
        let kit = Kit::new().await;
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Optimistic).await;
        let mut settings = (*kit.ctx.settings).clone();
        settings.lease_policy = LeasePolicy::Optimistic;
        let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        let link = CommitLink::new(&["docs/extra.md"]);
        *link.left_out.lock().unwrap() = vec!["core.17422".to_owned()];
        let tool = FinishTool::new(link as Arc<dyn WorkerLink>);
        let r = tool.call(&ctx, &builder_caller(&id), "c1", &finish_args()).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("docs/extra.md") && r.content.contains("outside"), "{}", r.content);
        assert!(r.content.contains("not committed: core.17422."), "{}", r.content);
        let task = ctx.store.task(&id).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Gate);
        assert_eq!(task.data.actual_files, ["docs/extra.md"]);
        let events: Vec<_> =
            ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == "lease").collect();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].level, Level::Info);
        assert!(events[0].title.contains("changed files outside its declared writes"), "{}", events[0].title);
        assert!(events[0].detail.contains("docs/extra.md"), "{}", events[0].detail);
    }

    #[tokio::test]
    async fn an_agent_is_stopped_once_for_files_too_large_and_reminded_of_them_after() {
        let kit = Kit::new().await;
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        let link = CommitLink::with_sha(&["src/a.rs"], &"a".repeat(40));
        let large = |names: &[&str]| {
            *link.too_big.lock().unwrap() =
                names.iter().map(|n| json!({"path": n, "bytes": 4_509_715_661_u64})).collect();
        };
        large(&[".bench/grype-db/6/vulnerability.db"]);
        let tool = FinishTool::new(link.clone() as Arc<dyn WorkerLink>);
        let (ctx, caller) = (&kit.ctx, builder_caller(&id));
        let r = tool.call(ctx, &caller, "c1", &finish_args()).await;
        assert!(r.is_error && !r.end, "{}", r.content);
        for said in
            ["not finished", ".bench/grype-db/6/vulnerability.db (4.2 GB)", "may have 20 MB", "SHA-256", "sample"]
        {
            assert!(r.content.contains(said), "{said}: {}", r.content);
        }
        assert!(!r.content.contains("branch is empty"), "{}", r.content);
        assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);

        // Told of one, it is not told of another. What tries the work before `finish` stops it as well.
        large(&[".bench/grype-db/6/vulnerability.db", "trivy.db"]);
        let task = ctx.store.task(&id).await.unwrap().unwrap();
        let why = commit_work(link.as_ref(), ctx, &caller, "c2", &task, "").await.err().unwrap();
        assert!(why.contains("trivy.db (4.2 GB)"), "{why}");
        let done = commit_work(link.as_ref(), ctx, &caller, "c3", &task, "").await.ok().unwrap();
        assert!(done.note.contains("trivy.db (4.2 GB)") && done.sha == link.commit, "{}", done.note);

        // From then on they are named with whatever else is said.
        link.set(&["src/a.rs", "docs/other.md"]);
        let r = tool.call(ctx, &caller, "c4", &finish_args()).await;
        assert!(r.is_error && r.content.contains("file lease") && r.content.contains("trivy.db"), "{}", r.content);
        link.set(&["src/a.rs"]);
        let r = tool.call(ctx, &caller, "c5", &finish_args()).await;
        assert!(!r.is_error && r.content.contains("merge gate.") && r.content.contains("trivy.db"), "{}", r.content);
        assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Gate);
    }

    #[test]
    fn test_counts_are_read_from_a_status_line() {
        assert_eq!(parse_counts("12 passed, 1 failed"), Some(TestCounts { passed: 12, failed: 1 }));
        assert_eq!(parse_counts("=== 3 passed in 0.2s ==="), Some(TestCounts { passed: 3, failed: 0 }));
        assert_eq!(parse_counts("all good"), None);
    }

    #[test]
    fn a_status_block_is_always_an_object() {
        assert_eq!(status_of(&json!({"summary": "x"})), json!({"summary": "x"}));
        assert!(status_of(&json!("text")).is_object());
    }

    fn with_helpers(ctx: &RunCtx) -> RunCtx {
        let mut settings = (*ctx.settings).clone();
        settings.helpers = HelperLimits { enabled: true, ..HelperLimits::default() };
        RunCtx { settings: Arc::new(settings), ..ctx.clone() }
    }

    async fn add_helper_agent(kit: &Kit) {
        kit.ctx
            .store
            .upsert_agent(NewAgent {
                id: "builder-02".into(),
                run_id: kit.ctx.run_id,
                cluster: "core".into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
    }

    fn helper_args(title: &str, files: &[&str]) -> Value {
        json!({
            "title": title,
            "description": "Find out what to report.",
            "kind": "research",
            "files": files,
        })
    }

    #[tokio::test]
    async fn spawn_helper_is_offered_to_worker_roles_only_when_enabled() {
        let kit = Kit::new().await;
        add_helper_agent(&kit).await;
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        let caller = builder_caller(&id);
        let args = helper_args("Check the API limits", &[]);

        // Off by default: the tool refuses.
        let r = SpawnHelper.call(&kit.ctx, &caller, "h0", &args).await;
        assert!(r.is_error && r.content.contains("helper tasks are off"), "{}", r.content);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);

        let ctx = with_helpers(&kit.ctx);
        let planner = Caller {
            agent: "master-plan".into(),
            session: 1,
            role: andaime_agent::Role::Planner,
            task: Some(id.clone()),
        };
        let r = SpawnHelper.call(&ctx, &planner, "h1", &args).await;
        assert!(r.is_error && r.content.contains("only builder and researcher"), "{}", r.content);
        let no_task = Caller { task: None, ..caller.clone() };
        let r = SpawnHelper.call(&ctx, &no_task, "h2", &args).await;
        assert!(r.is_error && r.content.contains("no task to delegate from"), "{}", r.content);
        let other = Caller { agent: "builder-02".into(), ..caller.clone() };
        let r = SpawnHelper.call(&ctx, &other, "h3", &args).await;
        assert!(r.is_error && r.content.contains("not running under you"), "{}", r.content);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn spawn_helper_adds_exactly_one_helper_and_replays_after_a_restart() {
        let kit = Kit::new().await;
        add_helper_agent(&kit).await;
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        let ctx = with_helpers(&kit.ctx);
        let caller = builder_caller(&id);
        let args = helper_args("Check the API limits", &[]);
        let mut events = ctx.events.subscribe();
        let r = SpawnHelper.call(&ctx, &caller, "builder-01.1.3.1", &args).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("Helper T-002 started"), "{}", r.content);
        let mut got = Vec::new();
        while let Ok(e) = events.try_recv() {
            got.push(e);
        }
        assert!(got.contains(&RunEvent::Task { id: "T-002".into() }), "{got:?}");
        assert!(got.contains(&RunEvent::Plan), "{got:?}");

        let tasks = ctx.store.tasks(ctx.run_id).await.unwrap();
        assert_eq!(tasks.len(), 2);
        let helper = &tasks[1];
        assert_eq!(helper.id, "T-002");
        assert_eq!(helper.state, TaskState::Ready);
        assert_eq!(helper.kind, "research");
        assert_eq!(helper.priority, tasks[0].priority);
        assert_eq!(helper.data.parent.as_deref(), Some(id.as_str()));
        assert_eq!(helper.data.spawn_depth, 1);
        assert_eq!(helper.data.created_by, "builder-01");
        assert!(helper.deps.is_empty());
        let recorded = ctx.store.recent_events(20).await.unwrap();
        assert!(
            recorded.iter().any(|e| e.subject == id && e.title == format!("{id} delegated helper T-002")),
            "{recorded:?}"
        );

        // A repeat after a restart answers the same and adds nothing.
        let again = SpawnHelper.call(&ctx, &caller, "builder-01.1.3.1", &args).await;
        assert_eq!(again, r);
        assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 2);

        // The store itself is replay-safe too (a crash between marker and reply).
        let direct = NewTask {
            key: String::new(),
            cluster: "core".into(),
            title: "Another".into(),
            kind: "research".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { description: "d".into(), created_by: "builder-01".into(), ..TaskData::default() },
        };
        let replay = kit
            .ctx
            .store
            .add_helper_task(kit.ctx.run_id, &id, "builder-01", direct, ctx.settings.helpers, "exec:builder-01.1.3.1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replay, "T-002");
        assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 2);

        // Fields the tool does not accept are parse errors.
        for (i, (field, value)) in
            [("deps", json!([])), ("replaces", json!("T-001")), ("cluster", json!("core")), ("priority", json!("path"))]
                .into_iter()
                .enumerate()
        {
            let mut bad = args.clone();
            bad[field] = value;
            let r = SpawnHelper.call(&ctx, &caller, &format!("extra{i}"), &bad).await;
            assert!(r.is_error && r.content.contains("do not fit spawn_helper"), "{field}: {}", r.content);
        }
        // A model-supplied done_test (host command) is refused, even for a research helper.
        let mut cmd = args.clone();
        cmd["done_test"] = json!("rm -rf /");
        let r = SpawnHelper.call(&ctx, &caller, "cmd", &cmd).await;
        assert!(r.is_error && r.content.contains("does not take a `done_test`"), "{}", r.content);
        assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn spawn_helper_refuses_overlap_caps_and_bad_text_with_actionable_errors() {
        let kit = Kit::new().await;
        add_helper_agent(&kit).await;
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        let ctx = with_helpers(&kit.ctx);
        let caller = builder_caller(&id);

        let overlap = SpawnHelper.call(&ctx, &caller, "o1", &helper_args("Overlap", &["src/a.py"])).await;
        assert!(
            overlap.is_error && overlap.content.contains("overlap") && overlap.content.contains("T-001"),
            "{}",
            overlap.content
        );
        let mut long = helper_args("Bad", &[]);
        long["title"] = json!("x".repeat(121));
        let mut invalid_glob = helper_args("Bad", &[]);
        invalid_glob["files"] = json!(["src/["]);
        let mut empty_title = helper_args("", &[]);
        empty_title["description"] = json!("Find it.");
        let mut empty_desc = helper_args("No desc", &[]);
        empty_desc["description"] = json!("   ");
        let mut build_kind = helper_args("Build", &[]);
        build_kind["kind"] = json!("build");
        let mut done_test = helper_args("Cmd", &[]);
        done_test["done_test"] = json!("touch /tmp/x");
        for (n, (args, want)) in [
            (long, "`title` has 121 characters"),
            (invalid_glob, "is not a valid glob"),
            (empty_title, "`title` is empty"),
            (empty_desc, "`description` is empty"),
            (build_kind, "only research helpers"),
            (done_test, "does not take a `done_test`"),
        ]
        .into_iter()
        .enumerate()
        {
            let r = SpawnHelper.call(&ctx, &caller, &format!("bad{n}"), &args).await;
            assert!(r.is_error && r.content.contains(want), "missing {want:?}: {}", r.content);
        }
        assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 1, "nothing added on refusals");

        // Open cap: two open helpers allowed by default, the third refused naming the key.
        let a = SpawnHelper.call(&ctx, &caller, "ok1", &helper_args("H1", &[])).await;
        assert!(!a.is_error, "{}", a.content);
        let b = SpawnHelper.call(&ctx, &caller, "ok2", &helper_args("H2", &[])).await;
        assert!(!b.is_error, "{}", b.content);
        let c = SpawnHelper.call(&ctx, &caller, "cap", &helper_args("H3", &[])).await;
        assert!(c.is_error && c.content.contains("max_open_children_per_task"), "{}", c.content);
        assert_eq!(ctx.store.tasks(ctx.run_id).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn finish_refuses_while_a_helper_is_open_and_accepts_after_it_merges() {
        let kit = Kit::new().await;
        add_helper_agent(&kit).await;
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        let ctx = with_helpers(&kit.ctx);
        let helper = NewTask {
            key: String::new(),
            cluster: "core".into(),
            title: "Helper".into(),
            kind: "research".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { description: "Find it".into(), created_by: "builder-01".into(), ..TaskData::default() },
        };
        let child = ctx
            .store
            .add_helper_task(ctx.run_id, &id, "builder-01", helper, ctx.settings.helpers, "exec:setup")
            .await
            .unwrap()
            .unwrap();
        let link = CommitLink::new(&[]);
        let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
        let caller = builder_caller(&id);
        let r = tool.call(&ctx, &caller, "c1", &finish_args()).await;
        assert!(r.is_error && !r.end, "{}", r.content);
        assert!(
            r.content.contains(&format!("{child} (ready)")) && r.content.contains("helper tasks are open"),
            "{}",
            r.content
        );
        assert!(link.execs().is_empty(), "no commit exec while the barrier holds");
        assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
        assert!(ctx.store.gate_rows(ctx.run_id, 10).await.unwrap().is_empty());
        assert!(
            ctx.store.recent_events(20).await.unwrap().iter().any(|e| e.title.contains("finish refused")),
            "barrier refusal recorded"
        );

        ctx.store.set_task_state(&child, TaskState::Merged, None).await.unwrap();
        let r = tool.call(&ctx, &caller, "c2", &finish_args()).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Gate);
        assert_eq!(link.execs().len(), 1);
        assert_eq!(link.execs()[0].id.as_deref(), Some("c2.commit"));
        assert_eq!(ctx.store.gate_rows(ctx.run_id, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_repeated_finish_after_a_restart_still_sees_the_barrier() {
        let kit = Kit::new().await;
        add_helper_agent(&kit).await;
        let id = claimed_task(&kit, &["src/**"], &[], LeaseMode::Serial).await;
        let ctx = with_helpers(&kit.ctx);
        let helper = NewTask {
            key: String::new(),
            cluster: "core".into(),
            title: "Helper".into(),
            kind: "research".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { description: "Find it".into(), created_by: "builder-01".into(), ..TaskData::default() },
        };
        let child = ctx
            .store
            .add_helper_task(ctx.run_id, &id, "builder-01", helper, ctx.settings.helpers, "exec:setup")
            .await
            .unwrap()
            .unwrap();
        let link = CommitLink::new(&[]);
        let tool = FinishTool::new(Arc::clone(&link) as Arc<dyn WorkerLink>);
        let caller = builder_caller(&id);
        let first = tool.call(&ctx, &caller, "c1", &finish_args()).await;
        assert!(first.is_error && !first.end, "{}", first.content);
        let second = tool.call(&ctx, &caller, "c1", &finish_args()).await;
        assert!(
            second.is_error && !second.end && second.content.contains(&format!("{child} (ready)")),
            "{}",
            second.content
        );
        assert!(link.execs().is_empty());
        assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Running);
        ctx.store.set_task_state(&child, TaskState::Merged, None).await.unwrap();
        let third = tool.call(&ctx, &caller, "c1", &finish_args()).await;
        assert!(!third.is_error && third.end, "{}", third.content);
        assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Gate);
        assert_eq!(link.execs().len(), 1);
        assert_eq!(link.execs()[0].id.as_deref(), Some("c1.commit"));
    }

    #[tokio::test]
    async fn note_search_finds_shared_notes_by_words_or_newest_and_bounds_its_output() {
        let kit = Kit::new().await;
        let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) };
        let long_body = format!("unique marker {}", "detail ".repeat(400));
        for (agent, task, title, body) in [
            ("builder-01", Some("T-001"), "SQLite indexes", "Use CREATE INDEX on links(code)."),
            ("research-01", None, "Deployment note", "The panel runs on port 7300."),
            ("builder-01", Some("T-002"), "Long note", long_body.as_str()),
        ] {
            let added = kit
                .ctx
                .store
                .add_note(NewNote {
                    run_id: kit.ctx.run_id,
                    agent_id: agent.into(),
                    task_id: task.map(str::to_owned),
                    title: title.into(),
                    body: body.into(),
                })
                .await
                .unwrap();
            assert!(added);
        }
        let r = NoteSearchTool.call(&kit.ctx, &caller, "n1", &json!({"query": "sqlite index"})).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("Found 1 note for `sqlite index`:"), "{}", r.content);
        assert!(
            r.content.contains("SQLite indexes")
                && r.content.contains("CREATE INDEX")
                && r.content.contains("from builder-01, task T-001"),
            "{}",
            r.content
        );
        assert!(!r.content.contains("Deployment note"), "{}", r.content);

        let latest = NoteSearchTool.call(&kit.ctx, &caller, "n2", &json!({"limit": 2})).await;
        assert!(!latest.is_error, "{}", latest.content);
        assert!(latest.content.starts_with("Latest 2 notes:"), "{}", latest.content);
        assert!(
            latest.content.contains("Long note") && latest.content.contains("Deployment note"),
            "{}",
            latest.content
        );
        assert!(!latest.content.contains("SQLite indexes"), "{}", latest.content);
        assert!(latest.content.contains("unique marker") && latest.content.contains("[note cut"), "{}", latest.content);

        let none = NoteSearchTool.call(&kit.ctx, &caller, "n3", &json!({"query": "zzzzqqqq"})).await;
        assert!(none.content.contains("No notes match `zzzzqqqq`."), "{}", none.content);
        let bad = NoteSearchTool.call(&kit.ctx, &caller, "n4", &json!({"limit": 0})).await;
        assert!(bad.is_error && bad.content.contains("between 1 and 10"), "{}", bad.content);
        let bad = NoteSearchTool.call(&kit.ctx, &caller, "n5", &json!({"surprise": true})).await;
        assert!(bad.is_error && bad.content.contains("invalid input"), "{}", bad.content);
        assert!(NoteSearchTool.read_only());
    }

    /// What the test of an outcome asks stays away from those who build it.
    #[tokio::test]
    async fn who_writes_a_test_leaves_no_notes() {
        let kit = Kit::new().await;
        let task = |kind: &str| NewTask {
            cluster: "core".into(),
            title: "Write the test".into(),
            kind: kind.into(),
            data: TaskData { outcome: Some("A1".into()), ..TaskData::default() },
            ..NewTask::default()
        };
        let both = vec![task("research"), task("build")];
        let ids = kit.ctx.store.add_tasks(kit.ctx.run_id, both).await.unwrap().unwrap();
        let args = json!({"title": "A1", "body": "The test pays twice."});
        let said = NoteTool.call(&kit.ctx, &builder_caller(&ids[0]), "c1", &args).await;
        assert!(said.is_error && said.content.contains("leaves no notes"), "{}", said.content);
        let said = NoteTool.call(&kit.ctx, &builder_caller(&ids[1]), "c2", &args).await;
        assert_eq!((said.is_error, said.content.as_str()), (false, "Noted."));
    }

    #[tokio::test]
    async fn note_search_reports_an_empty_memory() {
        let kit = Kit::new().await;
        let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: None };
        let r = NoteSearchTool.call(&kit.ctx, &caller, "n1", &json!({})).await;
        assert!(!r.is_error && r.content.contains("No notes have been left"), "{}", r.content);
    }

    #[tokio::test]
    async fn todo_saves_a_bounded_checklist_on_the_agent_row() {
        let kit = Kit::new().await;
        kit.add_agent("builder-01").await;
        let caller = builder_caller("T-001");
        let args = json!({"items": [{"text": "Read the API", "done": true}, {"text": "Write the tests"}]});
        let r = TodoTool.call(&kit.ctx, &caller, "t1", &args).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.starts_with("Checklist saved (1 of 2 done):"), "{}", r.content);
        assert!(r.content.contains("[x] 1. Read the API"), "{}", r.content);
        assert!(r.content.contains("[ ] 2. Write the tests"), "{}", r.content);
        let row = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(row.data["todo"]["items"][0]["text"], "Read the API");
        assert_eq!(row.data["todo"]["items"][0]["done"], true);
        assert_eq!(row.data["todo"]["items"][1]["done"], false);

        // A repeated call with the same exec id stores the same list and answers the same.
        let again = TodoTool.call(&kit.ctx, &caller, "t1", &args).await;
        assert_eq!(again, r);

        let cleared = TodoTool.call(&kit.ctx, &caller, "t2", &json!({"items": []})).await;
        assert!(!cleared.is_error && cleared.content.contains("Checklist cleared"), "{}", cleared.content);
        let row = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(row.data["todo"]["items"].as_array().map(Vec::len), Some(0));

        for (args, want) in [
            (json!({"items": [{"text": "  "}]}), "item 1 is empty"),
            (json!({"items": [{"text": "x".repeat(201)}]}), "longer than 200"),
            (
                json!({"items": (0..41).map(|i| json!({"text": format!("step {i}")})).collect::<Vec<_>>()}),
                "more than 40",
            ),
            (json!({"items": [{"text": "a", "extra": true}]}), "unknown field"),
            (json!({"items": "not a list"}), "invalid input"),
            (json!({}), "missing field"),
        ] {
            let r = TodoTool.call(&kit.ctx, &caller, "bad", &args).await;
            assert!(r.is_error && r.content.contains(want), "missing {want:?} in {}", r.content);
        }
        // A too-long list in total is refused too.
        let many = json!({"items": (0..35).map(|i| json!({"text": format!("{i:03} {}", "y".repeat(190))})).collect::<Vec<_>>()});
        let r = TodoTool.call(&kit.ctx, &caller, "long", &many).await;
        assert!(r.is_error && r.content.contains("longer than 6000"), "{}", r.content);
    }
}
