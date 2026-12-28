//! Finish-time preflight: runs the opted-in checks (and optionally the task's done-test) on a
//! clean, verified checkout of the pushed head before the task enters the merge gate.
//!
//! A real check failure returns a tool error and leaves the task running (no gate entry, no
//! send-back). Infrastructure problems, timeouts and a missing worker fail open to the gate with
//! `PreflightState::Unknown`. Only verified passing checks fill the gate cache, and the buffer is
//! flushed only when the whole preflight passes.
//!
//! A check can tell what the change is about: `CHECK_BASE` is the commit it starts from. With `git diff
//! --name-only "$CHECK_BASE"` it begins with what the change touches, for its time may not reach further.
//!
//! A check that fails in the same way on the commit the branch started from is not the task's
//! fault: the work goes on to the gate, which checks it with the latest main and waits for a
//! broken one to be repaired. Where the failures differ, part of it may be the writer's: the first
//! `finish` says so, and the next one for the same commit goes on.

use super::gate::attempt::no_memory;
use super::gate::baseline::{self, BaselineCheck, BaselineVerdict, Doubt};
use super::gate::{ExecCall, GateError, GateExec, GateWorker, again, chance, counts, env};
use super::host::WorkerLink;
use super::known::KnownPasses;
use super::pages::globs;
use super::repo::{self, DONE_TEST_TIMEOUT_SECS, MAX_SHELL_SECS, REPO_TIMEOUT, first_line, shell_input};
use super::{Caller, Check, RunCtx, reads};
use crate::git::{MAIN, full_sha};
use crate::sandbox::sandboxes;
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use andaime_store::{
    CheckCacheEntry, EnvIdentity, GateCheck, NewExec, Preflight, PreflightState, TaskData, TestCounts, now_ms,
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The end of the reason why no tools could be made that the model gets.
const LOG_TAIL: usize = 4096;
/// The extra controller-side time over the budget before a preflight call is given up.
const CALL_SLACK: Duration = Duration::from_secs(15);

/// How one preflight ended.
pub(crate) enum Outcome {
    Passed { preflight: Preflight, writes: Vec<CheckCacheEntry>, tests: Option<TestCounts> },
    Failed { preflight: Preflight, error: String },
    Unknown { preflight: Preflight, tests: Option<TestCounts> },
}

impl Outcome {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Passed { .. } => "passed",
            Self::Failed { .. } => "failed",
            Self::Unknown { .. } => "unknown",
        }
    }

    pub(crate) fn preflight(&self) -> &Preflight {
        match self {
            Self::Passed { preflight, .. } | Self::Failed { preflight, .. } | Self::Unknown { preflight, .. } => {
                preflight
            }
        }
    }
}

struct Job {
    index: usize,
    name: String,
    command: String,
    timeout_secs: u32,
    slot: String,
    cacheable: bool,
    is_done_test: bool,
}

enum Judged {
    Passed,
    Failed(String),
    Unknown(String),
}

