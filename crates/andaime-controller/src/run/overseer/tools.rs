//! The overseer's tools: schemas and dispatch through the controller and the store.

use super::super::api::held_by_owner;
use super::super::desk::{
    Action, CardOption, FROM_OVERSEER, MATTERS, MAX_OPEN_ASKS, card_options, fits_matter, line, matter_arg,
    not_the_owners, optional_line, optional_text,
};
use super::super::done::{Finish, RUN_DONE, declare, is_done, short};
use super::super::lease_tools::{NarrowLease, ReleaseLease};
use super::super::plan::{
    CONTROL_CLUSTER, MAX_TITLE_CHARS, PlanAsk, PlanRequest, Queued, RetireTask, TASK_PRIORITIES, quote,
};
use super::super::prove::{all_work, steers};
use super::super::watch::{machine_works, owner_makes_progress};
use super::super::{Caller, ControllerTool, RunCtx, RunEvent, RunSettings};
use super::{Overseer, PAUSE, PAUSED_BY, Told};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{
    CardKind, CardState, EventRow, Level, NewCard, NewEvent, RunEnd, StoreError, TaskRow, TaskState, now_ms,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// A question for the owner, at most, in words and characters: the desk shortens it further.
const ASK_WORDS: usize = 30;
const ASK_CHARS: usize = 240;
/// The newest cards a question is checked against, so an answered question is not asked again.
const RECENT_ASKS: u32 = 50;
/// How often the overseer may have one task repaired: what two repairs did not mend, a third
/// does not either.
const MAX_REISSUES: u32 = 2;
/// The newest of its flags that tell whether a question on the desk came from the overseer.
const FLAGS_READ: u32 = 200;
/// How long a tool waits to hear what became of its plan request. The plan master answers at
/// once unless it is held.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Pause,
    Resume,
    Message,
    Replan,
    Split,
    Reissue,
    Priority,
    Phase,
    /// A question on the owner's desk, on an owner's matter only.
    Ask,
    /// A question that the run has answered since goes off the desk.
    Withdraw,
    Flag,
    Finish,
    /// Only for a project without a done-test.
    FinishRun,
}

const ACTS: [Act; 13] = [
    Act::Pause,
    Act::Resume,
    Act::Message,
    Act::Replan,
    Act::Split,
    Act::Reissue,
    Act::Priority,
    Act::Phase,
    Act::Ask,
    Act::Withdraw,
    Act::Flag,
    Act::Finish,
    Act::FinishRun,
];

/// Whether the overseer ends the run itself: only when the project has no done-test, since a
/// done-test that passes on main ends it otherwise.
pub(super) fn offers_finish_run(settings: &RunSettings) -> bool {
    settings.done_test.as_deref().is_none_or(|t| t.trim().is_empty())
}

/// The overseer's tools, always in the same order (the request's tools are part of the cached
/// prefix): `finish_run` last, for a project without a done-test.
pub(super) fn tools(overseer: &Overseer, settings: &RunSettings) -> Vec<Arc<dyn ControllerTool>> {
    let shared = Arc::new(overseer.clone());
    let mut tools: Vec<Arc<dyn ControllerTool>> = ACTS
        .iter()
        .filter(|&&act| act != Act::FinishRun)
        .map(|&act| Arc::new(OverseerTool { act, shared: Arc::clone(&shared) }) as Arc<dyn ControllerTool>)
        .collect();
    tools.push(Arc::new(NarrowLease));
    tools.push(Arc::new(ReleaseLease));
    tools.push(Arc::new(RetireTask::new(overseer.live.clone())));
    if offers_finish_run(settings) {
        let act = Act::FinishRun;
        tools.push(Arc::new(OverseerTool { act, shared }));
    }
    tools
}

struct OverseerTool {
    act: Act,
    shared: Arc<Overseer>,
}

/// The owner's matters, for a tool's schema.
fn matter_schema() -> Value {
    let names: Vec<&str> = andaime_store::Matter::ALL.iter().map(|m| m.as_str()).collect();
    json!({"type": "string", "enum": names, "description": format!("Only these reach the owner: {MATTERS}.")})
}

/// Why pausing a worker for spend is refused.
const SPEND_PAUSE: &str = "Error: pause a worker only for how it works, never to save spend. Spending is bounded by \
     provider budgets and caps, not by pausing workers, and a worker may run on a budgeted route through the worker \
     pool. Only control sessions (you, the plan master, audits, watchdogs, summaries, the desk) may be paused or \
     stopped for their own budget.";

/// Whether a pause reason is about money: the budget, its cap or the spend.
fn about_spend(reason: &str) -> bool {
    let r = reason.to_lowercase();
    ["spend", "budget", "cost", "dollar", "money", "throttl", "price", "bill", "credit", "$"]
        .iter()
        .any(|w| r.contains(w))
}

fn object(props: &Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, HostResult> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostResult::error(format!("Error: `{key}` is missing; it must be a non-empty string.")))
}

fn failed(e: &StoreError) -> HostResult {
    tracing::error!(error = %e, "an overseer tool's store call failed");
    HostResult::error("Error: the controller could not do this now; try again.")
}

impl OverseerTool {
    /// The agent, if it works in this run and the owner does not hold it: the owner's pause or
    /// stop outranks the overseer, which neither lifts it nor changes the agent meanwhile.
    async fn agent(ctx: &RunCtx, args: &Value) -> Result<String, HostResult> {
        let id = arg(args, "agent")?;
        match ctx.store.agent(id).await {
            Ok(Some(a)) if a.run_id == ctx.run_id && a.role != "overseer" => {
                if held_by_owner(&a) {
                    return Err(HostResult::error(format!(
                        "Error: the owner holds {} ({}); only the owner lets it go on or changes it. Use \
                         `flag_owner` if it should go on.",
                        a.id, a.state
                    )));
                }
                Ok(a.id)
            }
            Ok(_) => Err(HostResult::error(format!("Error: there is no agent `{id}` in this run."))),
            Err(e) => Err(failed(&e)),
        }
    }

    /// Whether the agent works in a worker cluster (any cluster but the control center).
    async fn is_worker_agent(ctx: &RunCtx, id: &str) -> bool {
        matches!(ctx.store.agent(id).await, Ok(Some(a)) if a.cluster != CONTROL_CLUSTER)
    }

    async fn task(ctx: &RunCtx, args: &Value) -> Result<TaskRow, HostResult> {
        let id = arg(args, "task")?;
        match ctx.store.task(id).await {
            Ok(Some(t)) if t.run_id == ctx.run_id => Ok(t),
            Ok(_) => Err(HostResult::error(format!("Error: there is no task `{id}` in this run."))),
            Err(e) => Err(failed(&e)),
        }
    }

    /// Hands a request to the plan master and waits to hear what became of it: `None` when it
    /// has not taken it in yet.
    async fn ask_planner(&self, request: PlanRequest) -> Result<Option<Queued>, HostResult> {
        const GONE: &str = "Error: the plan master is not running.";
        let (ask, answer) = PlanAsk::answered(request);
        self.shared.replan.try_send(ask).map_err(|e| {
            HostResult::error(match e {
                mpsc::error::TrySendError::Full(_) => {
                    "Error: re-plans are already queued; wait for them before asking again."
                }
                mpsc::error::TrySendError::Closed(_) => GONE,
            })
        })?;
        match tokio::time::timeout(ANSWER_WAIT, answer).await {
            Ok(Ok(queued)) => Ok(Some(queued)),
            Ok(Err(_)) => Err(HostResult::error(GONE)),
            Err(_) => Ok(None),
        }
    }

