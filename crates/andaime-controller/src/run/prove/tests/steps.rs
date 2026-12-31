//! What one look at main leads to: work, another look, or a wait.

use super::{Loop, Piece, asked_for};
use crate::run::prove::next::TRIES;
use crate::run::prove::round::memory;
use crate::run::prove::*;
use andaime_store::{NewProofRun, ProofResult, TaskState};

#[tokio::test]
async fn a_red_outcome_gets_one_piece_of_work_and_waits_for_it() {
    let mut l = Loop::new(&["A", "B"]).await;
    let mut asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"], "the first alone");
    let Piece { task, text } = asked.remove(0);
    assert_eq!(
        (task.title.as_str(), task.kind.as_str(), task.cluster.as_str(), task.priority.as_str()),
        ("A step 1: the page opens", "build", "core", "path")
    );
    for part in ["| it says 404", "| listening", "step 1 of the outcome A works on the finished product"] {
        assert!(text.contains(part), "{part}\n---\n{text}");
    }
    let calls = l.bench.calls();
    let of = |end: &str| calls.iter().filter(|c| c.ends_with(end)).count();
    assert_eq!((of(".checkout"), of(".build"), of(".A.1"), of(".B.1")), (1, 1, 1, 1), "one build for all: {calls:?}");

    // Nothing moved, and it is on its way: nothing is tried or handed out again.
    assert!(l.look().await.is_empty() && l.bench.calls().is_empty());
    l.restart();
    assert!(l.look().await.is_empty());

    // It lands and brings the first step: main is tried at once, and the next piece is handed out.
    l.merge(&task.id).await;
    *l.bench.green.lock().unwrap() = 1;
    let asked = l.look().await;
    assert_eq!((asked.len(), asked[0].task.title.as_str()), (1, "A step 2: the account is made"));
    assert!(asked[0].text.contains("1. [works] the page opens"), "{}", asked[0].text);
    assert!(asked[0].text.contains(&format!("- {} (merged)", task.id)), "{}", asked[0].text);
    assert_eq!((l.row("A").await.best, next::tries(&l.row("A").await, &[])), (1, 0));
    assert_eq!(l.kit.script.requests(), 0, "it got further, so nobody doubts its test");
}

#[tokio::test]
async fn what_needs_another_outcome_comes_after_it_and_a_step_back_is_looked_at_twice() {
    let mut l = Loop::new(&["A", "B"]).await;
    let mut events = l.kit.ctx.events.subscribe();
    let mut works = || {
        let mut heard = Vec::new();
        while let Ok(event) = events.try_recv() {
            heard.extend(match event {
                crate::run::RunEvent::Works { outcome } => Some(outcome),
                _ => None,
            });
        }
        heard
    };
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty(), "both work");
    assert_eq!(works(), ["A", "B"], "whoever is still at one of them hears it");
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((shown.works, shown.total, shown.resting), (2, 2, false));
    assert_eq!(
        all_work(&l.kit.ctx, &memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap().main).await.unwrap(),
        Some(Ok(Tally { works: 2, looks: 0, total: 2 }))
    );
    assert_eq!(all_work(&l.kit.ctx, "another commit").await.unwrap(), Some(Err("A, B".into())));

    l.bench.calls();
    l.land("A").await;
    *l.bench.green.lock().unwrap() = 1;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"], "B waits for A");
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".A.2")) && calls.iter().any(|c| c.ends_with(".B.2")), "{calls:?}");
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(shown.list[0].state, Standing::Broke);
    let told = l.kit.ctx.store.recent_events(20).await.unwrap();
    assert!(told.iter().any(|e| e.title == "A does not work any more: step 2 of 3"), "{told:?}");
}

/// Seen live: the same commit was green on one worker and red on the next, and builders looked for a fault
/// that nobody had made.
#[tokio::test]
async fn what_worked_on_this_very_commit_is_asked_of_another_worker_before_it_counts_as_broken() {
    let mut l = Loop::new(&["A"]).await;
    let last = async |l: &Loop| {
        let run = l.kit.ctx.store.last_proof_runs("demo").await.unwrap().remove("A").unwrap().run;
        (run.worker, run.green)
    };
    *l.bench.more.lock().unwrap() = &["w-2"];
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    assert_eq!(last(&l).await, ("w-1".into(), 3));

    *l.bench.ill.lock().unwrap() = "w-1";
    ask_now(&l.kit.ctx).await.unwrap();
    assert!(l.look().await.is_empty(), "nothing broke");
    assert_eq!(last(&l).await, ("w-2".into(), 3));

    // The other one says the same: then it counts.
    *l.bench.green.lock().unwrap() = 1;
    ask_now(&l.kit.ctx).await.unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"]);
    assert_eq!(last(&l).await, ("w-2".into(), 1));

    // On another commit nothing speaks for the product.
    l.land("A").await;
    l.look().await;
    assert_eq!(last(&l).await, ("w-1".into(), 0));
}

