//! The done-test on main itself: one round on one worker in a checkout of its own, carried on over a restart.

use super::enqueue_dir_clean;
use crate::git::MAIN;
use crate::run::RunCtx;
use crate::run::done::short;
use crate::run::gate::attempt::{text, verdict};
use crate::run::gate::env::Env;
use crate::run::gate::{ExecCall, Gate, GateError, counts, env};
use crate::run::repo::{
    self, DONE_TEST_TIMEOUT_SECS, first_line, merge_input, new_ulid, project_test_step, settle_dir, settle_exec_prefix,
};
use andaime_store::MainTest;
use serde::{Deserialize, Serialize};

/// Where the check of main stands, kept in `meta` while it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct MainCheck {
    pub(super) commit: String,
    pub(super) round: u32,
    pub(super) worker: Option<String>,
    /// The branch the round's checkout pushes, named before it is asked for.
    pub(super) branch: Option<String>,
    /// The `gate-main` checkout of the round; `None` in a legacy record.
    pub(super) dir: Option<String>,
}

/// The `gate-main` checkout a run's stored main check would resume in, if any.
pub(in crate::run::gate) async fn current_check_dir_for(
    ctx: &RunCtx,
    run_id: i64,
) -> Result<Option<String>, GateError> {
    let Some(text) = ctx.store.meta(&check_key(run_id)).await? else { return Ok(None) };
    if let Ok(check) = serde_json::from_str::<MainCheck>(&text) {
        return Ok(check.dir);
    }
    Ok(serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("dir").and_then(|d| d.as_str()).map(str::to_owned)))
}

pub(super) fn check_key(run_id: i64) -> String {
    format!("main_check.{run_id}")
}

/// Reconciles a stored check with the current main: a different commit starts fresh (round 0);
/// a legacy record for the same commit without a `dir` bumps its round, worker and branch so new
/// exec ids and a fresh `gate-main` directory are used. Returns the check to continue with and
/// an old (worker, dir) to queue for cleanup, if any.
pub(super) fn prepare_check(stored: Option<MainCheck>, main: &str) -> (MainCheck, Option<(String, String)>) {
    match stored {
        Some(mut check) if check.commit == main => {
            if check.dir.is_none() {
                check.round = check.round.saturating_add(1);
                check.worker = None;
                check.branch = None;
                check.dir = None;
            }
            (check, None)
        }
        Some(old) => {
            let cleanup = old.worker.zip(old.dir);
            (MainCheck { commit: main.to_owned(), ..MainCheck::default() }, cleanup)
        }
        None => (MainCheck { commit: main.to_owned(), ..MainCheck::default() }, None),
    }
}

/// Runs the project's done-test on `main`: one round on one worker in its own `gate-main`
/// checkout, stored before its execs are asked for. A failure that is not the done-test's makes
/// the next try a new round. With the cache on, `known` is reused only after the checkout and
/// toolchain probe prove the same environment digest; the bool says whether it was reused.
pub(super) async fn check_main(
    gate: &mut Gate,
    main: &str,
    cmd: &str,
    known: Option<&MainTest>,
) -> Result<(MainTest, bool), GateError> {
    let run_id = gate.ctx.run_id;
    let project = gate.project().to_owned();
    let key = check_key(run_id);
    let stored = match gate.ctx.store.meta(&key).await? {
        Some(text) => serde_json::from_str::<MainCheck>(&text).ok(),
        None => None,
    };
    let (mut check, old_clean) = prepare_check(stored, main);
    if let Some((worker, dir)) = old_clean {
        enqueue_dir_clean(&gate.ctx, &worker, &dir).await?;
    }
    let mut online: Vec<String> =
        gate.exec.workers().into_iter().filter(|w| !gate.ctx.settings.exclude_workers.contains(w)).collect();
    online.sort();
    let mut changed = false;
    let worker = if let Some(w) = check.worker.clone().filter(|w| online.contains(w)) {
        w
    } else {
        let pick = gate
            .last_worker
            .clone()
            .filter(|w| online.contains(w))
            .or_else(|| online.first().cloned())
            .ok_or(GateError::NoWorker)?;
        if check.worker.is_some() {
            // Execs belong to the worker they were sent to: another worker is a new round.
            if let (Some(old_worker), Some(old_dir)) = (check.worker.clone(), check.dir.clone()) {
                enqueue_dir_clean(&gate.ctx, &old_worker, &old_dir).await?;
            }
            check.round = check.round.saturating_add(1);
            check.branch = None;
            check.dir = None;
        }
        check.worker = Some(pick.clone());
        gate.last_worker = Some(pick.clone());
        changed = true;
        pick
    };
    if check.branch.is_none() {
        check.branch = Some(format!("gate/main.{}.{}.{}", run_id, check.round, new_ulid()));
        changed = true;
    }
    if check.dir.is_none() {
        check.dir = Some(settle_dir(&project, run_id, check.round, &new_ulid()));
        changed = true;
    }
    if changed {
        store_check(gate, &key, &check).await?;
    }
    let result = run_check(gate, &worker, &check, cmd, known).await;
    if let Err(e) = &result
        && !matches!(e, GateError::Stopped | GateError::NoWorker | GateError::Paused)
    {
        if let (Some(old_worker), Some(old_dir)) = (check.worker.clone(), check.dir.clone()) {
            let _ = enqueue_dir_clean(&gate.ctx, &old_worker, &old_dir).await;
        }
        check.round = check.round.saturating_add(1);
        check.worker = None;
        check.branch = None;
        check.dir = None;
        store_check(gate, &key, &check).await?;
    }
    result
}

