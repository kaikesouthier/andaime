//! The checkouts that work in the background has now. That work is not kept over a restart, but where it was is: what
//! a stopped controller left on the workers is cleared when it starts again.

use crate::run::RunCtx;
use crate::run::gate::GateError;
use crate::run::gate::settle::enqueue_dir_clean;
use andaime_store::StoreError;

type Place = (String, String);

fn key(run_id: i64) -> String {
    format!("looks.{run_id}")
}

async fn edit(ctx: &RunCtx, change: impl FnOnce(&mut Vec<Place>) + Send + 'static) -> Result<(), StoreError> {
    let edit = move |old: Option<String>| {
        let mut places: Vec<Place> = old.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        change(&mut places);
        serde_json::to_string(&places).ok()
    };
    ctx.store.edit_meta(&key(ctx.run_id), edit).await
}

/// Remembers the folder `dir` on `worker`, before anything is made there.
pub(super) async fn take(ctx: &RunCtx, worker: &str, dir: &str) -> Result<(), StoreError> {
    let place = (worker.to_owned(), dir.to_owned());
    edit(ctx, |places| places.push(place)).await
}

/// Has it cleared: nobody uses it any more.
pub(super) async fn give_back(ctx: &RunCtx, worker: &str, dir: &str) -> Result<(), GateError> {
    enqueue_dir_clean(ctx, worker, dir).await?;
    let place = (worker.to_owned(), dir.to_owned());
    edit(ctx, move |places| places.retain(|p| *p != place)).await?;
    Ok(())
}

/// Has all cleared that is remembered, before any work in the background begins.
pub(super) async fn clear(ctx: &RunCtx) -> Result<(), GateError> {
    let text = ctx.store.meta(&key(ctx.run_id)).await?;
    let places: Vec<Place> = text.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    for (worker, dir) in places {
        give_back(ctx, &worker, &dir).await?;
    }
    Ok(())
}