/// Seen live: twice within ten minutes an outcome counted as lost on main, for the one tried before it had left
/// a price behind.
#[tokio::test]
async fn what_worked_and_fails_after_others_is_tried_in_another_checkout_before_it_counts_as_lost() {
    let mut l = Loop::new(&["A", "B"]).await;
    *l.bench.more.lock().unwrap() = &["w-2"];
    *l.bench.green.lock().unwrap() = 3;
    l.look().await;
    *l.bench.ill.lock().unwrap() = "w-1";
    l.land("A").await;
    let work = l.look().await;
    let last = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    let found = |id: &str| (last[id].run.worker.as_str(), last[id].run.green);
    assert_eq!((found("A"), found("B")), (("w-1", 0), ("w-2", 3)), "nothing was tried there before A");
    let repair = l.kit.ctx.store.tasks(l.kit.ctx.run_id).await.unwrap();
    let repair = repair.iter().find(|t| t.title == "Repair what works only sometimes: B").unwrap();
    assert!(repair.data.description.contains("- `data/prices.json`"), "{}", repair.data.description);
    assert_eq!(asked_for(&work), ["A"]);
}

/// Seen live: a slow line kept a build from ending in time, 27 outcomes counted as lost, and the next two
/// changes landed untried and broke 7 of them.
#[tokio::test]
async fn a_product_that_started_before_is_asked_of_another_worker_before_nothing_works() {
    let mut l = Loop::new(&["A", "B"]).await;
    let last = async |l: &Loop, id: &str| {
        let run = l.kit.ctx.store.last_proof_runs("demo").await.unwrap().remove(id).unwrap().run;
        (run.worker, run.result)
    };
    let builds = |l: &Loop| l.bench.calls().iter().filter(|c| c.ends_with(".build")).count();
    *l.bench.more.lock().unwrap() = &["w-2"];
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    assert_eq!((last(&l, "A").await, builds(&l)), (("w-1".into(), ProofResult::Green), 1));

    *l.bench.slow.lock().unwrap() = "w-1";
    l.land("A").await;
    assert!(l.look().await.is_empty(), "nothing broke");
    for id in ["A", "B"] {
        assert_eq!(last(&l, id).await, ("w-2".into(), ProofResult::Green), "{id}");
    }
    assert_eq!(builds(&l), 2, "once on each");

    // It starts nowhere: then it counts, and as long as it stays so nobody else is asked.
    *l.bench.unbuilt.lock().unwrap() = true;
    for (asked, worker) in [(2, "w-2"), (1, "w-1")] {
        l.land("A").await;
        l.look().await;
        for id in ["A", "B"] {
            assert_eq!(last(&l, id).await, (worker.into(), ProofResult::NotStarted), "{id}");
        }
        assert_eq!(builds(&l), asked);
    }
}

#[tokio::test]
async fn six_pieces_of_work_without_a_new_step_end_it_for_a_while() {
    let mut l = Loop::new(&["A"]).await;
    assert_eq!(l.look().await.len(), 1);
    for n in 1..=2 * TRIES {
        l.land("A").await;
        let asked = l.look().await;
        let (approach, last) = (if n < TRIES { 1 } else { 2 }, n == 2 * TRIES);
        assert_eq!(asked.len(), usize::from(!last), "after {n} pieces of work");
        assert_eq!(l.row("A").await.approach, approach, "after {n} pieces of work");
        assert_eq!(asked.iter().any(|a| a.text.contains("Take another way")), approach == 2 && !last);
    }
    assert_eq!(l.row("A").await.state, OutcomeState::Stuck);
    let cards = l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].title, "\"A works\" does not work yet after 6 tries");
    assert!(cards[0].details.contains("tries it again by itself in 30 minutes"), "{}", cards[0].details);
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert!(shown.resting, "it rests, and nothing else is left");
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().len(), 1, "said once");
    let told = l.kit.ctx.store.recent_events(50).await.unwrap();
    let rests = |e: &&andaime_store::EventRow| e.title == "Nothing is worked on for now: 0 of 1 outcomes work";
    assert_eq!(told.iter().filter(rests).count(), 1, "said once: {told:?}");

    // Work from elsewhere makes it work after all.
    l.git.land("src/other.rs", "x = 3\n").await;
    *l.bench.green.lock().unwrap() = 3;
    ask_now(&l.kit.ctx).await.unwrap();
    assert!(l.look().await.is_empty());
    assert_eq!(l.row("A").await.state, OutcomeState::Active);
}

