//! A test that is wrong is mended, and nobody builds for it.

use super::{Loop, asked_for, draft_of_b};
use crate::run::prove::*;
use andaime_store::{NewTask, TaskData, TaskState};
use serde_json::json;

/// Seen live: a test signed up with a name where the form wants an e-mail address. Two builders and
/// three planners looked for a fault that the product did not have.
#[tokio::test]
async fn a_test_that_is_wrong_is_mended_and_not_built_for() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let proof = Proof {
        run: "prove".into(),
        secs: 30,
        files: [("a.py".to_owned(), "type('customer-1')\n".to_owned())].into(),
        ..Proof::default()
    };
    store.put_proof("demo", Some("B"), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 1)]);
    let first = l.look().await.remove(0).task.id;
    assert_eq!(l.kit.script.requests(), 0, "the first piece of work is handed out without a doubt");

    // It landed, and the test says the same. The auditor compares it with the product.
    l.doubts("`test/a.py` types a name into the field for the e-mail address, and the form refuses that");
    l.bench.calls();
    l.merge(&first).await;
    assert!(l.look().await.is_empty(), "nobody builds for it");
    let read = l.kit.script.next_request().await;
    for part in [
        "# Who is wrong: the test or the product?",
        "the test still stops at step 2",
        "    | it says 404",
        "type('customer-1')",
        "`outcome-test/B/`",
        &format!("- {first} (merged)"),
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".lay.0")), "its files lie where it reads them: {calls:?}");
    let told = store.recent_events(20).await.unwrap();
    assert!(told.iter().any(|e| e.title.starts_with("B: its test is wrong at step 2")), "{told:?}");

    assert!(!told.iter().any(|e| e.title.starts_with("Nothing is worked on")), "{told:?}");

    // A writer mends it, and is told why.
    assert!(l.look().await.is_empty());
    let (id, caller) = l.writer("B").await;
    let task = store.task(&id).await.unwrap().unwrap();
    assert_eq!(task.title, "Mend the test of B: B works");
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(
        told.contains("seems to be wrong, not the product") && told.contains("- `test/a.py` types a name"),
        "{told}"
    );
    assert!(told.contains("    | it says 404"), "{told}");
    assert!(write::lay(&l.kit.ctx, &task).await.unwrap().concat().contains("test/a.py"));
    l.restart();
    assert!(l.look().await.is_empty(), "a restart changes nothing about it");
    assert_eq!((l.kit.script.requests(), l.writers().await.len()), (1, 1));

    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let read = l.kit.script.next_request().await;
    assert!(read.contains("- `test/a.py` types a name"), "whoever approves it knows why it was mended: {read}");

    // The mended test counts, and what was tried with the old one does not.
    assert_eq!(proof_version(&l, "B").await, 3);
    assert_eq!(asked_for(&l.look().await), ["B"]);
    assert_eq!(l.kit.script.requests(), 2, "no second look before work was measured with it");
}

/// Seen live: tests that were written before the product had what they use stopped where they signed up,
/// paid or made a server, and builders worked for hours on what other tests did on the same product.
#[tokio::test]
async fn a_test_that_never_worked_is_compared_with_those_that_do_before_anybody_builds() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let file = |name: &str, text: &str| Proof {
        run: "prove".into(),
        secs: 30,
        files: [(name.to_owned(), text.to_owned())].into(),
        ..Proof::default()
    };
    for (id, proof) in [("A", file("a.py", "sign_up_as_it_is()")), ("B", file("b.py", "sign_up_otherwise()"))] {
        store.put_proof("demo", Some(id), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    }
    let writer = NewTask {
        key: "w".into(),
        cluster: "core".into(),
        title: "Write the test of B".into(),
        kind: "research".into(),
        priority: "path".into(),
        deps: Vec::new(),
        data: TaskData { outcome: Some("B".into()), ..TaskData::default() },
    };
    let writer = store.add_tasks(l.kit.ctx.run_id, vec![writer]).await.unwrap().unwrap().remove(0);
    store.set_task_state(&writer, TaskState::Merged, None).await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 0)]);

    assert_eq!(asked_for(&l.look().await), ["B"], "the auditor finds the test right");
    let read = l.kit.script.next_request().await;
    for part in [
        "The test stops at step 1, and nobody has worked on it yet.",
        "In `given/<outcome>/` lie the tests of A. They work on this very product today.",
        "sign_up_otherwise()",
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    let works = write::tests_that_work(&l.kit.ctx, "B").await.unwrap();
    assert_eq!(works.iter().map(|(row, _)| row.id.as_str()).collect::<Vec<_>>(), ["A"]);
    l.restart();
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.script.requests(), 1, "once for each test");
}

