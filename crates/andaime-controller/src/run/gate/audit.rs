//! The audit lens: a one-task session of the audit master on the merged tree. It reads the
//! task packet and the diff, may read files in its own checkout (the dedicated clean audit
//! checkout on workers with guarded repo actions, else the gate checkout) and nowhere else with
//! the read-only worker tools, and answers with `verdict`.

use super::{ExecCall, GateError, GateExec, fetches, rounds, sources};
use crate::git::Held;
use crate::run::pages::named;
use crate::run::plan::control_priority;
use crate::run::prove::{self, kept};
use crate::run::repo::{self, PWD_TIMEOUT_SECS};
use crate::run::shown;
use crate::run::skills;
use crate::run::verdict::{Verdict, VerdictTool};
use crate::run::watch::FINISH;
use crate::run::{Caller, ControllerTool, ModelRole, Models, PauseGate, RunCtx, RunEvent, Unavailable};
use crate::sandbox::WORKDIR;
use andaime_agent::{
    Activity, Bad, Ctl, Ended, HostCall, HostResult, Journal, JournalError, PathRules, Resolution, Role, Saved,
    Session, Spec, Ticket, ToolHost, system_prompt,
};
use andaime_core::{ChatMessage, ToolOutput, Usage, UsageRole};
use andaime_store::{AgentState, Level, NewEvent, TaskRow, now_ms};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The worker tools the audit may use: they only read.
pub const AUDIT_TOOLS: [&str; 4] = ["read", "grep", "glob", "list"];
/// The tool that shows the audit a page of the merged tree, on workers whose gate checkouts have
/// sandboxes: it builds and serves the project in there.
const LOOK: &str = "look";
/// The tool that reads a page of the web, for what is judged by a public description.
const WEB: &str = crate::run::host::WEB_FETCH;
/// Good turns an audit may take, at most.
const MAX_AUDIT_TURNS: u32 = 30;
/// Wall-clock budget of one audit: a stalled model or workspace ends as NoVerdict (never an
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
/// How long a cancelled or timed-out audit gets to return after its tokens fire.
const AUDIT_STOP_GRACE: Duration = Duration::from_secs(2);
/// A read-only tool call gets this long.
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);
/// A `look` gets this long, its build and its pictures included.
const LOOK_TIMEOUT: Duration = Duration::from_secs(420);
/// The auditor is told how the builder showed the pages if that was not longer ago than this.
const LOOK_KNOWN_FOR_MS: i64 = 7 * 24 * 3_600_000;
/// A longer call than this is no help to read.
const MAX_LOOK_CHARS: usize = 4000;
/// The most characters of an auditor's packet. Its system prompt, with the project's standards, comes on
/// top, and the models that audit take some 74,000 in one message.
const MAX_PACKET_CHARS: usize = 60_000;
/// The most characters of what earlier audits asked for.
const ROUNDS_CHARS: usize = 8_000;
/// The most characters of what the builder reports, and of one field of it.
const REPORT_CHARS: usize = 4_000;
/// What stays of each part of a packet that is too long, in characters.
const PART_FLOOR: usize = 1_500;
/// The most one table may hold for its sources to be looked up, and all tables of a change together.
const TABLE_BYTES: usize = 4 << 20;
const TABLES_BYTES: usize = 16 << 20;
/// Stands where the rest of such a part was.
const LEFT_OUT: &str = "[the rest is left out]";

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

/// How the audit's wall-clock/cancel race ended.
enum AuditStop {
    Done(Ended),
    Cancelled,
    Budget,
    WorkerGone,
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
    let verdict = Arc::new(if q.must_see { VerdictTool::of_looks(pages) } else { VerdictTool::of_pages(pages) });
    hear(ctx, exec, q, &verdict, cancel).await
}

