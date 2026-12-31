//! One claimed call: what it waits for, the running of it, and what is confirmed gone after it.

use super::place::{Place, no_addresses, with_egress};
use super::{Call, Executor};
use crate::sandbox::{CheckoutTools, GATE_IDLE, Held, SandboxShell};
use crate::tools;
use crate::tools::{Need, Unready};
use andaime_core::ToolOutput;
use andaime_proto::{Sandbox, ServiceAccess};
use andaime_tools::{OutputLimits, OutputSink, ShellHost, ToolCtx};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long a tool gets to stop its processes after its time ran out.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often a call waits for tools: once, and again when its checkout asked for others by the
/// time they were there.
const TOOL_WAITS: u32 = 4;

/// What a call has once nothing is left to wait for.
struct Admitted {
    /// When its own time is over.
    deadline: Instant,
    /// The lock of its agent, if it has one.
    held: Option<Held>,
    cwd: PathBuf,
    /// What its commands get of what the checkout declares.
    checkout: Option<CheckoutTools>,
}

fn timed_out(timeout: Duration) -> ToolOutput {
    ToolOutput::error(format!("Error: the call did not finish within {} s and was stopped.", timeout.as_secs()))
}

impl Executor {
    pub(super) async fn run_inner(
        &self,
        call: Call,
        cancel: CancellationToken,
        output: Option<OutputSink>,
        waits: &(dyn Fn(u32) + Send + Sync),
    ) -> ToolOutput {
        if cancel.is_cancelled() {
            return ToolOutput::error("Cancelled before it started.");
        }
        match self.run_claimed(call, cancel, output, waits).await {
            Ok(out) | Err(out) => out,
        }
    }

    /// # Errors
    /// What to answer instead when the call did not run.
    async fn run_claimed(
        &self,
        call: Call,
        cancel: CancellationToken,
        output: Option<OutputSink>,
        waits: &(dyn Fn(u32) + Send + Sync),
    ) -> Result<ToolOutput, ToolOutput> {
        self.admit_room(&call).await?;
        self.start_on_disk(&call.tool).await?;
        let Call { exec_id, tool, input, cwd, timeout, sandbox, web_proxy, services } = call;
        let place = match sandbox {
            None => self.unconfined(),
            Some(sandbox) => {
                self.sandboxed(sandbox, &tool).map_err(|message| ToolOutput::error(format!("Error: {message}")))?
            }
        };
        if place.agent.is_some() {
            self.restore_left_held().await;
        }
        let Admitted { deadline, held, cwd, checkout } =
            self.admit(&place, &tool, cwd.as_deref(), timeout, &cancel, waits).await?;
        // A sandbox on the egress `proxy` network already leaves through the worker's proxy;
        // the controller's web proxy would bypass that profile, so it is not used there.
        let web_proxy = if place.proxied { None } else { web_proxy };
        let (services, unreachable) = self.services_of(services.as_deref(), &place).await;
        let env = if place.container.is_some() { Vec::new() } else { services.clone() };
        let Place { guard, container, agent, proxied, .. } = place;
        let ctx = ToolCtx {
            cwd,
            guard,
            cancel,
            output,
            limits: OutputLimits::default(),
            shell_host: container.map(|(sandbox, root)| self.shell_in(sandbox, root, checkout.clone(), services)),
            web_proxy,
            live: self.live.clone(),
            exec_id: Some(exec_id),
            env,
        };
        let agent = agent.as_deref();
        let out = self.run_until(deadline, &tool, input, &ctx, agent.filter(|_| proxied)).await;
        let out = self.with_notes(out.unwrap_or_else(|| timed_out(timeout)), checkout.as_ref(), agent, unreachable);
        if tool == "repo" && agent.is_none() {
            // It may have removed gate checkouts: their containers go with them.
            self.sandboxes.sweep_gate_containers(GATE_IDLE).await;
        }
        Ok(match agent.zip(held) {
            None => out,
            Some((agent, held)) => self.let_go(out, agent, held).await,
        })
    }

    /// Waits until the record of the call's start is on the disk: without it, a call could run
    /// twice after a crash. One that changes nothing may.
    async fn start_on_disk(&self, tool: &str) -> Result<(), ToolOutput> {
        if !self.registry.get(tool).is_some_and(|tool| tool.read_only())
            && let Err(e) = self.on_disk().await
        {
            tracing::error!(error = %e, "could not sync the exec journal");
            return Err(ToolOutput::error(format!(
                "The worker could not note that this call starts, so it did not run: {e}"
            )));
        }
        Ok(())
    }

    /// Where a call without a sandbox runs: in the workspace, as the worker itself.
    fn unconfined(&self) -> Place {
        Place {
            guard: Arc::clone(&self.guard),
            default_cwd: self.workspace.clone(),
            container: None,
            agent: None,
            exclusive: false,
            proxied: false,
        }
    }