/// Seen live: a writer named the line that was wrong and gave its task back, for it had been told that it may not write
/// there. The test counted from then on, and a builder opened a customer's admin pages to everybody to please it.
#[tokio::test]
async fn a_mend_that_is_given_back_is_looked_at_before_anybody_builds() {
    for wrong in [true, false] {
        let mut l = Loop::new(&["A"]).await;
        let piece = l.look().await.remove(0).task.id;
        l.doubts("it asks for 200 where nobody is signed in");
        l.merge(&piece).await;
        assert!(l.look().await.is_empty() && l.look().await.is_empty());
        l.kit.script.next_request().await;

        let (first, writer) = l.writer("A").await;
        if wrong {
            l.doubts("line 7 has to follow the way to the form");
        } else {
            l.auditor_says(json!({"decision": "approve", "reasons": []}));
        }
        let back = json!({"outcome": "blocked", "reason": "Line 7 is wrong, and I may not write there"});
        assert!(l.finish(&writer, "c1", back).await.end);
        let mut built = Vec::new();
        for _ in 0..4 {
            built.extend(l.look().await);
        }
        let read = l.kit.script.next_request().await;
        for part in [&format!("What the writer of {first} says"), "Line 7 is wrong", "it asks for 200 where nobody"] {
            assert!(read.contains(part), "{part} is missing in {read}");
        }
        assert_eq!(l.kit.script.requests(), 2, "it is asked about once");
        if !wrong {
            assert_eq!(asked_for(&built), ["A"], "the test is right, so the product is worked on");
            assert!(l.writers().await.is_empty());
            continue;
        }
        assert!(built.is_empty(), "nobody builds for a wrong test: {:?}", asked_for(&built));
        let (_, next) = l.writers().await.remove(0);
        assert_ne!(next.id, first);
        let told = write::tell_writer(&l.kit.ctx, &next).await.unwrap().unwrap();
        assert!(told.contains("- line 7 has to follow the way to the form"), "{told}");
    }
}

async fn proof_version(l: &Loop, id: &str) -> u32 {
    proof(&l.kit.ctx, id).await.unwrap().unwrap().0
}

/// The writer who was to mend the test says that it is right. Then the product is worked on again,
/// and it is not asked for ever. Seen live: two tests were wrong a third time at the same step, and
/// 27 pieces of work went into a product that did what it should. So nothing is given up without a
/// look at the test, and neither is it begun again when the owner says so.
#[tokio::test]
async fn a_test_is_doubted_twice_at_one_step_and_before_an_approach_is_given_up() {
    let mut l = Loop::new(&["A"]).await;
    let mut asked = l.look().await;
    for n in 1..=2 {
        l.doubts("it types a name");
        l.merge(&asked.remove(0).task.id).await;
        assert!(l.look().await.is_empty() && l.look().await.is_empty());
        let (_, caller) = l.writer("A").await;
        let why = json!({"outcome": "blocked", "reason": "the test is right: the field takes names"});
        assert!(l.finish(&caller, &format!("c{n}"), why).await.end);
        asked = l.look().await;
        assert_eq!((asked_for(&asked), l.writers().await.len()), (vec!["A"], 0));
        assert_eq!(l.kit.script.requests(), n, "it is not doubted again before work ended");
    }
    l.doubts("it types a name");
    l.merge(&asked.remove(0).task.id).await;
    assert!(l.look().await.is_empty() && l.look().await.is_empty());
    assert_eq!((l.kit.script.requests(), l.row("A").await.approach), (3, 1), "asked before another approach");
    let (_, caller) = l.writer("A").await;
    let why = json!({"outcome": "blocked", "reason": "the test is right: the field takes names"});
    assert!(l.finish(&caller, "c3", why).await.end);
    asked = l.look().await;
    assert_eq!((asked_for(&asked), l.kit.script.requests()), (vec!["A"], 3));
    assert_eq!(l.row("A").await.approach, 2);

    let store = l.kit.ctx.store.clone();
    let last = asked.remove(0).task.id;
    store.set_task_state(&last, TaskState::Replaced, None).await.unwrap();
    store.set_outcome_state("demo", "A", OutcomeState::Stuck, "").await.unwrap();
    store.set_outcome_state("demo", "A", OutcomeState::Active, "").await.unwrap();
    l.doubts("it types a name");
    assert!(l.look().await.is_empty() && l.look().await.is_empty(), "nobody builds before the test is looked at");
    assert_eq!(l.kit.script.requests(), 4);
}

/// Nobody waits for a planner or the overseer: what a builder hands back is followed by the next
/// piece of work, which goes on from it.
#[tokio::test]
async fn a_piece_that_is_handed_back_is_followed_by_the_next() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/door.rs", "open()\n")]).await;
    let mut events = l.kit.ctx.events.subscribe();
    let r = l.finish(&caller, "c1", json!({"outcome": "blocked", "reason": "the page needs a server first"})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, crate::run::RunEvent::Escalation { .. }), "the overseer is not asked: {event:?}");
    }
    assert!(l.look().await.is_empty(), "it is given up first");
    assert!(!l.kit.ctx.store.task(&id).await.unwrap().unwrap().state.is_open());

    let next = l.look().await.remove(0);
    assert_eq!(next.task.title, "A step 1: the page opens (try 2)");
    for part in [
        "because: \"the page needs a server first\"".to_owned(),
        format!("What {id} wrote is pushed and not on main, 1 file(s) of it."),
        format!("`git diff origin/main...origin/task/{id}`"),
    ] {
        assert!(next.text.contains(&part), "{part}\n---\n{}", next.text);
    }
}
