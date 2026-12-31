//! What worked and broke: who waits for its repair, who does not, and what the one who repairs it reads.

use super::*;
use crate::run::prove::loop_tests::{Loop, asked_for};
use crate::run::prove::tool::ProveTool;
use crate::run::{ControllerTool, host::WorkerLink};
use andaime_store::{NewProofRun, OutcomeData, OutcomeState, OutcomeStep, ProofResult};
use serde_json::json;
use std::sync::Arc;

impl Loop {
    /// Says how many steps of each outcome work from now on.
    fn stands(&self, of: &[(&'static str, u32)]) {
        self.bench.of.lock().unwrap().extend(of);
    }

    /// Main moves by work that no outcome asked for.
    async fn moves(&mut self) {
        self.git.land("src/other.rs", &format!("x = {}\n", now())).await;
        crate::run::prove::ask_now(&self.kit.ctx).await.unwrap();
    }
}

fn now() -> i64 {
    andaime_store::now_ms()
}

/// Seen live: the sign-in lost one step, and two outcomes that stand on it got no work for twelve hours.
#[tokio::test]
async fn a_step_back_in_what_an_outcome_needs_does_not_stop_the_work_on_it() {
    let mut l = Loop::new(&[]).await;
    l.tested("B", 1, &["A"]).await;
    l.tested("A", 2, &[]).await;
    let store = l.kit.ctx.store.clone();
    // All of A worked, and one step of B. A does not work now, and the test of B stops there.
    store.outcome_reached("demo", "A", 3).await.unwrap();
    store.outcome_reached("demo", "B", 1).await.unwrap();
    l.stands(&[("A", 1), ("B", 0)]);
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A", "B"], "the repair comes first, whatever its rank");
    let (repair, own) = (&asked[0], &asked[1]);
    assert_eq!(own.task.title, "B step 2: the account is made", "it goes on where it was");
    for part in [
        "### Broken on main right now: A\n",
        "This outcome stands on A (\"A works\", which stops at step 2)",
        "part of this task, except the repair of A,",
    ] {
        assert!(own.text.contains(part), "{part}\n---\n{}", own.text);
    }
    assert!(!repair.text.contains("Broken on main right now"), "{}", repair.text);

    // The test cannot say what its builder made, and the builder is told so.
    let caller = l.build(&own.task.id, &[("src/b.rs", "x = 2\n")]).await;
    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let said = tool.call(&l.kit.ctx, &caller, "c1", &json!({})).await.content;
    assert!(said.contains("do not repair A too. Show with tests of your own that step 2 works"), "{said}");
    let handed_in = l.finish(&caller, "c2", json!({})).await;
    assert!(!handed_in.is_error, "it is not held against the work: {}", handed_in.content);

    // It lands, and nobody can see yet what came of it: no more work before the repair.
    l.merge(&own.task.id).await;
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.script.requests(), 0, "nor does anybody doubt its test");
    l.stands(&[("A", 3), ("B", 1)]);
    l.merge(&repair.task.id).await;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["B"]);
    assert!(!asked[0].text.contains("Broken on main"), "{}", asked[0].text);
}

/// Seen live: what a goal stands on broke, and its test went on to name a fault of its own for six hours. One piece
/// of work had landed since, so nobody looked at it.
#[tokio::test]
async fn a_test_that_gets_as_far_as_ever_is_asked_though_what_it_stands_on_broke() {
    let mut l = Loop::new(&[]).await;
    l.tested("B", 1, &["A"]).await;
    l.tested("A", 2, &[]).await;
    let store = l.kit.ctx.store.clone();
    store.outcome_reached("demo", "A", 3).await.unwrap();
    store.outcome_reached("demo", "B", 1).await.unwrap();
    l.stands(&[("A", 1), ("B", 1)]);
    let mut asked = l.look().await;
    for _ in 0..2 {
        let own = asked.iter().find(|p| p.outcome() == "B").expect("its test says what is wrong");
        assert!(own.task.title.starts_with("B step 2: the account is made"), "{}", own.task.title);
        l.merge(&own.task.id).await;
        asked = l.look().await;
    }
    assert!(!asked_for(&asked).contains(&"B"), "the cause may be what broke: {asked:?}");

    // It was the test of A that was wrong. That says nothing of the product, so B waits for nobody.
    let (proof, _) = store.proof("demo", Some("A")).await.unwrap().unwrap();
    let wrong = json!({"proof": proof, "wrong": ["its stand-in answers one at a time"]});
    store.set_meta(&format!("doubt.{}.A", l.kit.ctx.run_id), &wrong.to_string()).await.unwrap();
    let asked = l.look().await;
    let own = asked.iter().find(|p| p.outcome() == "B").expect("its own test says what is wrong");
    assert!(!own.text.contains("Broken on main right now"), "{}", own.text);
}

