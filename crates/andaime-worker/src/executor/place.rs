//! Where a call runs: its folder, its lock, its sandbox, and what it may know of this machine.

use super::{Call, Executor};
use crate::sandbox::{Held, WORK_DIR};
use crate::services::Relay;
use crate::tools;
use andaime_core::{Mask, ToolOutput};
use andaime_proto::{EGRESS_METADATA, EgressUse, Network, Sandbox, ServiceAccess, is_service_env};
use andaime_tools::{LiveCalls, PathGuard};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Takes the token of a call out of what the call prints.
pub(crate) fn token_mask(access: &ServiceAccess) -> Mask {
    Mask::new([access.secret()])
}

pub(super) fn without_token(mut output: ToolOutput, token: &Mask) -> ToolOutput {
    output.content = token.text(&output.content);
    let metadata = output.metadata.to_string();
    if token.finds(metadata.as_bytes()) {
        output.metadata = serde_json::from_str(&token.text(&metadata)).unwrap_or_default();
    }
    output
}

/// What a call is told whose services cannot be reached: without it, a test that was skipped for
/// want of the variable looks like the test's own fault.
pub(super) fn no_addresses(access: &ServiceAccess, why: &str) -> String {
    let names: Vec<String> = access.vars.iter().map(|v| format!("${}", v.env)).collect();
    format!("[the worker could not set {} for this call: {why}]", names.join(", "))
}

impl Executor {
    /// The variables with the addresses of a call's services, as its command reaches them from
    /// `network`: that of its sandbox, or `None` for a command on this machine itself.
    pub(super) async fn addresses(
        &self,
        access: &ServiceAccess,
        network: Option<&Network>,
    ) -> Result<Vec<(String, String)>, String> {
        let relay = self.relay.as_ref().ok_or("this worker has no relay")?;
        let base = match network {
            None => relay.on_loopback().await,
            Some(Network::Default) => relay.on_bridge(&self.sandboxes.docker).await,
            Some(Network::Proxy) => Ok(Relay::through_the_proxy()),
            Some(Network::Disabled | Network::Sealed | Network::Unknown(_)) => {
                return Err("its sandbox has no network".to_owned());
            }
        };
        let base = base.map_err(|e| {
            tracing::warn!(error = %e, "a call runs without the addresses of its services");
            e.to_string()
        })?;
        let vars = access.vars.iter().filter(|v| is_service_env(&v.env));
        Ok(vars.map(|v| (v.env.clone(), access.address(&base, &v.service))).collect())
    }

