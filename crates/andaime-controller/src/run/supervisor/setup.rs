use super::aside;
use super::back::{REASONS_READ, came_back, told};
use super::packet::{Before, machine_message, packet, workspace_of};
use super::{MOVED_ON, Mode, PACKET_NOTES, Supervisor, SupervisorError, TASK_SESSION, WORKSPACES};
use crate::git::MAIN;
use crate::run::dispatch::priority_of;
use crate::run::host::{AgentHost, Place, READ_ONLY_TOOLS, WEB_FETCH, offered};
use crate::run::journal::{StoreJournal, encode_packet, load_session};
use crate::run::prove::ahead;
use crate::run::prove::tool::{PROVE, tell_builder};
use crate::run::prove::wave;
use crate::run::prove::write::{self, TRY_TEST};
use crate::run::repo;
use crate::run::search::{WEB_SEARCH, may_search};
use crate::run::tools::NOTE;
use crate::run::{Caller, Cluster, ModelRole, RunEvent, shape, shown, skills};
use crate::sandbox::fit;
use andaime_agent::{Ctl, JournalError, PathRules, Priority, Saved, Session, Spec, Ticket, system_prompt};
use andaime_core::{ChatMessage, ContentPart, ToolSpec};
use andaime_proto::Sandbox;
use andaime_store::lease::Lease;
use andaime_store::{AgentRow, AgentState, NewExec, NoteRow, NotesFor, StoreError, TaskRow, TaskState};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;

/// Helper children of `task` whose close notice the session's saved history already holds
/// (the quoted `[andaime] Helper T-00x ...` machine message). A close that happened while the
/// parent had no live session is not in the history and is announced on launch.
fn announced_children(saved: &Saved, children: &[TaskRow]) -> HashSet<String> {
    let mut texts: Vec<&str> = Vec::new();
    for (_, message) in &saved.messages {
        if let ChatMessage::User { content } = message {
            for part in content {
                if let ContentPart::Text { text } = part {
                    texts.push(text);
                }
            }
        }
    }
    children
        .iter()
        .filter(|c| matches!(c.state, TaskState::Merged | TaskState::Replaced))
        .filter(|c| {
            let marker = format!("[andaime] Helper {} ", c.id);
            texts.iter().any(|text| text.trim_start().starts_with(marker.as_str()))
        })
        .map(|c| c.id.clone())
        .collect()
}

/// The commit a real worker's `repo checkout` reports as `head`; fake links without one leave
/// `base_sha` empty (tolerated everywhere).
fn checkout_head(content: &str) -> Option<String> {
    serde_json::from_str::<Value>(content)
        .ok()?
        .get("head")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|head| !head.is_empty())
        .map(str::to_owned)
}

/// What a `pwd` probe said about an agent's checkout.
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    Found(String),
    /// The worker says the working directory is gone or not a checkout: recover/re-checkout.
    Missing,
    /// No usable answer (a link/timeout/unrelated error): leave the checkout untouched.
    Transient(String),
}

fn classify_pwd_error(content: &str) -> Probe {
    let lower = content.to_ascii_lowercase();
    if lower.contains("does not exist")
        || lower.contains("no such file or directory")
        || lower.contains("not a checkout")
        || lower.contains("no git directory")
    {
        Probe::Missing
    } else {
        Probe::Transient(content.to_owned())
    }
}

/// Whether the worker's `repo checkout` kept a branch it already had: that one may be behind
/// what was pushed from another worker meanwhile.
fn kept_local_branch(content: &str) -> bool {
    serde_json::from_str::<Value>(content).is_ok_and(|v| v.get("from").and_then(Value::as_str) == Some("local"))
}