/// Seen live: a goal needed all of another one, of which half had worked once, and that lost a step. It counted as
/// broken, and nobody was sent to the first goal for a day, though its own test said what was wrong.
#[tokio::test]
async fn what_never_worked_is_not_what_broke_a_goal() {
    let row = |best| {
        let step = |says: &str| OutcomeStep { says: says.into(), ..OutcomeStep::default() };
        let steps = vec![step("one"), step("two"), step("three")];
        let data = OutcomeData { steps, needs: vec!["A".into()], ..OutcomeData::default() };
        let (project, id, state) = ("p".into(), "B".into(), OutcomeState::Active);
        OutcomeRow {
            project,
            id,
            rank: 1,
            state,
            why: String::new(),
            data,
            best,
            approach: 1,
            mark_at: 0,
            updated_at: 0,
        }
    };
    let fallen = |best| [Fallen { id: "A".into(), says: "A works".into(), green: 1, best, steps: 3 }];
    // All of A worked once: how far B is cannot be seen now, and it goes on where it was.
    assert_eq!((next_step(&row(2), 1, &fallen(3)), in_the_way(&row(2), 2, &fallen(3)).len()), (3, 1));
    // It never did: what the test of B says is about B.
    assert_eq!((next_step(&row(2), 1, &fallen(2)), in_the_way(&row(2), 2, &fallen(2)).len()), (2, 0));
}

#[tokio::test]
async fn whoever_repairs_what_broke_reads_what_landed_since_it_worked() {
    let mut l = Loop::new(&[]).await;
    l.tested("X", 1, &[]).await;
    l.tested("A", 2, &[]).await;
    l.tested("B", 3, &["A"]).await;
    l.stands(&[("X", 0), ("A", 3), ("B", 3)]);
    let first = l.look().await.remove(0).task;
    assert_eq!(first.data.outcome.as_deref(), Some("X"));
    let good = l.git.rev("main").unwrap();

    // Work for X lands, and then a lot of other work.
    let branch = format!("task/{}", first.id);
    l.git.commit_all_on(&good, &branch, &[("src/door.rs", "shut()\n"), ("src/key.rs", "none()\n")]);
    let [_, _, merged] = l.git.merge(&branch, "main", "gate/landing").unwrap();
    l.git.move_main(&merged).await;
    l.kit.ctx.store.set_task_state(&first.id, TaskState::Merged, None).await.unwrap();
    // Seen live: on a slow worker nothing was built in between, and the builder looked at what landed before that.
    let slow = NewProofRun {
        project: "demo".into(),
        outcome: "A".into(),
        proof: 1,
        recipe: 1,
        commit: "0".repeat(40),
        worker: "w-9".into(),
        task: None,
        result: ProofResult::NotStarted,
        green: 0,
        detail: "The product could not be built.".into(),
        log: String::new(),
        began: now(),
        ms: 1,
    };
    l.kit.ctx.store.add_proof_run(slow).await.unwrap();
    l.stands(&[("A", 1), ("B", 1)]);
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A", "X"], "others stand on A, and what broke with it waits for the repair");
    let text = &asked[0].text;
    let files = "2 file(s): \"src/door.rs, src/key.rs\"";
    for part in [
        format!("All of it worked on main at {}, and at {} it did not any more.", short(&good), short(&merged)),
        format!("- {} {} \"X step 1: the page opens\", {files}\n", short(&merged), first.id),
        "### What broke with it".to_owned(),
        "- B: \"B works\"\n".to_owned(),
    ] {
        assert!(text.contains(&part), "{part}\n---\n{text}");
    }
    assert!(!asked[1].text.contains("It worked before"), "{}", asked[1].text);
}

