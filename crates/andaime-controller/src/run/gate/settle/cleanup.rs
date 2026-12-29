//! The checkouts that wait to be cleaned, one queue for each run.

use crate::run::RunCtx;
use crate::run::gate::GateError;
use serde::{Deserialize, Serialize};

/// One checkout queued for guarded cleanup after the settle check that used it is replaced or
/// the run ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::run) struct DirClean {
    pub worker: String,
    pub dir: String,
    pub at: i64,
}

fn cleanup_key(run_id: i64) -> String {
    format!("gate.dir_clean.{run_id}")
}

const CLEANUP_PREFIX: &str = "gate.dir_clean.";

/// Every run's queued settle-directory cleanup, so a scheduler drains the queues of older or
/// stopped runs as well as its own (their checkout directories would otherwise leak).
pub(in crate::run) async fn all_cleanup_queues(ctx: &RunCtx) -> Result<Vec<(i64, Vec<DirClean>)>, GateError> {
    let mut out = Vec::new();
    for (key, text) in ctx.store.meta_with_prefix(CLEANUP_PREFIX).await? {
        let Some(run_id) = key.strip_prefix(CLEANUP_PREFIX).and_then(|id| id.parse::<i64>().ok()) else {
            continue;
        };
        out.push((run_id, serde_json::from_str(&text).unwrap_or_default()));
    }
    Ok(out)
}

/// Changes a run's cleanup queue in one step: the lander, preflight and the scheduler write to it
/// at the same time.
async fn edit_cleanup_queue(
    ctx: &RunCtx,
    run_id: i64,
    edit: impl FnOnce(&mut Vec<DirClean>) + Send + 'static,
) -> Result<(), GateError> {
    let edit = move |old: Option<String>| {
        let mut queue: Vec<DirClean> = old.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        edit(&mut queue);
        serde_json::to_string(&queue).ok()
    };
    Ok(ctx.store.edit_meta(&cleanup_key(run_id), edit).await?)
}

/// Takes checkouts that need no cleanup any more off a run's queue.
pub(in crate::run::gate) async fn dirs_cleaned(
    ctx: &RunCtx,
    run_id: i64,
    done: Vec<DirClean>,
) -> Result<(), GateError> {
    if done.is_empty() {
        return Ok(());
    }
    edit_cleanup_queue(ctx, run_id, move |queue| queue.retain(|item| !done.contains(item))).await
}

pub(crate) async fn enqueue_dir_clean(ctx: &RunCtx, worker: &str, dir: &str) -> Result<(), GateError> {
    if worker.is_empty() || dir.is_empty() {
        return Ok(());
    }
    let item = DirClean { worker: worker.to_owned(), dir: dir.to_owned(), at: andaime_store::now_ms() };
    edit_cleanup_queue(ctx, ctx.run_id, move |queue| {
        if !queue.iter().any(|q| q.worker == item.worker && q.dir == item.dir) {
            queue.push(item);
        }
    })
    .await
}
