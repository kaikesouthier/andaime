//! The [`ToolHost`] of one agent session: worker tools go to the agent's worker as execs,
//! controller tools run here.
//!
//! The rules in code run before anything is sent: a path outside the agent's workspace, or a
//! write outside the task's file lease, is answered with an error that names the workspace,
//! and nothing runs. Each worker call is an exec with the session's stable id
//! (`agent.session.seq.n`), so a call asked again after a restart is answered from the
//! worker's journal instead of running twice. A call that gets no result in time is given up
//! (it never goes out later, and is cancelled on its worker if it went), and the agent hears
//! whether it can have run.
//!
//! With sandboxes on, every call carries the agent's sandbox ([`Place::sandbox`]), the same
//! for every call of the agent: see [`crate::sandbox`].

use super::prove::tool::PROVE;
use super::prove::write::TRY_TEST;
use super::{Caller, ControllerTool, RunCtx, RunSettings, reads, shown};
use crate::hub::{Hub, HubError, HubEvent};
use crate::reading;
use crate::sandbox::agent_dir;
use andaime_agent::{HostCall, HostResult, PathRules, Role, ToolHost, path_of};
use andaime_core::ToolOutput;
use andaime_proto::{Sandbox, SandboxCaps};
use andaime_store::{Abandoned, NewExec};
use andaime_tools::{ASKED_BYTES, SEE_ALL, USUAL_BYTES};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// The tools a worker runs for agents.
pub const WORKER_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "shell",
    "test",
    "env",
    "grep",
    "glob",
    "list",
    "web_fetch",
    "browse",
    "look",
];
/// The tool that reads a page of the web. A project that reads under a limit gets its pages from the
/// controller ([`reading`]), every other one from its worker.
pub const WEB_FETCH: &str = "web_fetch";
/// The worker tools that only read: several calls of one answer may run at once. `env` only
/// probes the environment (through the same shell host as `shell`).
pub const READ_ONLY_TOOLS: &[&str] = &["read", "grep", "glob", "list", "env"];

/// Whether an agent of `role` is offered `tool`. `browse` (a whole browser) is for researchers;
/// builders read the web with `web_fetch` and `web_search`. `look` shows the pages of the project:
/// it is for those who build them and those who judge them. `release_lease` is for builders (a
/// researcher has no write lease to release). `spawn_helper` is offered to builders and
/// researchers only when helper tasks are enabled. Every other tool (`apply_patch`, `test`,
/// `env`, `note_search`, `todo`, …) goes to every role that gets the worker tools.
#[must_use]
pub fn offered(role: Role, tool: &str, helpers_enabled: bool) -> bool {
    match tool {
        "browse" => matches!(role, Role::Researcher),
        "look" => matches!(role, Role::Builder | Role::Auditor),
        "release_lease" | PROVE => matches!(role, Role::Builder),
        TRY_TEST => matches!(role, Role::Builder | Role::Researcher),
        "spawn_helper" => helpers_enabled && matches!(role, Role::Builder | Role::Researcher),
        _ => true,
    }
}

/// The worker tools of this build, with their schemas and requirements, in registry order.
#[must_use]
pub fn worker_tool_manifest() -> Vec<andaime_proto::ToolManifest> {
    andaime_tools::Registry::standard()
        .manifest()
        .into_iter()
        .filter(|m| WORKER_TOOLS.contains(&m.name.as_str()))
        .map(proto_manifest)
        .collect()
}

fn proto_manifest(m: andaime_tools::ToolManifest) -> andaime_proto::ToolManifest {
    andaime_proto::ToolManifest {
        name: m.name,
        description: m.description,
        parameters: m.parameters,
        read_only: m.read_only,
        mutates_files: m.mutates_files,
        requires: m.requires,
        custom: m.custom,
    }
}

/// The worker tools a connected worker reports, from its capabilities. A worker that sent no
/// tool list (an older build, or a fake link) is offered the compiled worker tools.
#[must_use]
pub fn worker_tools_for(caps: Option<&andaime_proto::Capabilities>) -> Vec<andaime_proto::ToolManifest> {
    let all = worker_tool_manifest();
    match caps.filter(|c| !c.tools.is_empty()) {
        Some(caps) => all.into_iter().filter(|m| caps.tools.iter().any(|t| t == &m.name)).collect(),
        None => all,
    }
}

/// Whether `caps` says the worker runs `tool`. A worker that reported no tool list is assumed
/// to run the compiled tools; one that reported a list must name the tool.
#[must_use]
pub fn worker_supports(caps: Option<&andaime_proto::Capabilities>, tool: &str) -> bool {
    match caps.filter(|c| !c.tools.is_empty()) {
        Some(caps) => caps.tools.iter().any(|t| t == tool),
        None => true,
    }
}

/// The timeout of a `web_fetch` exec, in seconds: a few redirects, each paced.
const WEB_FETCH_TIMEOUT_SECS: u32 = 150;
/// The timeout of a `browse` exec, in seconds: the browser's own budget, and its start.
const BROWSE_TIMEOUT_SECS: u32 = 180;
/// `look` builds the project, starts its server and takes pictures; its own limits end it sooner.
pub(super) const LOOK_TIMEOUT_SECS: u32 = 420;

/// A worker tool's timeout when the call sets none, in seconds.
const DEFAULT_TIMEOUT_SECS: u32 = 120;
/// What a `test` call has, as its description says.
const TEST_TIMEOUT_SECS: u32 = 300;
/// What the worker gets on top of a shell command's own timeout, in seconds.
const SHELL_MARGIN_SECS: u32 = 30;
/// The longest timeout an exec asks for, in seconds.
const MAX_TIMEOUT_SECS: u32 = 3600 + SHELL_MARGIN_SECS;
/// How long a result may take past the exec's own timeout before the call is answered with an
/// error: the worker enforces the timeout, so this only covers an exec stuck in a queue.
const WAIT_GRACE: Duration = Duration::from_secs(300);

/// What a call that a move to another worker cut off is answered with, unless it only read.
const CUT_OFF: &str = "Error: you were moved to another worker while this call ran, so its result is lost. What it \
                       had changed in your checkout by then came along. Check its effects before you run it again.";