    /// `split_task` and `reissue_task`: asks the plan master to replace a task by smaller ones,
    /// or to repair it. A task its agent moves on is refused. A stuck one is taken off its agent
    /// here and held, or the dispatcher would hand it out again before a planner is free; any
    /// other task stays in the queue until its planner starts.
    async fn repair(&self, ctx: &RunCtx, args: &Value, split: bool) -> Result<HostResult, HostResult> {
        let done = if split { "split" } else { "reissued" };
        let task = Self::task(ctx, args).await?;
        let how = arg(args, "instructions")?;
        if task.aside() || task.plans() {
            let what = match task.writes_test() {
                Some(outcome) => format!("the test of {outcome}"),
                None if task.plans() => "a document of the first wave".to_owned(),
                None => "the list of outcomes".to_owned(),
            };
            return Err(HostResult::error(format!(
                "Error: {} writes {what}. It cannot be {done}: when it ends without that, the \
                 machine gives it to another agent by itself. If its agent goes nowhere, tell it so with \
                 `message_agent`, or retire the task.",
                task.id
            )));
        }
        let past = |t: &TaskRow| matches!(t.state, TaskState::Gate | TaskState::Merged | TaskState::Replaced);
        if past(&task) {
            return Err(HostResult::error(format!(
                "Error: {} is {}; a task in the merge gate, merged or replaced cannot be {done}.",
                task.id, task.state
            )));
        }
        let children = ctx.store.children(ctx.run_id, &task.id).await.map_err(|e| failed(&e))?;
        let open: Vec<String> =
            children.iter().filter(|c| c.state.is_open()).map(|c| format!("{} ({})", c.id, c.state)).collect();
        if !open.is_empty() {
            return Err(HostResult::error(format!(
                "Error: {} has open helper tasks ({}); wait for them to merge, or have the helper {done} instead.",
                task.id,
                open.join(", ")
            )));
        }
        if owner_makes_progress(ctx, &task).await.map_err(|e| failed(&e))? {
            let owner = task.owner.as_deref().unwrap_or("its agent");
            return Err(HostResult::error(format!(
                "Error: {owner} makes progress on {}, and that work would be lost if it were {done} now. Tell \
                 {owner} what to change with `message_agent`.",
                task.id
            )));
        }
        let repairs = if split { 0 } else { reissues(ctx, &task.id).await.map_err(|e| failed(&e))? };
        if repairs >= MAX_REISSUES {
            return Err(HostResult::error(format!(
                "Error: {} was reissued {repairs} times already; once more will not mend it. Retire it if it is not \
                 needed, split it, or ask the owner if it waits on one of the owner's matters.",
                task.id
            )));
        }
        let stuck = task.state == TaskState::Running;
        if stuck {
            if let Some(owner) = task.owner.as_deref() {
                self.shared.control.release(owner, &task.id).await;
            }
            // Re-read: a session that finished just now put the task in the gate.
            let task = Self::task(ctx, args).await?;
            if past(&task) || !ctx.store.set_task_repair_pending(&task.id, true).await.map_err(|e| failed(&e))? {
                return Err(HostResult::error(format!(
                    "Error: {} became {} while it was being taken off its agent; it cannot be {done} now.",
                    task.id, task.state
                )));
            }
            ctx.emit(RunEvent::Task { id: task.id.clone() });
        }
        let (id, title) = (&task.id, quote(&task.title, MAX_TITLE_CHARS));
        let request = if split {
            PlanRequest::split(
                id,
                format!(
                    "The overseer splits {id} {title} into smaller tasks: {how}\nIt is not paused; it stays in place \
                     until your batch is accepted. Add the tasks that together do its work in one `add_tasks` call \
                     with \"replaces\": \"{id}\": it is then retired, and the tasks that waited on it wait on yours."
                ),
            )
        } else {
            PlanRequest::reissue(
                &[id.as_str()],
                format!(
                    "The overseer asks to repair or reissue {id} {title}: {how}\nThe task is not paused and keeps its \
                     place until the repair is accepted. Use `amend_task` to fix its packet in place, or `add_tasks` \
                     with \"replaces\": \"{id}\" to replace it when its packet or scope needs splitting."
                ),
            )
        };
        let queued = match self.ask_planner(request).await {
            Ok(queued) => queued,
            Err(refused) => {
                if stuck {
                    Self::unhold_repair(ctx, id).await;
                }
                return Err(refused);
            }
        };
        if !split && matches!(queued, None | Some(Queued::Waiting { .. } | Queued::Joined)) {
            let count = (repairs + 1).to_string();
            ctx.store.set_meta(&reissues_key(id), &count).await.map_err(|e| failed(&e))?;
        }
        let what = format!("the {} of {id}", if split { "split" } else { "repair" });
        let answer = told(queued, &what)?;
        did(ctx, &format!("asked for {what}"), how).await;
        Ok(answer)
    }

    /// Lets a task go on that was held for a repair nobody will do.
    async fn unhold_repair(ctx: &RunCtx, id: &str) {
        if let Err(e) = ctx.store.set_task_repair_pending(id, false).await {
            tracing::warn!(task = %id, error = %e, "could not clear a task's repair marker after a failed request");
        } else {
            ctx.emit(RunEvent::Task { id: id.to_owned() });
        }
    }