/// Seen live: a panel was to start nothing on a machine it cannot reach, and a goal's test had such a machine.
#[tokio::test]
async fn whoever_repairs_what_was_broken_on_purpose_reads_why() {
    let mut l = Loop::new(&[]).await;
    l.tested("X", 1, &[]).await;
    l.stands(&[("X", 0)]);
    let mut task = l.look().await.remove(0).task;
    assert_eq!(on_purpose(&task, "A"), None);
    let done = "The door shuts at night. The test of A has to change: it comes in at midnight.";
    task.data.result = Some(serde_json::json!({ "outcome": "completed", "done": done }));
    let said = on_purpose(&task, "A").unwrap();
    let id = &task.id;
    for part in [
        format!("**{id} did that on purpose.**"),
        "the test of A has to change".into(),
        "    | it comes in at midnight.\n".into(),
        format!("what {id} was for, and this outcome"),
    ] {
        assert!(said.contains(&part), "{part}\n---\n{said}");
    }
    assert_eq!(on_purpose(&task, "B"), None, "that one is another outcome");
}

#[tokio::test]
async fn only_the_newest_of_what_landed_is_named() {
    let l = Loop::new(&[]).await;
    let from = l.git.rev("main").unwrap();
    l.git.git(&["checkout", "--quiet", "--detach", "main"]);
    for n in 1..=LANDED + 2 {
        l.git.git(&["commit", "--quiet", "--allow-empty", "-m", &format!("change {n}")]);
    }
    let to = l.git.git(&["rev-parse", "HEAD"]);
    l.git.push(&to, "gate/landing");
    let said = landed(&l.kit.ctx, "A", (&from, &to)).await.unwrap();
    assert!(said.contains("\"change 17\", 0 file(s)") && said.contains("- and 2 older ones\n"), "{said}");
    assert!(!said.contains("\"change 2\""), "{said}");
    assert!(landed(&l.kit.ctx, "A", ("--all", &to)).await.unwrap().contains("could not be read"));
}

#[tokio::test]
async fn what_stops_in_the_same_words_gets_one_repair() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in (1..).zip(["A", "B", "C"]) {
        l.tested(id, rank, &[]).await;
    }
    l.stands(&[("A", 3), ("B", 3), ("C", 3)]);
    assert!(l.look().await.is_empty(), "all work");
    l.stands(&[("A", 2), ("B", 1), ("C", 1)]);
    l.bench.says_of.lock().unwrap().push(("C", "wrong the price is missing"));
    l.moves().await;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A", "C"]);
    assert!(asked[0].text.contains("- B: \"B works\"") && !asked[0].text.contains("- C: "), "{}", asked[0].text);
    assert!(!asked[1].text.contains("What broke with it"), "{}", asked[1].text);

    // The repair helped only one of them.
    l.stands(&[("A", 3)]);
    l.merge(&asked[0].task.id).await;
    assert_eq!(asked_for(&l.look().await), ["B"]);
}

#[test]
fn nobody_waits_for_the_repair_of_another_for_ever() {
    let broke = |at: i64| {
        let run = NewProofRun {
            project: "p".into(),
            outcome: "A".into(),
            proof: 1,
            recipe: 1,
            commit: "c".into(),
            worker: "w".into(),
            task: None,
            result: ProofResult::Wrong,
            green: 0,
            detail: String::new(),
            log: String::new(),
            began: at,
            ms: 1,
        };
        Broke { good: None, first: ProofRunRow { id: 1, at, run } }
    };
    let own = broke(TOGETHER_MS);
    for (goes_on, most) in [(false, WAITS_MS), (true, WAITS_ON_MS)] {
        assert!(own.waits_for(&broke(0), goes_on, TOGETHER_MS + most - 1));
        assert!(!own.waits_for(&broke(0), goes_on, TOGETHER_MS + most), "it had its time");
        assert!(!own.waits_for(&broke(-1), goes_on, TOGETHER_MS), "they did not break together");
    }
}