/// The same where the worker is gone: what the call changed did not come along.
const CUT_OFF_FOR_GOOD: &str = "Error: the worker that ran this call is gone, so its result is lost, and so is \
                                whatever it changed: you are on another worker now, and your checkout is at what was \
                                last pushed. Look at what is there before you run it again.";

/// Why a call is given up on the worker an agent leaves ([`crate::hub::Hub::abandon_exec`]).
pub(crate) fn evacuated_from(worker: &str) -> String {
    format!("{EVACUATED}{worker}")
}

/// The same for an agent that leaves without what it had there: its worker is gone.
pub(crate) fn gone_with(worker: &str) -> String {
    format!("{EVACUATED}{worker}{GONE}")
}

const EVACUATED: &str = "the agent was evacuated from worker ";
const GONE: &str = ", which is gone";

/// What the agent is told of a call with this answer, if it was given up because the agent left the
/// worker.
fn cut_off(out: &ToolOutput) -> Option<&'static str> {
    let why = out.content.strip_prefix("Error: ").filter(|why| out.is_error && why.starts_with(EVACUATED))?;
    Some(if why.ends_with(GONE) { CUT_OFF_FOR_GOOD } else { CUT_OFF })
}

/// What became of a call on the worker an agent was on before.
enum Elsewhere {
    /// It ran to its end there.
    Answered(ToolOutput),
    /// The move cut it off: what the agent is told, unless the call only read.
    CutOff(&'static str),
}

/// Why a worker call has no result.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// The hub refused the call before it was queued: it did not run.
    #[error("the call was refused, so it did not run: {0}")]
    Refused(HubError),
    /// The result could not be read: the call may have run.
    #[error("its result could not be read, so it may have run: {0}")]
    Hub(HubError),
    /// No result came in time, and the call was given up. `ran` says whether it can have run.
    #[error("{}", no_result(*.secs, *.ran))]
    NoResult { secs: u64, ran: MayHaveRun },
    #[error("cancelled")]
    Cancelled,
}

/// Whether a call given up for want of a result can have run on its worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MayHaveRun {
    /// It was withdrawn before it was sent: it did not run, and never will.
    No,
    /// It went to its worker (or that is not known): it may have run, in part or in full.
    Maybe,
}

fn no_result(secs: u64, ran: MayHaveRun) -> String {
    match ran {
        MayHaveRun::No => {
            format!(
                "the worker did not answer within {secs} s, so the call was withdrawn before it was sent: it did not run"
            )
        }
        MayHaveRun::Maybe => format!(
            "the worker did not answer within {secs} s, so the call was given up (and cancelled on its worker), but \
             it may still have run, in part or in full"
        ),
    }
}

impl LinkError {
    /// Whether the call can have run on its worker.
    #[must_use]
    pub fn may_have_run(&self) -> bool {
        match self {
            Self::Refused(_) | Self::NoResult { ran: MayHaveRun::No, .. } => false,
            Self::Hub(_) | Self::NoResult { ran: MayHaveRun::Maybe, .. } | Self::Cancelled => true,
        }
    }
}

/// How the run reaches workers. The hub in the controller; a fake in tests.
#[async_trait]
pub trait WorkerLink: Send + Sync {
    /// The workers that are connected and take work, by id.
    fn online(&self) -> Vec<String>;
    /// The online workers with what their sandboxes can do, in the order of
    /// [`WorkerLink::online`]. By default none can run sandboxes, so no sandboxed agent is
    /// placed on them.
    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.online().into_iter().map(|w| (w, SandboxCaps::default())).collect()
    }
    /// What the worker reported, if it is connected. Default: not known (legacy fakes).
    fn worker_caps(&self, _worker: &str) -> Option<andaime_proto::Capabilities> {
        None
    }
    /// Runs one exec (its id makes it idempotent) in `sandbox`, or as the worker with `None`,
    /// and waits for its result.
    ///
    /// # Errors
    /// The hub refused it, no result came in time, or `cancel` fired.
    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError>;
    /// Gives up an exec whose result nobody waits for any more (best effort). By default
    /// nothing: a link without cancellation leaves it to its worker.
    async fn cancel_exec(&self, _exec_id: &str) {}
    /// Asks `worker` to remove `agent`'s sandbox, if it is connected and runs sandboxes. By
    /// default nothing: a link without sandboxes has none to remove.
    async fn remove_sandbox(&self, worker: &str, agent: &str) {
        let _ = (worker, agent);
    }
    /// Yields whenever the set of online workers may have changed.
    fn changes(&self) -> BoxStream<'static, ()>;
}

/// The hub as a [`WorkerLink`].
pub struct HubLink {
    hub: Arc<Hub>,
    /// The run whose calls go through it, and what holds for them.
    run: Option<(i64, Arc<RunSettings>)>,
}

impl HubLink {
    /// A link whose calls are of no run.
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub, run: None }
    }

    /// The link of `ctx`'s run.
    #[must_use]
    pub fn of_run(ctx: &RunCtx) -> Self {
        Self { hub: Arc::clone(&ctx.hub), run: Some((ctx.run_id, Arc::clone(&ctx.settings))) }
    }
}

