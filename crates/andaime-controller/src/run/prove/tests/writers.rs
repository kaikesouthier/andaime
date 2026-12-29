//! Who writes the test of an outcome, and who does not.

use super::{Loop, asked_for};
use crate::run::prove::write::WRITE_TRIES;
use crate::run::prove::*;
use andaime_store::{NewProofRun, ProofResult, TaskRow, TaskState};
use serde_json::json;

#[tokio::test]
async fn outcomes_without_a_test_get_one_written_in_order_and_never_too_many() {
    let mut l = Loop::new(&["A"]).await;
    for (rank, id) in (2..).zip(["B", "C", "D", "E"]) {
        l.untested(id, rank, if id == "E" { &["D"] } else { &["A"] }).await;
    }
    l.look().await;
    let ids = |w: &[(String, TaskRow)]| w.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
    let open = l.writers().await;
    assert_eq!(ids(&open), ["B", "C", "D"], "two researchers, and the builder whom A does not need");
    assert_eq!(open.iter().map(|(_, t)| t.cluster.as_str()).collect::<Vec<_>>(), ["study", "study", "core"]);
    let task = &open[0].1;
    assert_eq!((task.kind.as_str(), task.cluster.as_str(), task.priority.as_str()), ("research", "study", "path"));
    assert_eq!(
        (task.title.as_str(), &task.data.files[..]),
        ("Write the test of B: B works", &["outcome-test/B/**".to_owned()][..])
    );
    l.look().await;
    assert_eq!(l.writers().await.len(), 3, "each is asked for once");
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(shown.list[1].writing.as_ref().map(|w| w.id.as_str()), Some(task.id.as_str()));
    assert!(!shown.resting && shown.list[1].slice.is_none(), "it is no piece of work on the product");

    // The first works. E needs D, which has no test to learn from.
    *l.bench.green.lock().unwrap() = 3;
    l.land("A").await;
    l.look().await;
    l.look().await;
    assert_eq!(ids(&l.writers().await), ["B", "C", "D"]);
    assert_eq!(next::tries(&l.row("B").await, &[]), 0);
}

/// A and B are worked on for hours. The tests of what stands on them are written meanwhile, so that all of
/// it can start when they work.
#[tokio::test]
async fn tests_are_written_for_what_waits_for_another_outcome() {
    let mut l = Loop::new(&["A", "B"]).await;
    for (rank, id) in (2..).zip(["C", "D", "E", "F", "G", "H"]) {
        l.untested(id, rank, &["A"]).await;
        let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
        l.kit.ctx.store.put_proof("demo", Some(id), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    }
    l.untested("I", 9, &["A"]).await;
    for (rank, id) in (10..).zip(["J", "K"]) {
        l.untested(id, rank, &["B"]).await;
    }
    l.look().await;
    let ids = l.writers().await.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids, ["I", "J", "K"], "I can start once A works, and J and K once B does");
}

#[tokio::test]
async fn a_builder_whom_an_outcome_with_a_test_needs_writes_none() {
    let mut l = Loop::new(&["A"]).await;
    for (rank, id) in (2..).zip(["B", "C", "D", "E"]) {
        l.untested(id, rank, &["A"]).await;
    }
    assert_eq!(asked_for(&l.look().await), ["A"]);
    let on: Vec<String> = l.writers().await.into_iter().map(|(_, task)| task.cluster).collect();
    assert_eq!(on, ["study", "study", "core", "study"], "one of the two builders is for A");
}

