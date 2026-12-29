//! The agent's checkout: made, brought to where its task stands, and kept when a session goes on.

mod ensure;

use crate::git::MAIN;
use crate::run::host::Place;
use crate::run::journal::encode_packet;
use crate::run::prove::ahead;
use crate::run::supervisor::back::{REASONS_READ, came_back, told};
use crate::run::supervisor::packet::{machine_message, workspace_of};
use crate::run::supervisor::{Supervisor, SupervisorError};
use crate::run::{RunEvent, repo};
use andaime_agent::{Ctl, Saved};
use andaime_store::{AgentRow, TaskRow};
use serde_json::Value;

/// The commit a real worker's `repo checkout` reports as `head`; fake links without one leave
/// `base_sha` empty (tolerated everywhere).
pub(super) fn checkout_head(content: &str) -> Option<String> {
    serde_json::from_str::<Value>(content)
        .ok()?
        .get("head")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|head| !head.is_empty())
        .map(str::to_owned)
}

/// Whether the worker's `repo checkout` kept a branch it already had: that one may be behind
/// what was pushed from another worker meanwhile.
pub(super) fn kept_local_branch(content: &str) -> bool {
    serde_json::from_str::<Value>(content).is_ok_and(|v| v.get("from").and_then(Value::as_str) == Some("local"))
}

/// Whether the worker's `repo checkout` found changes in it that no commit has.
pub(super) fn has_open_changes(content: &str) -> bool {
    serde_json::from_str::<Value>(content).is_ok_and(|v| v.get("clean").and_then(Value::as_bool) == Some(false))
}

/// How bringing a branch into a checkout went.
#[derive(Debug, Default)]
struct Synced {
    /// What the agent is told; empty when there was nothing to bring in.
    note: String,
    /// Whether the agent has something to do about it: conflicts, or a merge that did not happen.
    open: bool,
}

impl Supervisor {
    /// Brings the pushed task branch into a checkout that was there already: the agent may be
    /// back on a worker whose checkout is from before it worked elsewhere, and could not push
    /// from it. Commits only this checkout has are kept (the two are merged). The agent is told
    /// when that leaves it something to do.
    pub(super) async fn catch_up_branch(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        id: String,
        ctl: &Ctl,
    ) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        let branch = repo::task_branch(task);
        // Nothing was ever pushed: the checkout has all there is.
        if !matches!(ctx.repos.rev(&ctx.settings.project, &branch).await, Ok(Some(_))) {
            return Ok(());
        }
        let synced = self.sync_upstream(agent, place, id, &branch, ctl).await?;
        if synced.open && !self.message(&agent.id, &synced.note) {
            tracing::warn!(agent = %agent.id, task = %task.id, note = %synced.note, "could not tell the agent about its branch");
        }
        Ok(())
    }

    /// Work that came back: brings the latest main and the task branch's pushed tip into the
    /// checkout, then carries the session `from` (the one that finished it) on as a new session
    /// whose next message says why. That message is stored before the session runs, so a stop
    /// before its first turn does not lose it; until then, a restart starts here again with the
    /// same sync.
    pub(super) async fn go_back(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        from: u32,
        ctl: &Ctl,
    ) -> Result<(u32, Saved, Option<String>), SupervisorError> {
        let ctx = &self.inner.ctx;
        // A session carried on must not run its turns on a checkout that is not on the
        // worker: check it out again when it is gone (a hold cut by a restart, a worker
        // restart), never burning turns on a missing workspace.
        let workspace = self.ensure_checkout(agent, task, place, from, ctl).await?;
        // The finished session and the round name the sync: asked again, the worker's journal
        // answers it.
        let id = format!("{}.{from}.sync{}", agent.id, task.data.send_backs);
        let synced = self.bring_in(agent, task, place, &id, ctl).await?;
        let reasons = ctx.store.gate_reasons(&task.id, REASONS_READ).await?;
        let id = format!("{}.{from}.aside{}", agent.id, task.data.send_backs);
        let laid = self.lay_aside(agent, task, place, id, (&reasons, &[]), ctl).await?;
        let text = machine_message(&came_back(&task.id, told(&reasons).as_ref(), &synced, laid));
        let number = ctx.store.continue_agent_session(&agent.id, from, &encode_packet(&text)?).await?;
        ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        Ok((number, self.load(&agent.id, number).await?, workspace.or_else(|| workspace_of(agent, &task.id))))
    }

    /// Merges into the checkout of work that came back what it has to fit with: the latest main, the
    /// task branch as it was pushed (perhaps from another worker), and the waiting work it builds on,
    /// which may have been mended meanwhile. Returns what the agent has to know of it.
    pub(super) async fn bring_in(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        id: &str,
        ctl: &Ctl,
    ) -> Result<String, SupervisorError> {
        let mut notes = vec![self.sync_upstream(agent, place, id.to_owned(), MAIN, ctl).await?.note];
        let branch = repo::task_branch(task);
        notes.push(self.sync_upstream(agent, place, format!("{id}.task"), &branch, ctl).await?.note);
        let below = ahead::starts_from(&self.inner.ctx, task).await?;
        if below != MAIN {
            notes.push(self.sync_upstream(agent, place, format!("{id}.below"), &below, ctl).await?.note);
        }
        notes.retain(|note| !note.is_empty());
        Ok(notes.join(" "))
    }

    /// Merges `base` (the latest main, or the pushed task branch) into the checkout's branch.
    /// A branch not pushed yet is an empty no-op.
    async fn sync_upstream(
        &self,
        agent: &AgentRow,
        place: &Place,
        id: String,
        base: &str,
        ctl: &Ctl,
    ) -> Result<Synced, SupervisorError> {
        let lower = if base == MAIN { "the latest main".to_owned() } else { format!("the task branch `{base}`") };
        let title = if base == MAIN { "The latest main".to_owned() } else { format!("The task branch `{base}`") };
        let sync = repo::sync_exec(id, &place.worker, &place.dir, base, &agent.id);
        Ok(match repo::run(self.inner.link.as_ref(), sync, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => {
                let missing = serde_json::from_str::<Value>(&out.content)
                    .ok()
                    .and_then(|v| v.get("missing").and_then(Value::as_bool))
                    .unwrap_or(false);
                if missing {
                    return Ok(Synced::default());
                }
                let conflicts = repo::sync_conflicts(&out.content);
                if conflicts.is_empty() {
                    Synced { note: format!("{title} is merged into your branch."), open: false }
                } else {
                    let note = format!(
                        "Merging {lower} into your branch left conflicts in: {}. Resolve them (remove every conflict \
                         marker) before you finish.",
                        conflicts.join(", ")
                    );
                    Synced { note, open: true }
                }
            }
            Err(repo::RepoRunError::Cancelled) => return Err(SupervisorError::Stopped),
            Err(e @ repo::RepoRunError::Output { .. }) => {
                self.record_repo_fault(&place.worker, &agent.id, &e).await;
                Synced { note: format!("Bringing in {lower} failed: {e}"), open: true }
            }
            Err(repo::RepoRunError::Link(e)) => {
                let note = format!(
                    "Bringing in {lower} got no result ({e}): merge `origin/{base}` into your branch before you \
                     finish."
                );
                Synced { note, open: true }
            }
        })
    }
}

#[cfg(test)]
#[path = "checkout_tests.rs"]
mod tests;