/// Runs the preflight of `data`'s pushed head `sha` on `worker`, in a fresh verified checkout.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    ctx: &RunCtx,
    shared_link: &Arc<dyn WorkerLink>,
    caller: &Caller,
    task_id: &str,
    exec_id: &str,
    data: &TaskData,
    sha: &str,
    worker: &str,
    branch: &str,
) -> Outcome {
    let link = shared_link.as_ref();
    let gate = &ctx.settings.gate;
    let project = ctx.settings.project.clone();
    let mut preflight =
        Preflight { head: sha.to_owned(), state: PreflightState::Unknown, at: now_ms(), ..Preflight::default() };

    let Some(caps) = link.worker_caps(worker) else {
        return unknown(preflight, "the worker did not report its capabilities");
    };
    if !caps.checkout_commit || !caps.verify_checkout {
        return unknown(preflight, "the worker cannot materialize a verified clean checkout");
    }
    if !full_sha(sha) {
        return unknown(preflight, "the commit is not a full commit id");
    }
    match ctx.repos.has_commit(&project, sha).await {
        Ok(true) => {}
        Ok(false) => return unknown(preflight, "the controller's repository does not have the committed head"),
        Err(e) => return unknown(preflight, format!("could not read the repository: {e}")),
    }
    match ctx.repos.rev(&project, branch).await {
        Ok(Some(head)) if head == sha => {}
        Ok(Some(head)) => {
            return unknown(
                preflight,
                format!("the task branch {branch} is at {}, not the committed head", repo::short_commit(&head)),
            );
        }
        Ok(None) => return unknown(preflight, format!("the task branch {branch} is not in the repository")),
        Err(e) => return unknown(preflight, format!("could not read the task branch: {e}")),
    }
    let main = match ctx.repos.rev(&project, MAIN).await {
        Ok(Some(main)) => main,
        Ok(None) => return unknown(preflight, "main has no commit"),
        Err(e) => return unknown(preflight, format!("could not read main: {e}")),
    };
    let base = match ctx.repos.merge_base(&project, &main, sha).await {
        Ok(Some(base)) => base,
        Ok(None) => return unknown(preflight, "the task branch shares no history with main"),
        Err(e) => return unknown(preflight, format!("could not find the merge base: {e}")),
    };
    preflight.base = base.clone();
    let tree = match ctx.repos.tree(&project, sha).await {
        Ok(tree) => tree,
        Err(e) => return unknown(preflight, format!("could not read the committed tree: {e}")),
    };
    preflight.tree = tree.clone();

    let deadline = Instant::now() + Duration::from_secs(u64::from(gate.pre_gate_timeout_secs));
    let remaining = || deadline.saturating_duration_since(Instant::now());
    if remaining() < Duration::from_secs(1) {
        return unknown(preflight, "the preflight budget ran out");
    }

    let ulid = repo::new_ulid();
    let dir = repo::preflight_dir(&project, task_id, sha, &ulid);
    // The checks run where the gate runs them: in the checkout's own sandbox, on workers that can.
    let sandbox = match ctx.settings.sandbox.as_ref().filter(|_| caps.sandbox.gate).map(|p| p.gate_sandbox(&dir)) {
        None => None,
        Some(Ok(sandbox)) => sandbox,
        Some(Err(e)) => return unknown(preflight, format!("the preflight checkout gets no sandbox: {e}")),
    };
    // Every preflight branch (passed, failed, unknown, timed out or cancelled) queues its
    // checkout for the worker's guarded `clean_gate`; otherwise one fresh directory per finish
    // would accumulate on the worker forever.
    let outcome: Outcome = async {
        let cancel = ctx.shutdown.clone();
        let checkout = NewExec {
            id: Some(format!("{exec_id}.pf.checkout")),
            worker_id: worker.to_owned(),
            tool: "repo".into(),
            input: repo::checkout_commit_input(&project, &dir, sha),
            cwd: None,
            timeout_secs: bounded_repo_secs(remaining()),
            requested_by: caller.agent.clone(),
        };
        let out =
            match call_bounded(link, checkout, None, remaining().min(REPO_TIMEOUT).saturating_add(CALL_SLACK), &cancel)
                .await
            {
                Ok(out) => out,
                Err(why) => return unknown(preflight, why),
            };
        let answer = match repo::repo_answer("checkout_commit", &out) {
            Ok(v) => v,
            Err(why) => return unknown(preflight, format!("the preflight checkout failed: {why}")),
        };
        if !checkout_matches(&answer, sha, &tree) {
            return unknown(preflight, "the preflight checkout is not the committed head");
        }

        if remaining() < Duration::from_secs(1) {
            return unknown(preflight, "the preflight budget ran out");
        }
        let verify = NewExec {
            id: Some(format!("{exec_id}.pf.verify")),
            worker_id: worker.to_owned(),
            tool: "repo".into(),
            input: repo::verify_checkout_input(&dir, sha, &tree),
            cwd: None,
            timeout_secs: bounded_repo_secs(remaining()),
            requested_by: caller.agent.clone(),
        };
        let out =
            match call_bounded(link, verify, None, remaining().min(REPO_TIMEOUT).saturating_add(CALL_SLACK), &cancel)
                .await
            {
                Ok(out) => out,
                Err(why) => return unknown(preflight, why),
            };
        let answer = match repo::repo_answer("verify_checkout", &out) {
            Ok(v) => v,
            Err(why) => return unknown(preflight, format!("the preflight verification failed: {why}")),
        };
        if !checkout_matches(&answer, sha, &tree) {
            return unknown(preflight, "the preflight checkout is not clean at the committed head");
        }

        let mut env = env::env_from_caps(&project, worker, &caps);
        let cache_requested = gate.cache == super::CacheMode::Run;
        if cache_requested && let Some(probe) = gate.toolchain_probe.as_deref().map(str::trim).filter(|p| !p.is_empty())
        {
            if remaining() < Duration::from_secs(1) {
                return unknown(preflight, "the preflight budget ran out");
            }
            let probe_secs = u32::try_from(remaining().as_secs()).unwrap_or(u32::MAX).clamp(1, env::PROBE_TIMEOUT_SECS);
            let (ask, dur) = shell_input(probe, probe_secs);
            let exec = NewExec {
                id: Some(format!("{exec_id}.pf.{}", env::probe_step(probe))),
                worker_id: worker.to_owned(),
                tool: "shell".into(),
                input: ask,
                cwd: Some(dir.clone()),
                timeout_secs: u32::try_from(dur.as_secs()).unwrap_or(probe_secs.saturating_add(30)),
                requested_by: caller.agent.clone(),
            };
            match call_bounded(link, exec, sandbox.clone(), remaining().saturating_add(CALL_SLACK), &cancel).await {
                Ok(out) => {
                    if let Some(digest) = env::toolchain_digest(probe, &out) {
                        env.toolchain_digest = digest;
                    } else {
                        tracing::info!(
                            task = task_id,
                            "the toolchain probe failed; the cache is off for this preflight"
                        );
                    }
                }
                Err(why) => {
                    tracing::warn!(
                        task = task_id, error = %why,
                        "the toolchain probe could not run; the cache is off for this preflight"
                    );
                }
            }
        }
        let cache_on = cache_requested && env.complete();
        let env_tag = env.tag();

        let gate_checks = &ctx.settings.checks;
        let candidates = gate_checks.iter().enumerate().filter(|(_, c)| c.pre_gate);
        // The done-test has the number after the gate's checks.
        let candidates = candidates.chain((gate_checks.len() + 1..).zip(&gate.at_finish)).collect::<Vec<_>>();
        let changed = if candidates.iter().any(|(_, c)| !c.ignore.is_empty()) {
            ctx.repos.changed_files(&project, &base, sha).await.unwrap_or_else(|error| {
                tracing::warn!(task = task_id, %error, "could not list the changed files; every check runs");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let mut jobs: Vec<Job> = candidates
            .into_iter()
            .filter(|(_, c)| !all_ignored(c, &changed))
            .map(|(i, c)| Job {
                index: i,
                name: c.name.clone(),
                command: c.command.clone(),
                timeout_secs: repo::normalized_timeout(c.timeout_secs),
                slot: format!("check:{}", c.name),
                cacheable: cache_on && c.cache != Some(super::CacheMode::Off),
                is_done_test: false,
            })
            .collect();
        if runs_done_test(&ctx.settings, &data.done_test) {
            jobs.push(Job {
                index: ctx.settings.checks.len(),
                name: "done-test".into(),
                command: data.done_test.clone(),
                timeout_secs: repo::normalized_timeout(DONE_TEST_TIMEOUT_SECS),
                slot: "done-test".into(),
                cacheable: cache_on,
                is_done_test: true,
            });
        }
        let mut checks: Vec<GateCheck> = jobs
            .iter()
            .map(|j| GateCheck { name: j.name.clone(), state: "queued".into(), ..GateCheck::default() })
            .collect();
        let mut writes: Vec<CheckCacheEntry> = Vec::new();
        let mut tests: Option<TestCounts> = None;

        for (i, job) in jobs.iter().enumerate() {
            let left = remaining();
            if left < Duration::from_secs(1) {
                for check in checks.iter_mut().skip(i) {
                    check.state = "queued".into();
                    check.detail = "the preflight budget ran out".into();
                }
                return unknown_with(preflight, checks, "the preflight budget ran out", tests);
            }
            if job.cacheable {
                let key = env::check_key(
                    ctx.run_id,
                    &project,
                    job.slot.clone(),
                    &tree,
                    &base,
                    &job.command,
                    job.timeout_secs,
                    &env,
                );
                match ctx.store.gate_cache_get(&key.key()).await {
                    Ok(Some(entry)) => {
                        set_check(&mut checks, i, "pass", entry.detail.clone(), true, None);
                        if job.is_done_test {
                            tests = entry.tests;
                        }
                        tracing::info!(
                            task = task_id, check = %job.name, cached = true, duration_ms = 0,
                            worker = %worker, env = %env_tag, "finish preflight check"
                        );
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(
                            task = task_id, slot = %job.slot, error = %e,
                            "could not read the gate cache"
                        );
                    }
                }
            }
            set_check(&mut checks, i, "running", String::new(), false, None);
            let left = remaining();
            if left < Duration::from_secs(1) {
                for check in checks.iter_mut().skip(i) {
                    check.state = "queued".into();
                    check.detail = "the preflight budget ran out".into();
                }
                return unknown_with(preflight, checks, "the preflight budget ran out", tests);
            }
            let secs = job.timeout_secs.min(u32::try_from(left.as_secs()).unwrap_or(u32::MAX)).clamp(1, MAX_SHELL_SECS);
            let (ask, dur) = shell_input(&reads::quick_check(&ctx.settings, &job.command, &base), secs);
            let step = repo::check_step(job.index, &job.command, &env_tag);
            let exec = NewExec {
                id: Some(format!("{exec_id}.pf.{step}")),
                worker_id: worker.to_owned(),
                tool: "shell".into(),
                input: ask,
                cwd: Some(dir.clone()),
                timeout_secs: u32::try_from(dur.as_secs()).unwrap_or(secs.saturating_add(30)),
                requested_by: caller.agent.clone(),
            };
            let started = Instant::now();
            let result = call_bounded(link, exec, sandbox.clone(), left.saturating_add(CALL_SLACK), &cancel).await;
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let out = match result {
                Ok(out) => out,
                Err(why) => {
                    set_check(&mut checks, i, "queued", first_line(&why), false, Some(elapsed_ms));
                    return unknown_with(preflight, checks, why, tests);
                }
            };
            let found = counts::parse(&out.content);
            match judge(&out, found, job.is_done_test) {
                Judged::Passed => {
                    let detail = found.map(describe).unwrap_or_default();
                    set_check(&mut checks, i, "pass", detail.clone(), false, Some(elapsed_ms));
                    if job.is_done_test {
                        tests = found;
                    }
                    tracing::info!(
                        task = task_id, check = %job.name, cached = false, duration_ms = elapsed_ms,
                        worker = %worker, env = %env_tag, "finish preflight check"
                    );
                    if job.cacheable {
                        let key = env::check_key(
                            ctx.run_id,
                            &project,
                            job.slot.clone(),
                            &tree,
                            &base,
                            &job.command,
                            job.timeout_secs,
                            &env,
                        );
                        writes.push(env::cache_entry(&key, found, detail, now_ms()));
                    }
                }
                Judged::Failed(log) => {
                    set_check(&mut checks, i, "fail", log.clone(), false, Some(elapsed_ms));
                    // Told before about this very commit: the model says it is not its to repair.
                    let told = |p: &Preflight| p.head == sha && p.base == base && p.on_base.contains(&job.name);
                    let on_base = if data.preflight.as_ref().is_some_and(told) {
                        OnBase::Same
                    } else if job.is_done_test {
                        OnBase::Unknown
                    } else {
                        let exec: Arc<dyn GateExec> =
                            Arc::new(LinkExec::new(ctx, shared_link, caller, worker, deadline));
                        let ids = format!("{exec_id}.pf.base{}", job.index);
                        fails_on_base(ctx, &exec, task_id, worker, &base, job, &env, cache_on, &ids, (&out, sha)).await
                    };
                    if matches!(on_base, OnBase::Same | OnBase::Differs) {
                        preflight.on_base.push(job.name.clone());
                    }
                    if on_base == OnBase::Same {
                        continue;
                    }
                    preflight.state = PreflightState::Failed;
                    preflight.checks = checks;
                    preflight.at = now_ms();
                    let short = repo::short_commit(sha);
                    let what_now = if on_base == OnBase::Differs {
                        preflight.detail = format!("check `{}` fails on main too", job.name);
                        format!(
                            "It fails on {} too, the commit of main your branch started from, but in another way: \
                             part of this may be yours. Repair what comes from your own change, and what your task \
                             asks for. The rest is not your fault and no reason to hand the task back: call `finish` \
                             again, and your work goes to the gate, which waits until main is repaired.",
                            repo::short_commit(&base)
                        )
                    } else {
                        preflight.detail = format!("check `{}` failed", job.name);
                        let passes = if on_base == OnBase::Passed {
                            format!(
                                "The same check passes on {}, the commit of main your branch started from, so your \
                                 own change breaks it. ",
                                repo::short_commit(&base)
                            )
                        } else {
                            String::new()
                        };
                        let broken = if job.is_done_test {
                            " If the test itself cannot pass, whatever you build (it asks for a file or an option \
                             nobody wants, or is no valid command), do not try on: `finish` with the outcome \
                             `blocked` and say what is wrong with it."
                        } else {
                            ""
                        };
                        format!("{passes}Fix the failure, then call `finish` again.{broken}")
                    };
                    let error = format!(
                        "Error: the pre-gate check `{}` failed on the committed tree of {short} (no gate entry was \
                         created; the task is still yours):\n{log}\n{what_now}",
                        job.name
                    );
                    return Outcome::Failed { preflight, error };
                }
                Judged::Unknown(why) => {
                    set_check(&mut checks, i, "queued", first_line(&why), false, Some(elapsed_ms));
                    return unknown_with(preflight, checks, why, tests);
                }
            }
        }

        if !preflight.on_base.is_empty() {
            let detail = format!("main fails `{}` as well", preflight.on_base.join("`, `"));
            return unknown_with(preflight, checks, detail, tests);
        }
        preflight.state = PreflightState::Passed;
        preflight.checks = checks;
        preflight.detail = String::new();
        preflight.at = now_ms();
        Outcome::Passed { preflight, writes, tests }
    }
    .await;
    if let Err(e) = super::gate::settle::enqueue_dir_clean(ctx, worker, &dir).await {
        tracing::warn!(task = task_id, worker, dir = %dir, error = %e, "could not queue the preflight checkout for cleanup");
    }
    outcome
}

/// Whether `finish` runs a task's `done_test`.
pub(super) fn runs_done_test(settings: &super::RunSettings, done_test: &str) -> bool {
    settings.gate.pre_gate_done_test && !done_test.trim().is_empty() && !settings.left_to_the_gate(done_test)
}

/// What a check that failed on the writer's commit does on the commit of main it started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnBase {
    /// It passes there: the failure is the writer's.
    Passed,
    /// Nobody could say, or nobody asked: it counts as the writer's.
    Unknown,
    /// It fails there with the same report.
    Same,
    /// It fails there too, with another report.
    Differs,
}

/// Whether `check` has nothing to say about a change of the files `changed`.
fn all_ignored(check: &Check, changed: &[String]) -> bool {
    if check.ignore.is_empty() || changed.is_empty() {
        return false;
    }
    // The configuration was read with the same patterns, so they are good.
    globs(check.ignore.iter().map(String::as_str)).is_ok_and(|ignored| changed.iter().all(|f| ignored.is_match(f)))
}

/// Whether two reports of a failed check say the same: but for numbers (times, line numbers).
fn same_report(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.chars().filter(|c| !c.is_ascii_digit()).collect::<String>();
    plain(a).split_whitespace().eq(plain(b).split_whitespace())
}

/// Whether the check `job`, which failed as the output says on the commit beside it, fails on `base`, the
/// commit of main the branch started from, as well. The gate answers it with the same code and remembers it,
/// so one broken main costs one run.
#[allow(clippy::too_many_arguments)]
async fn fails_on_base(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    task_id: &str,
    worker: &str,
    base: &str,
    job: &Job,
    env: &EnvIdentity,
    cache_on: bool,
    exec_prefix: &str,
    (out, head): (&ToolOutput, &str),
) -> OnBase {
    let project = &ctx.settings.project;
    let base_tree = match ctx.repos.tree(project, base).await {
        Ok(tree) => tree,
        Err(e) => {
            tracing::warn!(task = task_id, error = %e, "could not read the tree of the branch's base");
            return OnBase::Unknown;
        }
    };
    let pass = KnownPasses::key(base, &env.tag(), job.timeout_secs, &job.command);
    if ctx.known.passes.has(&pass) {
        tracing::info!(task = task_id, check = %job.name, "main passed this finish preflight check a moment ago");
        return OnBase::Passed;
    }
    let asked = BaselineCheck {
        worker,
        info: &GateWorker { checkout_commit: true, verify_checkout: true, ..GateWorker::default() },
        base_commit: base,
        base_tree: &base_tree,
        env,
        env_tag: &env.tag(),
        cache_on,
        doubt: Doubt::Environment,
        is_main: false,
        name: &job.name,
        slot: &job.slot,
        command: &job.command,
        timeout_secs: job.timeout_secs,
        exec_prefix,
        dir: &repo::preflight_dir(project, task_id, base, &repo::new_ulid()),
    };
    // Of a part of its tests, main has said nothing of the others.
    let part = again::files(ctx, &job.command, out, head).await.is_some();
    match baseline::check_on_base(ctx, exec, &asked, Some((out, head))).await {
        Ok((BaselineVerdict::Failed(theirs) | BaselineVerdict::FailedHere(theirs), cached)) => {
            let same = same_report(&baseline::report(out), &theirs) || chance::no_worse(out, &theirs);
            tracing::info!(task = task_id, check = %job.name, cached, same, "the finish preflight fails on main too");
            if same { OnBase::Same } else { OnBase::Differs }
        }
        Ok((BaselineVerdict::Passed, _)) => {
            if !part {
                ctx.known.passes.add(pass);
            }
            OnBase::Passed
        }
        Ok((BaselineVerdict::Unavailable(why), _)) => {
            tracing::info!(task = task_id, check = %job.name, %why, "could not run a finish preflight check on main");
            OnBase::Unknown
        }
        Err(_) => {
            tracing::info!(task = task_id, check = %job.name, "gave up a finish preflight check on main");
            OnBase::Unknown
        }
    }
}

/// Runs calls in a checkout of the machine's own through the agents' link, until a deadline.
pub(crate) struct LinkExec {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    agent: String,
    /// The worker runs a gate checkout's commands in the checkout's own sandbox.
    sandboxed: bool,
    deadline: Instant,
}

impl LinkExec {
    pub(crate) fn new(
        ctx: &RunCtx,
        link: &Arc<dyn WorkerLink>,
        caller: &Caller,
        worker: &str,
        deadline: Instant,
    ) -> Self {
        let sandboxed = sandboxes(link.worker_caps(worker).as_ref());
        Self { ctx: ctx.clone(), link: Arc::clone(link), agent: caller.agent.clone(), sandboxed, deadline }
    }
}

#[async_trait]
impl GateExec for LinkExec {
    fn workers(&self) -> Vec<String> {
        self.link.online()
    }

    fn sandboxed(&self, _worker: &str, dir: &str) -> bool {
        let plan = self.ctx.settings.sandbox.as_ref().filter(|_| self.sandboxed);
        plan.is_some_and(|plan| matches!(plan.gate_sandbox(dir), Ok(Some(_))))
    }

    async fn asked_before(&self, call: &ExecCall) -> Option<serde_json::Value> {
        let row = self.ctx.store.exec(&call.id).await.ok()??;
        row.is_of((&call.worker, &call.tool, call.cwd.as_deref())).then_some(row.input)
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        let left = self.deadline.saturating_duration_since(Instant::now()).min(call.timeout);
        if left < Duration::from_secs(1) {
            return Err(GateError::Worker("the preflight ran out of time".to_owned()));
        }
        let plan = self.ctx.settings.sandbox.as_ref().filter(|_| self.sandboxed && call.tool != "repo");
        let sandbox = match (plan, call.cwd.as_deref()) {
            (Some(plan), Some(dir)) => plan.gate_sandbox(dir).map_err(|e| GateError::Worker(e.to_string()))?,
            _ => None,
        };
        let exec = NewExec {
            id: Some(call.id),
            worker_id: call.worker,
            tool: call.tool,
            input: call.input,
            cwd: call.cwd,
            timeout_secs: u32::try_from(left.as_secs()).unwrap_or(u32::MAX),
            requested_by: self.agent.clone(),
        };
        call_bounded(self.link.as_ref(), exec, sandbox, left.saturating_add(CALL_SLACK), cancel)
            .await
            .map_err(GateError::Worker)
    }
}

/// A bounded worker call: a link error or timeout returns the reason instead of failing the
/// finish, and a timed-out exec is abandoned on its worker.
async fn call_bounded(
    link: &dyn WorkerLink,
    exec: NewExec,
    sandbox: Option<Sandbox>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ToolOutput, String> {
    let id = exec.id.clone().unwrap_or_default();
    match tokio::time::timeout(timeout, link.run(exec, sandbox, cancel)).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => {
            link.cancel_exec(&id).await;
            Err(format!("the worker call failed: {e}"))
        }
        Err(_) => {
            link.cancel_exec(&id).await;
            Err("the preflight ran out of time".to_owned())
        }
    }
}

fn bounded_repo_secs(remaining: Duration) -> u32 {
    let max = u32::try_from(REPO_TIMEOUT.as_secs()).unwrap_or(u32::MAX);
    u32::try_from(remaining.as_secs()).unwrap_or(u32::MAX).clamp(1, max)
}

fn checkout_matches(answer: &Value, commit: &str, tree: &str) -> bool {
    text(answer, "head").as_deref() == Some(commit)
        && text(answer, "tree").as_deref() == Some(tree)
        && answer.get("clean").and_then(Value::as_bool) == Some(true)
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// What programs say when they can write no more.
const NO_ROOM: [&str; 5] =
    ["No space left on device", "ENOSPC", "Out of diskspace", "database or disk is full", "Disk quota exceeded"];

/// Whether a check that did not pass says that its disk was full. That is mostly the check's own
/// doing: one that leaves a copy of the project behind for each of its tests fills the folder for
/// temporary files, and then every test fails, whatever the change is. The change goes to the
/// gate, whose checks say whether it is right; a change that fills the disk itself fails there too.
fn no_room(out: &ToolOutput) -> bool {
    let passed = !out.is_error && out.metadata.get("exit_code").and_then(Value::as_i64) == Some(0);
    !passed && NO_ROOM.iter().any(|said| out.content.contains(said))
}

fn judge(out: &ToolOutput, found: Option<TestCounts>, is_done_test: bool) -> Judged {
    let meta = &out.metadata;
    match env::no_tools(out) {
        Some(env::NoTools::Invalid(why)) => return Judged::Failed(tail(&why, LOG_TAIL)),
        Some(env::NoTools::Unavailable(why)) => return Judged::Unknown(first_line(&why)),
        None => {}
    }
    if let Some(why) = no_memory(out) {
        return Judged::Unknown(why.to_owned());
    }
    if no_room(out) {
        return Judged::Unknown("its disk was full while it ran".to_owned());
    }
    if meta.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return Judged::Unknown("the check timed out".to_owned());
    }
    match meta.get("exit_code").and_then(Value::as_i64) {
        Some(0) if !out.is_error => {
            if is_done_test {
                judge_done_test(out, found)
            } else {
                Judged::Passed
            }
        }
        Some(code) if code != 0 => Judged::Failed(baseline::report(out)),
        Some(_) => Judged::Unknown(first_line(&out.content)),
        None if meta.get("signal").is_some_and(|s| !s.is_null()) => {
            let sig = meta.get("signal").cloned().unwrap_or(Value::Null);
            Judged::Unknown(format!("the check was killed by signal {sig}"))
        }
        None => Judged::Unknown(if out.is_error {
            first_line(&out.content)
        } else {
            "the check exited without a code".to_owned()
        }),
    }
}

fn judge_done_test(out: &ToolOutput, found: Option<TestCounts>) -> Judged {
    match found {
        Some(c) if c.failed > 0 => {
            Judged::Failed(format!("{}\n\nIt exited 0, but {} test(s) failed.", baseline::report(out), c.failed))
        }
        Some(c) if c.passed == 0 => Judged::Failed(format!(
            "{}\n\nIt ran no test: a done-test passes only when it runs at least one.",
            baseline::report(out)
        )),
        _ => Judged::Passed,
    }
}

/// The end of `text`, at most `max` bytes, on a character boundary.
fn tail(text: &str, max: usize) -> String {
    let text = text.trim_end();
    if text.len() <= max {
        return text.to_owned();
    }
    let mut at = text.len() - max;
    while !text.is_char_boundary(at) {
        at += 1;
    }
    format!("[…]\n{}", text.get(at..).unwrap_or_default())
}

fn describe(c: TestCounts) -> String {
    format!("{} passed, {} failed", c.passed, c.failed)
}

fn set_check(checks: &mut [GateCheck], i: usize, state: &str, detail: String, cached: bool, duration_ms: Option<u64>) {
    if let Some(c) = checks.get_mut(i) {
        c.state = state.into();
        c.detail = detail;
        c.cached = cached;
        c.duration_ms = duration_ms;
    }
}

fn unknown(mut preflight: Preflight, detail: impl Into<String>) -> Outcome {
    preflight.state = PreflightState::Unknown;
    preflight.detail = first_line(&detail.into());
    preflight.at = now_ms();
    Outcome::Unknown { preflight, tests: None }
}

fn unknown_with(
    mut preflight: Preflight,
    checks: Vec<GateCheck>,
    detail: impl Into<String>,
    tests: Option<TestCounts>,
) -> Outcome {
    preflight.state = PreflightState::Unknown;
    preflight.checks = checks;
    preflight.detail = first_line(&detail.into());
    preflight.at = now_ms();
    Outcome::Unknown { preflight, tests }
}