    async fn run(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let control = &self.shared.control;
        Ok(match self.act {
            Act::Pause => {
                let agent = Self::agent(ctx, args).await?;
                let reason = arg(args, "reason")?;
                if about_spend(reason) && Self::is_worker_agent(ctx, &agent).await {
                    return Err(HostResult::error(SPEND_PAUSE));
                }
                if ctx.store.agent(&agent).await.ok().flatten().is_some_and(|a| machine_works(&a, now_ms())) {
                    return Err(HostResult::error(format!(
                        "Error: {agent} handed in its work, and the machine builds, tries and reads it now. A pause \
                         would throw that away, and it would start over. Its answer comes by itself."
                    )));
                }
                control.pause(&agent, &format!("{PAUSED_BY} {reason}")).await;
                did(ctx, &format!("paused {agent}"), reason).await;
                HostResult::ok(format!(
                    "{agent} pauses at its next turn boundary. It goes on by itself after {} minutes, or when you \
                     resume it.",
                    PAUSE.as_secs() / 60
                ))
            }
            Act::Resume => {
                let agent = Self::agent(ctx, args).await?;
                control.resume(&agent).await.map_err(|why| HostResult::error(format!("Error: {why}")))?;
                did(ctx, &format!("resumed {agent}"), "").await;
                HostResult::ok(format!("{agent} resumes."))
            }
            Act::Message => {
                let agent = Self::agent(ctx, args).await?;
                let text = arg(args, "text")?;
                let told = match control.message(&agent, &format!("[overseer] {text}")).await {
                    Told::Now => format!("{agent} gets the message at its next turn."),
                    Told::Later => format!("{agent} runs no session now: it gets the message when it goes on."),
                    Told::NoTask => {
                        return Err(HostResult::error(format!(
                            "Error: {agent} has no task, so it has nothing to do with a message; nothing was sent."
                        )));
                    }
                };
                let what = format!("wrote to {agent}");
                let before = acts(ctx, &what, now_ms()).await.map_err(|e| failed(&e))?.len();
                did(ctx, &what, text).await;
                let again = if before >= TOLD_OFTEN {
                    format!(
                        " You wrote to it {before} times in the last hours already. If that did not help, another \
                         message will not: look at what its task asks for (a done-test that cannot pass, a wrong \
                         path, two rules against each other) and have it repaired with `reissue_task`."
                    )
                } else {
                    String::new()
                };
                HostResult::ok(told + &again)
            }
            Act::Replan => {
                if is_done(ctx).await {
                    return Err(HostResult::error(format!("Error: {RUN_DONE}; there is nothing to plan.")));
                }
                let how = arg(args, "instructions")?;
                let cluster = cluster_arg(ctx, args)?;
                let what = cluster.as_deref().map_or_else(|| "a re-plan".to_owned(), |c| format!("a re-plan of `{c}`"));
                let reason = format!("The overseer asks for a re-plan: {how}");
                // Where outcomes ask for the work, a re-plan is for upkeep.
                let max_tasks = usize::from(steers(ctx).await);
                let request = PlanRequest { cluster, max_tasks, ..PlanRequest::overseer(reason) };
                let queued = self.ask_planner(request).await?;
                let answer = told(queued, &what)?;
                did(ctx, &format!("asked for {what}"), how).await;
                return Ok(answer);
            }
            Act::Split => return self.repair(ctx, args, true).await,
            Act::Reissue => return self.repair(ctx, args, false).await,
            Act::Priority => {
                let task = Self::task(ctx, args).await?;
                let priority = arg(args, "priority")?;
                if !TASK_PRIORITIES.contains(&priority) {
                    return Err(HostResult::error(format!(
                        "Error: `priority` must be one of {}.",
                        TASK_PRIORITIES.join(", ")
                    )));
                }
                ctx.store.set_task_priority(&task.id, priority).await.map_err(|e| failed(&e))?;
                ctx.emit(RunEvent::Task { id: task.id.clone() });
                did(ctx, &format!("gave {} priority {priority}", task.id), "").await;
                HostResult::ok(format!("{} now has priority {priority}.", task.id))
            }
            Act::Phase => {
                let phase = arg(args, "phase")?;
                if !self.shared.phases.iter().any(|p| p == phase) {
                    return Err(HostResult::error(format!(
                        "Error: `phase` must be one of {}.",
                        self.shared.phases.join(", ")
                    )));
                }
                ctx.store.set_run_phase(ctx.run_id, phase).await.map_err(|e| failed(&e))?;
                ctx.emit(RunEvent::Run);
                HostResult::ok(format!("The run is in phase {phase}."))
            }
            Act::Ask => return ask_owner(ctx, args).await,
            Act::Withdraw => return withdraw_question(ctx, args).await,
            Act::Flag => {
                let matter = matter_arg(args)?;
                let title = line(args, "title", 120, 16)?;
                let detail = optional_text(args, "detail", 600)?;
                if asks_something(&title) || asks_something(&detail) {
                    return Err(HostResult::error(
                        "Error: `flag_owner` tells the owner; it asks nothing. A question only the owner answers goes \
                         through `ask_owner`; anything else, decide yourself.",
                    ));
                }
                if !fits_matter(matter, &format!("{title} {detail}")) {
                    return Err(not_the_owners(matter));
                }
                let event = NewEvent {
                    level: Level::Warn,
                    kind: "owner",
                    subject: matter.as_str().into(),
                    title,
                    detail,
                    link: "overview",
                };
                ctx.store.add_event(event).await.map_err(|e| failed(&e))?;
                HostResult::ok("The owner is told.")
            }
            Act::Finish => {
                let summary = arg(args, "summary")?;
                ctx.store.add_review(ctx.run_id, summary).await.map_err(|e| failed(&e))?;
                HostResult::ending("Review recorded.")
            }
            Act::FinishRun => return finish_run(ctx, args).await,
        })
    }
}

/// How the title of an event about an act of the overseer's starts.
const DID: &str = "The overseer ";
/// How long its acts stand in the digest.
const ACTS_MS: i64 = 4 * 3_600_000;
/// Most of them, newest first.
const ACTS_LISTED: u32 = 30;
/// After how many messages to one agent within [`ACTS_MS`] another one is no help.
const TOLD_OFTEN: usize = 3;

/// Records what the overseer did, for the panel and for its own next reviews: a review starts
/// without the last one's memory, and told an agent the same thing a dozen times in a night.
async fn did(ctx: &RunCtx, what: &str, detail: &str) {
    let event = NewEvent {
        level: Level::Info,
        kind: "overseer",
        subject: ctx.names.overseer(),
        title: format!("{DID}{what}"),
        detail: detail.to_owned(),
        link: "agents",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording what the overseer did failed");
    }
}

/// The overseer's acts of the last hours whose words start with `what`, newest first.
async fn acts(ctx: &RunCtx, what: &str, now: i64) -> Result<Vec<EventRow>, StoreError> {
    ctx.store.events_titled("overseer", now - ACTS_MS, &format!("{DID}{what}"), ACTS_LISTED).await
}

/// What the overseer did in the last hours, one act a line with how long ago; empty when nothing.
pub(super) async fn acts_lines(
    ctx: &RunCtx,
    now: i64,
    line: impl Fn(i64, &str, &str) -> String,
) -> Result<Vec<String>, StoreError> {
    let acts = acts(ctx, "", now).await?;
    Ok(acts.iter().map(|e| line(e.at, e.title.strip_prefix(DID).unwrap_or(&e.title), &e.detail)).collect())
}

/// Where the overseer's reissues of a task are counted.
fn reissues_key(task: &str) -> String {
    format!("overseer_reissues.{task}")
}

async fn reissues(ctx: &RunCtx, task: &str) -> Result<u32, StoreError> {
    Ok(ctx.store.meta(&reissues_key(task)).await?.and_then(|n| n.parse().ok()).unwrap_or(0))
}

/// The optional `cluster` argument: one of the run's clusters.
fn cluster_arg(ctx: &RunCtx, args: &Value) -> Result<Option<String>, HostResult> {
    let Some(id) = args.get("cluster").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let clusters = &ctx.settings.clusters;
    if clusters.iter().any(|c| c.id == id) {
        return Ok(Some(id.to_owned()));
    }
    let ids: Vec<&str> = clusters.iter().map(|c| c.id.as_str()).collect();
    Err(HostResult::error(format!("Error: there is no such cluster; the clusters are {}.", ids.join(", "))))
}

/// What became of a plan request, as the overseer hears it: only what waits was accepted.
fn told(queued: Option<Queued>, what: &str) -> Result<HostResult, HostResult> {
    Ok(HostResult::ok(match queued {
        None => format!("Sent: the plan master has not taken in {what} yet; it will when it goes on."),
        Some(Queued::Waiting { behind: 0 }) => format!("Queued: {what} is next."),
        Some(Queued::Waiting { behind }) => format!("Queued: {what} waits behind {behind} other request(s)."),
        Some(Queued::Joined) => format!("Added: {what} was waiting already, and has your instructions now."),
        Some(Queued::Running) => {
            return Err(HostResult::error(format!(
                "Error: not queued: a planner works on {what} now. See what it brings first."
            )));
        }
        Some(Queued::NoRoom) => {
            return Err(HostResult::error(format!(
                "Error: not queued: {what} waits already, with as many instructions as one plan takes. See what it \
                 brings first."
            )));
        }
        Some(Queued::Full) => {
            return Err(HostResult::error(
                "Error: not queued: as many plans wait as may. Ask again in a later review, if it still matters.",
            ));
        }
    }))
}

/// Whether a text asks the owner something.
fn asks_something(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    lower.contains('?')
        || ["decide", "should ", "whether", "do you want", "please confirm", "let me know"]
            .iter()
            .any(|w| lower.starts_with(w) || lower.contains(&format!(" {w}")))
}