#[tokio::test]
async fn a_proof_that_fails_by_itself_asks_for_no_work_on_the_product() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.says.lock().unwrap() = "perhaps";
    assert!(l.look().await.is_empty());
    assert!(l.bench.calls().iter().any(|c| c.ends_with(".A.2")), "it is looked at twice");
    let told = l.kit.ctx.store.recent_events(5).await.unwrap();
    assert!(told.iter().any(|e| e.title == "The test of A failed by itself"), "{told:?}");
}

/// Seen live: three agents mended tests that typed a code of six digits, for the page took only a digit and a six
/// since the last change. What the same test could type before is the product's to take.
#[tokio::test]
async fn a_field_that_refuses_what_it_took_before_is_the_products_fault() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.says.lock().unwrap() = "refused The field 'Code' takes only digits.";
    let last = async |l: &Loop| l.kit.ctx.store.last_proof_runs("demo").await.unwrap().remove("A").unwrap().run;
    assert!(l.look().await.is_empty(), "nobody knows of a time when it took that");
    assert_eq!(last(&l).await.result, ProofResult::Broken);

    *l.bench.green.lock().unwrap() = 3;
    ask_now(&l.kit.ctx).await.unwrap();
    l.look().await;
    assert_eq!(last(&l).await.result, ProofResult::Green);
    l.land("A").await;
    *l.bench.green.lock().unwrap() = 1;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"], "a builder is sent");
    assert!(asked[0].text.contains("takes only digits. The same test typed that before"), "{}", asked[0].text);
    for _ in 0..2 {
        ask_now(&l.kit.ctx).await.unwrap();
        l.look().await;
        let run = last(&l).await;
        assert_eq!((run.result, run.green), (ProofResult::Wrong, 1), "it stays so: {}", run.detail);
    }
}

/// Seen live: a project had its plan and nothing else. All its tests were tried on that again and again, fell
/// over, and 24 agents mended them for 18 hours; one passed, and its goal counted as reached.
#[tokio::test]
async fn nothing_is_tried_while_nothing_is_there() {
    let text = crate::brief::check("# Shop\n\nA shop on the web.\n").unwrap();
    let mut l = Loop::of_brief(crate::brief::Brief { text, ..crate::brief::Brief::default() }).await;
    let recipe = Recipe {
        start: vec![Service { name: "app".into(), start: "run".into(), ready: "true".into() }],
        ..Recipe::default()
    };
    l.kit.ctx.store.put_proof("demo", None, serde_json::to_value(recipe).unwrap(), "owner").await.unwrap();
    l.tested("A", 1, &[]).await;
    l.tested("B", 2, &["A"]).await;
    *l.bench.says.lock().unwrap() = "perhaps";
    let tried = |l: &Loop| l.bench.calls().iter().any(|c| c.ends_with(".A.1"));
    let pieces = l.look().await;
    assert_eq!(asked_for(&pieces), ["A"], "it is built all the same");
    assert!(pieces[0].text.contains("Nothing of the product is on main yet."), "{}", pieces[0].text);
    assert!(!tried(&l) && l.writers().await.is_empty(), "no test is mended");

    l.merge(&pieces[0].task.id).await;
    l.look().await;
    assert!(tried(&l), "now there is something to try");
    l.look().await;
    assert_eq!(l.writers().await.len(), 2, "and what the tests do is their own fault");
}

/// Seen live: one stand-in did not start, all tests that share it failed in the same minute, and each got
/// an agent of its own to mend it.
#[tokio::test]
async fn what_several_tests_share_is_mended_once() {
    let mut l = Loop::new(&["A", "B", "C", "D"]).await;
    let store = l.kit.ctx.store.clone();
    l.look().await;
    let ran = |id: &str, detail: &str| NewProofRun {
        project: "demo".into(),
        outcome: id.into(),
        proof: 1,
        recipe: 1,
        commit: l.git.rev("main").unwrap(),
        worker: "w-1".into(),
        task: None,
        result: ProofResult::Broken,
        green: 0,
        detail: detail.into(),
        log: String::new(),
        began: 1,
        ms: 5,
    };
    let runs = [
        ran("A", "The stand-in `pay` did not start: it ended with 1."),
        ran("B", "The stand-in `pay` did not start: it was not ready after 20 s."),
        ran("C", "The stand-in `mail` did not start: it ended with 1."),
        ran("D", "it types a name where an address belongs"),
    ];
    for run in runs {
        store.add_proof_run(run).await.unwrap();
    }
    l.look().await;
    let on = async |l: &Loop| l.writers().await.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(on(&l).await, ["A", "C", "D"], "one for each cause");
    l.look().await;
    assert_eq!(on(&l).await, ["A", "C", "D"]);

    // It is mended for all of them: B is tried again before anybody looks for a fault in its test.
    let (_, now) = recipe(&l.kit.ctx).await.unwrap().unwrap();
    store.put_proof("demo", None, serde_json::to_value(now).unwrap(), "the test of A").await.unwrap();
    for (_, task) in l.writers().await {
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    l.look().await;
    assert!(!on(&l).await.contains(&"B".to_owned()), "{:?}", on(&l).await);
}

#[tokio::test]
async fn one_that_cannot_be_tried_does_not_keep_the_others_from_it() {
    let mut l = Loop::new(&["A", "B", "C"]).await;
    *l.bench.silent.lock().unwrap() = &[".A.1"];
    l.look().await;
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".B.1")) && calls.iter().any(|c| c.ends_with(".C.1")), "{calls:?}");
    let tried = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    assert!(!tried.contains_key("A") && tried.contains_key("C"), "{tried:?}");

    // Two in a row are the worker's fault: the others are left for another round.
    *l.bench.silent.lock().unwrap() = &[".A.1", ".B.1"];
    l.restart();
    ask_now(&l.kit.ctx).await.unwrap();
    l.look().await;
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".B.1")) && !calls.iter().any(|c| c.ends_with(".C.1")), "{calls:?}");
}

