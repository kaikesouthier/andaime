//! What the control agents share: the [`ControllerHost`] that runs controller tools in the
//! controller and hands every other call to the read-only worker tools, the control session
//! loop with its owner holds, and the helpers every control agent's packet uses. Their sessions
//! are kept by the supervisor's journal, like every agent's; the planner's own pool and tools
//! stay in [`super::plan`].

use super::journal::load_session;
use super::{Caller, ControllerTool, Models, PauseGate, RunCtx, RunEvent};
use andaime_agent::{Ctl, Ended, HostCall, HostResult, Journal, Priority, Saved, Session, Spec, ToolHost};
use andaime_store::{AgentState, TaskRow};
use async_trait::async_trait;
use std::fmt::Write as _;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

/// The cluster the control agents belong to: the panel's center.
pub const CONTROL_CLUSTER: &str = "center";

/// The longest task title, in characters: a title goes into every digest and plan packet.
pub(crate) const MAX_TITLE_CHARS: usize = 120;

/// The priority of a control session's turns: first in line, unless the masters' paid provider
/// is capped and they run on the bulk provider, where they go behind the workers.
#[must_use]
pub fn control_priority(models: &dyn Models) -> Priority {
    if models.masters_moved() { Priority::Improve } else { Priority::Control }
}

/// Runs a control session until it ends; the run's shutdown stops it at a turn boundary.
///
/// No turn starts while the owner holds the agent (pausing the center holds the control
/// agents): a hold set during a turn stops the session at the turn's end, and the session
/// carries on from the store once the agent is resumed.
pub(crate) async fn run_control_session(
    ctx: &RunCtx,
    spec: Spec,
    routes: andaime_agent::Routes,
    host: Arc<dyn ToolHost>,
    journal: Arc<dyn Journal>,
    saved: Saved,
) -> Ended {
    let agent = spec.agent.clone();
    let mut events = ctx.events.subscribe();
    let mut saved = saved;
    loop {
        if held(ctx, &agent).await {
            // The panel learns that the session waits.
            ctx.emit(RunEvent::Agent { id: agent.clone() });
            if !wait_unheld(ctx, &agent, &mut events).await {
                return Ended::Stopped;
            }
        }
        let ctl = Ctl {
            stop: ctx.shutdown.child_token(),
            abort: CancellationToken::new(),
            gate: Some(Arc::new(PauseGate::new(ctx.clone()))),
            ..Ctl::default()
        };
        let watch = tokio::spawn(stop_when_held(ctx.clone(), agent.clone(), ctl.stop.clone(), ctx.events.subscribe()));
        // A hold set before the watch listened is not missed.
        if held(ctx, &agent).await {
            ctl.stop.cancel();
        }
        // Control agents get no messages from the machine: their packet says everything.
        let (_tx, mut inbox) = mpsc::channel(1);
        let session = Session::new(spec.clone(), routes.clone(), Arc::clone(&host), Arc::clone(&journal), saved);
        let ended = session.run(&mut inbox, &ctl).await;
        watch.abort();
        if ended != Ended::Stopped || ctx.shutdown.is_cancelled() {
            return ended;
        }
        // Held at a turn boundary: carry on from what the store holds once resumed.
        saved = match load_session(&ctx.store, &agent, spec.session).await {
            Ok(Some((_, saved))) => saved,
            Ok(None) => return Ended::Failed { reason: format!("session {} is not stored", spec.session) },
            Err(e) => return Ended::Failed { reason: e.to_string() },
        };
    }
}

/// Whether the owner holds a control agent (paused or stopped). A planner of the pool is also
/// held while the first planner is: a hold on `master-plan` holds the whole pool, so
/// an extra planner never bypasses it.
pub(crate) async fn held(ctx: &RunCtx, agent: &str) -> bool {
    if held_agent(ctx, agent).await {
        return true;
    }
    pooled(ctx, agent) && held_agent(ctx, &ctx.names.planner(1)).await
}

async fn held_agent(ctx: &RunCtx, agent: &str) -> bool {
    match ctx.store.agent(agent).await {
        Ok(Some(a)) => matches!(a.state, AgentState::Paused | AgentState::Stopped),
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(%agent, error = %e, "could not read a control agent's hold");
            false
        }
    }
}