    /// Takes the lock of the call's agent, if it has one, and finds its working directory;
    /// `Ok(None)` when `deadline` comes first.
    ///
    /// A sandboxed agent's shell call runs alone, and so does a call of the worker's own tools in
    /// its folder; its file tools run together. The lock is held outside the call, so it outlives
    /// a call stopped part way. It is taken before the working directory is looked for: a
    /// concurrent repo call holds the agent's lock while its checkout is moved into
    /// `.andaime-held`, and a file tool waiting for the lock must see the checkout back, not
    /// report it missing.
    ///
    /// # Errors
    /// What to answer instead of running the call.
    pub(super) async fn enter(
        &self,
        place: &Place,
        cwd: Option<&str>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Option<(Option<Held>, PathBuf)>, String> {
        let held = match &place.agent {
            None => None,
            Some(agent) => {
                match tokio::time::timeout_at(deadline, self.sandboxes.hold(agent, place.exclusive, cancel)).await {
                    Err(_) => {
                        cancel.cancel();
                        return Ok(None);
                    }
                    Ok(Ok(Some(held))) => Some(held),
                    Ok(Ok(None)) => return Err("Cancelled while waiting for the agent's running call.".to_owned()),
                    Ok(Err(e)) => return Err(format!("Error: {e}")),
                }
            }
        };
        let cwd = match cwd {
            None => place.default_cwd.clone(),
            Some(dir) => place
                .guard
                .resolve(&self.workspace, dir)
                .map_err(|e| format!("Error: the working directory is not allowed: {e}"))?,
        };
        if !cwd.is_dir() {
            return Err(format!("Error: the working directory {} does not exist.", cwd.display()));
        }
        Ok(Some((held, cwd)))
    }

    /// Where a sandboxed call runs: confined to the agent's folder, `shell` and the web tools'
    /// programs in its container.
    /// The worker's own tools (`repo`) run in the worker, from the workspace, but may touch only
    /// the agent's folder, and while none of the agent's processes runs.
    pub(super) fn sandboxed(&self, sandbox: Sandbox, tool: &str) -> Result<Place, String> {
        sandbox.validate().map_err(|e| format!("the sandbox is not valid: {e}"))?;
        let root = self.sandboxes.folder_of(&sandbox).map_err(|e| e.to_string())?;
        let agent = sandbox.name.clone();
        let guard = Arc::new(self.guard.confined(&root, Some(WORK_DIR)));
        if self.own_tools.iter().any(|t| t == tool) {
            return Ok(Place {
                guard,
                default_cwd: self.workspace.clone(),
                container: None,
                agent: Some(agent),
                exclusive: true,
                proxied: false,
            });
        }
        // A call that runs commands is alone, and so is one of the web tools: their programs run in
        // the container or host outside the confined folder.
        let alone = tools::wants_tools(tool) || matches!(tool, "web_fetch" | "browse");
        let proxied = alone && sandbox.network == Network::Proxy;
        Ok(Place {
            guard,
            default_cwd: root.clone(),
            container: Some((sandbox, root)),
            agent: Some(agent),
            exclusive: alone,
            proxied,
        })
    }
}

/// Registers a call's workspace paths in the live-call registry until it ends.
pub(super) struct LiveCallGuard {
    live: LiveCalls,
    exec_id: String,
}

impl LiveCallGuard {
    pub(super) fn new(live: LiveCalls, exec_id: &str, paths: Vec<String>) -> Self {
        live.begin(exec_id, paths);
        Self { live, exec_id: exec_id.to_owned() }
    }
}

impl Drop for LiveCallGuard {
    fn drop(&mut self) {
        self.live.end(&self.exec_id);
    }
}

/// The workspace paths a call uses while it runs: its working directory, and a repo call's
/// `dir`. A guarded `clean_gate` call registers nothing: the directory it removes must not look
/// busy because of the cleanup call itself.
pub(super) fn live_paths_for_call(call: &Call) -> Vec<String> {
    if call.tool == "repo" && call.input.get("action").and_then(Value::as_str) == Some("clean_gate") {
        return Vec::new();
    }
    let mut paths = Vec::new();
    if let Some(cwd) = &call.cwd {
        paths.push(cwd.clone());
    }
    if call.tool == "repo"
        && let Some(dir) = call.input.get("dir").and_then(Value::as_str)
    {
        paths.push(dir.to_owned());
    }
    paths
}

/// `out` with `usage` in its metadata, under [`EGRESS_METADATA`].
pub(super) fn with_egress(out: ToolOutput, usage: &EgressUse) -> ToolOutput {
    match serde_json::to_value(usage) {
        Ok(usage) => tools::with_metadata(out, [(EGRESS_METADATA, usage)]),
        Err(_) => out,
    }
}

/// Where one call runs.
pub(super) struct Place {
    pub(super) guard: Arc<PathGuard>,
    pub(super) default_cwd: PathBuf,
    /// The container its commands run in, and the agent's folder on the worker.
    pub(super) container: Option<(Sandbox, PathBuf)>,
    /// The sandboxed agent whose lock the call holds.
    pub(super) agent: Option<String>,
    /// Whether it holds the lock alone.
    pub(super) exclusive: bool,
    /// Whether the call's requests to the egress proxy are counted in its result.
    pub(super) proxied: bool,
}

#[cfg(test)]
#[path = "place_tests.rs"]
mod tests;
