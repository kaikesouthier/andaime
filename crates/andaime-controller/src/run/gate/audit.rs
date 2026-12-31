//! The audit lens: a one-task session of the audit master on the merged tree. It reads the
//! task packet and the diff, may read files in its own checkout (the dedicated clean audit
//! checkout on workers with guarded repo actions, else the gate checkout) and nowhere else with
//! the read-only worker tools, and answers with `verdict`.

mod clock;
mod host;
mod packet;
mod told;
mod workspace;

pub(crate) use clock::{Time, bounded};
pub(crate) use host::AuditJournal;
pub(crate) use workspace::workspace;

use super::{GateExec, sources};
use crate::run::plan::control_priority;
use crate::run::prove::kept;
use crate::run::verdict::{Verdict, VerdictTool};
use crate::run::{Caller, ControllerTool, ModelRole, RunCtx, Unavailable, skills};
use andaime_agent::{Ended, Role, Saved, Session, Spec, Ticket, system_prompt};
use andaime_store::{Level, NewEvent, TaskRow};
use host::AuditHost;
use packet::{Beside, changed_files, packet, patch_of};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use workspace::workspace_rules;

/// The worker tools the audit may use: they only read.
pub const AUDIT_TOOLS: [&str; 4] = ["read", "grep", "glob", "list"];
/// The tool that shows the audit a page of the merged tree, on workers whose gate checkouts have
/// sandboxes: it builds and serves the project in there.
const LOOK: &str = "look";
/// The tool that reads a page of the web, for what is judged by a public description.
const WEB: &str = crate::run::host::WEB_FETCH;
/// Good turns an audit may take, at most.
const MAX_AUDIT_TURNS: u32 = 30;
/// Budget of one audit, without its waiting for a model: a stalled model or workspace ends as NoVerdict (never an
/// approval), so one audit cannot hold a batch or queue tail forever. Integration request:
/// expose `[project.gate] audit_timeout_secs` (0 = old unlimited) and `audit_max_turns`.
const AUDIT_WALL_BUDGET: Duration = Duration::from_secs(450);
/// The same for a change that shows on a page: building and looking takes its time too.
const LOOKING_WALL_BUDGET: Duration = Duration::from_secs(900);
/// The last third of its time is for the verdict: an auditor is told so, since one that reads on to
/// the end leaves nothing behind, and the next one reads all of it from the start again.
const FOR_THE_VERDICT: u32 = 3;
/// What it is told then.
const TIME_IS_UP: &str = "[andaime] Your time for this is nearly over. Read nothing more: call `verdict` now, with \
                          what you have seen. Without a verdict all of it is read again from the start. If something \
                          that matters is not checked, send it back and name exactly what you could not confirm.";
/// How long a cancelled or timed-out session gets to return after its tokens fire.
const AUDIT_STOP_GRACE: Duration = Duration::from_secs(2);
/// A read-only tool call gets this long.
pub(crate) const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// How the audit ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Audit {
    Approve,
    SendBack(Vec<String>),
    /// No audit model is configured: the change merges on its checks alone, and an event
    /// says why.
    Skipped(String),
    /// The audit model cannot be used now (its budget for the day is spent): the gate waits.
    Unavailable(String),
    /// The session ended without a verdict (out of turns, parked by the ladder, its journal
    /// failed). The change does not merge on that: the gate audits again, then holds it.
    NoVerdict(String),
    /// The worker with the audit's checkout left: the attempt goes on on another one.
    WorkerGone(String),
    /// The controller is stopping.
    Stopped,
}

/// What the audit reviews.
pub(super) struct Review<'a> {
    pub task: &'a TaskRow,
    /// The diff action's answer.
    pub diff: &'a serde_json::Value,
    /// The commits it lies between: main without the change, and with it.
    pub between: (&'a str, &'a str),
    /// The checks that passed, by name.
    pub checks: Vec<String>,
    /// The gate entry it is for.
    pub entry: i64,
    pub worker: &'a str,
    /// The gate checkout, relative to the worker's workspace.
    pub cwd: &'a str,
    /// Exec ids of the audit's tool calls start with this.
    pub exec_prefix: String,
    /// The audit session's number, for its exec ids.
    pub session: u32,
}