/// `ask_owner`: a question on the owner's desk, refused unless it is one of the owner's matters.
/// The answer comes back as the owner's escalation; meanwhile the machine goes on with
/// everything the question does not hold up.
pub(in crate::run) async fn ask_owner(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let matter = matter_arg(args)?;
    let question = line(args, "question", ASK_CHARS, ASK_WORDS)?;
    let waiting = optional_line(args, "waiting", 160)?;
    let details = optional_text(args, "details", 600)?;
    let list = args.get("options").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if !(2..=3).contains(&list.len()) {
        return Err(HostResult::error("Error: give two or three options."));
    }
    let mut options = Vec::with_capacity(list.len());
    for (o, key) in list.iter().zip(["a", "b", "c"]) {
        options.push(CardOption {
            key: key.into(),
            label: line(o, "label", 32, 4)?,
            consequence: line(o, "consequence", 120, usize::MAX)?,
            recommended: o.get("recommended").and_then(Value::as_bool).unwrap_or(false),
            action: Action::Answer,
        });
    }
    if options.iter().filter(|o| o.recommended).count() != 1 {
        return Err(HostResult::error("Error: mark exactly one option as recommended."));
    }
    // The question itself (or its details) says what it is about, not only its options.
    if !fits_matter(matter, &format!("{question} {waiting} {details}")) {
        return Err(not_the_owners(matter));
    }
    let open = ctx.store.open_cards(ctx.run_id).await.map_err(|e| failed(&e))?;
    let asks: Vec<_> = open.iter().filter(|c| c.kind == CardKind::Decision).collect();
    if let Some(same) = asks.iter().find(|c| c.title.eq_ignore_ascii_case(&question)) {
        return Ok(HostResult::ok(format!("The owner has this question already (D-{}); go on.", same.id)));
    }
    let recent = ctx.store.recent_cards(ctx.run_id, RECENT_ASKS).await.map_err(|e| failed(&e))?;
    if let Some(done) = recent
        .iter()
        .find(|c| matches!(c.state, CardState::Answered | CardState::Merged) && c.title.eq_ignore_ascii_case(&question))
    {
        return Ok(HostResult::ok(format!(
            "The owner answered this already (D-{}): the answer came as an escalation from the owner. Act on it.",
            done.id
        )));
    }
    if asks.iter().filter(|c| c.source == FROM_OVERSEER).count() >= MAX_OPEN_ASKS {
        return Err(HostResult::error(format!(
            "Error: {MAX_OPEN_ASKS} questions already wait for the owner. Decide this one yourself, or wait for their \
             answers."
        )));
    }
    let card = NewCard {
        run_id: ctx.run_id,
        kind: CardKind::Decision,
        matter,
        source: FROM_OVERSEER.into(),
        title: question,
        line: String::new(),
        options: serde_json::to_value(&options)
            .map_err(|_| HostResult::error("Error: the options could not be stored."))?,
        details,
        waiting,
        covers: Vec::new(),
        asks: Vec::new(),
    };
    let id = ctx.store.add_card(card).await.map_err(|e| failed(&e))?;
    ctx.emit(RunEvent::Desk);
    Ok(HostResult::ok(format!(
        "D-{id} is on the owner's desk. Go on with everything it does not hold up; the owner's answer comes as an \
         escalation from the owner."
    )))
}

/// `withdraw_question`: takes a question off the owner's desk that the run has settled since. Only
/// one that came from the overseer, asked or flagged: what the machine's rules put before the
/// owner, such as a budget, stays there.
async fn withdraw_question(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let question = arg(args, "question")?;
    let reason = line(args, "reason", ASK_CHARS, usize::MAX)?;
    let id: i64 = question
        .trim_start_matches(['D', 'd', '-'])
        .parse()
        .map_err(|_| HostResult::error("Error: `question` is an id from the digest, such as D-12."))?;
    let open = ctx.store.open_cards(ctx.run_id).await.map_err(|e| failed(&e))?;
    let Some(card) = open.iter().find(|c| c.id == id && c.kind == CardKind::Decision) else {
        return Err(HostResult::error(format!("Error: no question D-{id} waits for the owner.")));
    };
    let flags = ctx.store.notable_events_of(vec!["owner".into()], FLAGS_READ).await.map_err(|e| failed(&e))?;
    let own = |event: &i64| flags.iter().any(|f| f.id == *event);
    if !card.covers.iter().all(own) || (card.covers.is_empty() && card.asks.is_empty() && card.source != FROM_OVERSEER)
    {
        return Err(HostResult::error(format!("Error: D-{id} is not from you: it stays until the owner answers it.")));
    }
    if ctx.store.close_card(id, &format!("the overseer withdrew it: {reason}")).await.map_err(|e| failed(&e))? {
        ctx.emit(RunEvent::Desk);
    }
    Ok(HostResult::ok(format!("D-{id} is off the owner's desk.")))
}

/// The answer to the overseer's question `card` with the option the owner picked, as the
/// owner's words for its next review.
#[must_use]
pub fn answer_line(card: &andaime_store::CardRow, picked: &CardOption) -> String {
    let others: Vec<String> =
        card_options(card).iter().filter(|o| o.key != picked.key).map(|o| format!("\"{}\"", o.label)).collect();
    format!(
        "Answer to D-{} \"{}\": \"{}\" ({}), not {}.",
        card.id,
        card.title,
        picked.label,
        picked.consequence,
        others.join(" or ")
    )
}

/// `finish_run`: ends a run without a done-test, refused while a task is open. A call repeated
/// after a restart finds the run done and ends nothing twice.
async fn finish_run(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let summary = arg(args, "summary")?;
    if !offers_finish_run(&ctx.settings) {
        return Err(HostResult::error(
            "Error: this project has a done-test: the run is done when it passes on main with no task open.",
        ));
    }
    // A project without a repository ends on no commit.
    let commit = match ctx.repos.rev(&ctx.settings.project, crate::git::MAIN).await {
        Ok(commit) => commit,
        Err(crate::git::GitError::NoRepo(_)) => None,
        Err(e) => {
            tracing::error!(error = %e, "finish_run could not read main");
            return Err(HostResult::error("Error: the controller could not read main now; try again."));
        }
    };
    let main = commit.as_deref().unwrap_or_default();
    if let Some(Err(open)) = all_work(ctx, main).await.map_err(|e| failed(&e))? {
        return Err(HostResult::error(format!(
            "Error: the run ends when every outcome works on main, and these do not or were not tried on it: {open}. \
             Finish the review instead."
        )));
    }
    let at = commit.as_deref().map_or_else(|| "main has no commit".to_owned(), |c| format!("main at {}", short(c)));
    let finish = Finish {
        commit,
        summary: summary.to_owned(),
        detail: format!("The overseer finished the run, {at}: {summary}"),
    };
    match declare(ctx, finish).await.map_err(|e| failed(&e))? {
        RunEnd::Done(_) => {
            ctx.store.add_review(ctx.run_id, summary).await.map_err(|e| failed(&e))?;
            Ok(HostResult::ending("The run is done."))
        }
        RunEnd::AlreadyDone(_) => Ok(HostResult::ending("The run is done.")),
        RunEnd::Open(open) => {
            let n = open.len();
            let listed: Vec<&str> = open.iter().take(10).map(String::as_str).collect();
            let more = if n > listed.len() { ", …" } else { "" };
            Err(HostResult::error(format!(
                "Error: {n} task(s) are still open ({}{more}). The run can end only when every task is merged or \
                 replaced: let them finish, or split or re-plan what is stuck, then finish the review.",
                listed.join(", ")
            )))
        }
        RunEnd::Missing => Err(HostResult::error("Error: the run is not in the store.")),
    }
}