    /// For a sandboxed agent's call: a checkout a crashed call or failed move-back left held goes
    /// back before the agent's folder is mounted or its working directory looked for. The scan
    /// runs off the runtime thread; concurrent calls serialize inside the claims lock and a
    /// second restore of the same workspace returns at once.
    async fn restore_left_held(&self) {
        let workspace = self.workspace.clone();
        let restored = tokio::task::spawn_blocking(move || crate::repo::restore_held(&workspace)).await;
        match restored {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "could not restore checkouts held since an earlier call");
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not restore checkouts held since an earlier call");
            }
        }
    }

    /// Gets the call its agent's lock, its working directory and the tools its checkout declares.
    /// Its own time starts anew once tools it waited for are there.
    ///
    /// # Errors
    /// What to answer instead of running the call.
    async fn admit(
        &self,
        place: &Place,
        tool: &str,
        cwd: Option<&str>,
        timeout: Duration,
        cancel: &CancellationToken,
        waits: &(dyn Fn(u32) + Send + Sync),
    ) -> Result<Admitted, ToolOutput> {
        let mut waited = 0;
        loop {
            let deadline = Instant::now() + timeout;
            let (held, cwd) = match self.enter(place, cwd, deadline, cancel).await {
                Ok(Some(entered)) => entered,
                Ok(None) => return Err(timed_out(timeout)),
                Err(message) => return Err(ToolOutput::error(message)),
            };
            let need = match self.declared_at(place, tool, &cwd).await {
                Ok(None) => return Ok(Admitted { deadline, held, cwd, checkout: None }),
                Ok(Some(tools::Start::Now(checkout))) => {
                    return Ok(Admitted { deadline, held, cwd, checkout: Some(checkout) });
                }
                Ok(Some(tools::Start::After(need))) => need,
                Err(why) => return Err(tools::not_run(&why)),
            };
            // Others of the agent's calls may go on meanwhile.
            drop(held);
            if waited == TOOL_WAITS {
                return Err(tools::not_run(&Unready::Unavailable("what is declared keeps changing".to_owned())));
            }
            waited += 1;
            waits(Need::up_to_secs().saturating_add(u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX)));
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ToolOutput::error("Cancelled while waiting for its tools.")),
                met = need.meet() => if let Err(why) = met {
                    return Err(tools::not_run(&why));
                },
            }
        }
    }

    /// What the checkout at `cwd` declares, for a call that runs commands in a container.
    async fn declared_at(&self, place: &Place, tool: &str, cwd: &Path) -> Result<Option<tools::Start>, Unready> {
        match &place.container {
            Some((sandbox, root)) if tools::wants_tools(tool) => {
                self.sandboxes.declared(sandbox, root, &place.guard, cwd).await
            }
            _ => Ok(None),
        }
    }

    /// The variables with the addresses of the call's services, and what it is told when they
    /// cannot be reached.
    async fn services_of(
        &self,
        services: Option<&ServiceAccess>,
        place: &Place,
    ) -> (Vec<(String, String)>, Option<String>) {
        match services {
            None => (Vec::new(), None),
            Some(access) => match self.addresses(access, place.container.as_ref().map(|(s, _)| &s.network)).await {
                Ok(services) => (services, None),
                Err(why) => (Vec::new(), Some(no_addresses(access, &why))),
            },
        }
    }

    /// The shell of a call whose commands run in the container of `sandbox`.
    fn shell_in(
        &self,
        sandbox: Sandbox,
        root: PathBuf,
        checkout: Option<CheckoutTools>,
        services: Vec<(String, String)>,
    ) -> Arc<dyn ShellHost> {
        Arc::new(SandboxShell { sandboxes: Arc::clone(&self.sandboxes), sandbox, root, checkout, services })
    }

    /// Runs the tool until `deadline`; `None` when it had not finished by then and was stopped.
    /// The requests to the egress proxy are counted in its result for the agent `proxied`.
    async fn run_until(
        &self,
        deadline: Instant,
        tool: &str,
        input: Value,
        ctx: &ToolCtx,
        proxied: Option<&str>,
    ) -> Option<ToolOutput> {
        let run = async {
            let egress = self.sandboxes.egress();
            if let Some(agent) = proxied {
                egress.begin_call(agent);
            }
            let out = self.registry.run(tool, input, ctx).await;
            // The agent's lock is held: the requests counted are this call's.
            match proxied.and_then(|agent| egress.end_call(agent)) {
                Some(usage) => with_egress(out, &usage),
                None => out,
            }
        };
        tokio::pin!(run);
        tokio::select! {
            out = &mut run => Some(out),
            () = tokio::time::sleep_until(deadline) => {
                ctx.cancel.cancel();
                // Let the tool stop what it started (a shell kills its process group).
                if tokio::time::timeout(STOP_GRACE, &mut run).await.is_err() {
                    tracing::warn!("the tool did not stop after its time ran out");
                }
                None
            }
        }
        // A call that did not stop is dropped here, with whatever it had not finished.
    }

    /// `out` with what the worker adds to it: the tools its commands ran with, why its container
    /// stopped under it, and which services were `unreachable`.
    fn with_notes(
        &self,
        out: ToolOutput,
        checkout: Option<&CheckoutTools>,
        agent: Option<&str>,
        unreachable: Option<String>,
    ) -> ToolOutput {
        let out = match checkout {
            Some(checkout) => tools::with_tools(out, checkout),
            None => out,
        };
        let out = match agent.and_then(|agent| self.sandboxes.take_stopped(agent)) {
            Some(why) => tools::cut_short(out, why),
            None => out,
        };
        match unreachable {
            Some(note) => ToolOutput { content: format!("{}\n{note}", out.content), ..out },
            None => out,
        }
    }

    /// Lets the agent's lock go. Whatever a shell call left in the agent's container (all of it,
    /// if the call was dropped part way) is confirmed gone before it goes to anyone else.
    async fn let_go(&self, mut out: ToolOutput, agent: &str, held: Held) -> ToolOutput {
        if let Err(e) = self.sandboxes.settle_dirty(agent).await {
            out.content = format!("{}\n[{e}]", out.content);
            out.is_error = true;
        }
        // The idle hour counts from the call's end: a long call may have outlasted the time its
        // container was marked used when the call began.
        self.sandboxes.mark_used(agent);
        drop(held);
        out
    }
}