/// Seen live: five goals broke of one cause. The repair of the first stood in the gate's line for three
/// hours, and after two the other four got repairs of their own.
#[tokio::test]
async fn the_repair_of_what_broke_goes_first_and_the_others_wait_as_long_as_it_goes_on() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in (1..).zip(["N", "A", "B", "C"]) {
        l.tested(id, rank, &[]).await;
    }
    l.stands(&[("N", 1), ("A", 3), ("B", 3), ("C", 3)]);
    assert_eq!(asked_for(&l.look().await), ["N"], "all others work");
    l.stands(&[("A", 1), ("B", 1), ("C", 1)]);
    l.moves().await;
    let repair = l.look().await.remove(0).task;
    assert_eq!((repair.data.outcome.as_deref(), repair.data.mends), (Some("A"), 3), "all three wait for it");
    let ctx = l.kit.ctx.clone();
    let open = async || {
        let mut open = ctx.store.open_tasks(ctx.run_id).await.unwrap();
        open.sort_by_key(|t| std::cmp::Reverse(crate::run::first::urgency(t)));
        open.into_iter().map(|t| (t.data.outcome.unwrap(), t.data.mends)).collect::<Vec<_>>()
    };
    let as_it_was = [("A".to_owned(), 3), ("N".to_owned(), 0)];
    assert_eq!(open().await, as_it_was);

    // Main moves on while it is in the gate, and nobody begins the same repair once more.
    ctx.store.set_task_state(&repair.id, TaskState::Gate, None).await.unwrap();
    l.moves().await;
    assert!(l.look().await.is_empty());
    assert_eq!(open().await, as_it_was);

    // It helped all but one, which is as urgent now as one is.
    l.stands(&[("A", 3), ("B", 3)]);
    l.merge(&repair.id).await;
    assert_eq!(asked_for(&l.look().await), ["C"]);
    assert_eq!(open().await, [("C".to_owned(), 1), ("N".to_owned(), 0)]);
}

/// One landing leaves a product that answers nobody. Each test says so in its own words, and what the product
/// said stands in all of them: one repair is enough. What broke in another way gets its own.
#[tokio::test]
async fn what_broke_at_once_and_hears_the_same_from_the_product_gets_one_repair() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in (1..).zip(["A", "B", "C"]) {
        l.tested(id, rank, &[]).await;
    }
    l.stands(&[("A", 3), ("B", 3), ("C", 3)]);
    assert!(l.look().await.is_empty(), "all of them work");
    l.bench.says_of.lock().unwrap().extend([
        ("A", "wrong It printed no report. It said: 'Could not check: the site did not respond.'"),
        ("B", "wrong Only one page was visited. Output: 'Could not check: the site did not respond.'"),
        ("C", "wrong The button is too small for a finger."),
    ]);
    l.stands(&[("A", 1), ("B", 1), ("C", 1)]);
    l.moves().await;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A", "C"]);
    assert!(asked[0].text.contains("- B: ") && !asked[0].text.contains("- C: "), "{}", asked[0].text);
}

#[tokio::test]
async fn work_on_what_broke_meanwhile_gets_urgent_and_what_is_repaired_is_not_any_more() {
    let mut l = Loop::new(&[]).await;
    l.tested("A", 1, &[]).await;
    l.stands(&[("A", 3)]);
    assert!(l.look().await.is_empty());
    let id = l.add("A").await;
    let mends = async |l: &Loop| l.kit.ctx.store.task(&id).await.unwrap().unwrap().data.mends;
    for (steps, urgent) in [(3, 0), (1, 1), (3, 0)] {
        l.stands(&[("A", steps)]);
        l.moves().await;
        assert!(l.look().await.is_empty(), "it is worked on");
        assert_eq!(mends(&l).await, urgent, "{steps} steps work");
    }
}