#[async_trait]
impl ControllerTool for OverseerTool {
    fn spec(&self) -> ToolSpec {
        let s = |t: &str| json!({"type": "string", "description": t});
        let (name, description, parameters) = match self.act {
            Act::Pause => (
                "pause_agent",
                "Pause an agent at its next turn boundary, because of how it works; its state is kept. It goes on by \
                 itself after 45 minutes. Never to keep two tasks apart that change the same files: main moves on \
                 meanwhile, and the paused work only gets older. The merge gate settles overlaps.",
                object(&json!({"agent": s("The agent's id"), "reason": s("Why, for the panel")}), &["agent", "reason"]),
            ),
            Act::Resume => {
                ("resume_agent", "Resume a paused agent.", object(&json!({"agent": s("The agent's id")}), &["agent"]))
            }
            Act::Message => (
                "message_agent",
                "Send an agent a concrete hint or correction; it reads it at its next turn.",
                object(&json!({"agent": s("The agent's id"), "text": s("The message")}), &["agent", "text"]),
            ),
            Act::Replan => (
                "replan",
                "Ask the plan master to add missing tasks, with instructions. What you ask for a cluster whose \
                 re-plan waits already is added to it.",
                object(
                    &json!({
                        "instructions": s("What is missing and why"),
                        "cluster": s("The cluster it is about; leave it out when it is about several")
                    }),
                    &["instructions"],
                ),
            ),
            Act::Split => (
                "split_task",
                "Ask the plan master for smaller tasks that do a task's work. A stuck task goes off its agent at once; \
                 refused while its agent makes progress (send it a message instead) and for a task in the merge gate, \
                 merged or replaced.",
                object(
                    &json!({"task": s("The task's id, such as T-012"), "instructions": s("How to split it")}),
                    &["task", "instructions"],
                ),
            ),
            Act::Reissue => (
                "reissue_task",
                "Ask the plan master to repair or replace a paused, sent-back or stuck task whose packet is wrong; at \
                 most twice a task. Refused while its agent makes progress (send it a message instead) and for a task \
                 in the merge gate, merged or replaced.",
                object(
                    &json!({"task": s("The task's id, such as T-012"), "instructions": s("What is wrong and how to repair it")}),
                    &["task", "instructions"],
                ),
            ),
            Act::Priority => (
                "set_priority",
                "Move a task up or down: path (others wait on it), normal, or improve.",
                object(
                    &json!({"task": s("The task's id"), "priority": {"type": "string", "enum": TASK_PRIORITIES}}),
                    &["task", "priority"],
                ),
            ),
            Act::Phase => (
                "set_phase",
                "Move the run to another phase of the project.",
                object(&json!({"phase": s("The phase")}), &["phase"]),
            ),
            Act::Ask => (
                "ask_owner",
                "Ask the person who owns the machine a question only they can answer. Only for their matters; \
                 anything else, decide yourself. The machine goes on meanwhile; the answer comes as an owner \
                 escalation.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["matter", "question", "options"],
                    "properties": {
                        "matter": matter_schema(),
                        "question": {"type": "string", "maxLength": ASK_CHARS, "description": "One short question."},
                        "options": {
                            "type": "array", "minItems": 2, "maxItems": 3,
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["label", "consequence", "recommended"],
                                "properties": {
                                    "label": {"type": "string", "maxLength": 32, "description": "One to four words."},
                                    "consequence": {"type": "string", "maxLength": 120, "description": "One line: what follows."},
                                    "recommended": {"type": "boolean"}
                                }
                            }
                        },
                        "waiting": {"type": "string", "maxLength": 160, "description": "What waits on the answer."},
                        "details": {"type": "string", "maxLength": 600, "description": "What the owner may want to read."}
                    }
                }),
            ),
            Act::Withdraw => (
                "withdraw_question",
                "Take a question that came from you off the owner's desk, once it needs no answer any more: what it \
                 was about is fixed, or the owner has settled it elsewhere.",
                object(
                    &json!({"question": s("Its id, such as D-12"), "reason": s("One line: what settled it")}),
                    &["question", "reason"],
                ),
            ),
            Act::Flag => (
                "flag_owner",
                "Tell the person who owns the machine something they should know, on their matters only. It asks \
                 nothing: questions go through ask_owner.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["matter", "title"],
                    "properties": {
                        "matter": matter_schema(),
                        "title": {"type": "string", "maxLength": 120, "description": "One short line."},
                        "detail": {"type": "string", "maxLength": 600, "description": "What they need to know."}
                    }
                }),
            ),
            Act::Finish => (
                "finish_review",
                "End the review: how the run is going, what you changed and why.",
                object(&json!({"summary": s("The short review")}), &["summary"]),
            ),
            Act::FinishRun => (
                "finish_run",
                "End the run: every task is merged and the goal is met. Refused while any task is open. Nothing \
                 starts after it.",
                object(&json!({"summary": s("What the run built, for the owner")}), &["summary"]),
            ),
        };
        ToolSpec { name: name.into(), description: description.into(), parameters }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        tracing::info!(agent = %caller.agent, act = ?self.act, "overseer tool");
        self.run(ctx, args).await.unwrap_or_else(|e| e)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::PATIENCE;
    use super::super::{OVERSEER, review_packet, run_overseer};
    use super::*;
    use crate::run::plan::PlanKind;
    use crate::run::plan::testkit::Kit;
    use andaime_agent::Role;
    use andaime_store::AgentState;
    use std::collections::VecDeque;

    /// Takes in the next plan request as the plan master does, and answers it.
    async fn answer(replans: &mut mpsc::Receiver<PlanAsk>, queued: Queued) -> PlanRequest {
        let ask = tokio::time::timeout(PATIENCE, replans.recv()).await.expect("a plan request").unwrap();
        let (request, answer) = ask.split();
        answer.send(queued);
        request
    }

    const NEXT: Queued = Queued::Waiting { behind: 0 };

    fn question(matter: &str, question: &str, recommended: [bool; 2]) -> Value {
        json!({
            "matter": matter,
            "question": question,
            "options": [
                {"label": "Go on into M1", "consequence": "Planning starts on M1's tasks.", "recommended": recommended[0]},
                {"label": "Stop at M0", "consequence": "The run winds down after M0.", "recommended": recommended[1]}
            ],
            "waiting": "The next plan waits."
        })
    }

    /// Only the owner's matters reach the owner, and only through `ask_owner`: anything else the
    /// overseer is told to decide itself.
    #[tokio::test]
    async fn only_the_owners_matters_reach_the_owner() {
        let kit = Kit::new().await;
        let (overseer, _replans) = kit.overseer();
        let names: Vec<String> = tools(&overseer, &kit.ctx.settings).iter().map(|t| t.spec().name).collect();
        assert!(names.contains(&"ask_owner".to_owned()), "{names:?}");

        let not_a_matter = ask_owner(&kit.ctx, &question("agents", "Restart builder-03?", [true, false])).await;
        assert!(not_a_matter.unwrap_err().content.contains("decide it yourself"));
        let machine = question("scope", "builder-03 keeps failing its shell. Restart it?", [true, false]);
        let r = ask_owner(&kit.ctx, &machine).await.unwrap_err();
        assert!(
            r.content.contains("Stuck or paused agents") && r.content.contains("decide them yourself"),
            "{}",
            r.content
        );
        let two = ask_owner(&kit.ctx, &question("scope", "M0 is done. Go on into M1?", [true, true])).await;
        assert!(two.unwrap_err().content.contains("exactly one"));
        let mut one = question("scope", "M0 is done. Go on into M1?", [true, false]);
        one["options"].as_array_mut().unwrap().pop();
        assert!(ask_owner(&kit.ctx, &one).await.is_err(), "a question has two or three options");
        assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty());

        let mut events = kit.ctx.events.subscribe();
        let ok = question("scope", "M0 is done. Go on into M1?", [true, false]);
        let r = ask_owner(&kit.ctx, &ok).await.unwrap();
        assert!(r.content.starts_with("D-1 is on the owner's desk") && r.content.contains("Go on with everything"));
        assert!(matches!(events.try_recv(), Ok(RunEvent::Desk)));
        let again = ask_owner(&kit.ctx, &ok).await.unwrap();
        assert!(again.content.contains("already (D-1)"), "{}", again.content);
        assert_eq!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().len(), 1);
        let more = ["Raise today's cap?", "Raise the balance floor?", "Spend more on DNS?", "Add a budget?"];
        for (i, q) in more.into_iter().enumerate() {
            let r = ask_owner(&kit.ctx, &question("spend", q, [true, false])).await;
            assert_eq!(r.is_ok(), i < 4, "{q}");
        }
        let r = ask_owner(&kit.ctx, &question("spend", "Raise the monthly budget?", [true, false])).await;
        assert!(r.unwrap_err().content.contains("questions already wait"), "at most {MAX_OPEN_ASKS} at once");

        let digest = review_packet(&kit.ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap();
        assert!(
            digest.contains("## Questions waiting for the owner\n\n- D-1 (scope): \"M0 is done. Go on into M1?\"; waiting on it: \"The next plan waits.\""),
            "{digest}"
        );
        let card = kit.ctx.store.card(1).await.unwrap().unwrap();
        let picked = &card_options(&card)[0];
        assert_eq!(
            answer_line(&card, picked),
            "Answer to D-1 \"M0 is done. Go on into M1?\": \"Go on into M1\" (Planning starts on M1's tasks.), not \"Stop at M0\"."
        );
        // Answered, it is not asked again.
        assert!(kit.ctx.store.answer_card(1, "a").await.unwrap());
        let r = ask_owner(&kit.ctx, &ok).await.unwrap();
        assert!(r.content.contains("answered this already (D-1)"), "{}", r.content);
    }

    /// The owner had said that three questions were settled, and they stayed on the desk: the
    /// overseer could ask and not take back.
    #[tokio::test]
    async fn the_overseer_takes_back_its_own_questions_only() {
        let kit = Kit::new().await;
        let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
        let (overseer, _replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "withdraw_question").unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let withdraw = async |id: &str| {
            tool.call(&kit.ctx, &caller, "x", &json!({"question": id, "reason": "w-03 is healthy again"})).await
        };
        ask_owner(&kit.ctx, &question("scope", "M0 is done. Go on into M1?", [true, false])).await.unwrap();
        let event = |kind: &'static str| NewEvent {
            level: Level::Warn,
            kind,
            subject: "infrastructure".into(),
            title: "w-03 cannot open pages".into(),
            detail: String::new(),
            link: "overview",
        };
        let flag = store.add_event(event("owner")).await.unwrap();
        let budget = store.add_event(event("budget")).await.unwrap();
        for covers in [vec![flag], vec![flag, budget]] {
            let card = NewCard {
                run_id: run,
                kind: CardKind::Decision,
                matter: andaime_store::Matter::Infrastructure,
                source: "desk".into(),
                title: format!("Repair w-03 ({})?", covers.len()),
                line: String::new(),
                options: json!([]),
                details: String::new(),
                waiting: String::new(),
                covers,
                asks: Vec::new(),
            };
            store.add_card(card).await.unwrap();
        }
        let mut events = kit.ctx.events.subscribe();
        assert!(!withdraw("D-1").await.is_error, "its own question");
        assert!(matches!(events.try_recv(), Ok(RunEvent::Desk)));
        assert!(!withdraw("d-2").await.is_error, "the desk's question about its flag");
        let kept = withdraw("D-3").await;
        assert!(kept.is_error && kept.content.contains("not from you"), "{}", kept.content);
        assert!(withdraw("D-1").await.is_error, "gone already");
        assert!(withdraw("the first").await.content.contains("such as D-12"));
        let open: Vec<i64> = store.open_cards(run).await.unwrap().iter().map(|c| c.id).collect();
        assert_eq!(open, [3]);
        let closed = store.card(2).await.unwrap().unwrap();
        assert_eq!(closed.closed_why, "the overseer withdrew it: w-03 is healthy again");
        assert!(store.settled_covers(run).await.unwrap().contains(&flag), "its flag raises no new question");
    }

    /// A review starts without the last one's memory: one agent was told the same a dozen times in
    /// a night, though its done-test asked for the opposite.
    #[tokio::test]
    async fn a_review_knows_what_the_last_ones_did_and_when_words_do_not_help() {
        let kit = Kit::new().await;
        kit.add_agent("builder-01").await;
        let (overseer, _replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
        let (message, finish) = (by("message_agent"), by("finish_review"));
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let packet =
            || async { review_packet(&kit.ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap() };
        assert!(!packet().await.contains("## What you did"), "nothing yet");

        let args = json!({"agent": "builder-01", "text": "Delete the stray page\nand go on."});
        for n in 0..=TOLD_OFTEN {
            let r = message.call(&kit.ctx, &caller, "x", &args).await;
            assert!(!r.is_error, "{}", r.content);
            assert_eq!(r.content.contains("reissue_task"), n == TOLD_OFTEN, "message {n}: {}", r.content);
        }
        finish.call(&kit.ctx, &caller, "x", &json!({"summary": "All is well."})).await;
        let digest = packet().await;
        let told = "ago: wrote to builder-01: Delete the stray page and go on.";
        assert_eq!(digest.matches(told).count(), TOLD_OFTEN + 1, "{digest}");
        assert!(digest.contains("ago, your review: All is well."), "{digest}");
    }

    #[tokio::test]
    async fn the_overseer_tools_act_through_the_control_and_the_store() {
        let kit = Kit::new().await;
        kit.add_task("Parse the config").await;
        kit.add_agent("builder-01").await;
        let (overseer, mut replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let call = |name: &str, args: Value| {
            let (tool, ctx, caller) = (by(name), kit.ctx.clone(), caller.clone());
            async move { tool.call(&ctx, &caller, "x", &args).await }
        };

        let r = call("pause_agent", json!({"agent": "builder-01", "reason": "loops"})).await;
        assert!(!r.is_error, "{}", r.content);
        let r = call("message_agent", json!({"agent": "builder-01", "text": "read the test first"})).await;
        assert!(!r.is_error);
        assert!(call("pause_agent", json!({"agent": "ghost", "reason": "x"})).await.is_error);
        // What it handed in is with the machine: a pause would throw that away.
        let doing = async |doing: &str| {
            kit.ctx.store.set_agent_activity("builder-01", AgentState::Tool, doing).await.unwrap();
        };
        doing("finish: the auditor reads it").await;
        let r = call("pause_agent", json!({"agent": "builder-01", "reason": "stale"})).await;
        assert!(r.is_error && r.content.contains("Its answer comes by itself"), "{}", r.content);
        doing("shell: make").await;
        // Workers are paused for how they work, never to save spend: budgets and caps carry that.
        let r = call("pause_agent", json!({"agent": "builder-01", "reason": "Throttling spend near the $5 cap"})).await;
        assert!(r.is_error && r.content.contains("never to save spend"), "{}", r.content);
        assert_eq!(
            kit.control.calls(),
            ["pause builder-01 overseer: loops", "message builder-01 [overseer] read the test first"]
        );

        assert!(call("set_priority", json!({"task": "T-001", "priority": "urgent"})).await.is_error);
        assert!(!call("set_priority", json!({"task": "T-001", "priority": "path"})).await.is_error);
        assert_eq!(kit.ctx.store.task("T-001").await.unwrap().unwrap().priority, "path");

        assert!(call("set_phase", json!({"phase": "party"})).await.is_error);
        assert!(!call("set_phase", json!({"phase": "build"})).await.is_error);
        assert_eq!(kit.ctx.store.current_run("demo").await.unwrap().phase, "build");

        let split = call("split_task", json!({"task": "T-001", "instructions": "parser and loader"}));
        let (r, req) = tokio::join!(split, answer(&mut replans, NEXT));
        assert!(!r.is_error, "{}", r.content);
        let split_task = kit.ctx.store.task("T-001").await.unwrap().unwrap();
        assert_eq!(split_task.state, TaskState::Ready);
        assert!(!split_task.data.repair_pending, "agents may take it until its planner starts");
        assert!(req.reason.contains("parser and loader"));
        assert_eq!(req.kind, PlanKind::Split { target: "T-001".into() });
        assert!(req.is_repair());

        let r = call("retire_task", json!({"task": "T-001", "reason": "main does it already"})).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(kit.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Replaced);

        let flag = json!({"matter": "security", "title": "Needs a key", "detail": "no API key"});
        assert!(!call("flag_owner", flag).await.is_error);
        let flagged = kit.ctx.store.notable_events(10).await.unwrap();
        assert!(flagged.iter().any(|e| e.kind == "owner" && e.level == Level::Warn && e.title == "Needs a key"));
        assert_eq!(flagged[0].subject, "security", "a flag carries its matter");
        let question = json!({"matter": "scope", "title": "Decide whether to let M1 continue"});
        let r = call("flag_owner", question).await;
        assert!(r.is_error && r.content.contains("ask_owner"), "a flag asks nothing: {}", r.content);
        let machine = json!({"matter": "scope", "title": "builder-03 keeps failing its shell"});
        assert!(call("flag_owner", machine).await.is_error, "the machine's own work never reaches the owner");

        let r = call("finish_review", json!({"summary": "fine"})).await;
        assert!(r.end && !r.is_error);
    }

    /// A task left running under an agent that was paused or failed cannot be split while it
    /// reads as running: splitting takes it off its agent and holds it for the re-plan.
    #[tokio::test]
    async fn split_task_takes_a_running_task_off_its_agent() {
        let kit = Kit::new().await;
        let id = kit.add_task("Big task").await;
        kit.add_agent("builder-01").await;
        let data = kit.ctx.store.task(&id).await.unwrap().unwrap().data;
        assert!(kit.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        kit.ctx.store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
        kit.ctx.store.set_agent_hold("builder-01", AgentState::Paused, "watchdogs: stuck").await.unwrap();
        let (overseer, mut replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "split_task").unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let args = json!({"task": id, "instructions": "smaller pieces"});
        let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(kit.control.calls(), ["release builder-01 T-001"]);
        let t = kit.ctx.store.task(&id).await.unwrap().unwrap();
        assert_eq!((t.state, t.owner), (TaskState::Ready, None), "the split holds the task off dispatch, not paused");
        assert!(t.data.repair_pending);
        assert!(req.reason.contains("smaller pieces"));
        assert_eq!(req.kind, PlanKind::Split { target: id.clone() });
        // A task in the merge gate still cannot be split.
        kit.ctx.store.set_task_state(&id, TaskState::Gate, None).await.unwrap();
        let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "again"})).await;
        assert!(r.is_error && r.content.contains("merge gate"), "{}", r.content);
    }

    /// The machine itself gives the test of an outcome to the next writer.
    #[tokio::test]
    async fn a_task_that_writes_a_test_is_never_split_or_reissued() {
        let kit = Kit::new().await;
        let task = andaime_store::NewTask {
            key: "test".into(),
            cluster: "study".into(),
            title: "Write the test of A2".into(),
            kind: "research".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: andaime_store::TaskData { outcome: Some("A2".into()), ..Default::default() },
        };
        let id = kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
        let (overseer, _replans) = kit.overseer();
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        for tool in tools(&overseer, &kit.ctx.settings) {
            if ["split_task", "reissue_task"].contains(&tool.spec().name.as_str()) {
                let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "smaller"})).await;
                assert!(r.is_error && r.content.contains("writes the test of A2"), "{}", r.content);
            }
        }
        assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Ready);
    }

    /// A running task with open helper children cannot be split; once the helper closes, the
    /// split request is accepted.
    #[tokio::test]
    async fn split_task_refuses_a_parent_with_open_helpers() {
        let kit = Kit::new().await;
        let id = kit.add_task("Parent").await;
        let child = kit
            .ctx
            .store
            .add_tasks(
                kit.ctx.run_id,
                vec![andaime_store::NewTask {
                    key: String::new(),
                    cluster: "core".into(),
                    title: "Helper".into(),
                    kind: "research".into(),
                    priority: "normal".into(),
                    deps: Vec::new(),
                    data: andaime_store::TaskData { parent: Some(id.clone()), spawn_depth: 1, ..Default::default() },
                }],
            )
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        let (overseer, mut replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "split_task").unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "smaller pieces"})).await;
        assert!(r.is_error && r.content.contains(&child) && r.content.contains("open helper tasks"), "{}", r.content);
        assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Ready, "nothing changed");
        kit.ctx.store.set_task_state(&child, TaskState::Merged, None).await.unwrap();
        let args = json!({"task": id, "instructions": "smaller pieces"});
        let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Ready);
        assert!(req.reason.contains("smaller pieces"));
    }

    /// The overseer took running tasks off agents that were getting on: 85 sessions a day ended
    /// so, with their work lost.
    #[tokio::test]
    async fn a_task_whose_agent_makes_progress_is_neither_split_nor_reissued() {
        let kit = Kit::new().await;
        let id = kit.add_task("Big task").await;
        kit.add_agent("builder-01").await;
        let store = &kit.ctx.store;
        let data = store.task(&id).await.unwrap().unwrap().data;
        assert!(store.claim_task(&id, "builder-01", data).await.unwrap());
        store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
        store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
        store.start_agent_session("builder-01", "task", Some(&id), "packet").await.unwrap();
        let (overseer, mut replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        for name in ["split_task", "reissue_task"] {
            let tool = tools.iter().find(|t| t.spec().name == name).unwrap();
            let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "instructions": "do less"})).await;
            assert!(r.is_error && r.content.contains("builder-01 makes progress"), "{name}: {}", r.content);
            assert!(r.content.contains("`message_agent`"), "{name}: {}", r.content);
        }
        assert!(kit.control.calls().is_empty() && replans.try_recv().is_err());
        let t = store.task(&id).await.unwrap().unwrap();
        assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-01")));
        assert!(!t.data.repair_pending);
    }

    /// The tools called every request queued, whatever the plan master did with it.
    #[tokio::test]
    async fn the_overseer_hears_what_became_of_its_plan_requests() {
        let kit = Kit::new().await;
        let (overseer, mut replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "replan").unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let args = json!({"instructions": "add X", "cluster": "core"});
        for (queued, refused, says) in [
            (NEXT, false, "Queued: a re-plan of `core` is next."),
            (Queued::Waiting { behind: 2 }, false, "waits behind 2 other"),
            (Queued::Joined, false, "was waiting already, and has your instructions now"),
            (Queued::NoRoom, true, "not queued"),
            (Queued::Running, true, "not queued: a planner works on"),
            (Queued::Full, true, "not queued: as many plans wait as may"),
        ] {
            let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, queued));
            assert!(r.is_error == refused && r.content.contains(says), "{queued:?}: {}", r.content);
            assert_eq!((&req.kind, req.cluster.as_deref()), (&PlanKind::OverseerReplan, Some("core")));
        }
        let r = tool.call(&kit.ctx, &caller, "x", &json!({"instructions": "add X", "cluster": "party"})).await;
        assert!(r.is_error && r.content.contains("the clusters are core, study"), "{}", r.content);
    }

    #[tokio::test]
    async fn the_third_reissue_of_a_task_is_refused() {
        let kit = Kit::new().await;
        let id = kit.add_task("Wrong packet").await;
        let (overseer, mut replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let args = json!({"task": id, "instructions": "mend it"});
        // One that was not queued does not count.
        for queued in [NEXT, Queued::Full, Queued::Joined] {
            let tool = by("reissue_task");
            tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, queued));
        }
        let r = by("reissue_task").call(&kit.ctx, &caller, "x", &args).await;
        assert!(r.is_error && r.content.contains("Retire it"), "{}", r.content);
        assert!(replans.try_recv().is_err(), "nothing was sent");
        let tool = by("split_task");
        let (r, _) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
        assert!(!r.is_error, "it may still be split: {}", r.content);
    }

    /// `reissue_task` queues a structured Reissue request (not a plain replan) and leaves a ready
    /// task to the agents until its planner starts. Only a stuck running one is taken off its
    /// agent and held at once, and let go again if the request cannot be sent.
    #[tokio::test]
    async fn reissue_task_queues_structured_reissue_without_pausing_and_releases_on_send_failure() {
        let kit = Kit::new().await;
        let id = kit.add_task("Stuck task").await;
        let (overseer, mut replans) = kit.overseer();
        let tools = tools(&overseer, &kit.ctx.settings);
        let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "reissue_task").unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let args = json!({"task": id, "instructions": "fix the packet"});
        let (r, req) = tokio::join!(tool.call(&kit.ctx, &caller, "x", &args), answer(&mut replans, NEXT));
        assert!(!r.is_error, "{}", r.content);
        let t = kit.ctx.store.task(&id).await.unwrap().unwrap();
        assert_eq!(t.state, TaskState::Ready, "a reissued ready task is not paused");
        assert!(!t.data.repair_pending, "nor held while its request waits");
        assert!(req.reason.contains("fix the packet"));
        assert_eq!(req.kind, PlanKind::Reissue { targets: vec![id.clone()] });
        // Drop the receiver: the request cannot be sent, so the hold of a stuck task is released.
        drop(replans);
        kit.add_agent("builder-01").await;
        assert!(kit.ctx.store.claim_task(&id, "builder-01", t.data).await.unwrap());
        kit.ctx.store.set_agent_hold("builder-01", AgentState::Paused, "watchdogs: stuck").await.unwrap();
        let r = tool.call(&kit.ctx, &caller, "y", &args).await;
        assert!(r.is_error && r.content.contains("plan master is not running"), "{}", r.content);
        assert_eq!(kit.control.calls(), ["release builder-01 T-001"]);
        let t = kit.ctx.store.task(&id).await.unwrap().unwrap();
        assert_eq!(t.state, TaskState::Ready);
        assert!(!t.data.repair_pending, "a failed queue attempt does not leave the task held");
    }

    /// Rule 4 of a run's end: without a done-test the overseer ends the run, never while a task
    /// is open, and once it is done the overseer reviews and re-plans no more.
    /// A project with outcomes is done when they work, and asks for its work itself.
    #[tokio::test]
    async fn outcomes_end_the_run_and_a_replan_adds_one_task() {
        let kit = Kit::new().await;
        let (overseer, mut replans) = kit.overseer();
        let data = andaime_store::OutcomeData { says: "A link is made short".into(), ..Default::default() };
        kit.ctx.store.put_outcome("demo", "A", 1, data).await.unwrap();
        let settings = RunSettings { done_test: None, ..(*kit.ctx.settings).clone() };
        let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        let packet = review_packet(&ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap();
        assert!(packet.contains("A link is made short") && !packet.contains("call `finish_run`"), "{packet}");

        let tools = tools(&overseer, &ctx.settings);
        let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let id = kit.add_task("Parse the config").await;
        ctx.store.set_task_state(&id, TaskState::Merged, None).await.unwrap();
        let r = by("finish_run").call(&ctx, &caller, "x", &json!({"summary": "Done."})).await;
        assert!(r.is_error && r.content.contains("not tried on it: A."), "{}", r.content);
        assert!(!ctx.store.run_by_id(ctx.run_id).await.unwrap().unwrap().is_done());

        let args = json!({"instructions": "The lint job is broken"});
        let replan = by("replan");
        let (r, asked) = tokio::join!(replan.call(&ctx, &caller, "x", &args), answer(&mut replans, NEXT));
        assert!(!r.is_error, "{}", r.content);
        assert_eq!((asked.max_tasks, asked.kind), (1, PlanKind::OverseerReplan));
    }

    #[tokio::test]
    async fn finish_run_ends_a_run_without_a_done_test_only_when_no_task_is_open() {
        let kit = Kit::new().await;
        let (overseer, _replans) = kit.overseer();
        let names = |s: &RunSettings| tools(&overseer, s).iter().map(|t| t.spec().name).collect::<Vec<_>>();
        assert!(!names(&kit.ctx.settings).contains(&"finish_run".to_owned()), "a done-test ends this project's run");
        let settings =
            RunSettings { done_test: None, flow: crate::run::FlowSettings::default(), ..(*kit.ctx.settings).clone() };
        let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        assert_eq!(names(&ctx.settings).last().map(String::as_str), Some("finish_run"));
        let digest = review_packet(&ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap();
        assert!(digest.contains("call `finish_run`"), "{digest}");

        let id = kit.add_task("Parse the config").await;
        let tools = tools(&overseer, &ctx.settings);
        let by = |name: &str| Arc::clone(tools.iter().find(|t| t.spec().name == name).unwrap());
        let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
        let args = json!({"summary": "A link shortener with its tests."});
        let r = by("finish_run").call(&ctx, &caller, "x", &args).await;
        assert!(r.is_error && !r.end && r.content.contains("1 task(s) are still open (T-001)"), "{}", r.content);
        assert!(!ctx.store.run_by_id(ctx.run_id).await.unwrap().unwrap().is_done());
        assert!(!ctx.shutdown.is_cancelled());

        ctx.store.set_task_state(&id, TaskState::Merged, None).await.unwrap();
        let mut events = ctx.events.subscribe();
        let r = by("finish_run").call(&ctx, &caller, "x", &args).await;
        assert!(!r.is_error && r.end, "{}", r.content);
        let run = ctx.store.run_by_id(ctx.run_id).await.unwrap().unwrap();
        assert!(run.is_done());
        assert_eq!(run.done_summary.as_deref(), Some("A link shortener with its tests."));
        assert_eq!(run.done_commit, None, "the repository has no commit");
        assert_eq!(events.try_recv().unwrap(), RunEvent::Run);
        assert!(ctx.shutdown.is_cancelled(), "the run's own stop fires: its loops end");
        let ends: Vec<_> =
            ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.title == "Run done").collect();
        assert_eq!(ends.len(), 1);
        assert_eq!((ends[0].level, ends[0].kind.as_str()), (Level::Info, "run"));
        let again = by("finish_run").call(&ctx, &caller, "x", &args).await;
        assert!(!again.is_error && again.end, "a repeat after a restart ends nothing twice");
        assert_eq!(ctx.store.recent_events(20).await.unwrap().iter().filter(|e| e.title == "Run done").count(), 1);

        let r = by("replan").call(&ctx, &caller, "x", &json!({"instructions": "more"})).await;
        assert!(r.is_error && r.content.contains("the run is done"), "{}", r.content);

        // The overseer's loop, started on the done run (as by a restart), reviews nothing.
        let live = RunCtx { shutdown: tokio_util::sync::CancellationToken::new(), ..ctx.clone() };
        let task = tokio::spawn(run_overseer(live.clone(), overseer));
        live.emit(RunEvent::Escalation { agent: "gate".into(), reason: "look".into() });
        tokio::time::timeout(PATIENCE, task).await.expect("the overseer stops on a done run").unwrap();
        assert_eq!(kit.script.requests(), 0, "no provider call after the run is done");
    }
}