/// What the auditor is asked, and where it may look.
pub(crate) struct Question<'a> {
    /// What it is about, for the model's queue.
    pub what: String,
    pub task: &'a str,
    /// Its whole first message.
    pub asked: String,
    pub worker: &'a str,
    /// The checkout it reads in, relative to the worker's workspace.
    pub cwd: &'a str,
    /// Exec ids of its tool calls start with this.
    pub exec_prefix: String,
    pub session: u32,
    /// The files that show on a page, which it has to look at before it approves.
    pub pages: Vec<String>,
    pub can_look: bool,
    /// It judges how `pages`, addresses then, look: without a picture there is no verdict.
    pub must_see: bool,
    /// It may read pages of the web.
    pub web: bool,
    /// What the project asks for, as far as it is about this.
    pub standards: Option<andaime_agent::Playbook>,
    /// The role card its session speaks under: the gate's auditor, or the critic, test reviewer or
    /// doubt judge that asks a question of finished work.
    pub role: Role,
    pub budget: Duration,
    /// The agent whose call waits for the answer: its row says so meanwhile, or it looks stuck.
    pub asker: Option<&'a str>,
}

/// What an approval was given for: the task branch's head and everything the auditor was handed
/// (the task's packet and the change as it applies to main). While both stay the same, a new
/// attempt asks the same question, and the answer it already has stands. What the builder said beside it
/// changes nothing of what was approved.
#[must_use]
pub(super) fn digest(head: &str, task: &TaskRow, diff: &serde_json::Value, checks: &[String]) -> String {
    let mut unsaid = task.clone();
    unsaid.data.result = None;
    let mut asked = format!("audit1\0{head}\0{}", packet(&unsaid, diff, checks, &[], &Beside::default()));
    for (outcome, why) in kept::claims(task) {
        let _ = write!(asked, "\0{outcome}\0{why}"); // an approval from before it said so does not cover this
    }
    hex::encode(Sha256::digest(asked.as_bytes()))
}

/// Runs the audit lens to its verdict. `cancel` stops it promptly (the attempt's checks failed,
/// so the audit is no longer useful); the wall-clock budget ends it as `NoVerdict`, never an
/// approval, after which the gate retries once and then holds the entry. With the verdict come the
/// remarks beside it.
pub(super) async fn audit(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    review: Review<'_>,
    cancel: &CancellationToken,
) -> (Audit, Vec<String>) {
    // What the change shows on a page, if this worker can show it.
    let can_look = exec.worker_info(review.worker).is_some_and(|w| w.look) && exec.sandboxed(review.worker, review.cwd);
    let pages = if can_look { ctx.settings.pages.of(changed_files(review.diff)) } else { Vec::new() };
    let budget = if pages.is_empty() { AUDIT_WALL_BUDGET } else { LOOKING_WALL_BUDGET };
    let changed: Vec<String> = changed_files(review.diff).into_iter().map(str::to_owned).collect();
    let beside = Beside::of(ctx, &review, !pages.is_empty(), &changed).await;
    let asked = packet(review.task, review.diff, &review.checks, &pages, &beside);
    // Whoever is asked about pages has to open them: from memory an auditor says what is not there.
    let web = sources::named(patch_of(review.diff)) || !beside.rounds.is_empty();
    let verdict = Arc::new(VerdictTool::of_change(pages.clone()));
    let question = Question {
        what: format!("{} audit", review.task.id),
        task: &review.task.id,
        asked,
        worker: review.worker,
        cwd: review.cwd,
        exec_prefix: review.exec_prefix,
        session: review.session,
        pages,
        can_look,
        must_see: false,
        web,
        standards: skills::standards_of(ctx, review.task, &changed).await,
        role: Role::Auditor,
        budget,
        asker: None,
    };
    let audit = hear(ctx, exec, question, &verdict, cancel).await;
    (audit, verdict.remarks())
}

/// Asks the auditor one question and returns its verdict. Stops as [`audit`] says.
pub(crate) async fn judge(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    q: Question<'_>,
    cancel: &CancellationToken,
) -> Audit {
    let pages = q.pages.clone();
    let verdict = if q.must_see { VerdictTool::of_looks(pages) } else { VerdictTool::of_pages(pages) };
    let verdict = Arc::new(verdict.with_role(q.role));
    hear(ctx, exec, q, &verdict, cancel).await
}

/// The same with a `verdict` of the asker's own: with the answer comes what is remarked beside it.
pub(crate) async fn judge_and_remark(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    q: Question<'_>,
    verdict: VerdictTool,
    cancel: &CancellationToken,
) -> (Audit, Vec<String>) {
    let verdict = Arc::new(verdict.with_role(q.role));
    let audit = hear(ctx, exec, q, &verdict, cancel).await;
    (audit, verdict.remarks())
}

