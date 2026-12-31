//! What planners and the overseer read of the code: in a checkout of main, on a worker that answers.

use crate::git::MAIN;
use crate::run::host::{AgentHost, Place, READ_ONLY_TOOLS, WorkerLink};
use crate::run::plan::ReadTools;
use crate::run::{Caller, RunCtx, repo};
use andaime_agent::{HostCall, HostResult, PathRules, Role, ToolHost};
use andaime_store::{Level, NewEvent};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The plan master's read-only worker tools, on a clean, verified, per-project checkout of the
/// latest main.
pub(super) fn read_tools(ctx: &RunCtx, link: &Arc<dyn WorkerLink>) -> ReadTools {
    let specs = andaime_tools::Registry::standard()
        .specs()
        .into_iter()
        .filter(|s| READ_ONLY_TOOLS.contains(&s.name.as_str()) && ctx.settings.lets(&s.name))
        .collect();
    let host = MasterReads { ctx: ctx.clone(), link: Arc::clone(link), ready: tokio::sync::Mutex::new(None) };
    ReadTools { specs, host: Arc::new(host), workspace: None }
}

/// Why one worker's read checkout could not be prepared.
enum PrepareFailure {
    Cancelled,
    Failed { message: String, code: String, worker_fault: bool },
}

impl PrepareFailure {
    fn failed(message: impl Into<String>, code: &str, worker_fault: bool) -> Self {
        Self::Failed { message: message.into(), code: code.to_owned(), worker_fault }
    }

    fn from_repo(e: repo::RepoRunError) -> Self {
        match e {
            repo::RepoRunError::Cancelled => Self::Cancelled,
            // The link failed, not the worker: a stopping or slow controller fails it too.
            repo::RepoRunError::Link(e) => Self::failed(e.to_string(), "worker_lost", false),
            repo::RepoRunError::Output { content, code, worker_fault } => {
                // A controller-side idempotency clash (the same exec id with another payload) is
                // our own mistake, never the worker's fault: do not quarantine a healthy worker.
                if content.contains(andaime_store::OTHER_CALL) {
                    return Self::failed(crate::hub::informative_line(&content), "exec_id_conflict", false);
                }
                let fault = crate::hub::typed_fault(&content, code.as_deref(), worker_fault);
                Self::failed(crate::hub::informative_line(&content), fault.code, fault.worker_fault)
            }
        }
    }
}

/// Whether an error says the worker does not know the newer read-only action (an older worker):
/// then the controller falls back to `checkout` + `sync` with the same verification.
fn unsupported_action(e: &repo::RepoRunError) -> bool {
    e.content().is_some_and(|content| {
        let lower = content.to_ascii_lowercase();
        lower.contains("unknown variant `sync_readonly`") || lower.contains("bad repo input")
    })
}

/// Checks a read-checkout answer: a merge is never a success without `merged: true` and no
/// conflicts; the head/tree must be the expected commit/tree and the tree clean.
fn check_read_answer(
    answer: &Value,
    main: &str,
    tree: Option<&str>,
    require_clean: bool,
) -> Result<(), PrepareFailure> {
    if let Some(merged) = answer.get("merged").and_then(Value::as_bool)
        && !merged
    {
        let conflicts: Vec<&str> = answer
            .get("conflicts")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let shown = if conflicts.is_empty() { "unknown".to_owned() } else { conflicts.join(", ") };
        return Err(PrepareFailure::failed(
            format!("sync did not merge cleanly (conflicts: {shown})"),
            "branch_conflict",
            false,
        ));
    }
    if let Some(conflicts) = answer.get("conflicts").and_then(Value::as_array)
        && !conflicts.is_empty()
    {
        let conflicts: Vec<&str> = conflicts.iter().filter_map(Value::as_str).collect();
        return Err(PrepareFailure::failed(
            format!("merge conflicts remain: {}", conflicts.join(", ")),
            "branch_conflict",
            false,
        ));
    }
    if let Some(head) = answer.get("head").and_then(Value::as_str).filter(|h| !h.is_empty())
        && head != main
    {
        return Err(PrepareFailure::failed(
            format!("the read checkout is at {head}, not {main}"),
            "worktree_dirty",
            false,
        ));
    }
    if let Some(tree) = tree
        && let Some(got) = answer.get("tree").and_then(Value::as_str).filter(|t| !t.is_empty())
        && got != tree
    {
        return Err(PrepareFailure::failed(
            format!("the read checkout's tree is {got}, not {tree}"),
            "worktree_dirty",
            false,
        ));
    }
    match answer.get("clean").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        Some(false) => {
            Err(PrepareFailure::failed("the read checkout is not clean after preparation", "worktree_dirty", false))
        }
        None if require_clean => {
            Err(PrepareFailure::failed("the read checkout did not report a clean state", "repo_failed", false))
        }
        None => Ok(()),
    }
}

