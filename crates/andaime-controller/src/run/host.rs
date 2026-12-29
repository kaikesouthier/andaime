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

mod link;
mod tools;

pub use link::{HubLink, LinkError, MayHaveRun, WorkerLink};
pub(crate) use link::{evacuated_from, gone_with};
pub use tools::{
    READ_ONLY_TOOLS, WEB_FETCH, WORKER_TOOLS, offered, worker_supports, worker_tool_manifest, worker_tools_for,
};

use super::tools::commit_id;
use super::{Caller, ControllerTool, RunCtx, reads, shown};
use crate::reading;
use crate::sandbox::agent_dir;
use andaime_agent::{HostCall, HostResult, PathRules, ToolHost, path_of};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use andaime_store::NewExec;
use andaime_tools::{ASKED_BYTES, SEE_ALL, USUAL_BYTES};
use async_trait::async_trait;
use link::{CUT_OFF, cut_off};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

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

/// What became of a call on the worker an agent was on before.
enum Elsewhere {
    /// It ran to its end there.
    Answered(ToolOutput),
    /// The move cut it off: what the agent is told, unless the call only read.
    CutOff(&'static str),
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

    /// What the commands of a tool of the controller's are numbered with: the call's own id, so that a restart goes
    /// on with them. An agent that moved in between has the call answered from the start, for what its first command
    /// committed was on the worker it left, and no worker takes over an id of another's.
    async fn numbered(&self, exec_id: &str) -> String {
        match self.ctx.store.exec(&commit_id(exec_id)).await {
            Ok(Some(row)) if row.worker_id != self.place.worker => format!("{exec_id}.{}", self.place.worker),
            Ok(_) => exec_id.to_owned(),
            Err(e) => {
                tracing::warn!(error = %e, "could not read where a call began");
                exec_id.to_owned()
            }
        }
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
            let id = self.numbered(&call.exec_id).await;
            return tokio::select! {
                biased;
                () = call.cancel.cancelled() => HostResult::error("Error: the call was cancelled."),
                r = tool.call(&self.ctx, &self.caller, &id, call.args) => r,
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
#[path = "host_tests.rs"]
mod tests;