/// Runs the session of one question, whose answer goes to `verdict`.
async fn hear(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    q: Question<'_>,
    verdict: &Arc<VerdictTool>,
    cancel: &CancellationToken,
) -> Audit {
    let routes = match ctx.models.routes(ModelRole::Audit) {
        Ok(r) => r,
        Err(e @ Unavailable::NotConfigured(_)) => return Audit::Skipped(format!("no audit model: {e}")),
        Err(e) => return Audit::Unavailable(e.to_string()),
    };
    let workspace = match workspace(ctx, exec, (q.worker, q.cwd, &q.exec_prefix)).await {
        Ok(workspace) => workspace,
        Err(why) => return Audit::NoVerdict(format!("the audit workspace could not be resolved: {why}")),
    };
    let rules = match workspace_rules(&workspace, &[]) {
        Ok(rules) => rules,
        Err(why) => return Audit::NoVerdict(why),
    };
    let usual = !ctx.settings.only_reads();
    let (can_look, web, budget) = (q.can_look && usual, q.web && usual, q.budget);
    let mut tools: Vec<_> = andaime_tools::Registry::standard()
        .specs()
        .into_iter()
        .filter(|s| AUDIT_TOOLS.contains(&s.name.as_str()) || (can_look && s.name == LOOK) || (web && s.name == WEB))
        .collect();
    tools.push(verdict.spec());
    let spec = Spec {
        agent: ctx.names.auditor(),
        session: q.session,
        role: q.role,
        system: system_prompt(q.role, q.standards.as_ref()),
        tools,
        parallel: AUDIT_TOOLS.iter().map(|t| (*t).to_owned()).collect::<HashSet<_>>(),
        // Reads stay in the audit checkout. The audit has no writing tool, so no lease applies.
        rules,
        ladder: ctx.settings.ladder,
        compact_at_pct: ctx.settings.compact_at_pct,
        max_turns: ctx.settings.max_turns.clamp(1, MAX_AUDIT_TURNS),
        // Like the plan master's: behind the workers while masters run on their model.
        ticket: Ticket {
            agent: ctx.names.auditor(),
            what: q.what,
            priority: control_priority(ctx.models.as_ref()),
            unblocks: 0,
        },
    };
    let gone = CancellationToken::new();
    let host = AuditHost {
        ctx: ctx.clone(),
        exec: Arc::clone(exec),
        verdict: Arc::clone(verdict),
        worker: q.worker.to_owned(),
        cwd: q.cwd.to_owned(),
        prefix: q.exec_prefix,
        can_look,
        web,
        gone: gone.clone(),
        caller: Caller { agent: ctx.names.auditor(), session: q.session, role: q.role, task: Some(q.task.to_owned()) },
    };
    let journal = AuditJournal { models: Arc::clone(&ctx.models), asker: q.asker.map(|a| (ctx.clone(), a.to_owned())) };
    let time = Time::new(budget, budget / FOR_THE_VERDICT, TIME_IS_UP);
    let journal = time.over(Arc::new(journal));
    let session = Session::new(spec, routes, Arc::new(host), journal, Saved::new(q.asked));
    let ended = bounded(ctx, session, &time, cancel, &gone).await;
    if verdict.verdict().is_some() && !verdict.stands() {
        return Audit::NoVerdict("no page came up, so nobody saw how it looks".into());
    }
    match (verdict.verdict(), ended) {
        (Some(Verdict::Approve), _) => {
            if let Some(why) = verdict.unseen() {
                approved_unseen(ctx, q.task, &why).await;
            }
            Audit::Approve
        }
        (Some(Verdict::SendBack { reasons }), _) => Audit::SendBack(reasons),
        (None, None) if cancel.is_cancelled() => Audit::Stopped,
        (None, _) if gone.is_cancelled() => {
            Audit::WorkerGone(format!("the gate worker {} left during the audit", q.worker))
        }
        (None, None) => Audit::NoVerdict(format!("the audit exceeded its {} s wall budget", budget.as_secs())),
        (None, Some(Ended::Stopped)) => Audit::Stopped,
        (None, Some(other)) => Audit::NoVerdict(format!("the audit ended without a verdict: {other:?}")),
    }
}

/// Tells the owner that a change to page files merges although no `look` could show it.
async fn approved_unseen(ctx: &RunCtx, task: &str, why: &str) {
    let event = NewEvent {
        level: Level::Warn,
        kind: "gate",
        subject: task.to_owned(),
        title: format!("{task} was approved without being seen: no page shows it"),
        detail: why.to_owned(),
        link: "gate",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(%task, error = %e, "could not record an unseen approval");
    }
}

#[cfg(test)]
#[path = "audit_tests.rs"]
mod tests;
