//! What the agent is: its role, its tools, its sandbox and its place in the queue.

use crate::run::dispatch::priority_of;
use crate::run::first::urgent;
use crate::run::host::{READ_ONLY_TOOLS, WEB_FETCH, offered};
use crate::run::prove::mend;
use crate::run::prove::tool::PROVE;
use crate::run::prove::write::TRY_TEST;
use crate::run::search::{WEB_SEARCH, may_search};
use crate::run::supervisor::{Supervisor, SupervisorError};
use crate::run::tools::NOTE;
use crate::run::{Cluster, skills};
use crate::sandbox::fit;
use andaime_agent::{PathRules, Priority, Spec, Ticket, system_prompt};
use andaime_core::ToolSpec;
use andaime_proto::Sandbox;
use andaime_store::{AgentRow, StoreError, TaskRow};
use std::collections::HashSet;

/// How urgent the turns of `task`'s agent are, when `unblocks` others wait for it: ordinary work goes
/// before its like when others wait, when it is nearly landed and only repairs what the gate
/// sent it back for, and when it repairs what broke for everybody. What only improves something goes beside ordinary
/// work once the gate sent it back: it is nearly done.
fn urgency(task: &TaskRow, unblocks: u32) -> Priority {
    match priority_of(&task.priority) {
        Priority::Normal if unblocks > 0 || task.data.send_backs > 0 || urgent(task) => Priority::Path,
        Priority::Improve if task.data.send_backs > 0 => Priority::Normal,
        given => given,
    }
}

impl Supervisor {
    /// The sandbox `agent` of `cluster` works in on `worker`, or `None` with sandboxes off.
    /// An online worker must be able to run it; an offline one is checked when it connects
    /// (the hub sends a sandboxed call to no worker that cannot run it).
    pub(in crate::run::supervisor) fn sandbox_on(
        &self,
        agent: &str,
        cluster: &str,
        worker: &str,
    ) -> Result<Option<Sandbox>, SupervisorError> {
        let sandbox = self
            .inner
            .ctx
            .settings
            .agent_sandbox(agent, cluster)
            .map_err(|source| SupervisorError::NoSandbox { agent: agent.to_owned(), source })?;
        if let Some(s) = &sandbox
            && let Some((_, caps)) = self.inner.link.sandbox_caps().into_iter().find(|(w, _)| w == worker)
        {
            fit(&caps, s).map_err(|reason| SupervisorError::Unfit { worker: worker.to_owned(), reason })?;
        }
        Ok(sandbox)
    }

    /// How urgent the turns of `task`'s agent are now, and how many tasks wait for it.
    pub(in crate::run::supervisor) async fn urgency_of(&self, task: &TaskRow) -> Result<(Priority, u32), StoreError> {
        let ctx = &self.inner.ctx;
        let unblocks = ctx.store.tasks(ctx.run_id).await?.iter().filter(|t| t.deps.contains(&task.id)).count();
        let unblocks = u32::try_from(unblocks).unwrap_or(u32::MAX);
        Ok((urgency(task, unblocks), unblocks))
    }

    pub(super) async fn spec(
        &self,
        agent: &AgentRow,
        cluster: &Cluster,
        task: &TaskRow,
        session: u32,
        rules: PathRules,
    ) -> Result<Spec, SupervisorError> {
        let ctx = &self.inner.ctx;
        let role = cluster.role;
        let helpers_enabled = ctx.settings.helpers.enabled;
        let mut tools: Vec<ToolSpec> =
            self.inner.worker_specs.iter().filter(|s| offered(role, &s.name, helpers_enabled)).cloned().collect();
        tools.extend(self.inner.tools.iter().map(|t| t.spec()).filter(|s| offered(role, &s.name, helpers_enabled)));
        tools.retain(|s| s.name != WEB_SEARCH || may_search(&ctx.settings, &cluster.id));
        let mends = mend::mends(ctx, task).await?;
        let of_use = |tool: &str| of_use(task, tool) || (mends && tool == PROVE);
        tools.retain(|s| of_use(&s.name) && ctx.settings.lets(&s.name));
        let mut parallel: HashSet<String> = READ_ONLY_TOOLS.iter().map(|s| (*s).to_owned()).collect();
        parallel.extend(self.inner.tools.iter().filter(|t| t.read_only()).map(|t| t.spec().name));
        if ctx.hub.services().is_some_and(|s| s.reading().of(&ctx.settings.project).is_some()) {
            // Pages come from the controller: no browser reaches them, and several may be asked for at once.
            tools.retain(|s| s.name != "browse");
            parallel.insert(WEB_FETCH.to_owned());
        }
        let (priority, unblocks) = self.urgency_of(task).await?;
        Ok(Spec {
            agent: agent.id.clone(),
            session,
            role: cluster.role,
            system: system_prompt(
                cluster.role,
                Some(&skills::with_standards(&cluster.playbook, skills::standards_of(ctx, task, &[]).await.as_ref())),
            ),
            tools,
            parallel,
            rules,
            ladder: ctx.settings.ladder,
            compact_at_pct: ctx.settings.compact_at_pct,
            max_turns: ctx.settings.max_turns,
            ticket: Ticket { agent: agent.id.clone(), what: format!("{} {}", task.id, task.title), priority, unblocks },
        })
    }
}

/// Whether who works on `task` has a use for `tool`, which its role may call.
fn of_use(task: &TaskRow, tool: &str) -> bool {
    let writes = task.writes_test().is_some();
    match tool {
        // Without an outcome there is nothing to prove, and who writes its test proves it with that.
        PROVE => task.data.outcome.is_some() && !writes,
        TRY_TEST => writes,
        // It would only be refused: whoever builds the outcome reads the notes.
        NOTE => !task.aside(),
        _ => true,
    }
}

#[cfg(test)]
#[path = "spec_tests.rs"]
mod tests;