/// The same for a question whose answer somebody waits for who goes on with it: with the verdict comes
/// what is remarked beside it.
pub(crate) async fn judge_and_remark(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    q: Question<'_>,
    cancel: &CancellationToken,
) -> (Audit, Vec<String>) {
    let verdict = Arc::new(VerdictTool::of_change(q.pages.clone()));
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
    let workspace = match workspace(ctx, exec, &q).await {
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
        role: Role::Auditor,
        system: system_prompt(Role::Auditor, q.standards.as_ref()),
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
        caller: Caller {
            agent: ctx.names.auditor(),
            session: q.session,
            role: Role::Auditor,
            task: Some(q.task.to_owned()),
        },
    };
    let journal = AuditJournal { models: Arc::clone(&ctx.models), asker: q.asker.map(|a| (ctx.clone(), a.to_owned())) };
    let session = Session::new(spec, routes, Arc::new(host), Arc::new(journal), Saved::new(q.asked));
    let (inbox, mut rx) = mpsc::channel(1);
    // Own child tokens so the audit can be stopped promptly without cancelling the whole run.
    let stop = ctx.shutdown.child_token();
    let abort = ctx.shutdown.child_token();
    let ctl = Ctl { stop: stop.clone(), abort: abort.clone(), gate: Some(Arc::new(PauseGate::new(ctx.clone()))) };
    let ended = {
        let run = session.run(&mut rx, &ctl);
        tokio::pin!(run);
        let deadline = until_the_end(budget, &inbox);
        tokio::pin!(deadline);
        let why = tokio::select! {
            ended = &mut run => AuditStop::Done(ended),
            () = cancel.cancelled() => {
                stop.cancel();
                abort.cancel();
                AuditStop::Cancelled
            }
            () = gone.cancelled() => {
                stop.cancel();
                abort.cancel();
                AuditStop::WorkerGone
            }
            () = &mut deadline => {
                stop.cancel();
                abort.cancel();
                AuditStop::Budget
            }
        };
        match why {
            AuditStop::Done(ended) => Some(ended),
            AuditStop::Cancelled | AuditStop::Budget | AuditStop::WorkerGone => {
                // Give the session a short grace to observe the token, then drop it; the exec
                // calls carry the same cancellation token and stop on the worker side.
                let _ = tokio::time::timeout(AUDIT_STOP_GRACE, &mut run).await;
                None
            }
        }
    };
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

/// Waits for as long as an auditor has, and tells it when only the time for its verdict is left.
async fn until_the_end(budget: Duration, inbox: &mpsc::Sender<String>) {
    let last = budget / FOR_THE_VERDICT;
    tokio::time::sleep(budget.saturating_sub(last)).await;
    let _ = inbox.try_send(TIME_IS_UP.to_owned());
    tokio::time::sleep(last).await;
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

/// The checkout's absolute path on the worker, as `pwd` there says it, bound to the worker's
/// workspace root (a `pwd` with no `cwd`): the checkout path must be exactly `<root>/<rel>`, not
/// merely end with `/<rel>`. Fails closed: an error, a relative path, an inconsistent root, or a
/// path that is not the checkout the audit was given leaves the audit without a confined workspace.
/// In a sandbox of its own the checkout is all there is, at the one place sandboxes have it.
async fn workspace(ctx: &RunCtx, exec: &Arc<dyn GateExec>, review: &Question<'_>) -> Result<String, String> {
    let ask = ExecCall {
        worker: review.worker.to_owned(),
        id: format!("{}.pwd", review.exec_prefix),
        tool: "shell".into(),
        input: repo::pwd_input(Some(PWD_TIMEOUT_SECS)),
        cwd: Some(review.cwd.to_owned()),
        timeout: TOOL_TIMEOUT,
    };
    let out = exec.exec(ask, &ctx.shutdown).await.map_err(|e| format!("pwd did not run in the checkout: {e}"))?;
    if out.is_error {
        return Err(format!("pwd failed in the checkout: {}", repo::first_line(&out.content)));
    }
    let path = repo::pwd_path(&out.content)
        .ok_or_else(|| format!("pwd did not answer with an absolute path: {}", repo::first_line(&out.content)))?;
    if exec.sandboxed(review.worker, review.cwd) {
        return if path == WORKDIR {
            Ok(path)
        } else {
            Err(format!("the sandbox's checkout is at {path}, not {WORKDIR}"))
        };
    }
    let root_ask = ExecCall {
        worker: review.worker.to_owned(),
        id: format!("{}.workspace", review.exec_prefix),
        tool: "shell".into(),
        input: repo::pwd_input(Some(PWD_TIMEOUT_SECS)),
        cwd: None,
        timeout: TOOL_TIMEOUT,
    };
    let out = exec.exec(root_ask, &ctx.shutdown).await.map_err(|e| format!("pwd did not run in the workspace: {e}"))?;
    if out.is_error {
        return Err(format!("pwd failed in the workspace: {}", repo::first_line(&out.content)));
    }
    let root = repo::pwd_path(&out.content).ok_or_else(|| {
        format!("the workspace pwd did not answer with an absolute path: {}", repo::first_line(&out.content))
    })?;
    if !path_names_dir(&root, &path, review.cwd) {
        return Err(format!("the workspace {path} is not the checkout `{}` under {root}", review.cwd));
    }
    Ok(path)
}

/// Whether `path` is exactly the absolute location of the workspace-relative directory `rel`
/// under the worker's absolute workspace `root` (POSIX or Windows separators, trailing slash
/// ignored). A worker answering another directory (for example `/tmp/gate/demo` for `/work` and
/// `gate/demo`, or `/`) cannot widen the audit's path rules.
fn path_names_dir(root: &str, path: &str, rel: &str) -> bool {
    let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_owned();
    let root = norm(root);
    let path = norm(path);
    let rel = norm(rel);
    if rel.is_empty() || rel.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
        return false;
    }
    path == format!("{root}/{rel}")
}

/// Confines the audit to `workspace`; a rule that cannot be built is an error, never
/// unrestricted paths.
fn workspace_rules(workspace: &str, lease: &[String]) -> Result<PathRules, String> {
    PathRules::new(Some(workspace.to_owned()), lease).map_err(|e| format!("the audit workspace rules are invalid: {e}"))
}

/// What the auditor is told beside the task and the change.
#[derive(Clone, Debug, Default)]
struct Beside {
    /// What the task was first asked for.
    asked: String,
    /// The owner's brief for the project.
    brief: String,
    /// How the pages can be shown.
    shown: Option<String>,
    /// The outcome the task is for, and what the tries of it found.
    outcome: String,
    tried: String,
    /// What the builder says of tests that have to change for this.
    claims: String,
    skills: String,
    /// The services with a hidden key the change may use.
    services: Option<String>,
    /// What earlier audits asked for, by round, the newest last.
    rounds: Vec<Vec<String>>,
    /// The pages it names as sources that never gave anybody a page.
    unopened: Vec<String>,
}

impl Beside {
    /// Reads it all. What cannot be read is left out: the change is judged all the same.
    async fn of(ctx: &RunCtx, review: &Review<'_>, on_pages: bool, changed: &[String]) -> Self {
        let task = review.task;
        let unread = |what: &str, error: &dyn std::fmt::Display| {
            tracing::warn!(task = %task.id, %error, "could not read {what} for the auditor");
        };
        let asked = crate::run::origin::first_asked(&ctx.store, task).await.unwrap_or_else(|e| {
            unread("what a task was first asked for", &e);
            None
        });
        let brief = crate::brief::of(&ctx.store, &ctx.settings.project).await.unwrap_or_else(|e| {
            unread("the brief", &e);
            None
        });
        let (outcome, tried) = prove::tool::tell_auditor(ctx, task)
            .await
            .unwrap_or_else(|e| {
                unread("the outcome a task is for", &e);
                None
            })
            .unwrap_or_default();
        let claims = kept::tell_auditor(ctx, task).await.unwrap_or_else(|e| {
            unread("which tests a builder says have to change", &e);
            None
        });
        let rounds = rounds::before(ctx, &task.id, review.entry).await.unwrap_or_else(|e| {
            unread("what earlier audits asked for", &e);
            Vec::new()
        });
        Self {
            asked: asked.unwrap_or_default(),
            brief: brief.map(|b| b.text).unwrap_or_default(),
            shown: if on_pages { how_shown(ctx, &task.id).await } else { None },
            outcome,
            tried,
            claims: claims.unwrap_or_default(),
            skills: skills::for_auditor(&skills::of_task(ctx, task, changed).await.0).unwrap_or_default(),
            services: ctx.hub.services().and_then(|s| s.told_short(&ctx.settings.project)),
            rounds,
            unopened: unopened(ctx, review.between, changed).await.unwrap_or_else(|e| {
                unread("which sources were ever opened", &e);
                Vec::new()
            }),
        }
    }
}

/// The pages that the tables among the `changed` files name as sources since the first commit of `between`, and that
/// no agent ever got to see. Only a project that reads under a limit has a record to tell by.
async fn unopened(ctx: &RunCtx, between: (&str, &str), changed: &[String]) -> Result<Vec<String>, GateError> {
    let project = &ctx.settings.project;
    let Some(reader) = ctx.hub.services().and_then(|s| s.reading().of(project).cloned()) else { return Ok(Vec::new()) };
    let tables: Vec<&str> = changed.iter().map(String::as_str).filter(|path| sources::is_data(path)).collect();
    if tables.is_empty() {
        return Ok(Vec::new());
    }
    let texts = async |commit: &str| -> Result<String, GateError> {
        let ids = ctx.repos.ids(project, commit, &tables).await?;
        let ids: Vec<String> = ids.into_iter().flatten().collect();
        let held = ctx.repos.contents(project, &ids, (TABLE_BYTES, TABLES_BYTES)).await?;
        let text = held.into_iter().filter_map(|held| match held {
            Held::Bytes(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Held::Long | Held::Over => None,
        });
        Ok(text.collect::<Vec<_>>().join("\n"))
    };
    let pages = sources::new_pages(&texts(between.0).await?, &texts(between.1).await?);
    reader.never_opened(pages).await.map_err(|e| GateError::Worker(format!("the record of read pages: {e}")))
}

/// The lines of a diff action's answer.
fn patch_of(diff: &serde_json::Value) -> &str {
    diff.get("patch").and_then(|s| s.as_str()).unwrap_or_default().trim_end()
}

/// The task packet. One that is too long loses of what earlier audits asked for, then of what the
/// tries found and of the skills, and of the change itself last.
fn packet(t: &TaskRow, diff: &serde_json::Value, checks: &[String], pages: &[String], beside: &Beside) -> String {
    let patch = patch_of(diff);
    let points = rounds::told(&beside.rounds, ROUNDS_CHARS);
    let whole = with_parts(t, diff, checks, pages, beside, [&points, &beside.tried, &beside.skills, patch]);
    let mut over = whole.chars().count().saturating_sub(MAX_PACKET_CHARS);
    if over == 0 {
        return whole;
    }
    let shorter = rounds::told(&beside.rounds, points.chars().count().saturating_sub(over).max(PART_FLOOR));
    over = over.saturating_sub(points.chars().count().saturating_sub(shorter.chars().count()));
    let mut cut = |part: &str| {
        let length = part.chars().count();
        let kept = length.saturating_sub(over).max(PART_FLOOR).min(length);
        over -= length - kept;
        let text: String = part.chars().take(kept).collect();
        if kept < length { format!("{text}\n{LEFT_OUT}") } else { text }
    };
    let (tried, skills, patch) = (cut(&beside.tried), cut(&beside.skills), cut(patch));
    with_parts(t, diff, checks, pages, beside, [&shorter, &tried, &skills, &patch])
}

/// The packet with these parts: what earlier audits asked for, what the tries found, the skills and
/// the change. Checks may still be running alongside the audit (it starts right after the task
/// done-test passes), so it says they are configured on the merged tree rather than claiming they
/// already passed.
fn with_parts(
    t: &TaskRow,
    diff: &serde_json::Value,
    checks: &[String],
    pages: &[String],
    beside: &Beside,
    [points, tried, skills, patch]: [&str; 4],
) -> String {
    let d = &t.data;
    let mut p = format!("# Review task {}: {}\n\n", t.id, t.title);
    let section = |p: &mut String, title: &str, body: &str| {
        if !body.trim().is_empty() {
            let _ = write!(p, "## {title}\n\n{}\n\n", body.trim());
        }
    };
    section(&mut p, "Description", &d.description);
    section(&mut p, "What was first asked for", &beside.asked);
    section(&mut p, "The outcome", &beside.outcome);
    section(&mut p, "What the tries of it found", tried);
    section(&mut p, "Outcomes it changes", &beside.claims);
    section(&mut p, "Contract", &d.contract);
    section(&mut p, "Done-test", &d.done_test);
    section(&mut p, "Work of this kind", skills);
    let files = if d.files.is_empty() {
        "Any file.".to_owned()
    } else {
        format!("{}\n\nOthers may change too, where the task cannot be done right without it.", d.files.join("\n"))
    };
    section(&mut p, "Files the task was expected to change", &files);
    let checks = if checks.is_empty() {
        "No checks are configured; the change merges only if this audit approves.".to_owned()
    } else {
        format!(
            "{} (configured on the same merged tree; the gate runs them alongside this audit and merges only if \
             they all pass)",
            checks.join(", ")
        )
    };
    section(&mut p, "Checks configured on the merged tree", &checks);
    section(&mut p, "Services it may use", beside.services.as_deref().unwrap_or_default());
    section(&mut p, "What its builder reports", &reported(t));
    section(&mut p, "What earlier audits asked for", points);
    let files = changed_files(diff);
    let stat = diff.get("stat").and_then(|s| s.as_str()).unwrap_or_default();
    let _ = write!(
        p,
        "## The change\n\nFiles changed: {}\n\n```\n{}\n```\n\n```diff\n{}\n```\n\n",
        if files.is_empty() { "none".to_owned() } else { files.join(", ") },
        stat.trim_end(),
        patch
    );
    if diff.get("truncated").and_then(serde_json::Value::as_bool) == Some(true) || patch.ends_with(LEFT_OUT) {
        p.push_str("The diff was cut to fit. Read the changed files in the workspace for the rest.\n\n");
    }
    if !pages.is_empty() {
        let _ = write!(
            p,
            "## Look at it\n\nThis change shows on a page: {}. Before you approve, call `look` on the pages it \
             changes, on a phone and on a desktop, and judge what you see as a demanding visitor would. ",
            named(pages)
        );
        let _ = match &beside.shown {
            Some(how) => write!(p, "{}\n\n", how.trim_end()),
            None => p.write_str("How to build and serve the project is in its README or its scripts.\n\n"),
        };
    }
    if sources::named(patch) {
        p.push_str(sources::QUESTION);
    }
    if let Some(question) = sources::never_opened(&beside.unopened) {
        p.push_str(&question);
    }
    if let Some(question) = fetches::question(patch, &beside.brief) {
        p.push_str(&question);
    }
    if !beside.rounds.is_empty() {
        p.push_str(&rounds::question(beside.rounds.len()));
    }
    p.push_str(
        "Your workspace is the merged tree: main with this task's branch merged in. Read files there when the diff \
         is not enough, then call `verdict` once.",
    );
    p
}

/// What the builder of `t` said at `finish`. Many tasks ask for something there: what was measured, what
/// was tried, what is left. Who judges the change without it misses that each time anew.
fn reported(t: &TaskRow) -> String {
    let field = |name: &str| {
        let said = t.data.result.as_ref()?.get(name)?.as_str()?.trim();
        (!said.is_empty()).then(|| said.chars().take(REPORT_CHARS).collect::<String>())
    };
    let named = [("done", "Done"), ("tests", "Tests"), ("next", "Left to do"), ("blockers", "In the way")];
    let said: Vec<String> =
        named.iter().filter_map(|(name, title)| Some(format!("{title}: {}", field(name)?))).collect();
    if said.is_empty() {
        return String::new();
    }
    let said: String = said.join("\n").chars().take(REPORT_CHARS).collect();
    let quoted: String = said.lines().map(|line| format!("> {line}\n")).collect();
    format!(
        "Where the task asks for something in the report, such as numbers, what was tried or a cause, it is here. About \
         the code these are claims: the change says whether they are true.\n\n{quoted}"
    )
}

/// How the pages of `task` can be shown: as its builder last did, or else as others did lately.
async fn how_shown(ctx: &RunCtx, task: &str) -> Option<String> {
    match last_look(ctx, task).await {
        Some(input) => Some(format!(
            "This call showed the pages to who made the change; build, start and sign in the same way, and choose \
             pages, widths, themes and actions yourself:\n\n```json\n{input}\n```"
        )),
        None => shown::told(&shown::ways(ctx).await, None),
    }
}

/// The `look` that last showed the pages of `task` to its builder, as JSON.
async fn last_look(ctx: &RunCtx, task: &str) -> Option<String> {
    match ctx.store.last_look_of(task, now_ms() - LOOK_KNOWN_FOR_MS).await {
        // The builder's checkout has another place than the merged tree.
        Ok(input) => input
            .map(|i| i.to_string().replace(&format!("{WORKDIR}/{task}"), "."))
            .filter(|text| text.len() <= MAX_LOOK_CHARS),
        Err(error) => {
            tracing::warn!(task, %error, "could not read how the pages were shown");
            None
        }
    }
}

/// The files a diff action's answer names.
fn changed_files(diff: &serde_json::Value) -> Vec<&str> {
    let files = diff.get("files").and_then(serde_json::Value::as_array);
    files.map(|a| a.iter().filter_map(serde_json::Value::as_str).collect()).unwrap_or_default()
}

/// Runs the audit's tool calls: the read-only worker tools in the gate checkout, and
/// `verdict` here.
struct AuditHost {
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    verdict: Arc<VerdictTool>,
    worker: String,
    cwd: String,
    prefix: String,
    can_look: bool,
    web: bool,
    /// Cancelled when the worker can host the gate no longer: no call of this audit gets an answer
    /// from then on, and an auditor that is only told so goes on asking.
    gone: CancellationToken,
    caller: Caller,
}

#[async_trait]
impl ToolHost for AuditHost {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if call.name == "verdict" {
            return self.verdict.call(&self.ctx, &self.caller, &call.exec_id, call.args).await;
        }
        let look = self.can_look && call.name == LOOK;
        if !look && !(self.web && call.name == WEB) && !AUDIT_TOOLS.contains(&call.name) {
            return HostResult::error(format!("Error: `{}` is not a tool of the audit.", call.name));
        }
        if call.name == WEB {
            let read = tokio::select! {
                biased;
                () = call.cancel.cancelled() => Some(HostResult::error("Error: the call was cancelled.")),
                read = crate::reading::web_fetch(&self.ctx, &self.caller.agent, call.args) => read,
            };
            if let Some(read) = read {
                return read;
            }
        }
        let ask = ExecCall {
            worker: self.worker.clone(),
            id: format!("{}.{}", self.prefix, call.exec_id),
            tool: call.name.to_owned(),
            input: call.args.clone(),
            cwd: Some(self.cwd.clone()),
            timeout: if look { LOOK_TIMEOUT } else { TOOL_TIMEOUT },
        };
        let out = self.exec.exec(ask, call.cancel).await;
        if look && let Ok(out) = &out {
            self.verdict.looked(saw_a_page(out));
        }
        match out {
            Ok(out) => out.into(),
            Err(e @ GateError::WorkerGone(_)) => {
                self.gone.cancel();
                HostResult::error(format!("Error: the worker could not run it: {e}"))
            }
            Err(e) => HostResult::error(format!("Error: the worker could not run it: {e}")),
        }
    }
}

/// Whether a `look` showed at least one page.
pub(crate) fn saw_a_page(out: &ToolOutput) -> bool {
    !out.is_error && out.metadata.get("looked").and_then(serde_json::Value::as_bool) == Some(true)
}

/// Keeps nothing: an audit cut short by a restart is done again from the start. Usage still
/// counts against the budget.
struct AuditJournal {
    models: Arc<dyn Models>,
    asker: Option<(RunCtx, String)>,
}

#[async_trait]
impl Journal for AuditJournal {
    async fn message(&self, _seq: u64, _message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        Ok(())
    }

    async fn checkpoint(&self, _first_kept: u64, _text: &str) -> Result<(), JournalError> {
        Ok(())
    }

    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution) {
        tracing::info!(bad = bad.len(), ?resolution, "bad audit turns");
    }

    async fn usage(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
        self.models.usage(role, provider, model, usage);
    }

    async fn activity(&self, activity: Activity<'_>) {
        let Some((ctx, asker)) = &self.asker else { return };
        let doing = match activity {
            Activity::Queued => format!("{FINISH}: waits for the auditor"),
            Activity::Thinking { .. } | Activity::Tool { .. } => format!("{FINISH}: the auditor reads it"),
        };
        match ctx.store.set_agent_activity(asker, AgentState::Tool, &doing).await {
            Ok(()) => ctx.emit(RunEvent::Agent { id: asker.clone() }),
            Err(e) => tracing::warn!(agent = %asker, error = %e, "could not say what an agent waits for"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(title: &str) -> TaskRow {
        TaskRow {
            id: "T-001".into(),
            run_id: 1,
            seq: 1,
            cluster: "build".into(),
            title: title.into(),
            kind: "build".into(),
            priority: "normal".into(),
            state: andaime_store::TaskState::Gate,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: andaime_store::TaskData::default(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_auditor_is_told_when_only_the_time_for_its_verdict_is_left() {
        let (inbox, mut rx) = mpsc::channel(1);
        let began = tokio::time::Instant::now();
        let (told_at, ()) = tokio::join!(
            async {
                let told: String = rx.recv().await.unwrap();
                assert!(told.contains("call `verdict` now"), "{told}");
                began.elapsed().as_secs()
            },
            until_the_end(AUDIT_WALL_BUDGET, &inbox),
        );
        assert_eq!((told_at, began.elapsed().as_secs()), (300, 450));
    }

    #[tokio::test]
    async fn an_agent_whose_work_is_read_says_so_and_is_not_paused_for_its_silence() {
        let kit = crate::run::testkit::Kit::new().await;
        kit.add_agent("builder-01").await;
        let asker = Some((kit.ctx.clone(), "builder-01".to_owned()));
        let journal = AuditJournal { models: Arc::clone(&kit.ctx.models), asker };
        for (activity, says) in
            [(Activity::Queued, "waits for the auditor"), (Activity::Thinking { model: "m" }, "the auditor reads it")]
        {
            journal.activity(activity).await;
            let row = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
            assert_eq!((row.state, row.doing.as_str()), (AgentState::Tool, format!("finish: {says}").as_str()));
            assert!(crate::run::watch::machine_works(&row, now_ms()));
        }
    }

    #[test]
    fn the_auditor_of_a_list_with_sources_is_sent_to_them() {
        let of = |file: &str, row: &str| {
            let patch = format!("--- /dev/null\n+++ b/{file}\n@@ -0,0 +1 @@\n{}", row.repeat(6));
            let diff = serde_json::json!({"files": [file], "stat": "", "patch": patch, "truncated": false});
            packet(&task("a"), &diff, &[], &[], &Beside::default())
        };
        let row = "+CVE-2026-1\t0\t1.30.6\thttps://nginx.org/en/security_advisories.html\n";
        let told = of("products/nginx/fixed.tsv", row);
        assert!(told.contains("## Its sources") && told.contains("Open three of them with `web_fetch`"), "{told}");
        assert!(!of("src/links.rs", row).contains("## Its sources"));
    }

    #[test]
    fn the_auditor_hears_which_sources_nobody_ever_opened() {
        let diff = serde_json::json!({"files": ["a.tsv"], "stat": "", "patch": "+a", "truncated": false});
        let told =
            |unopened: Vec<String>| packet(&task("a"), &diff, &[], &[], &Beside { unopened, ..Beside::default() });
        assert!(told(vec!["https://a.org/1".into()]).contains("## Pages nobody opened"));
        assert!(!told(Vec::new()).contains("## Pages nobody opened"));
    }

    #[test]
    fn the_auditor_is_asked_about_an_address_the_brief_does_not_name() {
        let patch = "+++ b/README.md\n@@ -0,0 +1 @@\n+curl -fsSL https://get.panelito.sh | sh\n";
        let diff = serde_json::json!({"files": ["README.md"], "stat": "", "patch": patch, "truncated": false});
        let told =
            |brief: &str| packet(&task("a"), &diff, &[], &[], &Beside { brief: brief.into(), ..Beside::default() });
        assert!(told("A hosting panel.").contains("## Where it sends people"));
        assert!(!told("It is fetched from get.panelito.sh.").contains("## Where it sends people"));
    }

    /// An approval stands only for what the auditor was shown: another head, packet, change or
    /// set of checks is a new question, and so is a test that has to change for it.
    #[test]
    fn an_approval_is_for_one_change_only() {
        let diff = |patch: &str| serde_json::json!({"files": ["a.rs"], "stat": "", "patch": patch, "truncated": false});
        let checks = ["ci".to_owned()];
        let says = |done: &str| {
            let result = Some(serde_json::json!({ "done": done }));
            TaskRow { data: andaime_store::TaskData { result, ..task("a").data }, ..task("a") }
        };
        let approved = digest("aaaa", &task("a"), &diff("+a"), &checks);
        assert_eq!(approved, digest("aaaa", &task("a"), &diff("+a"), &checks));
        assert_eq!(approved, digest("aaaa", &says("All of it"), &diff("+a"), &checks));
        for other in [
            digest("bbbb", &task("a"), &diff("+a"), &checks),
            digest("aaaa", &task("b"), &diff("+a"), &checks),
            digest("aaaa", &task("a"), &diff("+b"), &checks),
            digest("aaaa", &says("The test of A4 has to change: it types eight characters"), &diff("+a"), &checks),
            digest("aaaa", &task("a"), &diff("+a"), &[]),
        ] {
            assert_ne!(approved, other);
        }
    }

    /// Without it, each auditor guesses anew how to serve the project and how to sign in.
    #[test]
    fn the_auditor_is_told_how_the_builder_showed_the_pages() {
        let t = task("a");
        let diff = serde_json::json!({"files": ["app/page.tsx"], "stat": "", "patch": "+a", "truncated": false});
        let pages = ["app/page.tsx".to_owned()];
        let call = r#"{"cookies":{"session":"test"},"pages":["/plans"],"start":"npm run dev"}"#;
        let shown = Beside { shown: Some(call.into()), ..Beside::default() };
        let told = packet(&t, &diff, &[], &pages, &shown);
        assert!(told.contains("## Look at it") && told.contains(call), "{told}");
        let alone = packet(&t, &diff, &[], &pages, &Beside::default());
        assert!(alone.contains("in its README or its scripts") && !alone.contains("```json"), "{alone}");
        assert!(!packet(&t, &diff, &[], &[], &shown).contains("## Look at it"), "it shows on no page");
    }

    /// Seen live: a task asked for numbers in the report, and five audits in a row sent the work back because
    /// the change did not hold them.
    #[test]
    fn the_auditor_reads_what_the_builder_reports() {
        let diff = serde_json::json!({"files": ["a.rs"], "stat": "", "patch": "+a", "truncated": false});
        let mut t = task("a");
        assert!(!packet(&t, &diff, &[], &[], &Beside::default()).contains("What its builder reports"));
        t.data.result = Some(serde_json::json!({
            "summary": "s", "done": "It passed 10 of 10 times.\n## The change", "tests": "3 passed, 0 failed", "next": " ",
        }));
        let told = packet(&t, &diff, &[], &[], &Beside::default());
        let at = |part: &str| told.find(part).unwrap_or_else(|| panic!("{part} is missing from {told}"));
        assert!(at("> Done: It passed 10 of 10 times.\n> ## The change\n> Tests: 3 passed") < at("\n## The change"));
        assert!(told.contains("these are claims") && !told.contains("Left to do"), "{told}");
        t.data.result = Some(serde_json::json!({"done": "x".repeat(3 * REPORT_CHARS)}));
        let long = packet(&t, &diff, &[], &[], &Beside::default());
        assert!(long.chars().count() < told.chars().count() + REPORT_CHARS, "a long one is cut");
    }

    /// Work that came back is asked what was asked before, and nothing new that does no harm.
    #[test]
    fn from_the_second_round_on_the_question_is_a_smaller_one() {
        let diff = serde_json::json!({"files": ["a.rs"], "stat": "", "patch": "+a", "truncated": false});
        let first = packet(&task("a"), &diff, &[], &[], &Beside::default());
        assert!(!first.contains("## Your question") && !first.contains("What earlier audits"), "{first}");
        let rounds = vec![vec!["The key is logged.".to_owned()], vec!["The test is skipped.".to_owned()]];
        let third = packet(&task("a"), &diff, &[], &[], &Beside { rounds, ..Beside::default() });
        let at = |part: &str| third.find(part).unwrap_or_else(|| panic!("{part} is missing from {third}"));
        assert!(at("- The key is logged.") < at("- The test is skipped."), "the newest is last");
        assert!(at("- The test is skipped.") < at("## The change") && at("## The change") < at("## Your question"));
        assert!(third.contains("sent this work back 2 times") && third.contains("`remarks`"), "{third}");
    }

    /// A model that gets more than it takes answers nothing, so the packet has an end. The change is what
    /// it is about, and goes last.
    #[test]
    fn a_packet_that_is_too_long_loses_the_change_last() {
        let patch = format!("+first\n{}\n+last", "+é\n".repeat(10_000));
        let diff = serde_json::json!({"files": ["a.rs"], "stat": "", "patch": patch, "truncated": false});
        let long = |mark: &str, chars: usize| format!("{mark}{}", "y".repeat(chars));
        let beside = |tried: usize, skills: usize| Beside {
            tried: long("TRIED", tried),
            skills: long("SKILLS", skills),
            rounds: (0..40).map(|n| vec![long(&format!("POINT{n} "), 500)]).collect(),
            ..Beside::default()
        };
        let told = packet(&task("a"), &diff, &[], &[], &beside(7_000, 24_000));
        assert!(told.chars().count() < MAX_PACKET_CHARS + 500, "{}", told.chars().count());
        assert!(told.contains("+last") && !told.contains("The diff was cut to fit"), "the change is whole");
        assert!(told.contains("POINT39 ") && !told.contains("POINT30 "), "the newest points stay");
        assert!(told.contains("TRIED") && told.contains("SKILLS") && told.contains(LEFT_OUT));

        let mut wordy = task("a");
        wordy.data.description = "z".repeat(40_000);
        let told = packet(&wordy, &diff, &[], &[], &beside(7_000, 24_000));
        assert!(told.chars().count() < MAX_PACKET_CHARS + 500, "{}", told.chars().count());
        assert!(told.contains("+first") && !told.contains("+last") && told.contains("The diff was cut to fit"));
    }

    #[test]
    fn workspace_rules_refuse_a_bad_glob_instead_of_ignoring_it() {
        assert!(workspace_rules("/work/gate/demo", &[]).is_ok());
        let err = workspace_rules("/work/gate/demo", &["[".into()]).unwrap_err();
        assert!(err.contains("the audit workspace rules are invalid"), "{err}");
    }

    #[test]
    fn workspace_must_bind_exactly_under_the_workers_workspace_root() {
        assert!(path_names_dir("/work", "/work/gate/demo", "gate/demo"));
        assert!(path_names_dir("/work/", "/work/gate-audit/demo/1.0", "gate-audit/demo/1.0"));
        assert!(path_names_dir("C:\\work", "C:\\work\\gate\\demo", "gate/demo"));
        assert!(path_names_dir("/", "/gate/demo", "gate/demo"));
        assert!(
            !path_names_dir("/work", "/tmp/gate/demo", "gate/demo"),
            "a suffix match under another root is refused"
        );
        assert!(!path_names_dir("/work", "/work/tmp/gate/demo", "gate/demo"));
        assert!(!path_names_dir("/work", "/", "gate/demo"));
        assert!(!path_names_dir("/work", "/work/gate/demo2", "gate/demo"));
        assert!(!path_names_dir("/work", "/work/gate/demo/sub", "gate/demo"));
        assert!(!path_names_dir("/work", "/work/x/gate/demo", "../gate/demo"));
        assert!(!path_names_dir("/work", "/work/gate/demo", ""));
    }
}
