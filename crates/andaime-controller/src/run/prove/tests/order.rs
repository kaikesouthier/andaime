//! What is tried and built first, and what beside one another.

use super::builders::tried;
use super::{Loop, asked_for, data};
use crate::run::prove::round::order;
use crate::run::prove::*;
use andaime_store::{OutcomeState, ProofResult, TaskData, TaskRow, TaskState};
use std::sync::Arc;
use std::time::Duration;

/// Seen live: a round of twelve outcomes took a quarter of an hour, and nothing was handed out meanwhile.
#[tokio::test]
async fn work_is_handed_out_while_a_round_goes_on() {
    for (patience, handed_out) in [(Duration::from_secs(600), 0), (Duration::ZERO, 1)] {
        let mut l = Loop::new(&["A", "B"]).await;
        l.prover.patience.round = patience;
        *l.bench.stuck.lock().unwrap() = ".B.1";
        let bench = Arc::clone(&l.bench);
        let at_b = async {
            while !bench.calls().iter().any(|call| call.ends_with(".B.1")) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::select! {
            done = l.prover.look() => panic!("B is still being tried: {done:?}"),
            () = at_b => {}
        }
        assert_eq!(l.pieces().await.len(), handed_out, "A does not work, and its round goes on: {patience:?}");
    }
}

#[tokio::test]
async fn a_round_begins_with_what_somebody_waits_for() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "A"), (2, "B"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    l.look().await;
    assert_eq!(tried(&l.bench.calls()), ["A", "B", "C"]);
    l.land("C").await;
    l.look().await;
    assert_eq!(tried(&l.bench.calls()), ["C", "A", "B"]);
}

/// One line broke A and C, and the repair is asked for by A. B never worked.
#[tokio::test]
async fn after_a_repair_all_that_broke_is_tried_first() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "B"), (2, "A"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    let bench = Arc::clone(&l.bench);
    let says = |a: u32, b: u32, c: u32| *bench.of.lock().unwrap() = vec![("A", a), ("B", b), ("C", c)];
    says(3, 1, 3);
    l.look().await;
    says(1, 1, 1);
    l.land("B").await;
    l.look().await;
    l.bench.calls();
    says(3, 1, 3);
    l.land("A").await;
    l.look().await;
    assert_eq!(tried(&l.bench.calls())[..3], ["A", "C", "B"]);
}

/// Seen live: what did not work yet was tried last 80 minutes ago, while main moved all the time.
#[tokio::test]
async fn what_does_not_work_and_waited_longest_is_tried_before_the_rest() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "A"), (2, "B"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    l.look().await;
    let mut cases = l.prover.cases().await.unwrap();
    for case in &mut cases {
        let last = case.last.as_mut().unwrap();
        (last.at, last.run.result) = match case.row.id.as_str() {
            "A" => (30, ProofResult::Wrong),
            "B" => (10, ProofResult::Green),
            _ => (20, ProofResult::Wrong),
        };
    }
    for (landed, first) in [(None, ["C", "A", "B"]), (Some("B"), ["B", "C", "A"])] {
        order(&mut cases, &landed.into_iter().map(str::to_owned).collect());
        assert_eq!(cases.iter().map(|c| c.row.id.as_str()).collect::<Vec<_>>(), first);
    }
}

/// Seen live: twelve outcomes in a row waited a minute each for the same program.
#[tokio::test]
async fn what_does_not_start_is_waited_for_by_two_and_not_by_all() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "A"), (2, "B"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    *l.bench.pay_down.lock().unwrap() = true;
    l.look().await;
    assert_eq!(tried(&l.bench.calls()), ["A", "A", "B", "B"], "each looks twice");
    let last = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    assert_eq!(last.len(), 3);
}

/// Seen live: writers mended tests for an hour that worked again since somebody else had mended the stand-in.
#[tokio::test]
async fn a_test_that_does_not_fail_by_itself_any_more_is_mended_no_further() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.pay_down.lock().unwrap() = true;
    l.look().await;
    l.look().await;
    assert_eq!(l.writers().await.len(), 1);
    l.look().await;
    assert_eq!(l.writers().await.len(), 1, "it is as wrong as before");

    l.new_recipe().await;
    *l.bench.pay_down.lock().unwrap() = false;
    l.look().await;
    l.look().await;
    assert!(l.writers().await.is_empty());
}

/// Seen live: a test was kept while the prover looked which are missing, and another agent wrote it again.
#[tokio::test]
async fn a_test_that_was_kept_meanwhile_is_not_written_again() {
    let l = Loop::new(&["A"]).await;
    let ctx = &l.kit.ctx;
    l.untested("B", 1, &[]).await;
    assert!(!write::kept_since(ctx, "B", None).await.unwrap());
    l.new_test("B", 30).await;
    assert!(write::kept_since(ctx, "B", None).await.unwrap());
    assert!(!write::kept_since(ctx, "A", Some(1)).await.unwrap());
}

