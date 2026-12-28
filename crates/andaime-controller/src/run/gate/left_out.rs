//! A batch goes on without the members that do not fit.
//!
//! Its members are merged one onto the other, and git may refuse one of them. Beginning again without
//! it would throw away what is merged by then, once for each that does not fit; with many changes in line
//! hardly any batch came to its checks that way. So the one leaves, another ready one takes its place
//! where there is one, and the merging goes on where it is. What becomes of those that left is for the
//! scheduler to say, which reads it in the batch's own row: also after a restart.

use super::GateError;
use crate::run::{RunCtx, RunEvent};
use andaime_store::{BatchLeftOut, GateBatchEntryRow, GateBatchRow};

/// Why a member left, for people.
pub(super) fn why(left: &BatchLeftOut) -> String {
    let who = &left.task_id;
    let with = if left.with.is_empty() { "main".to_owned() } else { left.with.join(", ") };
    if left.files.is_empty() {
        return format!("{with} has the work of {who} already");
    }
    format!("{who} conflicts with {with} in {}", left.files.join(", "))
}

/// The entry at `step` as one that leaves its batch: it does not merge in `files` with the `before` it,
/// or with main when there are none.
pub(super) async fn leaves(
    ctx: &RunCtx,
    entry: &GateBatchEntryRow,
    before: &[GateBatchEntryRow],
    files: Vec<String>,
) -> Result<BatchLeftOut, GateError> {
    // Git says in which files, not with whose work: those are meant that changed one of them.
    let mut with = Vec::new();
    for other in before {
        let task = ctx.store.task(&other.task_id).await?;
        if task.is_some_and(|task| task.data.actual_files.iter().any(|file| files.contains(file))) {
            with.push(other.task_id.clone());
        }
    }
    if with.is_empty() {
        with = before.iter().map(|other| other.task_id.clone()).collect();
    }
    Ok(BatchLeftOut {
        task_id: entry.task_id.clone(),
        gate_id: entry.gate_id,
        attempt_id: entry.attempt_id,
        with_main: before.is_empty(),
        with,
        files,
    })
}

/// Goes on with `batch` and its `entries` without one of them, and reads both again. False when nobody
/// would be left in it, or it is not where it was thought to be.
pub(super) async fn go_on_without(
    ctx: &RunCtx,
    batch: &mut GateBatchRow,
    entries: &mut Vec<GateBatchEntryRow>,
    left: BatchLeftOut,
) -> Result<bool, GateError> {
    let why = why(&left);
    if !ctx.store.gate_batch_leave_out(batch.id, batch.step, left).await? {
        return Ok(false);
    }
    let Some(row) = ctx.store.gate_batch(batch.id).await? else { return Ok(false) };
    *batch = row;
    *entries = ctx.store.gate_batch_entries(batch.id).await?;
    tracing::info!(batch = batch.id, %why, members = entries.len(), "a batch goes on without a member");
    // The scheduler looks at who left.
    ctx.emit(RunEvent::Gate);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_said_with_whom_a_member_does_not_fit() {
        let left = |with: &[&str], files: &[&str]| BatchLeftOut {
            task_id: "T-003".into(),
            with_main: with.is_empty(),
            with: with.iter().map(|task| (*task).to_owned()).collect(),
            files: files.iter().map(|file| (*file).to_owned()).collect(),
            ..BatchLeftOut::default()
        };
        assert_eq!(why(&left(&[], &["a.ts", "b.ts"])), "T-003 conflicts with main in a.ts, b.ts");
        assert_eq!(why(&left(&["T-001", "T-002"], &["a.ts"])), "T-003 conflicts with T-001, T-002 in a.ts");
        assert_eq!(why(&left(&["T-001"], &[])), "T-001 has the work of T-003 already");
        assert_eq!(why(&left(&[], &[])), "main has the work of T-003 already");
    }
}