/// Whether a hold event for `event_agent` concerns `agent`: its own, or the base planner's for
/// another planner of the pool.
fn watches_hold(ctx: &RunCtx, event_agent: &str, agent: &str) -> bool {
    event_agent == agent || (pooled(ctx, agent) && event_agent == ctx.names.planner(1))
}

/// Whether `agent` is a planner beside the first one.
fn pooled(ctx: &RunCtx, agent: &str) -> bool {
    ctx.names.planner_index(agent).is_some_and(|n| n > 1)
}

/// Waits while `agent` is held, looking again on each of its events. False when the run stops
/// meanwhile.
async fn wait_unheld(ctx: &RunCtx, agent: &str, events: &mut broadcast::Receiver<RunEvent>) -> bool {
    while held(ctx, agent).await {
        loop {
            tokio::select! {
                () = ctx.shutdown.cancelled() => return false,
                e = events.recv() => match e {
                    Ok(RunEvent::Agent { id }) if watches_hold(ctx, &id, agent) => break,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => break,
                    Err(broadcast::error::RecvError::Closed) => return false,
                },
            }
        }
    }
    !ctx.shutdown.is_cancelled()
}

/// Stops a control session at its next turn boundary once its agent is held.
pub(crate) async fn stop_when_held(
    ctx: RunCtx,
    agent: String,
    stop: CancellationToken,
    mut events: broadcast::Receiver<RunEvent>,
) {
    loop {
        match events.recv().await {
            Ok(RunEvent::Agent { id }) if watches_hold(&ctx, &id, &agent) => {}
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
        if held(&ctx, &agent).await {
            stop.cancel();
            return;
        }
    }
}

/// How a session ended, as the store keeps it.
pub(crate) fn ended_label(ended: &Ended) -> &'static str {
    match ended {
        Ended::Finished => "finished",
        Ended::Stopped => "stopped",
        Ended::Parked { .. } => "parked",
        Ended::OutOfTurns => "out_of_turns",
        Ended::Failed { .. } => "failed",
    }
}

/// What a task writes that the machine keeps and that never comes onto main, if that is its work.
pub(crate) fn written_aside(t: &TaskRow) -> Option<String> {
    if let Some(outcome) = t.writes_test() {
        return Some(format!("the test of {outcome}"));
    }
    if t.plans() {
        return Some("a document of the first wave".to_owned());
    }
    t.writes_list().then(|| "the list of outcomes".to_owned())
}

/// One task in a packet or a digest. The title, which a model or the owner wrote, is quoted.
/// The lease suffix is bounded and quoted and only appears for fields that are set.
pub(crate) fn task_line(t: &TaskRow, policy: andaime_store::LeasePolicy) -> String {
    let title = quote(&t.title, MAX_TITLE_CHARS);
    let mut line = format!("- {} [{}] {title} ({}, {}, {})", t.id, t.state, t.cluster, t.kind, t.priority);
    if !t.deps.is_empty() {
        let _ = write!(line, "; after {}", t.deps.join(", "));
    }
    if let Some(lower) = &t.data.builds_on {
        let _ = write!(line, "; builds on {lower}, lands after it and waits in the gate until then");
    }
    if let Some(owner) = &t.owner {
        let _ = write!(line, "; owner {owner}");
    }
    if t.data.send_backs > 0 {
        let _ = write!(line, "; sent back {}x", t.data.send_backs);
        if t.data.conflict_send_backs > 0 {
            let _ = write!(line, " ({} conflict)", t.data.conflict_send_backs);
        }
    }
    if let Some(parent) = &t.data.parent {
        let _ = write!(line, "; helper of {parent}");
    }
    let lease = andaime_store::Lease::of_data(&t.data, &t.kind, policy);
    if let Some(what) = written_aside(t) {
        // Called read-only, the overseer told its agent to stop, for it could not do its task.
        let _ = write!(line, "; writes {what}, for which its agent has all it needs");
    } else if lease.read_only {
        line.push_str("; read-only");
    } else {
        let mode = match lease.mode {
            andaime_store::LeaseMode::Serial => "serial",
            andaime_store::LeaseMode::Optimistic => "optimistic",
        };
        let _ = write!(line, "; lease {mode}");
        if t.data.files.is_empty() {
            if t.kind != "research" {
                line.push_str("; writes any file");
            }
        } else {
            let _ = write!(line, "; writes {}", quoted_list(&t.data.files));
        }
    }
    if !t.data.exclusive.is_empty() {
        let _ = write!(line, "; exclusive {}", quoted_list(&t.data.exclusive));
    }
    if !t.data.reads.is_empty() {
        let _ = write!(line, "; reads {}", quoted_list(&t.data.reads));
    }
    if !t.data.base_sha.is_empty() {
        let short: String = t.data.base_sha.chars().take(7).collect();
        let _ = write!(line, "; base {short}");
    }
    if !t.data.actual_files.is_empty() {
        let _ = write!(line, "; changed {}", quoted_list(&t.data.actual_files));
        let written = andaime_store::Lease::of_data(&t.data, &t.kind, andaime_store::LeasePolicy::Legacy);
        let undeclared: Vec<String> =
            t.data.actual_files.iter().filter(|file| !written.allows_file(file)).cloned().collect();
        if !undeclared.is_empty() {
            // The gate takes an optimistic task's files wherever they are. Called undeclared, they
            // had agents told to throw finished work away.
            let _ = match lease.mode {
                andaime_store::LeaseMode::Serial => write!(line, "; undeclared {}", quoted_list(&undeclared)),
                andaime_store::LeaseMode::Optimistic => write!(
                    line,
                    "; more than it declared, which is allowed and which the gate settles: {}",
                    quoted_list(&undeclared)
                ),
            };
        }
    }
    if t.data.lease_rev > 0 {
        let _ = write!(line, "; lease_rev {}", t.data.lease_rev);
    }
    line
}