/// Whether the worker's `repo checkout` found changes in it that no commit has.
fn has_open_changes(content: &str) -> bool {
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

/// What an agent is told whose checkout had to be made again in the middle of its work, such as on
/// another worker while its own is updated: its history says that it installed what is gone now.
const REMADE: &str = "Your checkout was made again from your pushed branch, probably on another worker. Your work in \
                      it came along, but nothing that git ignores and nothing outside it did: installed packages \
                      (`node_modules`, a virtual environment), build results, files in `/tmp`, servers you started. A \
                      program or module that is missing now is no fault of the project: install it again first.";

/// Refuses a session on a task that is not running under its agent.
fn still_running_under(agent: &str, task: &TaskRow) -> Result<(), SupervisorError> {
    if task.state == TaskState::Running && task.owner.as_deref() == Some(agent) {
        return Ok(());
    }
    Err(SupervisorError::NotReady {
        agent: agent.to_owned(),
        task: task.id.clone(),
        why: format!("it is {} and owned by {}", task.state, task.owner.as_deref().unwrap_or("nobody")),
    })
}

/// How urgent the turns of `task`'s agent are, when `unblocks` others wait for it: ordinary work goes
/// before its like when others wait, and when it is nearly landed and only repairs what the gate
/// sent it back for.
fn urgency(task: &TaskRow, unblocks: u32) -> Priority {
    match priority_of(&task.priority) {
        Priority::Normal if unblocks > 0 || task.data.send_backs > 0 => Priority::Path,
        given => given,
    }
}

/// The exec-id suffix for the Nth setup retry of one claim: empty for the first try (stable
/// ids), `.rN` afterwards so a failed or interrupted journal result never sticks.
fn setup_retry_suffix(tries: u32) -> String {
    if tries == 0 { String::new() } else { format!(".r{tries}") }
}

impl Supervisor {
    /// Everything a session needs, from the store and the worker.
    pub(super) async fn prepare(
        &self,
        agent: &str,
        task: &str,
        mode: Mode,
        ctl: &Ctl,
    ) -> Result<(Session, u32, HashSet<String>), SupervisorError> {
        let ctx = &self.inner.ctx;
        let row = ctx.store.agent(agent).await?.ok_or_else(|| SupervisorError::NoSuchAgent(agent.to_owned()))?;
        let task_row = ctx.store.task(task).await?.ok_or_else(|| SupervisorError::NoSuchTask(task.to_owned()))?;
        // A session only ever starts on a task still Running and owned by its agent. A split,
        // retirement, reassign or split-time pause between launch and prepare must never
        // resurrect a session on work that moved on.
        still_running_under(agent, &task_row)?;
        let worker = row.worker_id.clone().ok_or_else(|| SupervisorError::NoWorker(agent.to_owned()))?;
        let cluster = ctx
            .settings
            .clusters
            .iter()
            .find(|c| c.id == row.cluster)
            .ok_or_else(|| SupervisorError::NoCluster { agent: agent.to_owned(), cluster: row.cluster.clone() })?;
        let routes = ctx.models.routes(ModelRole::Worker)?;
        let sandbox = self.sandbox_on(agent, &row.cluster, &worker)?;
        let place = Place::new(worker, agent, task).in_sandbox(sandbox);

        let (number, saved, workspace, announced) = match mode {
            Mode::Resume(n) => {
                let mut workspace = None;
                if !self.still_runs_a_call(agent, &place.worker).await? {
                    workspace = self.ensure_checkout(&row, &task_row, &place, n, ctl).await?;
                    // A fresh id each time: the session may come back here with the branch moved again.
                    let id = format!("{agent}.{n}.sync.r{}", andaime_store::now_ms());
                    self.catch_up_branch(&row, &task_row, &place, id, ctl).await?;
                }
                let saved = self.load(agent, n).await?;
                let announced = self.history_announced(&task_row, &saved).await?;
                (n, saved, workspace.or_else(|| workspace_of(&row, task)), announced)
            }
            Mode::SentBack(from) => {
                let (number, saved, workspace) = self.go_back(&row, &task_row, &place, from, ctl).await?;
                let announced = self.history_announced(&task_row, &saved).await?;
                (number, saved, workspace, announced)
            }
            Mode::Fresh => self.begin(&row, &task_row, &place, ctl).await?,
        };

        let rules = PathRules::new(workspace, &Lease::of_task(&task_row, ctx.settings.lease_policy).enforced_globs())?;
        let caller =
            Caller { agent: agent.to_owned(), session: number, role: cluster.role, task: Some(task.to_owned()) };
        let host =
            AgentHost::new(ctx.clone(), Arc::clone(&self.inner.link), place, rules.clone(), caller, &self.inner.tools);
        let spec = self.spec(&row, cluster, &task_row, number, rules).await?;
        let journal = StoreJournal::new(ctx.clone(), agent, number);
        // The setup took a while: the task may have been taken off the agent meanwhile (the
        // agent's row says so first). Its session must not run then, nor go on later.
        let now = ctx.store.task(task).await?.ok_or_else(|| SupervisorError::NoSuchTask(task.to_owned()))?;
        let holds = ctx.store.agent(agent).await?.is_some_and(|a| a.task_id.as_deref() == Some(task));
        let taken = || SupervisorError::NotReady {
            agent: agent.to_owned(),
            task: task.to_owned(),
            why: "it was taken off the agent".into(),
        };
        if let Err(moved) = still_running_under(agent, &now).and_then(|()| holds.then_some(()).ok_or_else(taken)) {
            ctx.store.end_agent_session(agent, number, MOVED_ON).await?;
            return Err(moved);
        }
        ctx.store.set_agent_activity(agent, AgentState::Queued, "").await?;
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        Ok((Session::new(spec, routes, Arc::new(host), Arc::new(journal), saved), number, announced))
    }

    /// Brings the pushed task branch into a checkout that was there already: the agent may be
    /// back on a worker whose checkout is from before it worked elsewhere, and could not push
    /// from it. Commits only this checkout has are kept (the two are merged). The agent is told
    /// when that leaves it something to do.
    async fn catch_up_branch(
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

    /// Closed helper children of `task` whose close notice the saved session history holds.
    async fn history_announced(&self, task: &TaskRow, saved: &Saved) -> Result<HashSet<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let children = ctx.store.children(ctx.run_id, &task.id).await?;
        Ok(announced_children(saved, &children))
    }

    /// The sandbox `agent` of `cluster` works in on `worker`, or `None` with sandboxes off.
    /// An online worker must be able to run it; an offline one is checked when it connects
    /// (the hub sends a sandboxed call to no worker that cannot run it).
    pub(super) fn sandbox_on(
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

    /// Session `n` of `agent`, as the journal holds it.
    async fn load(&self, agent: &str, n: u32) -> Result<Saved, SupervisorError> {
        let (_, saved) = load_session(&self.inner.ctx.store, agent, n)
            .await?
            .ok_or_else(|| SupervisorError::Journal(JournalError(format!("session {n} of {agent} is not stored"))))?;
        Ok(saved)
    }

    /// Work that came back: brings the latest main and the task branch's pushed tip into the
    /// checkout, then carries the session `from` (the one that finished it) on as a new session
    /// whose next message says why. That message is stored before the session runs, so a stop
    /// before its first turn does not lose it; until then, a restart starts here again with the
    /// same sync.
    async fn go_back(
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
    async fn bring_in(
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

    /// Whether a call of the agent goes on on its worker, from before the controller restarted. It
    /// has the agent's checkout to itself: a look at the checkout would wait behind it, minutes for
    /// a long test run, and the call itself shows that the checkout is there.
    async fn still_runs_a_call(&self, agent: &str, worker: &str) -> Result<bool, SupervisorError> {
        Ok(self.inner.ctx.store.open_execs(worker).await?.iter().any(|call| call.requested_by == agent))
    }

    /// Makes sure the agent's checkout of `task` is on its worker before a session carries on
    /// (resume, or work the gate sent back): probes the workspace, and only when the worker says
    /// the checkout is truly gone (and no held copy can be moved back) checks the task's branch
    /// out again. Returns the workspace path when the worker gave one. A transient probe failure
    /// or a held checkout never turns into a destructive checkout over it.
    async fn ensure_checkout(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        session: u32,
        ctl: &Ctl,
    ) -> Result<Option<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        // A fresh probe id each time: a failed check never answers a later one.
        let attempt =
            format!("{}.{}.c{}.s{}.r{}", agent.id, task.id, task.data.claims, session, andaime_store::now_ms());
        match self.probe_workspace(agent, place, &format!("{attempt}.probe"), ctl).await? {
            Probe::Found(workspace) => return Ok(Some(workspace)),
            Probe::Transient(why) => {
                tracing::warn!(
                    agent = %agent.id, task = %task.id, why = %repo::first_line(&why),
                    "the checkout probe got no usable answer; leaving the checkout as it is"
                );
                return Ok(None);
            }
            Probe::Missing => {}
        }
        let branch = repo::task_branch(task);
        // Ask the worker before re-checking out: a held or stranded checkout is recovered, never
        // covered over by a fresh checkout (which could refuse and wedge the agent). A corrupt
        // git directory is a worker fault: report it, repair the workspace (corrupt checkouts
        // are quarantined, never deleted) and re-probe before falling back to a fresh checkout.
        if let Some(mut status) = self.checkout_status(agent, place, &format!("{attempt}.status"), ctl).await? {
            if let Some(problem) = status.get("problem").and_then(Value::as_str).map(str::to_owned) {
                let code = crate::hub::classify_text(&problem).0;
                self.inner.ctx.hub.record_worker_fault(&place.worker, code, true, &agent.id, &problem).await;
                tracing::warn!(
                    agent = %agent.id, worker = %place.worker, %problem,
                    "the checkout's git directory is corrupt; repairing the worker workspace"
                );
                let repair = repo::repo_exec(
                    format!("{attempt}.repair"),
                    &place.worker,
                    repo::repair_workspace_input(),
                    repo::CHECKOUT_TIMEOUT_SECS,
                    &agent.id,
                );
                match repo::run(self.inner.link.as_ref(), repair, place.sandbox.clone(), &ctl.abort).await {
                    Ok(_) => {}
                    Err(repo::RepoRunError::Cancelled) => return Err(SupervisorError::Stopped),
                    Err(e) => {
                        tracing::warn!(agent = %agent.id, error = %e, "the worker workspace repair failed");
                    }
                }
                if let Some(refreshed) = self.checkout_status(agent, place, &format!("{attempt}.status2"), ctl).await? {
                    status = refreshed;
                }
                if let Some(still) = status.get("problem").and_then(Value::as_str) {
                    return Err(SupervisorError::Checkout {
                        branch,
                        reason: format!("the checkout is unusable on worker {}: {still}", place.worker),
                    });
                }
            }
            let exists = status.get("exists").and_then(Value::as_bool) == Some(true);
            let git_dir = status.get("git_dir").and_then(Value::as_bool);
            if exists && git_dir != Some(false) {
                match self.probe_workspace(agent, place, &format!("{attempt}.probe2"), ctl).await? {
                    Probe::Found(workspace) => {
                        self.remember_workspace(agent, &task.id, &workspace).await?;
                        return Ok(Some(workspace));
                    }
                    Probe::Transient(why) => {
                        tracing::warn!(
                            agent = %agent.id, task = %task.id, why = %repo::first_line(&why),
                            "the checkout probe got no usable answer; leaving the checkout as it is"
                        );
                        return Ok(None);
                    }
                    Probe::Missing => {}
                }
            } else if exists && git_dir == Some(false) {
                tracing::warn!(
                    agent = %agent.id, task = %task.id,
                    "the checkout has no git directory; restoring it while keeping its files"
                );
            }
            if status.get("held").and_then(Value::as_bool) == Some(true) {
                let recovered = self.recover_checkout(agent, place, &format!("{attempt}.recover"), ctl).await?;
                if let Probe::Found(workspace) =
                    self.probe_workspace(agent, place, &format!("{attempt}.probe3"), ctl).await?
                {
                    self.remember_workspace(agent, &task.id, &workspace).await?;
                    return Ok(Some(workspace));
                }
                let restored = recovered
                    .as_ref()
                    .and_then(|v| v.get("restored"))
                    .map_or_else(|| "no answer".to_owned(), Value::to_string);
                return Err(SupervisorError::Checkout {
                    branch,
                    reason: format!(
                        "the checkout {} is held on worker {} and could not be moved back (restored {restored}): free \
                         its place on the worker or reassign the task",
                        place.dir, place.worker
                    ),
                });
            }
        }
        tracing::warn!(agent = %agent.id, task = %task.id, "the checkout is missing on its worker; checking it out again");
        let checkout = repo::checkout_exec(
            format!("{attempt}.checkout"),
            (&ctx.settings.project, &place.worker, &place.dir),
            (&branch, &ahead::starts_from(ctx, task).await?),
            &agent.id,
        );
        let out = match repo::run(self.inner.link.as_ref(), checkout, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => out,
            Err(e) => {
                if !matches!(e, repo::RepoRunError::Cancelled) {
                    self.record_repo_fault(&place.worker, &agent.id, &e).await;
                }
                return Err(match e {
                    repo::RepoRunError::Cancelled => SupervisorError::Stopped,
                    e => SupervisorError::Checkout { branch, reason: e.to_string() },
                });
            }
        };
        if task.data.base_sha.is_empty()
            && let Some(head) = checkout_head(&out.content)
        {
            ctx.store.set_task_base_sha(&task.id, &head).await?;
        }
        let workspace = match self.probe_workspace(agent, place, &format!("{attempt}.path"), ctl).await? {
            Probe::Found(workspace) => Some(workspace),
            _ => None,
        };
        if let Some(workspace) = &workspace {
            self.remember_workspace(agent, &task.id, workspace).await?;
        }
        // What its packet names as laid beside the work was not in the branch.
        let known = (ctx.store.gate_reasons(&task.id, REASONS_READ).await?, self.notes_of(task).await);
        self.lay_aside(agent, task, place, format!("{attempt}.aside"), (&known.0, &known.1), ctl).await?;
        // Who lost what it had there is told so as its session begins: `REMADE` says that it came along.
        if !self.has_lost_work(&agent.id, &task.id).await? && !self.message(&agent.id, REMADE) {
            tracing::warn!(agent = %agent.id, task = %task.id, "could not tell the agent that its checkout is new");
        }
        Ok(workspace)
    }

    /// A new session on a claimed task: the checkout, the workspace's path, the latest main if
    /// the gate sent the task back, the packet.
    async fn begin(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        ctl: &Ctl,
    ) -> Result<(u32, Saved, Option<String>, HashSet<String>), SupervisorError> {
        let ctx = &self.inner.ctx;
        // The setup execs carry the task and its claim; the first try uses the stable ids, and
        // a failed or interrupted try bumps a stored counter so the next setup of the same
        // claim uses fresh ids instead of the worker journal's old error forever.
        let setup = format!("{}.{}.c{}", agent.id, task.id, task.data.claims);
        let retry_key = format!("setup_retry.{setup}");
        let tries: u32 = ctx.store.meta(&retry_key).await.ok().flatten().and_then(|s| s.parse().ok()).unwrap_or(0);
        let setup_ids = format!("{setup}{}", setup_retry_suffix(tries));
        let branch = repo::task_branch(task);
        let checkout = repo::checkout_exec(
            format!("{setup_ids}.checkout"),
            (&ctx.settings.project, &place.worker, &place.dir),
            (&branch, &ahead::starts_from(ctx, task).await?),
            &agent.id,
        );
        let out = match repo::run(self.inner.link.as_ref(), checkout, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => out,
            Err(e) => {
                self.bump_setup_retry(&retry_key, tries).await;
                if !matches!(e, repo::RepoRunError::Cancelled) {
                    self.record_repo_fault(&place.worker, &agent.id, &e).await;
                }
                return Err(match e {
                    repo::RepoRunError::Cancelled => SupervisorError::Stopped,
                    e => SupervisorError::Checkout { branch, reason: e.to_string() },
                });
            }
        };
        // A branch that already exists (a later fresh claim after reassign/sent-back) checks out
        // at its own head, which is not the task's base: record the checkout head only when the
        // task has no base yet (the first claim creates the branch).
        if task.data.base_sha.is_empty()
            && let Some(head) = checkout_head(&out.content)
        {
            ctx.store.set_task_base_sha(&task.id, &head).await?;
        }
        let workspace = match self.probe_workspace(agent, place, &setup_ids, ctl).await? {
            Probe::Found(ws) => Some(ws),
            Probe::Missing | Probe::Transient(_) => {
                self.bump_setup_retry(&retry_key, tries).await;
                None
            }
        };
        if let Some(ws) = &workspace {
            self.remember_workspace(agent, &task.id, ws).await?;
        }
        // Sent back, and not carried on from its own finished session (another agent has it
        // now, or that session was taken away): the reason goes in the packet.
        let mut synced = String::new();
        let reasons = ctx.store.gate_reasons(&task.id, REASONS_READ).await?;
        if !reasons.is_empty() {
            synced = self.bring_in(agent, task, place, &format!("{setup_ids}.sync"), ctl).await?;
        } else if kept_local_branch(&out.content) {
            // The branch this worker kept from before may be behind what was pushed since. What an
            // earlier session left open there would keep it from being merged in.
            if has_open_changes(&out.content) {
                self.keep_work(agent, &place.worker, &task.id, "left open").await;
            }
            self.catch_up_branch(agent, task, place, format!("{setup_ids}.sync.task"), ctl).await?;
        }
        let notes = self.notes_of(task).await;
        let laid = self.lay_aside(agent, task, place, format!("{setup_ids}.aside"), (&reasons, &notes), ctl).await?;
        let back = told(&reasons).map(|told| came_back(&task.id, Some(&told), &synced, laid));
        let helpers = ctx.store.children(ctx.run_id, &task.id).await?;
        // What was pushed for this task before, by whoever had it: without a branch, nothing.
        let changed =
            async |branch: &str| ctx.repos.changed_files(&ctx.settings.project, MAIN, branch).await.unwrap_or_default();
        let asked = crate::run::origin::first_asked(&ctx.store, task).await?;
        let gate_runs = ctx.settings.left_to_the_gate(&task.data.done_test);
        let mut before = Before { gate_runs, asked, own: changed(&branch).await, laid, ..Before::default() };
        before.outcome = tell_builder(ctx, task).await?;
        before.long = shape::told(ctx, &task.data.files).await;
        before.test = write::tell_writer(ctx, task).await?;
        before.wave = wave::tell(ctx, task).await?;
        before.plan = wave::pointer(ctx, task).await?;
        let mut beside = write::lay(ctx, task).await?;
        beside.extend(wave::lay(ctx, task).await?);
        for (n, command) in beside.iter().enumerate() {
            let id = if n == 0 { format!("{setup_ids}.lay") } else { format!("{setup_ids}.lay{n}") };
            self.lay(agent, place, id, command, ctl).await?;
        }
        if shown::may_show(ctx, task) {
            before.shown = shown::told(&shown::ways(ctx).await, None);
        }
        let (with, rest) = skills::of_task(ctx, task, &[]).await;
        before.skills = skills::for_agent(&with, &rest);
        before.services = ctx.hub.services().and_then(|s| s.told(&ctx.settings.project));
        ctx.store.set_task_skills(&task.id, &skills::ids(&with)).await?;
        for old in &task.data.replaces {
            let files = changed(&format!("task/{old}")).await;
            if !files.is_empty() {
                before.replaced.push((old.clone(), files));
            }
        }
        let mode = Lease::of_task(task, ctx.settings.lease_policy).mode;
        let text = packet(
            (task, mode),
            (&branch, &before),
            workspace.as_deref(),
            &place.dir,
            back.as_deref(),
            &notes,
            &helpers,
        );
        // Merged helpers' reports are in the fresh packet: the session has been told, so the
        // close notifier does not also queue a message for them. Replaced helpers are left to it.
        let announced: HashSet<String> =
            helpers.iter().filter(|h| h.state == TaskState::Merged).map(|h| h.id.clone()).collect();
        let number =
            ctx.store.start_agent_session(&agent.id, TASK_SESSION, Some(&task.id), &encode_packet(&text)?).await?;
        Ok((number, Saved::new(text), workspace, announced))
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

    /// The notes of other agents that fit `task`, the best first; none if they cannot be read.
    async fn notes_of(&self, task: &TaskRow) -> Vec<NoteRow> {
        let store = &self.inner.ctx.store;
        let found = async {
            let helpers = store.children(task.run_id, &task.id).await?;
            let close = [&task.id].into_iter().chain(&task.deps).chain(&task.data.replaces).chain(&task.data.parent);
            let about = NotesFor {
                run_id: task.run_id,
                title: task.title.clone(),
                text: format!("{}\n{}", task.data.description, task.data.contract),
                files: task.data.files.clone(),
                tasks: close.chain(helpers.iter().map(|h| &h.id)).cloned().collect(),
            };
            store.notes_for(about, PACKET_NOTES).await
        };
        found.await.unwrap_or_else(|error: StoreError| {
            tracing::warn!(task = %task.id, %error, "could not search the notes");
            Vec::new()
        })
    }

    /// Lays beside the agent's work what it is told in short, if there is any ([`aside`]). Returns
    /// whether the files are there.
    async fn lay_aside(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        id: String,
        (reasons, notes): (&[String], &[NoteRow]),
        ctl: &Ctl,
    ) -> Result<bool, SupervisorError> {
        match aside::lay(&task.id, reasons, notes) {
            Some(command) => self.lay(agent, place, id, &command, ctl).await,
            None => Ok(false),
        }
    }

    /// Lays what a task starts from into the agent's checkout. Returns whether it is there.
    async fn lay(
        &self,
        agent: &AgentRow,
        place: &Place,
        id: String,
        command: &str,
        ctl: &Ctl,
    ) -> Result<bool, SupervisorError> {
        if self.inner.ctx.settings.only_reads() {
            // Nothing but the owner's checks runs there.
            return Ok(false);
        }
        let (input, timeout) = repo::shell_input(command, 60);
        let exec = NewExec {
            id: Some(id),
            worker_id: place.worker.clone(),
            tool: "shell".into(),
            input,
            cwd: Some(place.dir.clone()),
            timeout_secs: u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX),
            requested_by: agent.id.clone(),
        };
        match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
            // A command that ran and failed is an answer too: only its exit code says so.
            Ok(out) => Ok(out.metadata.get("exit_code").and_then(Value::as_i64).is_none_or(|code| code == 0)),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            // The work can still be done without it.
            Err(error) => {
                tracing::warn!(agent = %agent.id, %error, "what a task starts from could not be laid out");
                Ok(false)
            }
        }
    }

    /// Probes the checkout's absolute path with `pwd`, retrying a transient (non-missing) failure
    /// with fresh exec ids before giving up. The first try's id is `{base}.pwd`; retries add
    /// `.rN` so the worker journal's error for one attempt never answers the next.
    async fn probe_workspace(
        &self,
        agent: &AgentRow,
        place: &Place,
        base: &str,
        ctl: &Ctl,
    ) -> Result<Probe, SupervisorError> {
        let mut attempt = 0u32;
        loop {
            let suffix = if attempt == 0 { String::new() } else { format!(".r{attempt}") };
            let exec = repo::pwd_exec(format!("{base}{suffix}.pwd"), &place.worker, &place.dir, &agent.id);
            let probe = match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
                Ok(out) => match repo::pwd_path(&out.content) {
                    Some(path) => return Ok(Probe::Found(path)),
                    None => Probe::Transient(format!(
                        "pwd answered without an absolute path: {}",
                        repo::first_line(&out.content)
                    )),
                },
                Err(repo::RepoRunError::Cancelled) => return Err(SupervisorError::Stopped),
                Err(repo::RepoRunError::Output { content, .. }) => classify_pwd_error(&content),
                Err(repo::RepoRunError::Link(e)) => Probe::Transient(e.to_string()),
            };
            match probe {
                Probe::Found(path) => return Ok(Probe::Found(path)),
                Probe::Missing => return Ok(Probe::Missing),
                Probe::Transient(why) => {
                    if attempt >= 2 {
                        tracing::warn!(
                            agent = %agent.id, why = %repo::first_line(&why),
                            "pwd got no usable answer; paths are checked as relative"
                        );
                        return Ok(Probe::Transient(why));
                    }
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(20 * u64::from(attempt))).await;
                }
            }
        }
    }

    /// Asks the worker for one checkout's state without creating it. `None` when the worker is
    /// older (the action is unknown) or gave no usable answer.
    async fn checkout_status(
        &self,
        agent: &AgentRow,
        place: &Place,
        id: &str,
        ctl: &Ctl,
    ) -> Result<Option<Value>, SupervisorError> {
        let exec = repo::repo_exec(
            id.to_owned(),
            &place.worker,
            repo::checkout_status_input(&place.dir),
            repo::PWD_TIMEOUT_SECS,
            &agent.id,
        );
        match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => Ok(serde_json::from_str::<Value>(&out.content).ok()),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            Err(repo::RepoRunError::Output { content, .. }) => {
                tracing::warn!(agent = %agent.id, output = %repo::first_line(&content), "checkout_status got no answer");
                Ok(None)
            }
            Err(repo::RepoRunError::Link(e)) => {
                tracing::warn!(agent = %agent.id, error = %e, "checkout_status got no answer");
                Ok(None)
            }
        }
    }

    /// Asks the worker to move stranded held checkouts back. `None` when the worker is older or
    /// gave no usable answer.
    async fn recover_checkout(
        &self,
        agent: &AgentRow,
        place: &Place,
        id: &str,
        ctl: &Ctl,
    ) -> Result<Option<Value>, SupervisorError> {
        let exec = repo::repo_exec(
            id.to_owned(),
            &place.worker,
            repo::recover_checkout_input(&place.dir),
            repo::CHECKOUT_TIMEOUT_SECS,
            &agent.id,
        );
        match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => Ok(serde_json::from_str::<Value>(&out.content).ok()),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            Err(repo::RepoRunError::Output { content, .. }) => {
                tracing::warn!(agent = %agent.id, output = %repo::first_line(&content), "recover_checkout got no answer");
                Ok(None)
            }
            Err(repo::RepoRunError::Link(e)) => {
                tracing::warn!(agent = %agent.id, error = %e, "recover_checkout got no answer");
                Ok(None)
            }
        }
    }

    /// Records a classified repo fault against the worker (never for bad input or normal task
    /// conflicts), so repeated corruption leads to quarantine and repair.
    async fn record_repo_fault(&self, worker: &str, source: &str, error: &repo::RepoRunError) {
        let Some(code) = error.fault_code() else { return };
        if code == "repo_failed" || code == "bad_input" {
            return;
        }
        let worker_fault = error.is_worker_fault();
        self.inner.ctx.hub.record_worker_fault(worker, &code, worker_fault, source, &error.to_string()).await;
    }

    /// Records one more setup try for a claim, so its next setup uses fresh exec ids.
    async fn bump_setup_retry(&self, key: &str, tries: u32) {
        if let Err(e) = self.inner.ctx.store.set_meta(key, &tries.saturating_add(1).to_string()).await {
            tracing::warn!(key, error = %e, "could not record a setup retry");
        }
    }

    /// Keeps the absolute path of the agent's checkout of `task`, for the sessions that carry
    /// its work on.
    async fn remember_workspace(&self, agent: &AgentRow, task: &str, path: &str) -> Result<(), StoreError> {
        let mut all = agent.data.get(WORKSPACES).and_then(Value::as_object).cloned().unwrap_or_default();
        all.insert(task.to_owned(), json!(path));
        self.inner.ctx.store.set_agent_data(&agent.id, WORKSPACES, &Value::Object(all)).await
    }

    async fn spec(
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
        tools.retain(|s| of_use(task, &s.name) && ctx.settings.lets(&s.name));
        let mut parallel: HashSet<String> = READ_ONLY_TOOLS.iter().map(|s| (*s).to_owned()).collect();
        parallel.extend(self.inner.tools.iter().filter(|t| t.read_only()).map(|t| t.spec().name));
        if ctx.hub.services().is_some_and(|s| s.reading().of(&ctx.settings.project).is_some()) {
            // Pages come from the controller: no browser reaches them, and several may be asked for at once.
            tools.retain(|s| s.name != "browse");
            parallel.insert(WEB_FETCH.to_owned());
        }
        let unblocks = ctx.store.tasks(ctx.run_id).await?.iter().filter(|t| t.deps.contains(&task.id)).count();
        let unblocks = u32::try_from(unblocks).unwrap_or(u32::MAX);
        let priority = urgency(task, unblocks);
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
mod tests {
    use super::*;
    use crate::git::Repos;
    use crate::hub::Hub;
    use crate::run::host::{LinkError, WorkerLink};
    use crate::run::supervisor::{RETIRED, Supervisor};
    use crate::run::{ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
    use andaime_agent::{Ctl, LadderConfig, Routes};
    use andaime_core::{ToolOutput, Usage, UsageRole};
    use andaime_proto::{Sandbox, SandboxCaps};
    use andaime_store::{AgentOrigin, NewAgent, NewExec, NewTask, Store, TaskData};
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn nobody_is_offered_a_tool_that_only_refuses() {
        let kit = crate::run::testkit::Kit::new().await;
        let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
        let task = |kind: &str, outcome: Option<&str>| NewTask {
            title: "Work".into(),
            cluster: "core".into(),
            kind: kind.into(),
            data: TaskData { outcome: outcome.map(str::to_owned), ..TaskData::default() },
            ..NewTask::default()
        };
        let all = vec![task("research", Some("A1")), task("build", Some("A1")), task("research", None)];
        let ids = store.add_tasks(run, all).await.unwrap().unwrap();
        // Who writes the test of an outcome, who builds it, and who finds something out.
        for (id, has) in ids.iter().zip([[false, true, false], [true, false, true], [false, false, true]]) {
            let task = store.task(id).await.unwrap().unwrap();
            assert_eq!([PROVE, TRY_TEST, NOTE].map(|tool| of_use(&task, tool)), has, "{id}");
            assert!(of_use(&task, "shell"));
        }
    }

    #[derive(Default)]
    struct SetupLink {
        calls: Mutex<Vec<NewExec>>,
        done: Mutex<HashMap<String, ToolOutput>>,
        fail_checkout_once: AtomicBool,
        pwd_missing_once: AtomicBool,
        pwd_always_error: Mutex<Option<String>>,
        status: Mutex<Option<Value>>,
        status_seq: Mutex<std::collections::VecDeque<Value>>,
        recover: Mutex<Option<Value>>,
        /// What a checkout answers instead of a new one.
        checkout: Mutex<Option<Value>>,
        fail_commit: AtomicBool,
        fail_aside: AtomicBool,
        /// Whose task it was when work was committed: read from here.
        store: OnceLock<Store>,
        committed: Mutex<Vec<String>>,
    }

    impl SetupLink {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn ids(&self) -> Vec<String> {
            self.calls.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect()
        }

        fn committed(&self) -> Vec<String> {
            self.committed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkerLink for SetupLink {
        fn online(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
            Vec::new()
        }

        async fn run(
            &self,
            exec: NewExec,
            _sandbox: Option<Sandbox>,
            _cancel: &CancellationToken,
        ) -> Result<ToolOutput, LinkError> {
            self.calls.lock().unwrap().push(exec.clone());
            let id = exec.id.clone().unwrap_or_default();
            if let Some(out) = self.done.lock().unwrap().get(&id).cloned() {
                return Ok(out);
            }
            let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
            let out = match (exec.tool.as_str(), action) {
                ("repo", "checkout") => {
                    if self.fail_checkout_once.swap(false, Ordering::SeqCst) {
                        ToolOutput::error(
                            "The worker stopped before this call finished. It was not run again, because a half-run \
                             call may already have changed files; check its effects before retrying.",
                        )
                    } else if let Some(answer) = self.checkout.lock().unwrap().clone() {
                        ToolOutput::ok(answer.to_string())
                    } else {
                        ToolOutput::ok(json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string())
                    }
                }
                ("repo", "checkout_status") => {
                    if let Some(v) = self.status_seq.lock().unwrap().pop_front() {
                        ToolOutput::ok(v.to_string())
                    } else {
                        match self.status.lock().unwrap().clone() {
                            Some(v) => ToolOutput::ok(v.to_string()),
                            None => ToolOutput::error("Error: bad repo input: unknown variant `checkout_status`"),
                        }
                    }
                }
                ("repo", "repair_workspace") => {
                    ToolOutput::ok(json!({"quarantined": 1, "masters_removed": 0, "errors": []}).to_string())
                }
                ("repo", "recover_checkout") => {
                    let v = self
                        .recover
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| json!({"restored": 0, "exists": false, "held": false}));
                    ToolOutput::ok(v.to_string())
                }
                ("repo", "commit") => {
                    let task = self.store.get().unwrap().task("T-001").await.unwrap().unwrap();
                    let (branch, message) = (exec.input["branch"].as_str(), exec.input["message"].as_str());
                    self.committed.lock().unwrap().push(format!(
                        "{} {} | {} | {}",
                        task.state,
                        task.owner.unwrap_or_default(),
                        branch.unwrap_or_default(),
                        message.unwrap_or_default()
                    ));
                    if self.fail_commit.load(Ordering::SeqCst) {
                        ToolOutput::error("Error: git push failed")
                    } else {
                        ToolOutput::ok(json!({"head": "c0ffee"}).to_string())
                    }
                }
                ("repo", "sync") => ToolOutput::ok(json!({"merged": true, "conflicts": []}).to_string()),
                ("shell", _) if exec.input.get("command").and_then(Value::as_str) == Some("pwd") => {
                    if let Some(error) = self.pwd_always_error.lock().unwrap().clone() {
                        ToolOutput::error(error)
                    } else if self.pwd_missing_once.swap(false, Ordering::SeqCst) {
                        ToolOutput::error("Error: the working directory agents/builder-01/T-001 does not exist.")
                    } else {
                        ToolOutput::ok("/work/agents/builder-01/T-001\n[exit code 0]")
                    }
                }
                _ if id.contains(".aside") && self.fail_aside.load(Ordering::SeqCst) => {
                    ToolOutput::error("Error: no space left")
                }
                _ => ToolOutput::ok("done"),
            };
            self.done.lock().unwrap().insert(id, out.clone());
            Ok(out)
        }

        fn changes(&self) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }
    }

    struct NoModels;

    impl Models for NoModels {
        fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
            Err(Unavailable::NotConfigured(role))
        }

        fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

        fn spend(&self) -> Vec<Spend> {
            Vec::new()
        }
    }

    struct SetupWorld {
        _dir: tempfile::TempDir,
        store: Store,
        ctx: RunCtx,
        sup: Supervisor,
        agent: AgentRow,
        task: TaskRow,
        place: Place,
    }

    async fn setup_world(link: Arc<SetupLink>) -> SetupWorld {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let run_id = store.current_run("demo").await.unwrap().id;
        store
            .ensure_configured_agent(NewAgent {
                id: "builder-01".into(),
                run_id,
                cluster: "build".into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
        store
            .add_tasks(
                run_id,
                vec![NewTask {
                    key: "a".into(),
                    cluster: "build".into(),
                    title: "task a".into(),
                    kind: "build".into(),
                    priority: "normal".into(),
                    deps: Vec::new(),
                    data: TaskData::default(),
                }],
            )
            .await
            .unwrap()
            .unwrap();
        let data = TaskData { branch: "task/T-001".into(), ..TaskData::default() };
        assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
        let task = store.task("T-001").await.unwrap().unwrap();
        let agent = AgentRow {
            id: "builder-01".into(),
            run_id,
            cluster: "build".into(),
            role: "builder".into(),
            state: AgentState::Idle,
            updated_at: 0,
            worker_id: Some("w-1".into()),
            task_id: Some("T-001".into()),
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: Value::Null,
            origin: AgentOrigin::Configured,
        };
        let shutdown = CancellationToken::new();
        let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
        let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
        let (events, _) = broadcast::channel(64);
        let settings = RunSettings {
            project: "demo".into(),
            goal: "a demo".into(),
            standards: None,
            pages: crate::run::pages::Pages::default(),
            done_test: None,
            checks: Vec::new(),
            clusters: Vec::new(),
            exclude_workers: Vec::new(),
            max_send_backs: 3,
            lease_policy: andaime_store::LeasePolicy::Legacy,
            max_conflict_send_backs: 0,
            gate_parallelism: 1,
            gate_batch_size: 1,
            gate_per_worker: 1,
            gate: crate::run::GateSettings::default(),
            pool: crate::run::scale::PoolSettings::default(),
            helpers: andaime_store::HelperLimits::default(),
            review_every: Duration::from_secs(900),
            max_turns: 50,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: None,
            flow: crate::run::FlowSettings::default(),
        };
        let ctx = RunCtx {
            store: store.clone(),
            hub,
            repos: Arc::new(Repos::new(dir.path()).unwrap()),
            models: Arc::new(NoModels) as Arc<dyn Models>,
            settings: Arc::new(settings),
            run_id,
            names: crate::run::names::Names::default(),
            events,
            shutdown,
            live: Arc::default(),
            known: Arc::default(),
        };
        let sup = Supervisor::new(ctx.clone(), Arc::clone(&link) as Arc<dyn WorkerLink>, Vec::new());
        let place = Place::new("w-1", "builder-01", "T-001");
        link.store.get_or_init(|| store.clone());
        SetupWorld { _dir: dir, store, ctx, sup, agent, task, place }
    }

    #[test]
    fn pwd_errors_classify_missing_vs_transient_and_retry_suffixes_are_fresh() {
        assert_eq!(classify_pwd_error("Error: the working directory agents/a/T-1 does not exist."), Probe::Missing);
        assert_eq!(classify_pwd_error("`agents/a/T-1` is not a checkout on this worker"), Probe::Missing);
        assert!(matches!(classify_pwd_error("Error: the worker is busy"), Probe::Transient(_)));
        assert_eq!(setup_retry_suffix(0), "");
        assert_eq!(setup_retry_suffix(1), ".r1");
        assert_eq!(setup_retry_suffix(2), ".r2");
    }

    #[tokio::test]
    async fn work_that_others_wait_for_and_repairs_go_first() {
        let mut task = setup_world(Arc::new(SetupLink::default())).await.task;
        task.priority = "normal".into();
        assert_eq!((urgency(&task, 0), urgency(&task, 1)), (Priority::Normal, Priority::Path));
        task.data.send_backs = 1;
        assert_eq!(urgency(&task, 0), Priority::Path);
        task.priority = "low".into();
        assert_eq!(urgency(&task, 1), priority_of("low"), "what the plan holds back stays back");
    }

    #[tokio::test]
    async fn a_failed_setup_checkout_is_retried_with_a_fresh_exec_id() {
        let link = SetupLink::new();
        link.fail_checkout_once.store(true, Ordering::SeqCst);
        let w = setup_world(Arc::clone(&link)).await;
        let ctl = Ctl::default();
        match w.sup.begin(&w.agent, &w.task, &w.place, &ctl).await {
            Err(SupervisorError::Checkout { .. }) => {}
            Err(e) => panic!("unexpected error: {e}"),
            Ok(_) => panic!("the interrupted checkout must fail the first setup"),
        }
        let c = w.task.data.claims;
        let first_checkout = format!("builder-01.T-001.c{c}.checkout");
        assert_eq!(
            link.ids().first().map(String::as_str),
            Some(first_checkout.as_str()),
            "the first try uses the stable per-claim id"
        );
        let (_, _, ws, _) =
            w.sup.begin(&w.agent, &w.task, &w.place, &ctl).await.expect("the same claim's retry uses fresh ids");
        assert_eq!(ws.as_deref(), Some("/work/agents/builder-01/T-001"));
        let ids = link.ids();
        let retry_checkout = format!("builder-01.T-001.c{c}.r1.checkout");
        let retry_pwd = format!("builder-01.T-001.c{c}.r1.pwd");
        assert!(ids.iter().any(|i| i == &retry_checkout), "{ids:?}");
        assert!(ids.iter().any(|i| i == &retry_pwd), "{ids:?}");
        assert_eq!(ids.iter().filter(|i| *i == &first_checkout).count(), 1, "{ids:?}");
    }

    /// The next step of an outcome starts from the work on the last one while that is in the gate.
    #[tokio::test]
    async fn work_that_builds_on_other_work_starts_from_its_branch() {
        let link = SetupLink::new();
        let w = setup_world(Arc::clone(&link)).await;
        w.ctx.repos.init("demo").await.unwrap();
        w.ctx.repos.put_file("demo", None, ("a.md", "a"), "first").await.unwrap().unwrap();
        let repo = w.ctx.repos.path("demo").unwrap();
        let made = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["update-ref", "refs/heads/task/T-002", "refs/heads/main"])
            .status();
        assert!(made.unwrap().success());
        let below = NewTask {
            key: "b".into(),
            cluster: "build".into(),
            title: "task b".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData::default(),
        };
        w.store.add_tasks(w.ctx.run_id, vec![below]).await.unwrap().unwrap();
        let mut task = w.task.clone();
        task.data.builds_on = Some("T-002".into());
        for (state, base) in [(TaskState::Gate, "task/T-002"), (TaskState::Merged, "main")] {
            w.store.set_task_state("T-002", state, None).await.unwrap();
            link.calls.lock().unwrap().clear();
            w.sup.begin(&w.agent, &task, &w.place, &Ctl::default()).await.unwrap();
            let calls = link.calls.lock().unwrap();
            let checkout = calls.iter().find(|c| c.input["action"] == "checkout").unwrap();
            assert_eq!((&checkout.input["branch"], &checkout.input["base"]), (&json!("task/T-001"), &json!(base)));
        }
    }

    /// What was left out of a packet lies beside the work, again after the checkout was made anew;
    /// where it could not be laid, the packet names no file.
    #[tokio::test]
    async fn what_a_packet_leaves_out_is_laid_beside_the_work() {
        for refused in [false, true] {
            let link = SetupLink::new();
            link.fail_aside.store(refused, Ordering::SeqCst);
            let w = setup_world(Arc::clone(&link)).await;
            let long = "The clock counts in seconds. ".repeat(200);
            let note = andaime_store::NewNote {
                run_id: w.ctx.run_id,
                agent_id: "research-01".into(),
                task_id: Some("T-001".into()),
                title: "Clocks".into(),
                body: long.clone(),
            };
            assert!(w.store.add_note(note).await.unwrap());
            let gate = w.store.gate_enter(w.ctx.run_id, "T-001").await.unwrap();
            w.store.gate_sent_back(gate, "T-001", &[], &long, &w.task.data).await.unwrap();
            let ctl = Ctl::default();
            let (_, saved, _, _) = w.sup.begin(&w.agent, &w.task, &w.place, &ctl).await.expect("the session begins");
            let Some((_, ChatMessage::User { content })) = saved.messages.first() else { panic!("no packet") };
            let Some(ContentPart::Text { text }) = content.first() else { panic!("no text") };
            assert!(text.contains("## Sent back") && text.contains("- **Clocks** (research-01, T-001)"), "{text}");
            for file in [aside::BACK, aside::NOTES] {
                assert_eq!(text.contains(file), !refused, "{file}\n---\n{text}");
            }
            link.pwd_missing_once.store(true, Ordering::SeqCst);
            w.sup.ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl).await.expect("checked out again");
            let calls = link.calls.lock().unwrap().clone();
            let laid = calls.iter().filter(|c| c.id.as_deref().is_some_and(|id| id.ends_with(".aside")));
            let laid: Vec<&str> = laid.filter_map(|c| c.input["command"].as_str()).collect();
            assert_eq!(laid.len(), 2, "{laid:?}");
            assert!(laid.iter().all(|c| c.contains("sent-back.md") && c.contains("notes.md")), "{laid:?}");
        }
    }

    /// A session of `builder-01` on `T-001`, on `worker`.
    async fn session_on(w: &SetupWorld, worker: &str) -> u32 {
        w.store.set_agent_work("builder-01", Some("T-001"), Some(worker)).await.unwrap();
        w.store.start_agent_session("builder-01", TASK_SESSION, Some("T-001"), "{}").await.unwrap()
    }

    #[tokio::test]
    async fn a_session_that_gives_up_pushes_its_work_before_the_task_goes_back() {
        for refused in [false, true] {
            let link = SetupLink::new();
            link.fail_commit.store(refused, Ordering::SeqCst);
            let w = setup_world(Arc::clone(&link)).await;
            let n = session_on(&w, "w-1").await;
            w.sup.park("builder-01", "T-001", n, "parked", "it answered without a tool call").await.unwrap();
            assert_eq!(link.committed(), ["running builder-01 | task/T-001 | T-001: work so far (parked)"]);
            let task = w.store.task("T-001").await.unwrap().unwrap();
            assert_eq!((task.state, task.owner), (TaskState::Ready, None), "a refused commit holds nobody up");
            assert_eq!(w.store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Paused);
        }
    }

    #[tokio::test]
    async fn an_agent_out_of_turns_pushes_its_work_and_is_free() {
        let link = SetupLink::new();
        let w = setup_world(Arc::clone(&link)).await;
        let n = session_on(&w, "w-1").await;
        w.sup.out_of_turns("builder-01", "T-001", n).await.unwrap();
        assert_eq!(link.committed(), ["running builder-01 | task/T-001 | T-001: work so far (out_of_turns)"]);
        let task = w.store.task("T-001").await.unwrap().unwrap();
        assert_eq!((task.state, task.owner), (TaskState::Ready, None));
        let agent = w.store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((agent.state, agent.task_id, agent.paused_reason), (AgentState::Idle, None, String::new()));
    }

    #[tokio::test]
    async fn a_task_taken_from_its_agent_keeps_the_work_unless_it_is_retired() {
        for (how, kept) in [("reassigned", true), ("split", true), (RETIRED, false)] {
            let link = SetupLink::new();
            let w = setup_world(Arc::clone(&link)).await;
            session_on(&w, "w-1").await;
            assert!(w.sup.take_task("builder-01", "T-001", how).await.unwrap());
            let expected = format!("running builder-01 | task/T-001 | T-001: work so far ({how})");
            assert_eq!(link.committed(), if kept { vec![expected] } else { Vec::new() }, "{how}");
            assert_eq!(w.store.agent("builder-01").await.unwrap().unwrap().task_id, None);
        }
    }

    #[tokio::test]
    async fn work_is_kept_only_by_the_agent_that_has_the_task_and_on_a_worker_that_is_there() {
        let link = SetupLink::new();
        let w = setup_world(Arc::clone(&link)).await;
        let n = session_on(&w, "w-away").await;
        let other = AgentRow { id: "builder-02".into(), ..w.agent.clone() };
        w.sup.keep_work(&other, "w-1", "T-001", "parked").await;
        w.sup.park("builder-01", "T-001", n, "parked", "stuck").await.unwrap();
        w.sup.keep_work(&w.agent, "w-1", "T-001", "parked").await;
        assert_eq!(link.committed(), Vec::<String>::new());
        assert_eq!(w.store.task("T-001").await.unwrap().unwrap().state, TaskState::Ready);
    }

    #[tokio::test]
    async fn changes_left_open_in_a_kept_checkout_are_committed() {
        for (clean, kept) in [(false, 1), (true, 0)] {
            let link = SetupLink::new();
            *link.checkout.lock().unwrap() = Some(json!({"head": "c0ffee", "from": "local", "clean": clean}));
            let w = setup_world(Arc::clone(&link)).await;
            w.sup.begin(&w.agent, &w.task, &w.place, &Ctl::default()).await.expect("the session begins");
            assert_eq!(link.committed().len(), kept, "clean: {clean}");
        }
    }

    #[tokio::test]
    async fn ensure_checkout_recovers_a_held_checkout_instead_of_rechecking_out() {
        let link = SetupLink::new();
        *link.status.lock().unwrap() =
            Some(json!({"dir": "agents/builder-01/T-001", "exists": false, "git_dir": false, "held": true}));
        *link.recover.lock().unwrap() =
            Some(json!({"dir": "agents/builder-01/T-001", "restored": 1, "exists": true, "held": false}));
        link.pwd_missing_once.store(true, Ordering::SeqCst);
        let w = setup_world(Arc::clone(&link)).await;
        let ctl = Ctl::default();
        let ws = w.sup.ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl).await.expect("checkout recovered");
        assert_eq!(ws.as_deref(), Some("/work/agents/builder-01/T-001"));
        let calls = link.calls.lock().unwrap().clone();
        let actions: Vec<String> = calls
            .iter()
            .map(|c| c.input.get("action").and_then(Value::as_str).map_or_else(|| c.tool.clone(), str::to_owned))
            .collect();
        assert_eq!(actions, ["shell", "checkout_status", "recover_checkout", "shell"], "{actions:?}");
        let ids: Vec<String> = calls.iter().map(|c| c.id.clone().unwrap_or_default()).collect();
        assert!(ids[0].ends_with(".probe.pwd"), "{ids:?}");
        assert!(ids[1].ends_with(".status"), "{ids:?}");
        assert!(ids[2].ends_with(".recover"), "{ids:?}");
        assert!(ids[3].ends_with(".probe3.pwd"), "{ids:?}");
    }

    #[tokio::test]
    async fn ensure_checkout_leaves_the_checkout_alone_on_a_transient_probe_failure() {
        let link = SetupLink::new();
        *link.pwd_always_error.lock().unwrap() = Some("Error: the worker is busy".into());
        let w = setup_world(Arc::clone(&link)).await;
        let ctl = Ctl::default();
        let ws = w.sup.ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl).await.expect("no error");
        assert_eq!(ws, None, "an unknown workspace path is not treated as a missing checkout");
        let calls = link.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3, "pwd retried twice with fresh ids");
        let ids: Vec<String> = calls.iter().map(|c| c.id.clone().unwrap_or_default()).collect();
        assert!(ids[0].ends_with(".probe.pwd"), "{ids:?}");
        assert!(ids[1].ends_with(".probe.r1.pwd"), "{ids:?}");
        assert!(ids[2].ends_with(".probe.r2.pwd"), "{ids:?}");
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c.input.get("action").and_then(Value::as_str), Some("checkout" | "checkout_status"))),
            "a transient probe failure must not re-checkout over the agent's files"
        );
    }

    #[tokio::test]
    async fn ensure_checkout_repairs_a_corrupt_checkout_and_records_the_worker_fault() {
        let link = SetupLink::new();
        {
            let mut seq = link.status_seq.lock().unwrap();
            seq.push_back(json!({
                "dir": "agents/builder-01/T-001", "exists": true, "git_dir": true, "held": false,
                "problem": "the git directory has a broken reflog (`logs/HEAD` is not a readable file)",
            }));
            seq.push_back(json!({
                "dir": "agents/builder-01/T-001", "exists": true, "git_dir": true, "held": false,
                "head": "abc", "tree": "def", "branch": "task/T-001", "clean": false,
            }));
        }
        link.pwd_missing_once.store(true, Ordering::SeqCst);
        let w = setup_world(Arc::clone(&link)).await;
        let ctl = Ctl::default();
        let ws = w
            .sup
            .ensure_checkout(&w.agent, &w.task, &w.place, 1, &ctl)
            .await
            .expect("the corrupt checkout is repaired");
        assert_eq!(ws.as_deref(), Some("/work/agents/builder-01/T-001"));
        let calls = link.calls.lock().unwrap().clone();
        let actions: Vec<String> = calls
            .iter()
            .map(|c| c.input.get("action").and_then(Value::as_str).map_or_else(|| c.tool.clone(), str::to_owned))
            .collect();
        assert!(actions.iter().any(|a| a == "repair_workspace"), "{actions:?}");
        assert!(
            !actions.iter().any(|a| a == "checkout"),
            "no fresh checkout overwrites the agent's files: {actions:?}"
        );
        let faults = w.store.worker_faults("w-1").await.unwrap();
        assert_eq!(faults.len(), 1);
        assert_eq!(
            (faults[0]["code"].as_str(), faults[0]["worker_fault"].as_bool()),
            (Some("git_unreadable"), Some(true))
        );
    }

    #[tokio::test]
    async fn prepare_refuses_a_task_that_is_not_running_under_the_agent() {
        let link = SetupLink::new();
        let w = setup_world(Arc::clone(&link)).await;
        let ctl = Ctl::default();
        // Paused while still owned by the agent: no session may start.
        w.store.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
        match w.sup.prepare("builder-01", "T-001", Mode::Fresh, &ctl).await {
            Err(SupervisorError::NotReady { why, .. }) => {
                assert!(why.contains("paused"), "{why}");
            }
            other => panic!("expected NotReady, got {:?}", other.err().map(|e| e.to_string())),
        }
        // Owned by another agent: rejected too.
        w.store.set_task_state("T-001", TaskState::Running, Some(Some("builder-02"))).await.unwrap();
        match w.sup.prepare("builder-01", "T-001", Mode::Fresh, &ctl).await {
            Err(SupervisorError::NotReady { why, .. }) => assert!(why.contains("builder-02"), "{why}"),
            other => panic!("expected NotReady, got {:?}", other.err().map(|e| e.to_string())),
        }
    }

    #[tokio::test]
    async fn running_tasks_no_agent_holds_go_back_to_the_queue_on_the_second_look() {
        let w = setup_world(SetupLink::new()).await;
        // T-001 is running under builder-01, whose row names no task.
        let mut seen = HashSet::new();
        assert!(w.sup.release_lost(&mut seen).await.unwrap().is_empty(), "it may be between two writes");
        // A session that is starting or ending is on it: not lost.
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let live = crate::run::supervisor::Live {
            generation: 1,
            task: "T-001".into(),
            ctl: Ctl::default(),
            inbox: tx,
            gone: CancellationToken::new(),
        };
        w.sup.live().insert("builder-01".into(), live);
        assert!(w.sup.release_lost(&mut seen).await.unwrap().is_empty());
        w.sup.live().clear();
        assert_eq!(w.sup.release_lost(&mut seen).await.unwrap(), ["T-001"]);
        let task = w.store.task("T-001").await.unwrap().unwrap();
        assert_eq!((task.state, task.owner), (TaskState::Ready, None));

        // A task its agent holds is left alone, however often it is looked at.
        assert!(w.store.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
        w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        for _ in 0..3 {
            assert!(w.sup.release_lost(&mut seen).await.unwrap().is_empty());
        }
    }

    /// What was written to a paused agent used to be lost, and its sender was told it was read.
    #[tokio::test]
    async fn what_is_written_to_an_agent_without_a_session_waits_for_its_next_one_on_the_task() {
        use crate::run::overseer::Told;
        let w = setup_world(SetupLink::new()).await;
        assert_eq!(w.sup.tell("builder-01", "drop the lock file").await, Told::NoTask);
        w.store.set_agent_work("builder-01", Some("T-009"), Some("w-1")).await.unwrap();
        assert_eq!(w.sup.tell("builder-01", "about a task it has no more").await, Told::Later);
        w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        for text in ["drop the lock file", "then merge main", "drop the lock file"] {
            assert_eq!(w.sup.tell("builder-01", text).await, Told::Later);
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let (ctl, gone) = (Ctl::default(), CancellationToken::new());
        let live = crate::run::supervisor::Live { generation: 1, task: "T-001".into(), ctl, inbox: tx, gone };
        w.sup.live().insert("builder-01".into(), live);
        w.sup.deliver_mail("builder-01", "T-001").await;
        assert_eq!(rx.try_recv().unwrap(), "[andaime] then merge main");
        assert_eq!(rx.try_recv().unwrap(), "[andaime] drop the lock file", "said twice, kept once, as the newest");
        assert!(rx.try_recv().is_err());
        w.sup.deliver_mail("builder-01", "T-001").await;
        assert!(rx.try_recv().is_err(), "it is read once");
        assert_eq!(w.sup.tell("builder-01", "go on").await, Told::Now);
        assert_eq!(rx.try_recv().unwrap(), "[andaime] go on");
    }

    #[tokio::test]
    async fn take_task_clears_the_agent_before_stopping_the_session_so_no_ghost_relaunches() {
        use crate::run::supervisor::Live;
        let link = SetupLink::new();
        let w = setup_world(Arc::clone(&link)).await;
        w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        w.store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();

        // A live session on the task whose abort ends it and emits the Agent event, as launch does.
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ctl = Ctl::default();
        let gone = tokio_util::sync::CancellationToken::new();
        let (abort, end_gone) = (ctl.abort.clone(), gone.clone());
        w.sup.live().insert("builder-01".into(), Live { generation: 1, task: "T-001".into(), ctl, inbox: tx, gone });
        let events = w.ctx.events.clone();
        let cleaner = w.sup.clone();
        let emitter = tokio::spawn(async move {
            abort.cancelled().await;
            // As launch does: the live entry goes before `gone` fires and the Agent event is sent.
            cleaner.live().remove("builder-01");
            end_gone.cancel();
            // The same event the real launch task emits right after the session ends.
            let _ = events.send(RunEvent::Agent { id: "builder-01".into() });
        });
        // A dispatcher-like watcher reacts to the Agent event by carrying waiting agents on.
        let mut watcher = w.ctx.events.subscribe();
        let sup = w.sup.clone();
        let race = tokio::spawn(async move {
            while let Ok(RunEvent::Agent { id }) = watcher.recv().await {
                if id == "builder-01" {
                    return sup.carry_waiting().await.map_or(0, |r| r.len());
                }
            }
            0
        });
        assert!(w.sup.take_task("builder-01", "T-001", "split").await.unwrap());
        emitter.await.unwrap();
        let resumed = tokio::time::timeout(Duration::from_secs(5), race).await.unwrap().unwrap();
        assert_eq!(resumed, 0, "no ghost session may be relaunched on the taken task");
        assert!(w.sup.running().is_empty(), "no live session remains");
        let row = w.store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(row.task_id, None, "the agent no longer names the taken task");
        assert_eq!(row.state, AgentState::Idle);
    }

    /// Seen live: a goal was taken off the list, and its agent went on for an hour until it called `finish`.
    #[tokio::test]
    async fn a_session_ends_when_its_task_is_taken_out() {
        use crate::run::supervisor::Live;
        let link = SetupLink::new();
        let w = setup_world(Arc::clone(&link)).await;
        w.store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        w.store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let (ctl, gone) = (Ctl::default(), CancellationToken::new());
        let (abort, end_gone) = (ctl.abort.clone(), gone.clone());
        let live = Live { generation: 1, task: "T-001".into(), ctl, inbox: tx.clone(), gone: gone.clone() };
        w.sup.live().insert("builder-01".into(), live);
        let cleaner = w.sup.clone();
        tokio::spawn(async move {
            abort.cancelled().await;
            cleaner.live().remove("builder-01");
            end_gone.cancel();
        });
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (sup, events, of) = (w.sup.clone(), w.ctx.events.subscribe(), gone.clone());
        let watches = tokio::spawn(async move {
            let who = ("builder-01".to_owned(), "T-001".to_owned());
            sup.notify_helper_closes(tx, who, of, events, std::collections::HashSet::new(), ready_tx).await;
        });
        ready_rx.await.unwrap();

        // Whatever else happens to the task is none of its business.
        w.ctx.emit(RunEvent::Task { id: "T-001".into() });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!gone.is_cancelled());
        w.store.set_task_state("T-001", andaime_store::TaskState::Replaced, None).await.unwrap();
        w.ctx.emit(RunEvent::Task { id: "T-001".into() });
        tokio::time::timeout(Duration::from_secs(20), gone.cancelled()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), watches).await.unwrap().unwrap();
        let row = w.store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((row.task_id, row.state), (None, AgentState::Idle));
    }
}