/// Runs the masters' read-only tools on a healthy online worker in a clean, verified,
/// per-project read checkout (`masters/<project>/main`), brought up to date whenever main moves.
/// One host is shared by the planners of the pool: `prepare` holds `ready` across preparation.
/// Every preparation attempt uses fresh exec ids (a ULID suffix) so a failed result in the
/// worker's journal is never replayed for the same worker/project/commit. On any failure the
/// next healthy worker is tried; conflicts are never treated as success.
struct MasterReads {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    /// The worker whose read checkout holds main, the project and the commit it holds.
    ready: tokio::sync::Mutex<Option<(String, String, String)>>,
}

impl MasterReads {
    /// Whether `worker` is still a healthy choice for read work.
    fn eligible(&self, worker: &str, live: &HashMap<String, (bool, bool, u32)>) -> bool {
        !self.ctx.settings.exclude_workers.contains(&worker.to_owned())
            && !self.ctx.hub.cached_quarantined(worker)
            && live.get(worker).is_none_or(|(draining, short, _)| !draining && !short)
            && self
                .link
                .worker_caps(worker)
                .is_none_or(|caps| caps.tools.is_empty() || caps.tools.iter().any(|t| t == "repo"))
    }

    /// Prepares and verifies the read checkout on `worker`: a modern worker gets the guarded
    /// `sync_readonly` (force-reset/clean/rebuild) followed by `verify_checkout`; an older one
    /// gets `checkout` + verified clean `sync`, whose conflicts are failures.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_on(
        &self,
        worker: &str,
        project: &str,
        main: &str,
        tree: Option<&str>,
        dir: &str,
        attempt: &str,
        cancel: &CancellationToken,
    ) -> Result<(), PrepareFailure> {
        let caps = self.link.worker_caps(worker);
        let modern = caps.as_ref().is_none_or(|c| c.checkout_commit && c.verify_checkout);
        if modern {
            let exec = repo::readonly_sync_exec(
                repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "sync_readonly", attempt),
                project,
                worker,
                dir,
                main,
                &self.ctx.names.master_reads(),
            );
            match repo::run(self.link.as_ref(), exec, None, cancel).await {
                Ok(out) => {
                    let answer: Value = serde_json::from_str(&out.content).map_err(|e| {
                        PrepareFailure::failed(
                            format!("sync_readonly answered with bad JSON: {e}"),
                            "repo_failed",
                            false,
                        )
                    })?;
                    check_read_answer(&answer, main, tree, true)?;
                    return self.verify_on(worker, project, main, tree, dir, attempt, cancel, true).await;
                }
                Err(e) if unsupported_action(&e) => {
                    tracing::debug!(worker, "the worker does not support sync_readonly; using checkout + sync");
                }
                Err(e) => return Err(PrepareFailure::from_repo(e)),
            }
        }
        // Older worker: checkout main, then sync origin/main into it, checking every answer.
        let checkout = repo::checkout_exec(
            repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "checkout", attempt),
            (project, worker, dir),
            (MAIN, MAIN),
            &self.ctx.names.master_reads(),
        );
        let out = repo::run(self.link.as_ref(), checkout, None, cancel).await.map_err(PrepareFailure::from_repo)?;
        if let Ok(answer) = serde_json::from_str::<Value>(&out.content) {
            check_read_answer(&answer, main, tree, false)?;
        }
        let sync = repo::sync_exec(
            repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "sync", attempt),
            worker,
            dir,
            MAIN,
            &self.ctx.names.master_reads(),
        );
        let out = repo::run(self.link.as_ref(), sync, None, cancel).await.map_err(PrepareFailure::from_repo)?;
        let answer: Value = serde_json::from_str(&out.content)
            .map_err(|e| PrepareFailure::failed(format!("sync answered with bad JSON: {e}"), "repo_failed", false))?;
        // `try_sync_conflicts` refuses a malformed answer instead of reading it as no conflicts.
        repo::try_sync_conflicts(&out.content).map_err(|e| PrepareFailure::failed(e, "repo_failed", false))?;
        check_read_answer(&answer, main, tree, false)?;
        // Older workers that know `verify_checkout` get the explicit commit/tree/clean proof too;
        // ones that do not are verified by the sync answer's head/tree/clean fields above.
        if caps.as_ref().is_some_and(|c| c.verify_checkout) {
            self.verify_on(worker, project, main, tree, dir, attempt, cancel, false).await?;
        }
        Ok(())
    }

    /// Asks the worker's `verify_checkout` to prove the read checkout is at `main`, has the
    /// expected tree and is clean. `required` fails when the worker does not know the action.
    #[allow(clippy::too_many_arguments)]
    async fn verify_on(
        &self,
        worker: &str,
        project: &str,
        main: &str,
        tree: Option<&str>,
        dir: &str,
        attempt: &str,
        cancel: &CancellationToken,
        required: bool,
    ) -> Result<(), PrepareFailure> {
        let input = match tree {
            Some(tree) => json!({"action": "verify_checkout", "dir": dir, "commit": main, "tree": tree}),
            None => json!({"action": "verify_checkout", "dir": dir, "commit": main}),
        };
        let exec = repo::repo_exec(
            repo::read_exec_id(&self.ctx.names.planner(1), worker, project, main, "verify", attempt),
            worker,
            input,
            repo::PWD_TIMEOUT_SECS,
            &self.ctx.names.master_reads(),
        );
        match repo::run(self.link.as_ref(), exec, None, cancel).await {
            Ok(out) => {
                let answer: Value = serde_json::from_str(&out.content).map_err(|e| {
                    PrepareFailure::failed(
                        format!("verify_checkout answered with bad JSON: {e}"),
                        "checkout_corrupt",
                        true,
                    )
                })?;
                let head = answer.get("head").and_then(Value::as_str).unwrap_or_default();
                if head != main {
                    return Err(PrepareFailure::failed(
                        format!("verify_checkout reports head `{head}`, not {main}"),
                        "checkout_corrupt",
                        true,
                    ));
                }
                if let Some(tree) = tree {
                    let got = answer.get("tree").and_then(Value::as_str).unwrap_or_default();
                    if got != tree {
                        return Err(PrepareFailure::failed(
                            format!("verify_checkout reports tree `{got}`, not {tree}"),
                            "checkout_corrupt",
                            true,
                        ));
                    }
                }
                if answer.get("clean").and_then(Value::as_bool) != Some(true) {
                    return Err(PrepareFailure::failed(
                        "verify_checkout reports the read checkout is not clean",
                        "worktree_dirty",
                        false,
                    ));
                }
                Ok(())
            }
            Err(e) if !required && unsupported_action(&e) => Ok(()),
            Err(e) => Err(PrepareFailure::from_repo(e)),
        }
    }

    /// The worker to read on, its checkout at the latest main. `Err` is the tool's answer.
    async fn prepare(&self, cancel: &CancellationToken) -> Result<String, String> {
        let project = self.ctx.settings.project.clone();
        let main = match self.ctx.repos.rev(&project, MAIN).await {
            Ok(Some(main)) => main,
            Ok(None) => {
                return Err("Error: the repository has no commit on main yet, so there is nothing to read. Plan \
                            from the goal alone."
                    .into());
            }
            Err(e) => return Err(format!("Error: the repository cannot be read now: {e}. Try again later.")),
        };
        let tree = self.ctx.repos.tree(&project, &main).await.ok();
        // Candidate workers: online, not excluded, not quarantined/draining or out of disk room,
        // with the repo tool.
        let live: HashMap<String, (bool, bool, u32)> = self
            .ctx
            .hub
            .live_workers()
            .into_iter()
            .map(|w| {
                let short = w.short_of_disk();
                (w.id, (w.draining, short, w.load.running))
            })
            .collect();
        let mut candidates: Vec<String> = self.link.online().into_iter().filter(|w| self.eligible(w, &live)).collect();
        // Prefer the least loaded worker (hub heartbeat); keep the link order for ties/legacy.
        candidates.sort_by_key(|w| live.get(w).map_or(0, |(_, _, running)| *running));
        let mut ready = self.ready.lock().await;
        if let Some((worker, ready_project, at)) = ready.as_ref()
            && ready_project == &project
            && at == &main
            && candidates.contains(worker)
        {
            return Ok(worker.clone());
        }
        if candidates.is_empty() {
            return Err("Error: no healthy worker is online to read the repository on. Try again in a minute.".into());
        }
        if let Some((worker, _, _)) = ready.as_ref().filter(|(w, ..)| candidates.contains(w))
            && let Some(pos) = candidates.iter().position(|w| w == worker)
        {
            let worker = candidates.remove(pos);
            candidates.insert(0, worker);
        }
        let dir = repo::master_read_dir(&project);
        let mut failures: Vec<String> = Vec::new();
        for worker in candidates {
            // A read-only sync can catch another reader (a gate audit) briefly inside the same
            // master checkout: that is transient, not a fault of the worker. Retry the same
            // worker a few times with fresh exec ids before moving on.
            let mut tries = 0usize;
            loop {
                let attempt = repo::new_ulid();
                match self.prepare_on(&worker, &project, &main, tree.as_deref(), &dir, &attempt, cancel).await {
                    Ok(()) => {
                        *ready = Some((worker.clone(), project.clone(), main.clone()));
                        return Ok(worker);
                    }
                    Err(PrepareFailure::Cancelled) => return Err("Error: the read checkout was cancelled.".into()),
                    Err(PrepareFailure::Failed { message, code, worker_fault }) => {
                        if message.contains("is in use by a running call") && tries < 12 {
                            tries += 1;
                            if cancel.is_cancelled() {
                                return Err("Error: the read checkout was cancelled.".into());
                            }
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            continue;
                        }
                        tracing::warn!(
                            worker = %worker,
                            project = %self.ctx.settings.project,
                            commit = repo::short_commit(&main),
                            code,
                            %message,
                            "master read checkout failed on a worker; trying the next healthy one"
                        );
                        self.ctx
                            .hub
                            .record_worker_fault(&worker, &code, worker_fault, &self.ctx.names.master_reads(), &message)
                            .await;
                        failures.push(format!("{worker}: {message}"));
                        break;
                    }
                }
            }
        }
        *ready = None;
        let detail: String =
            failures.iter().take(4).cloned().collect::<Vec<_>>().join("; ").chars().take(400).collect();
        let event = NewEvent {
            level: Level::Warn,
            kind: "worker",
            subject: project,
            title: "Master reads could not prepare a clean checkout".into(),
            detail: detail.clone(),
            link: "fleet",
        };
        if let Err(e) = self.ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "could not record the read checkout failure");
        }
        Err(format!(
            "Error: the repository could not be checked out on any healthy worker ({}). Try again later.",
            if detail.is_empty() { "no answer".to_owned() } else { detail }
        ))
    }
}

#[async_trait]
impl ToolHost for MasterReads {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if !READ_ONLY_TOOLS.contains(&call.name) {
            return HostResult::error(format!("Error: there is no tool `{}`.", call.name));
        }
        let worker = match self.prepare(call.cancel).await {
            Ok(w) => w,
            Err(answer) => return HostResult::error(answer),
        };
        let caller = Caller { agent: self.ctx.names.master_reads(), session: 0, role: Role::Planner, task: None };
        let place = Place { worker, dir: repo::master_read_dir(&self.ctx.settings.project), sandbox: None };
        let host = AgentHost::new(self.ctx.clone(), Arc::clone(&self.link), place, PathRules::default(), caller, &[]);
        host.call(call).await
    }
}

#[cfg(test)]
#[path = "reads_tests.rs"]
mod tests;