#[async_trait]
impl WorkerLink for HubLink {
    fn online(&self) -> Vec<String> {
        self.hub.live_workers().into_iter().filter(|w| !w.draining).map(|w| w.id).collect()
    }

    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.hub.live_workers().into_iter().filter(|w| !w.draining).map(|w| (w.id, w.capabilities.sandbox)).collect()
    }

    fn worker_caps(&self, worker: &str) -> Option<andaime_proto::Capabilities> {
        self.hub.live_workers().into_iter().find(|w| w.id == worker).map(|w| w.capabilities)
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        if let Some(why) = self.run.as_ref().and_then(|(_, own)| reads::held_back(own, &exec.tool, &exec.input)) {
            return Ok(ToolOutput::error(why));
        }
        let wait = Duration::from_secs(u64::from(exec.timeout_secs)) + WAIT_GRACE;
        let row =
            self.hub.exec_of(self.run.as_ref().map(|(id, _)| *id), exec, sandbox).await.map_err(LinkError::Refused)?;
        let open = row.is_open();
        if let Some(out) = row.output.filter(|_| !open) {
            return Ok(out);
        }
        // A cancel leaves the exec open: the session asks for it again, by its id, when it
        // resumes, and the worker's journal answers.
        let waited = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LinkError::Cancelled),
            r = self.hub.wait_exec(&row.id, wait) => r.map_err(LinkError::Hub)?,
        };
        if let Some(out) = waited.and_then(|r| r.output) {
            return Ok(out);
        }
        // Nobody waits for it any more: it must not run later, unseen.
        let secs = wait.as_secs();
        let maybe = LinkError::NoResult { secs, ran: MayHaveRun::Maybe };
        match self.hub.cancel_exec(&row.id).await {
            Ok(Some(Abandoned::Done(row))) => row.output.ok_or(maybe),
            Ok(Some(Abandoned::NotSent)) => Err(LinkError::NoResult { secs, ran: MayHaveRun::No }),
            Ok(Some(Abandoned::Sent { .. }) | None) => Err(maybe),
            Err(e) => {
                tracing::warn!(exec = %row.id, error = %e, "could not give up an exec");
                Err(maybe)
            }
        }
    }

    async fn cancel_exec(&self, exec_id: &str) {
        match self.hub.cancel_exec(exec_id).await {
            Ok(_) => {}
            Err(e) => tracing::warn!(exec = %exec_id, error = %e, "could not cancel an exec"),
        }
    }

    async fn remove_sandbox(&self, worker: &str, agent: &str) {
        if self.hub.remove_sandbox(worker, agent).await {
            tracing::info!(%worker, %agent, "asked the worker to remove the agent's sandbox");
        }
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        let rx = self.hub.subscribe();
        let hub = Arc::clone(&self.hub);
        let seen = usable_workers(&hub);
        Box::pin(futures::stream::unfold((rx, hub, seen), |(mut rx, hub, seen)| async move {
            loop {
                match rx.recv().await {
                    // Every heartbeat says so too; only a worker that came, went, drains or can
                    // do something else is a change.
                    Ok(HubEvent::Workers) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        let now = usable_workers(&hub);
                        if now != seen {
                            return Some(((), (rx, hub, now)));
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }))
    }
}

/// The connected workers as the scheduler sees them: which there are, which take new work, and
/// what each can do. Their load is left out: it changes with every heartbeat.
fn usable_workers(hub: &Hub) -> Vec<(String, bool, andaime_proto::Capabilities)> {
    hub.live_workers().into_iter().map(|w| (w.id, w.draining, w.capabilities)).collect()
}

/// Where one agent works on one task.
#[derive(Clone, Debug)]
pub struct Place {
    pub worker: String,
    /// The task's checkout, relative to the worker's workspace: `agents/<agent>/<task>`.
    pub dir: String,
    /// The agent's sandbox, which every call of the agent carries; `None` when sandboxes are
    /// off (and for the masters, which only read).
    pub sandbox: Option<Sandbox>,
}

impl Place {
    /// `agent`'s checkout of `task` on `worker`, without a sandbox.
    #[must_use]
    pub fn new(worker: impl Into<String>, agent: &str, task: &str) -> Self {
        Self { worker: worker.into(), dir: task_dir(agent, task), sandbox: None }
    }

    /// The same place, with every call in `sandbox`.
    #[must_use]
    pub fn in_sandbox(self, sandbox: Option<Sandbox>) -> Self {
        Self { sandbox, ..self }
    }
}

/// An agent's checkout of a task, relative to the worker's workspace.
#[must_use]
pub fn task_dir(agent: &str, task: &str) -> String {
    format!("{}/{task}", agent_dir(agent))
}

/// The timeout an exec of `tool` asks for, in seconds.
fn exec_timeout(tool: &str, args: &Value) -> u32 {
    if tool == "web_fetch" {
        return WEB_FETCH_TIMEOUT_SECS;
    }
    if tool == "browse" {
        return BROWSE_TIMEOUT_SECS;
    }
    if tool == "look" {
        return LOOK_TIMEOUT_SECS;
    }
    if tool == "shell" || tool == "test" {
        let asked = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .map_or(if tool == "test" { TEST_TIMEOUT_SECS } else { DEFAULT_TIMEOUT_SECS }, |s| {
                u32::try_from(s).unwrap_or(MAX_TIMEOUT_SECS)
            });
        asked.saturating_add(SHELL_MARGIN_SECS).min(MAX_TIMEOUT_SECS)
    } else {
        DEFAULT_TIMEOUT_SECS
    }
}

/// The result of a call of `tool` as its agent gets it, which keeps it in its memory: the exec has
/// all of it for people. The tools that read hold themselves to a size and say how to go on; a
/// command prints what it likes, and a worker of an older build may still answer with a whole page.
fn for_agent(tool: &str, mut out: ToolOutput) -> HostResult {
    let (most, how) = match tool {
        "shell" | "test" => (USUAL_BYTES, SEE_ALL),
        _ => (ASKED_BYTES, ""),
    };
    let printed = out.metadata.get("output_bytes").and_then(Value::as_u64).unwrap_or_default();
    if let Some(short) = andaime_tools::shortened(&out.content, printed, most, how) {
        out.content = short;
    }
    out.into()
}

/// Runs one agent session's tool calls.
pub struct AgentHost {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    place: Place,
    rules: PathRules,
    caller: Caller,
    tools: HashMap<String, Arc<dyn ControllerTool>>,
}

impl AgentHost {
    #[must_use]
    pub fn new(
        ctx: RunCtx,
        link: Arc<dyn WorkerLink>,
        place: Place,
        rules: PathRules,
        caller: Caller,
        tools: &[Arc<dyn ControllerTool>],
    ) -> Self {
        let tools = tools.iter().map(|t| (t.spec().name, Arc::clone(t))).collect();
        Self { ctx, link, place, rules, caller, tools }
    }

    /// The rules in code. `Err` is the answer to give instead of running the call.
    fn check(&self, tool: &str, args: &Value) -> Result<(), String> {
        if tool == "apply_patch" {
            return self.check_patch(args);
        }
        if matches!(tool, "write" | "edit") {
            self.is_an_answer(path_of(tool, args).unwrap_or_default())?;
        }
        self.rules.check(tool, args)?;
        if tool == "test" {
            if let Some(path) = args.get("path").and_then(Value::as_str) {
                // A test run's directory is read like `list` (workspace, no lease restriction).
                self.rules.check("list", &serde_json::json!({"path": path}))?;
                if self.rules.workspace().is_none() {
                    self.check_relative(path)?;
                }
            }
            return Ok(());
        }
        if self.rules.workspace().is_some() {
            return Ok(());
        }
        // The worker did not say where its workspace is: only relative paths inside it.
        let Some(path) = path_of(tool, args).filter(|_| tool != "shell") else { return Ok(()) };
        self.check_relative(path)
    }

    /// Checks every path an `apply_patch` call writes, moves or deletes against the workspace and
    /// the task's file lease, exactly as `write` would.
    fn check_patch(&self, args: &Value) -> Result<(), String> {
        let paths = andaime_tools::patch_target_paths(args)
            .map_err(|e| format!("Error: the patch is not valid: {e}, so nothing was changed."))?;
        if paths.is_empty() {
            return Err("Error: the patch names no files, so nothing was changed.".to_owned());
        }
        for path in &paths {
            self.is_an_answer(path)?;
            self.rules.check("write", &serde_json::json!({"path": path}))?;
            if self.rules.workspace().is_none() {
                self.check_relative(path)?;
            }
        }
        Ok(())
    }

    /// Where agents only read, nothing but answers is written.
    fn is_an_answer(&self, path: &str) -> Result<(), String> {
        reads::no_answer(&self.ctx.settings, self.rules.workspace(), path).map_or(Ok(()), Err)
    }

    /// Refuses an absolute path or one that climbs out when the workspace path is unknown.
    fn check_relative(&self, path: &str) -> Result<(), String> {
        let absolute = path.starts_with(['/', '\\', '~']) || path.as_bytes().get(1) == Some(&b':');
        let climbs = path.split(['/', '\\']).any(|p| p == "..");
        if absolute || climbs {
            return Err(format!(
                "Error: {path} is outside your workspace, so the call was not run. Your workspace is the folder \
                 {} on your worker: use paths relative to it (for example `src/main.rs`).",
                self.place.dir
            ));
        }
        Ok(())
    }

    /// What became of `exec` on the worker the agent was on when it was first asked for, if that
    /// was another one: a session that moves asks for its open calls again on the new worker.
    async fn asked_elsewhere(&self, exec: &NewExec) -> Option<Elsewhere> {
        let row = match self.ctx.store.exec(exec.id.as_deref()?).await {
            Ok(row) => row?,
            Err(e) => {
                tracing::warn!(error = %e, "could not read what became of a call on another worker");
                return None;
            }
        };
        if row.worker_id == exec.worker_id || row.tool != exec.tool || row.input != exec.input {
            return None;
        }
        let open = row.is_open();
        let Some(out) = row.output.filter(|_| !open) else { return Some(Elsewhere::CutOff(CUT_OFF)) };
        Some(cut_off(&out).map_or_else(|| Elsewhere::Answered(out), Elsewhere::CutOff))
    }

    async fn worker_call(&self, call: &HostCall<'_>) -> HostResult {
        if let Err(refused) = self.check(call.name, call.args) {
            return HostResult::error(refused);
        }
        let caps = self.link.worker_caps(&self.place.worker);
        if !worker_supports(caps.as_ref(), call.name) {
            let offered = caps.as_ref().map(|c| c.tools.join(", ")).unwrap_or_default();
            return HostResult::error(format!(
                "Error: the worker `{}` does not provide the tool `{}` (it offers {offered}).",
                self.place.worker, call.name
            ));
        }
        let exec = NewExec {
            id: Some(call.exec_id.clone()),
            worker_id: self.place.worker.clone(),
            tool: call.name.to_owned(),
            input: call.args.clone(),
            cwd: Some(self.place.dir.clone()),
            timeout_secs: exec_timeout(call.name, call.args),
            requested_by: self.caller.agent.clone(),
        };
        let mut answer = self.link.run(exec.clone(), self.place.sandbox.clone(), call.cancel).await;
        if let Err(LinkError::Refused(_)) = &answer {
            match self.asked_elsewhere(&exec).await {
                Some(Elsewhere::Answered(out)) => return for_agent(call.name, out),
                Some(Elsewhere::CutOff(_)) if READ_ONLY_TOOLS.contains(&call.name) => {
                    let again = format!("{}.{}", call.exec_id, self.place.worker);
                    let exec = NewExec { id: Some(again), ..exec };
                    answer = self.link.run(exec, self.place.sandbox.clone(), call.cancel).await;
                }
                Some(Elsewhere::CutOff(told)) => return HostResult::error(told),
                None => {}
            }
        }
        match answer {
            Ok(mut out) => {
                if out.is_error && call.name == "look" {
                    // The pages did not come up. How they did for others is known.
                    let ways = shown::ways(&self.ctx).await;
                    if let Some(told) = shown::told(&ways, Some((call.args, &self.place.dir))) {
                        out.content.push_str("\n\n");
                        out.content.push_str(told.trim_end());
                    }
                }
                for_agent(call.name, out)
            }
            Err(LinkError::Cancelled) => HostResult::error("Error: the call was cancelled."),
            Err(e) if e.may_have_run() => {
                HostResult::error(format!("Error: {e}. Check its effects before you run it again."))
            }
            Err(e) => HostResult::error(format!("Error: {e}. Try again later.")),
        }
    }
}

#[async_trait]
impl ToolHost for AgentHost {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        let settings = &self.ctx.settings;
        if !offered(self.caller.role, call.name, settings.helpers.enabled) || !settings.lets(call.name) {
            return HostResult::error(format!("Error: there is no tool `{}`.", call.name));
        }
        if let Some(tool) = self.tools.get(call.name) {
            return tokio::select! {
                biased;
                () = call.cancel.cancelled() => HostResult::error("Error: the call was cancelled."),
                r = tool.call(&self.ctx, &self.caller, &call.exec_id, call.args) => r,
            };
        }
        if call.name == WEB_FETCH {
            let read = tokio::select! {
                biased;
                () = call.cancel.cancelled() => Some(HostResult::error("Error: the call was cancelled.")),
                read = reading::web_fetch(&self.ctx, &self.caller.agent, call.args) => read,
            };
            if let Some(read) = read {
                return read;
            }
        }
        if WORKER_TOOLS.contains(&call.name) {
            return self.worker_call(&call).await;
        }
        HostResult::error(format!("Error: there is no tool `{}`.", call.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testing::enroll_as;
    use crate::run::testkit::Kit;
    use andaime_proto::Capabilities;
    use serde_json::json;
    use std::sync::Mutex;

    struct TestLink {
        execs: Mutex<Vec<NewExec>>,
        caps: Option<Capabilities>,
    }

    impl TestLink {
        fn new(caps: Option<Capabilities>) -> Arc<Self> {
            Arc::new(Self { execs: Mutex::new(Vec::new()), caps })
        }

        fn execs(&self) -> Vec<NewExec> {
            self.execs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkerLink for TestLink {
        fn online(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        fn worker_caps(&self, _worker: &str) -> Option<Capabilities> {
            self.caps.clone()
        }

        async fn run(
            &self,
            exec: NewExec,
            _sandbox: Option<andaime_proto::Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            self.execs.lock().unwrap().push(exec);
            Ok(ToolOutput::ok("done"))
        }

        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    fn builder_caller() -> Caller {
        Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some("T-001".into()) }
    }

    async fn call(host: &AgentHost, id: &str, name: &str, args: &Value) -> HostResult {
        let cancel = CancellationToken::new();
        host.call(HostCall { exec_id: id.into(), name, args, cancel: &cancel }).await
    }

    #[test]
    fn browse_is_offered_to_researchers_and_the_web_tools_get_their_time() {
        assert!(offered(Role::Researcher, "browse", false) && !offered(Role::Builder, "browse", false));
        assert!(offered(Role::Builder, "look", false) && offered(Role::Auditor, "look", false));
        assert!(!offered(Role::Researcher, "look", false) && !READ_ONLY_TOOLS.contains(&"look"));
        assert!(offered(Role::Builder, "release_lease", false) && !offered(Role::Researcher, "release_lease", false));
        for tool in ["web_fetch", "web_search", "shell", "note", "apply_patch", "test", "env", "note_search", "todo"] {
            assert!(offered(Role::Builder, tool, false) && offered(Role::Researcher, tool, false), "{tool}");
            assert!(offered(Role::Builder, tool, true) && offered(Role::Researcher, tool, true), "{tool}");
        }
        assert!(!offered(Role::Builder, "spawn_helper", false) && !offered(Role::Researcher, "spawn_helper", false));
        assert!(offered(Role::Builder, "spawn_helper", true) && offered(Role::Researcher, "spawn_helper", true));
        for role in [Role::Planner, Role::Auditor, Role::Overseer, Role::Desk] {
            assert!(!offered(role, "spawn_helper", true), "{role:?}");
        }
        assert!(["web_fetch", "browse", "look"].iter().all(|tool| WORKER_TOOLS.contains(tool)));
        for tool in ["apply_patch", "test", "env"] {
            assert!(WORKER_TOOLS.contains(&tool), "{tool}");
        }
        assert!(!READ_ONLY_TOOLS.contains(&"web_fetch"), "a web call holds the agent's sandbox alone");
        assert!(READ_ONLY_TOOLS.contains(&"env"), "the planner can inspect the worker's toolchain");
        assert!(!READ_ONLY_TOOLS.contains(&"apply_patch") && !READ_ONLY_TOOLS.contains(&"test"));
        assert_eq!(exec_timeout("web_fetch", &json!({})), WEB_FETCH_TIMEOUT_SECS);
        assert_eq!(exec_timeout("browse", &json!({})), BROWSE_TIMEOUT_SECS);
        assert_eq!(exec_timeout("look", &json!({})), LOOK_TIMEOUT_SECS);
    }

    #[test]
    fn shell_calls_get_their_own_timeout_and_a_margin() {
        assert_eq!(exec_timeout("read", &json!({})), DEFAULT_TIMEOUT_SECS);
        assert_eq!(exec_timeout("shell", &json!({"command": "x"})), DEFAULT_TIMEOUT_SECS + SHELL_MARGIN_SECS);
        assert_eq!(exec_timeout("shell", &json!({"command": "x", "timeout_secs": 600})), 630);
        assert_eq!(exec_timeout("shell", &json!({"command": "x", "timeout_secs": u64::MAX})), MAX_TIMEOUT_SECS);
        assert_eq!(exec_timeout("test", &json!({})), TEST_TIMEOUT_SECS + SHELL_MARGIN_SECS);
        assert_eq!(exec_timeout("test", &json!({"timeout_secs": 600})), 630);
        assert_eq!(exec_timeout("apply_patch", &json!({})), DEFAULT_TIMEOUT_SECS);
    }

    #[test]
    fn worker_tool_manifests_describe_the_surface_and_follow_worker_capabilities() {
        let all = worker_tool_manifest();
        let names: Vec<&str> = all.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, WORKER_TOOLS);
        assert!(!names.contains(&"repo"), "the worker's own tool is not offered to models");
        let patch = all.iter().find(|m| m.name == "apply_patch").unwrap();
        assert!(patch.mutates_files && !patch.read_only && patch.requires.iter().any(|r| r == "fs"));
        assert_eq!(patch.parameters["type"], "object");
        let caps = Capabilities { tools: vec!["env".into(), "read".into(), "shell".into()], ..Capabilities::default() };
        let filtered_manifests = worker_tools_for(Some(&caps));
        let filtered: Vec<&str> = filtered_manifests.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(filtered, ["read", "shell", "env"], "registry order, filtered by caps");
        assert!(worker_supports(Some(&caps), "env") && !worker_supports(Some(&caps), "apply_patch"));
        assert!(worker_supports(None, "apply_patch"), "an older worker with no list keeps the compiled tools");
        let empty = Capabilities::default();
        assert_eq!(worker_tools_for(Some(&empty)).len(), WORKER_TOOLS.len());
        assert!(worker_supports(Some(&empty), "apply_patch"));
    }

    /// What a builder is told about its tools goes out with every one of its turns, and a provider
    /// that keeps only the end of a long prompt has room for 85,000 characters in all. So a tool
    /// says what it is for and what is easily done wrong; the rest belongs into its errors, its
    /// results or its `help`.
    #[test]
    fn a_builders_tools_are_told_in_few_words() {
        const BUDGET: usize = 11_000;
        let web_search = crate::run::search::WebSearchTool::from_config(
            &crate::config::Config::default(),
            &crate::config::Env::new(HashMap::new()),
        );
        let worker = worker_tool_manifest().into_iter().map(|m| (m.name, m.description, m.parameters));
        let ours = crate::run::tools::agent_tools(TestLink::new(None)).into_iter().map(|t| t.spec());
        let ours = ours.chain([web_search.unwrap().spec()]).map(|s| (s.name, s.description, s.parameters));
        // `try_test` goes to those who write tests, who do not get `prove`, which is longer.
        let mut sizes: Vec<(usize, String)> = worker
            .chain(ours)
            .filter(|(name, ..)| offered(Role::Builder, name, true) && name != TRY_TEST)
            .map(|(name, about, takes)| {
                let chars = [&name, &about, &takes.to_string()].iter().map(|text| text.chars().count()).sum();
                (chars, name)
            })
            .collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        let total: usize = sizes.iter().map(|(chars, _)| chars).sum();
        let told = sizes.iter().map(|(chars, name)| format!("{name} {chars}")).collect::<Vec<_>>().join(", ");
        println!("{total}: {told}");
        assert!(sizes.len() > 20, "{told}");
        assert!(total < BUDGET, "a builder's tools take {total} characters of its {BUDGET}, the biggest first: {told}");
    }

    /// The end stays, for the watch reads there how a command ended.
    #[test]
    fn a_long_result_reaches_the_agent_short_with_its_end_and_the_way_to_the_rest() {
        let log = format!("start\n{}[exit code: 3]", "a line of a long log\n".repeat(2800));
        let long = ToolOutput::ok(log.clone()).with_metadata(json!({"output_bytes": 5_000_000}));
        for tool in ["shell", "test"] {
            let got = for_agent(tool, long.clone()).content;
            assert!(got.len() <= USUAL_BYTES && got.len() > 9_000, "{}", got.len());
            assert!(got.starts_with("start\n") && got.ends_with("\n[exit code: 3]"));
            assert!(got.contains("[... 49") && got.contains("/tmp/out.txt"), "{got}");
        }
        assert!(for_agent("web_fetch", long).content.len() <= ASKED_BYTES, "an older worker's whole page");
        let short = for_agent("read", ToolOutput::error("x".repeat(20_000)));
        assert!(short.is_error && short.content.len() == 20_000, "what was asked for is not cut again");
    }

    /// Seen live: an agent moved to another worker in the middle of four reads was told that an
    /// exec id cannot name another worker, four times, and a watchdog took it for a loop.
    #[tokio::test]
    async fn a_moved_agent_gets_its_open_calls_answered() {
        struct Moved(andaime_store::Store, Mutex<Vec<String>>);

        #[async_trait]
        impl WorkerLink for Moved {
            fn online(&self) -> Vec<String> {
                vec!["w-2".into()]
            }

            async fn run(
                &self,
                exec: NewExec,
                _sandbox: Option<andaime_proto::Sandbox>,
                _cancel: &CancellationToken,
            ) -> Result<ToolOutput, LinkError> {
                self.0.create_exec(exec.clone()).await.map_err(|e| LinkError::Refused(HubError::Store(e)))?;
                self.1.lock().unwrap().push(exec.id.unwrap());
                Ok(ToolOutput::ok("ran on w-2"))
            }

            fn changes(&self) -> BoxStream<'static, ()> {
                Box::pin(futures::stream::pending())
            }
        }

        let kit = Kit::new().await;
        let (old, new) = (enroll_as(&kit.ctx.store, "w-1").await, enroll_as(&kit.ctx.store, "w-2").await);
        let link = Arc::new(Moved(kit.ctx.store.clone(), Mutex::default()));
        let host = AgentHost::new(
            kit.ctx.clone(),
            Arc::clone(&link) as Arc<dyn WorkerLink>,
            Place::new(new.clone(), "builder-01", "T-001"),
            PathRules::new(Some("/work/T-001".to_owned()), &[]).unwrap(),
            builder_caller(),
            &[],
        );
        let path = json!({"path": "a.txt"});
        let write = json!({"path": "a.txt", "content": "x"});
        let asked = async |id: &str, tool: &str, input: &Value, answer: ToolOutput| {
            let exec = NewExec {
                id: Some(id.into()),
                worker_id: old.clone(),
                tool: tool.into(),
                input: input.clone(),
                cwd: Some("agents/builder-01/T-001".into()),
                timeout_secs: 60,
                requested_by: "builder-01".into(),
            };
            kit.ctx.store.create_exec(exec).await.unwrap();
            kit.ctx.store.finish_exec(id, &answer, 1).await.unwrap();
        };
        let left = || ToolOutput::error(format!("Error: {}", evacuated_from(&old)));
        asked("e.0", "read", &path, ToolOutput::ok("read on w-1")).await;
        asked("e.1", "read", &path, left()).await;
        asked("e.2", "write", &write, left()).await;
        asked("e.3", "write", &write, ToolOutput::error(format!("Error: {}", gone_with(&old)))).await;

        assert_eq!(call(&host, "e.0", "read", &path).await.content, "read on w-1", "it had its answer there");
        assert_eq!(call(&host, "e.1", "read", &path).await.content, "ran on w-2", "a read is asked again");
        let cut = call(&host, "e.2", "write", &write).await;
        assert!(cut.is_error && cut.content.contains("moved to another worker"), "{}", cut.content);
        let lost = call(&host, "e.3", "write", &write).await;
        assert!(lost.is_error && lost.content.contains("is gone"), "{}", lost.content);
        assert!(!lost.content.contains("came along"), "nothing did: {}", lost.content);
        assert_eq!(*link.1.lock().unwrap(), [format!("e.1.{new}")], "a write never runs twice unseen");
        // An id used for something else is still refused.
        let other = call(&host, "e.0", "read", &json!({"path": "b.txt"})).await;
        assert!(other.is_error && other.content.contains("was refused"), "{}", other.content);
    }

    /// Each agent used to find out for itself how the project is served, a build at a time.
    #[tokio::test]
    async fn a_look_that_shows_nothing_says_how_the_pages_were_shown_to_others() {
        struct Dark;

        #[async_trait]
        impl WorkerLink for Dark {
            fn online(&self) -> Vec<String> {
                vec!["w-1".into()]
            }

            async fn run(
                &self,
                _exec: NewExec,
                _sandbox: Option<andaime_proto::Sandbox>,
                _cancel: &CancellationToken,
            ) -> Result<ToolOutput, LinkError> {
                Ok(ToolOutput::error("Nothing answered on port 3000."))
            }

            fn changes(&self) -> BoxStream<'static, ()> {
                Box::pin(futures::stream::pending())
            }
        }

        let kit = Kit::new().await;
        let worker = enroll_as(&kit.ctx.store, "w-1").await;
        let host = AgentHost::new(
            kit.ctx.clone(),
            Arc::new(Dark),
            Place::new(worker.clone(), "builder-01", "T-001"),
            PathRules::new(Some("/work/T-001".to_owned()), &[]).unwrap(),
            builder_caller(),
            &[],
        );
        let tried = json!({"start": "node server.js", "port": 3000, "pages": ["/plans"]});
        assert_eq!(call(&host, "e.0", "look", &tried).await.content, "Nothing answered on port 3000.");

        let new = andaime_store::NewAgent {
            id: "builder-02".into(),
            run_id: kit.ctx.run_id,
            cluster: "build".into(),
            role: "builder".into(),
        };
        kit.ctx.store.upsert_agent(new).await.unwrap();
        let exec = NewExec {
            id: Some("o.1".into()),
            worker_id: worker,
            tool: "look".into(),
            input: json!({"start": "cd /work/T-002/app && npm run dev", "port": 3000, "pages": ["/"], "widths": [375]}),
            cwd: Some("agents/builder-02/T-002".into()),
            timeout_secs: 60,
            requested_by: "builder-02".into(),
        };
        kit.ctx.store.create_exec(exec).await.unwrap();
        let seen = ToolOutput::ok("one view").with_metadata(json!({"looked": true}));
        kit.ctx.store.finish_exec("o.1", &seen, 1).await.unwrap();

        let r = call(&host, "e.1", "look", &tried).await;
        assert!(r.is_error && r.content.starts_with("Nothing answered on port 3000.\n\n"), "{}", r.content);
        assert!(r.content.contains(r#"- `{"port":3000,"start":"cd app && npm run dev"}` showed `/`"#), "{}", r.content);
        let r = call(&host, "e.2", "read", &json!({"path": "a.txt"})).await;
        assert_eq!(r.content, "Nothing answered on port 3000.", "only a look is told");
    }

    #[tokio::test]
    async fn apply_patch_paths_are_checked_against_the_workspace_and_lease() {
        let kit = Kit::new().await;
        let link = TestLink::new(None);
        let ws = "/work/agents/builder-01/T-001";
        let rules = PathRules::new(Some(ws.to_owned()), &["src/**".to_owned()]).unwrap();
        let place = Place::new("w-1", "builder-01", "T-001");
        let host = AgentHost::new(
            kit.ctx.clone(),
            Arc::clone(&link) as Arc<dyn WorkerLink>,
            place,
            rules,
            builder_caller(),
            &[],
        );
        let ok = json!({"changes": [{"op": "write", "path": "src/a.rs", "content": "x"}]});
        let r = call(&host, "e1", "apply_patch", &ok).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(link.execs().len(), 1);
        assert_eq!(link.execs()[0].tool, "apply_patch");

        for (id, args, want) in [
            ("e2", json!({"changes": [{"op": "write", "path": "docs/out.md", "content": "x"}]}), "lease"),
            ("e3", json!({"changes": [{"op": "move", "path": "src/a.rs", "to": "docs/a.rs"}]}), "lease"),
            (
                "e4",
                json!({"diff": "diff --git a/src/a.rs b/docs/a.rs\nrename from src/a.rs\nrename to docs/a.rs\n"}),
                "lease",
            ),
            ("e5", json!({"changes": [{"op": "write", "path": "/home/user/project/src/a.rs", "content": "x"}]}), ws),
            ("e6", json!({"changes": []}), "not valid"),
            ("e7", json!({"changes": [{"op": "write", "path": "src/a.rs"}]}), "not valid"),
        ] {
            let r = call(&host, id, "apply_patch", &args).await;
            assert!(r.is_error, "{id}: {}", r.content);
            assert!(r.content.contains(want), "{id}: missing {want:?} in {}", r.content);
        }
        assert_eq!(link.execs().len(), 1, "only the valid patch reached the worker");

        // A later valid patch still goes through after refusals.
        let r =
            call(&host, "e8", "apply_patch", &json!({"diff": "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n"}))
                .await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(link.execs().len(), 2);
    }

    /// Where agents only read, what they ask for beyond reading and the answers reaches no worker.
    #[tokio::test]
    async fn an_agent_that_only_reads_runs_nothing_and_writes_only_answers() {
        let mut kit = Kit::new().await;
        let gate = crate::run::GateSettings { fills_in: vec!["answers/".into()], ..kit.ctx.settings.gate.clone() };
        kit.ctx.settings = Arc::new(RunSettings { gate, ..(*kit.ctx.settings).clone() });
        let link = TestLink::new(None);
        let host = AgentHost::new(
            kit.ctx.clone(),
            Arc::clone(&link) as Arc<dyn WorkerLink>,
            Place::new("w-1", "builder-01", "T-001"),
            PathRules::new(Some("/work".to_owned()), &[]).unwrap(),
            builder_caller(),
            &[],
        );
        for (tool, args) in [
            ("shell", json!({"command": "python3 samples/a.py"})),
            ("test", json!({"path": "samples"})),
            ("web_fetch", json!({"url": "https://example.com/"})),
            ("env", json!({})),
            ("write", json!({"path": "samples/a.py", "content": "x"})),
            ("edit", json!({"path": "/work/check/form.py", "old": "a", "new": "b"})),
            ("apply_patch", json!({"changes": [{"op": "write", "path": "mise.toml", "content": "x"}]})),
            ("apply_patch", json!({"changes": [{"op": "move", "path": "answers/a.json", "to": "ci.sh"}]})),
        ] {
            let r = call(&host, "e1", tool, &args).await;
            assert!(r.is_error && link.execs().is_empty(), "{tool} {args}: {}", r.content);
        }
        for (id, tool, args) in [
            ("e2", "read", json!({"path": "samples/a.py"})),
            ("e3", "write", json!({"path": "answers/a.json", "content": "{}"})),
        ] {
            assert!(!call(&host, id, tool, &args).await.is_error, "{tool}");
        }
        assert_eq!(link.execs().len(), 2);
        // The machine's own calls go through the same door, whatever it was that asked for them.
        let exec = NewExec {
            id: Some("m.1".into()),
            worker_id: "w-1".into(),
            tool: "shell".into(),
            input: json!({"command": "python3 samples/a.py"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        };
        let cancel = CancellationToken::new();
        let said = HubLink::of_run(&kit.ctx).run(exec.clone(), None, &cancel).await.unwrap();
        assert!(said.is_error && said.content.contains("nothing was run"), "{}", said.content);
        let call = crate::run::gate::ExecCall {
            worker: exec.worker_id,
            id: "m.2".into(),
            tool: exec.tool,
            input: exec.input,
            cwd: None,
            timeout: Duration::from_secs(60),
        };
        let gate = crate::run::gate::HubExec::of_run(&kit.ctx);
        let said = crate::run::gate::GateExec::exec(&gate, call, &cancel).await.unwrap();
        assert!(said.is_error && said.content.contains("nothing was run"), "{}", said.content);
        for id in ["m.1", "m.2"] {
            assert_eq!(kit.ctx.store.exec(id).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn apply_patch_and_test_paths_stay_relative_when_the_workspace_is_unknown() {
        let kit = Kit::new().await;
        let link = TestLink::new(None);
        let rules = PathRules::new(None, &["src/**".to_owned()]).unwrap();
        let host = AgentHost::new(
            kit.ctx.clone(),
            Arc::clone(&link) as Arc<dyn WorkerLink>,
            Place::new("w-1", "builder-01", "T-001"),
            rules,
            builder_caller(),
            &[],
        );
        let r = call(
            &host,
            "e1",
            "apply_patch",
            &json!({"changes": [{"op": "write", "path": "src/a.rs", "content": "x"}]}),
        )
        .await;
        assert!(!r.is_error, "{}", r.content);
        let r = call(
            &host,
            "e2",
            "apply_patch",
            &json!({"changes": [{"op": "write", "path": "../T-002/src/a.rs", "content": "x"}]}),
        )
        .await;
        assert!(r.is_error && r.content.contains("workspace"), "{}", r.content);
        let r =
            call(&host, "e3", "apply_patch", &json!({"diff": "--- /dev/null\n+++ b//etc/passwd\n@@ -0,0 +1 @@\n+x\n"}))
                .await;
        assert!(r.is_error, "{}", r.content);
        let r = call(&host, "e4", "test", &json!({"path": "../builder-02"})).await;
        assert!(r.is_error && r.content.contains("agents/builder-01/T-001"), "{}", r.content);
        let r = call(&host, "e5", "test", &json!({"path": "src"})).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(link.execs().len(), 2, "the valid patch and the valid test call");
    }

    #[tokio::test]
    async fn test_directories_are_checked_against_the_workspace_and_the_tool_gets_its_timeout() {
        let kit = Kit::new().await;
        let link = TestLink::new(None);
        let ws = "/work/agents/builder-01/T-001";
        let rules = PathRules::new(Some(ws.to_owned()), &[]).unwrap();
        let host = AgentHost::new(
            kit.ctx.clone(),
            Arc::clone(&link) as Arc<dyn WorkerLink>,
            Place::new("w-1", "builder-01", "T-001"),
            rules,
            builder_caller(),
            &[],
        );
        let r = call(&host, "e1", "test", &json!({"path": "../builder-02"})).await;
        assert!(r.is_error && r.content.contains(ws), "{}", r.content);
        assert!(link.execs().is_empty());
        let r = call(&host, "e2", "test", &json!({"path": "src", "timeout_secs": 600})).await;
        assert!(!r.is_error, "{}", r.content);
        let execs = link.execs();
        assert_eq!((execs[0].tool.as_str(), execs[0].timeout_secs), ("test", 630));
        let r = call(&host, "e3", "env", &json!({})).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(link.execs()[1].tool, "env");
    }

    #[tokio::test]
    async fn a_worker_that_does_not_report_a_tool_gets_a_clear_refusal_without_an_exec() {
        let kit = Kit::new().await;
        let caps = Capabilities { tools: vec!["read".into(), "write".into()], ..Capabilities::default() };
        let link = TestLink::new(Some(caps));
        let host = AgentHost::new(
            kit.ctx.clone(),
            Arc::clone(&link) as Arc<dyn WorkerLink>,
            Place::new("w-1", "builder-01", "T-001"),
            PathRules::default(),
            builder_caller(),
            &[],
        );
        let r = call(
            &host,
            "e1",
            "apply_patch",
            &json!({"changes": [{"op": "write", "path": "src/a.rs", "content": "x"}]}),
        )
        .await;
        assert!(r.is_error && r.content.contains("does not provide the tool `apply_patch`"), "{}", r.content);
        assert!(r.content.contains("read, write"), "{}", r.content);
        assert!(link.execs().is_empty());
        let r = call(&host, "e2", "read", &json!({"path": "src/a.rs"})).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(link.execs().len(), 1);
    }

    #[test]
    fn a_task_dir_is_under_agents() {
        assert_eq!(task_dir("builder-01", "T-001"), "agents/builder-01/T-001");
    }
}
