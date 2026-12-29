//! Which entries and attempts a reader gets, and that no closed one is walked for them.

use super::*;
use crate::gate_attempts::testkit::{claim, fixture};

#[tokio::test]
async fn open_and_waiting_entries_follow_active_attempts() {
    let (_d, s, run, gate) = fixture().await;
    assert_eq!(s.gate_open_entries(run).await.unwrap().len(), 1);
    assert_eq!(s.gate_waiting_entries(run).await.unwrap().len(), 1);
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    assert_eq!(s.gate_open_entries(run).await.unwrap().len(), 1);
    assert!(s.gate_waiting_entries(run).await.unwrap().is_empty(), "an active attempt is not waiting");
    assert!(s.attempt_supersede(a.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    assert_eq!(s.gate_waiting_entries(run).await.unwrap().len(), 1, "checking with no active attempt waits again");
}

#[tokio::test]
async fn open_and_waiting_entries_never_walk_the_closed_ones() {
    let (_d, s, _run, _gate) = fixture().await;
    for sql in [open_entries_sql(), WAITING_ENTRIES.to_owned()] {
        let plan: Vec<String> =
            s.db.read(move |c| {
                query_all(c, &format!("EXPLAIN QUERY PLAN {sql}"), [1], |r| r.get(3), ("prepare a plan", "read a plan"))
            })
            .await
            .unwrap();
        assert!(plan.iter().any(|l| l.contains("gate_by_run (run_id=? AND state=?)")), "{plan:?}");
    }
}

#[tokio::test]
async fn attempts_that_ended_lately_come_with_their_entry() {
    let (_d, s, run, gate) = fixture().await;
    let entered = s.gate_row(gate).await.unwrap().unwrap().entered_at;
    let old = claim(&s, gate, 0, "w-01", "d0", "b0", "fp").await.unwrap();
    assert!(s.attempt_supersede(old.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    let ended = s.gate_attempt(old.id).await.unwrap().unwrap().ended_at.unwrap();
    // An attempt that still runs has not ended.
    assert!(claim(&s, gate, 1, "w-01", "d1", "b1", "fp").await.is_some());
    let since = async |at| s.gate_attempts_ended_since(run, at).await.unwrap();
    let found = since(ended).await;
    assert_eq!(found.iter().map(|(a, at)| (a.id, *at)).collect::<Vec<_>>(), [(old.id, entered)]);
    assert!(since(ended + 1).await.is_empty(), "an older one is left out");
    let on = async |worker| s.gate_work_on(worker).await.unwrap();
    assert_eq!((on("w-01").await, on("w-02").await), (1, 0), "the one that ended does not count");
    s.set_run_paused(run, true).await.unwrap();
    assert_eq!(on("w-01").await, 0, "of a run that is paused, none comes to its end");
    s.set_run_paused(run, false).await.unwrap();
    assert_eq!(on("w-01").await, 1);
}