#[tokio::test]
async fn a_round_goes_on_after_a_restart_with_the_same_calls() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.away.lock().unwrap() = true;
    assert!(l.look().await.is_empty());
    let after = memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap();
    assert!(after.round.is_none(), "a worker that went away ends the round: {after:?}");

    // A stop in the middle leaves it where it was.
    *l.bench.away.lock().unwrap() = false;
    *l.bench.stops_in.lock().unwrap() = ".A.1";
    l.restart();
    assert!(l.look().await.is_empty());
    let left = memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap().round.unwrap();
    assert_eq!(left.now.unwrap().0, "A");
    let before = l.bench.calls();
    assert_eq!(before.len(), 2, "{before:?}");

    *l.bench.stops_in.lock().unwrap() = "";
    l.restart();
    assert_eq!(l.look().await.len(), 1);
    let calls = l.bench.calls();
    assert_eq!((calls.len(), &calls[..2]), (3, &before[..]), "the worker's journal answers what ran");
}

/// A build that does not end in time says nothing of any outcome, hands out no product work, and the round
/// tries the same main again after a pause.
#[tokio::test]
async fn a_build_that_does_not_end_in_time_is_no_verdict_and_is_tried_again_after_a_pause() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.timed_out.lock().unwrap() = &[".build"];
    assert!(l.look().await.is_empty(), "no piece of product work is handed out for a build timeout");
    let runs = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    assert!(runs.is_empty(), "a build timeout is no verdict on the outcomes: {runs:?}");
    let calls = l.bench.calls();
    assert_eq!(calls.iter().filter(|c| c.ends_with(".build")).count(), 1, "{calls:?}");
    let stored = memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap();
    assert!(stored.timed_out.is_some(), "{stored:?}");

    // While the pause lasts, the same main is not built again.
    assert!(l.look().await.is_empty());
    assert!(l.bench.calls().is_empty(), "paused after a build that did not end in time");

    // After the pause the same main is tried again, and its outcomes are stored.
    let mut stored = memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap();
    if let Some(timed_out) = stored.timed_out.as_mut() {
        timed_out.at = 0;
    }
    l.kit
        .ctx
        .store
        .set_meta(&format!("prove.{}", l.kit.ctx.run_id), &serde_json::to_string(&stored).unwrap())
        .await
        .unwrap();
    *l.bench.timed_out.lock().unwrap() = &[];
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".build")), "the round tries main again: {calls:?}");
    let last = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    assert_eq!(last["A"].run.result, ProofResult::Green);
}

/// Seen live: every outcome had the old 600 s build timeout stored as `NotStarted`, and builders were handed
/// product work for it that no builder could do.
#[tokio::test]
async fn a_cached_build_timeout_hands_out_no_product_work_and_is_not_tried_again_at_once() {
    let mut l = Loop::new(&["A"]).await;
    let main = l.git.rev("main").unwrap();
    let run = NewProofRun {
        project: "demo".into(),
        outcome: "A".into(),
        proof: 1,
        recipe: 1,
        commit: main,
        worker: "w-1".into(),
        task: None,
        result: ProofResult::NotStarted,
        green: 0,
        detail: "The product could not be built: the build was not done after 600 s.".into(),
        log: String::new(),
        began: 1,
        ms: 5,
    };
    l.kit.ctx.store.add_proof_run(run).await.unwrap();
    assert!(l.look().await.is_empty(), "a build timeout is no reason to build the product");
    assert!(l.bench.calls().is_empty(), "nor to try main again before the pause: {:?}", l.bench.calls());
}