#[tokio::test]
async fn what_nobody_waits_for_has_one_builder_and_the_time_it_takes() {
    let mut l = Loop::new(&["A"]).await;
    let task = l.look().await.remove(0).task;
    (l.prover.patience.paused, l.prover.patience.slow) = (0, 0);
    l.give(&task).await;
    assert!(l.look().await.is_empty());
    l.kit.ctx.store.set_task_state(&task.id, TaskState::Paused, None).await.unwrap();
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.ctx.store.task(&task.id).await.unwrap().unwrap().state, TaskState::Paused);
}

#[tokio::test]
async fn what_needs_nothing_open_is_built_side_by_side() {
    let mut l = Loop::new(&["A"]).await;
    let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
    let store = l.kit.ctx.store.clone();
    for (rank, id) in (2..).zip(["B", "C", "D", "E", "F", "G"]) {
        l.untested(id, rank, if id == "C" { &["B"] } else { &["A"] }).await;
        store.put_proof("demo", Some(id), serde_json::to_value(&proof).unwrap(), "owner").await.unwrap();
    }
    assert_eq!(asked_for(&l.look().await), ["A"], "the first is what the others stand on");

    l.bench.of.lock().unwrap().push(("A", 3));
    l.land("A").await;
    assert_eq!(asked_for(&l.look().await), ["B", "D", "E", "F", "G"], "C needs B");
    l.restart();
    assert!(l.look().await.is_empty(), "each gets one piece of work at a time");

    // A second one works: what needs it can start.
    l.bench.of.lock().unwrap().push(("B", 3));
    l.land("B").await;
    assert_eq!(asked_for(&l.look().await), ["C"]);

    // The first breaks: that comes before everything else again.
    l.bench.of.lock().unwrap().push(("A", 1));
    l.git.land("src/x.rs", "x = 9\n").await;
    ask_now(&l.kit.ctx).await.unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"]);
}

/// Most of a product often stands on the first steps of one outcome, and its last ones take days.
#[tokio::test]
async fn what_needs_only_the_first_steps_of_another_starts_when_these_work() {
    let mut l = Loop::new(&["A", "B"]).await;
    let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
    for (rank, id, need) in [(3, "C", "B:2"), (4, "D", "B")] {
        l.untested(id, rank, &[need]).await;
        l.kit.ctx.store.put_proof("demo", Some(id), serde_json::to_value(&proof).unwrap(), "owner").await.unwrap();
    }
    // Of E, only the second step needs B.
    let mut e = data("E works", &["A"]);
    e.steps[1].needs = vec!["B".into()];
    l.kit.ctx.store.put_outcome("demo", "E", 5, e).await.unwrap();
    l.kit.ctx.store.put_proof("demo", Some("E"), serde_json::to_value(&proof).unwrap(), "owner").await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 1)]);
    assert_eq!(asked_for(&l.look().await), ["B", "E"]);
    l.bench.of.lock().unwrap().extend([("B", 2), ("E", 1)]);
    l.land("B").await;
    l.land("E").await;
    assert_eq!(asked_for(&l.look().await), ["B", "C"], "D needs all of B, and so does the rest of E");
    l.bench.of.lock().unwrap().push(("B", 3));
    l.land("B").await;
    assert_eq!(asked_for(&l.look().await), ["D", "E"]);
}

#[test]
fn the_first_outcome_is_built_alone() {
    assert_eq!([0, 1, 2, 3, 20].map(next::at_once), [1, 24, 24, 24, 24]);
}

/// Seen live: the pieces of the last six goals waited in one line with four times as many others.
#[tokio::test]
async fn a_piece_of_an_outcome_that_does_not_work_goes_before_what_else_is_urgent() {
    let mut l = Loop::new(&["A", "B"]).await;
    let piece = l.look().await.remove(0).task;
    let ctx = l.kit.ctx.clone();
    assert!(piece.data.outcome.as_deref() == Some("A") && is_missing(&ctx, &piece).await.unwrap());
    let other = |outcome: Option<&str>, in_advance| {
        let data = TaskData { outcome: outcome.map(str::to_owned), in_advance, ..piece.data.clone() };
        TaskRow { data, ..piece.clone() }
    };
    assert!(!is_missing(&ctx, &other(None, false)).await.unwrap(), "it is urgent for another reason");
    assert!(!is_missing(&ctx, &other(Some("A"), true)).await.unwrap(), "its outcome waits for others");

    // The test of it is one too, until the outcome works.
    let test = TaskRow { kind: "research".into(), ..piece.clone() };
    assert!(is_missing(&ctx, &test).await.unwrap());
    l.bench.of.lock().unwrap().push(("A", 3));
    l.merge(&piece.id).await;
    l.look().await;
    assert!(!is_missing(&ctx, &test).await.unwrap(), "what is improved now can wait");
    ctx.store.set_outcome_state("demo", "B", OutcomeState::Waits, "").await.unwrap();
    assert!(!is_missing(&ctx, &other(Some("B"), false)).await.unwrap(), "nobody works on it now");
}