/// Who wrote the test of an outcome knows what its builders must not know, and the other way round.
#[tokio::test]
async fn nobody_builds_for_an_outcome_whose_test_they_wrote() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    l.bench.of.lock().unwrap().push(("A", 3));
    assert!(l.look().await.is_empty(), "A works");
    for (rank, id) in (2..).zip(["B", "C", "D", "E"]) {
        l.untested(id, rank, &["A"]).await;
    }
    l.look().await;
    let open = l.writers().await;
    let on: Vec<(&str, &str)> = open.iter().map(|(id, t)| (id.as_str(), t.cluster.as_str())).collect();
    assert_eq!(on, [("B", "study"), ("C", "study"), ("D", "core"), ("E", "core")], "both builders are free");
    for agent in ["builder-01", "builder-02"] {
        l.kit.add_agent(agent).await;
    }
    // One of them had it, and has something else by now.
    let had = async |agent: &str, task: &str| {
        store.start_agent_session(agent, "task", Some(task), "packet").await.unwrap();
    };
    let written = &open[2].1;
    assert!(written.data.not_by.is_empty(), "nobody built anything for it");
    had("builder-01", &written.id).await;
    for (id, task) in &open {
        l.new_test(id, 30).await;
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    let pieces = l.look().await;
    assert_eq!(asked_for(&pieces), ["B", "C", "D", "E"]);
    let not_by = |id: &str| pieces.iter().find(|p| p.outcome() == id).unwrap().task.data.not_by.clone();
    assert_eq!((not_by("D"), not_by("E")), (vec!["builder-01".to_owned()], Vec::new()));

    // Whoever built for it does not mend its test, unless nobody else is there.
    let built = &pieces.iter().find(|p| p.outcome() == "D").unwrap().task.id;
    had("builder-02", built).await;
    let strangers = async |tests: bool| write::strangers(&l.kit.ctx, "D", "core", tests).await.unwrap();
    assert_eq!((strangers(true).await, strangers(false).await), (vec!["builder-01".into()], vec!["builder-02".into()]));
    had("builder-02", &written.id).await;
    assert!(strangers(true).await.is_empty(), "better one who knows the test than nobody");
}

/// All writers have hours of work, and a test turns out to be wrong. Whoever builds for it meanwhile
/// builds for nothing.
#[tokio::test]
async fn a_wrong_test_does_not_wait_for_a_writers_place() {
    let mut l = Loop::new(&["A", "B"]).await;
    l.bench.of.lock().unwrap().push(("A", 3));
    l.look().await;
    for (rank, id) in (2..).zip(["C", "D", "E", "F", "G"]) {
        l.untested(id, rank, &["A"]).await;
    }
    l.look().await;
    l.look().await;
    let ids = |w: Vec<(String, TaskRow)>| w.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids(l.writers().await), ["C", "D", "E", "F"]);
    let run = NewProofRun {
        project: "demo".into(),
        outcome: "B".into(),
        proof: 1,
        recipe: 1,
        commit: l.git.rev("main").unwrap(),
        worker: "w-1".into(),
        task: None,
        result: ProofResult::Broken,
        green: 0,
        detail: "it types a name where an address belongs".into(),
        log: String::new(),
        began: 1,
        ms: 5,
    };
    l.kit.ctx.store.add_proof_run(run).await.unwrap();
    l.look().await;
    assert_eq!(ids(l.writers().await), ["B", "C", "D", "E", "F"]);
}

#[tokio::test]
async fn three_writers_without_a_test_end_it_for_a_while() {
    let mut l = Loop::new(&["A"]).await;
    l.untested("B", 2, &["A"]).await;
    for n in 1..=WRITE_TRIES {
        l.look().await;
        let (id, caller) = l.writer("B").await;
        let task = l.kit.ctx.store.task(&id).await.unwrap().unwrap();
        let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
        assert_eq!(told.matches("there is no way to pay, says").count(), n - 1, "{told}");
        let why = json!({"outcome": "blocked", "reason": format!("there is no way to pay, says {n}")});
        let r = l.finish(&caller, "c1", why).await;
        assert!(r.end && !r.is_error, "{}", r.content);
        assert!(!l.kit.ctx.store.task(&id).await.unwrap().unwrap().state.is_open());
    }
    assert!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().is_empty());
    l.look().await;
    let cards = l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].title, "Nobody could write a test for \"B works\" yet");
    assert_eq!(l.row("B").await.state, OutcomeState::Stuck);
    l.look().await;
    assert!(l.writers().await.is_empty());
    assert_eq!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().len(), 1, "it rests");

    // The owner sets it going on its own page, not on the card: that one goes.
    assert!(l.kit.ctx.store.set_outcome_state("demo", "B", OutcomeState::Active, "").await.unwrap());
    l.look().await;
    assert!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().is_empty());
    assert_eq!(l.writers().await.len(), 1, "and it is tried again");
}