/// A bounded list of quoted entries for a packet line: at most `MAX_PACKET_LIST` entries, then
/// `, …` when more were omitted.
fn quoted_list(items: &[String]) -> String {
    const MAX_PACKET_LIST: usize = 4;
    let mut out: Vec<String> = items.iter().take(MAX_PACKET_LIST).map(|s| quote(s, 80)).collect();
    if items.len() > MAX_PACKET_LIST {
        out.push("…".to_owned());
    }
    out.join(", ")
}

/// Text an agent or the repository wrote (a title, a status, a reason) as it goes into a control
/// agent's packet: in double quotes, on one line, at most `max_chars` characters. Quotes,
/// backslashes, line breaks and other control or layout characters are escaped, so the text can
/// neither end its quote nor start a line of its own: the packet's structure stays the
/// controller's, and the packet says that quoted text is data.
pub(crate) fn quote(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    let mut out = String::with_capacity(text.len().min(max_chars.saturating_mul(4)) + 2);
    out.push('"');
    for (i, c) in text.chars().enumerate() {
        if i == max_chars {
            out.push('…');
            break;
        }
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if hidden(c) => {
                let _ = write!(out, "\\u{{{:04x}}}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Characters that break or reorder a line without showing: controls, line and paragraph
/// separators, direction marks and overrides, the byte-order mark.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200e}' | '\u{200f}' | '\u{feff}')
        || ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
}

/// Runs controller tools in the controller and every other call on `fallback` (the read-only
/// worker tools), or answers that there is no such tool.
pub(crate) struct ControllerHost {
    ctx: RunCtx,
    caller: Caller,
    tools: Vec<(String, Arc<dyn ControllerTool>)>,
    fallback: Option<Arc<dyn ToolHost>>,
}

impl ControllerHost {
    pub(crate) fn new(
        ctx: RunCtx,
        caller: Caller,
        tools: Vec<Arc<dyn ControllerTool>>,
        fallback: Option<Arc<dyn ToolHost>>,
    ) -> Self {
        let tools = tools.into_iter().map(|t| (t.spec().name, t)).collect();
        Self { ctx, caller, tools, fallback }
    }
}

#[async_trait]
impl ToolHost for ControllerHost {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if let Some((_, tool)) = self.tools.iter().find(|(name, _)| name == call.name) {
            return tool.call(&self.ctx, &self.caller, &call.exec_id, call.args).await;
        }
        match &self.fallback {
            Some(host) => host.call(call).await,
            None => HostResult::error(format!("Error: there is no tool `{}`.", call.name)),
        }
    }
}