async fn store_check(gate: &Gate, key: &str, check: &MainCheck) -> Result<(), GateError> {
    let text = serde_json::to_string(check).map_err(|e| GateError::Worker(format!("the check of main: {e}")))?;
    Ok(gate.ctx.store.set_meta(key, &text).await?)
}

/// One round of the check: a clean tree of main in the round's own `gate-main` checkout, then
/// the done-test. With the cache on, the environment is probed and `known` is reused only when
/// its recorded `MainTest.env` matches the complete environment digest.
async fn run_check(
    gate: &Gate,
    worker: &str,
    check: &MainCheck,
    cmd: &str,
    known: Option<&MainTest>,
) -> Result<(MainTest, bool), GateError> {
    let project = gate.project();
    let dir = check.dir.as_deref();
    let dir = dir.ok_or_else(|| GateError::Worker("the check of main has no checkout directory".into()))?;
    let main = check.commit.as_str();
    let prefix = settle_exec_prefix(gate.ctx.run_id, main, check.round);
    let id = |step: &str| format!("{prefix}.{step}");
    let branch = check.branch.as_deref().unwrap_or_default();
    let info = gate.exec.worker_info(worker);
    let identity = env::identity_of(project, info.as_ref());
    // Main merged into itself: the repo tool's clean checkout of main, changing nothing. The
    // checkout exec id carries the base env tag so a rebooted worker cannot replay an old checkout
    // proof after the controller persisted this round.
    let checkout = id(&format!("checkout{}", repo::env_suffix(&identity.tag())));
    let input = merge_input(project, dir, MAIN, MAIN, branch, "Check main");
    let merged = gate.repo(ExecCall::repo(worker, checkout, input)).await;
    delete_main_branches(gate).await;
    let merged = merged?;
    let (base, head) = (text(&merged, "base"), text(&merged, "commit"));
    if merged.get("merged").and_then(serde_json::Value::as_bool) != Some(true)
        || base.as_deref() != Some(main)
        || head.as_deref() != Some(main)
    {
        return Err(GateError::Worker(format!("the checkout of main at {main} answered {merged}")));
    }
    // A pause recorded while the checkout ran stops the round before any probe or done-test.
    if crate::run::run_paused(&gate.ctx).await {
        return Err(GateError::Paused);
    }
    let verifies = info.as_ref().is_some_and(|w| w.verify_checkout);
    let env = if let Some(probe) = env::probe_of(&gate.ctx.settings.gate).filter(|_| verifies) {
        let ask = ExecCall::shell(worker, id(&env::probe_step(probe)), dir, probe, env::PROBE_TIMEOUT_SECS);
        let unknown = |error: &GateError| {
            tracing::warn!(commit = %short(main), %error, "the toolchain probe failed; the cache is off for this settle");
        };
        Env::probed(identity, probe, gate.run(ask).await, unknown)?
    } else {
        Env::of(identity)
    };
    if env.cache_on
        && let Some(known) = known
        && known.commit == main
        && known.env == env.in_verdict()
    {
        return Ok((known.clone(), true));
    }
    if crate::run::run_paused(&gate.ctx).await {
        return Err(GateError::Paused);
    }
    let step = id(&project_test_step(cmd, &env.tag));
    let out = gate.run(ExecCall::shell(worker, step, dir, cmd, DONE_TEST_TIMEOUT_SECS)).await?;
    let found = counts::parse(&out.content);
    let test = verdict(main, &env.in_verdict(), &out, found).ok_or_else(|| {
        GateError::Worker(format!("the done-test could not run on main: {}", first_line(&out.content)))
    })?;
    Ok((test, false))
}

/// The branches the checks of main pushed.
async fn delete_main_branches(gate: &Gate) {
    let prefix = format!("gate/main.{}.", gate.ctx.run_id);
    if let Err(e) = gate.ctx.repos.delete_branches(gate.project(), &prefix).await {
        tracing::warn!(%prefix, error = %e, "could not delete the branches of the check of main");
    }
}
