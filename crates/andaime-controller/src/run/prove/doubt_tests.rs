//! A builder who says that the test is wrong, and a test that mending does not help.

use super::record::DAY_MS;
use super::*;
use crate::brief;
use crate::run::host::WorkerLink;
use crate::run::overseer::digest;
use crate::run::plan::RetireTask;
use crate::run::prove::loop_tests::{Loop, Piece, asked_for};
use crate::run::prove::round;
use crate::run::prove::tool::{ProveTool, tell_builder};
use crate::run::prove::write::tell_writer;
use crate::run::{Caller, ControllerTool, LiveSessions, ModelRole, RunEvent};
use andaime_agent::Role;
use andaime_store::{FailureInfo, NewTask, TaskData, TaskState};
use serde_json::json;
use std::collections::{HashSet, VecDeque};

impl Loop {
    async fn doubt(&self, id: &str) -> Doubt {
        Doubt::of(&self.kit.ctx, id).await.unwrap()
    }

    /// The builder of `task` tries its work once and hands it back for `reason`. Nobody can answer it.
    async fn hands_back(&self, task: &str, reason: &str) {
        let caller = self.build(task, &[("src/door.rs", &format!("open({task})\n"))]).await;
        let tool = ProveTool::new(Arc::clone(&self.bench) as Arc<dyn WorkerLink>);
        assert!(!tool.call(&self.kit.ctx, &caller, &format!("p.{task}"), &json!({})).await.is_error);
        let back = json!({"outcome": "blocked", "reason": reason});
        self.kit.models.over_budget(ModelRole::Audit, 1);
        assert!(self.finish(&caller, &format!("f.{task}"), back).await.end);
        self.kit.models.over_budget(ModelRole::Audit, 0);
        self.kit.ctx.emit(RunEvent::Run);
    }

    /// The auditors of the merge gate send the work on `task` back for `reason`.
    async fn auditors_send_back(&self, task: &str, reason: &str) {
        let (store, run) = (&self.kit.ctx.store, self.kit.ctx.run_id);
        store.set_task_state(task, TaskState::Gate, None).await.unwrap();
        let entry = store.gate_enter(run, task).await.unwrap();
        let no = store.gate_attempt_next_no(entry).await.unwrap();
        let (dir, branch) = (format!("d-{task}-{entry}-{no}"), format!("b-{task}-{entry}-{no}"));
        let carry = andaime_store::AttemptCarry::default();
        let claimed = store.claim_gate_attempt(entry, no, 0, "w-1", &dir, &branch, "fp", "", carry);
        let attempt = claimed.await.unwrap().unwrap().id;
        let (end, data) = (andaime_store::AttemptEnd::SentBack, store.task(task).await.unwrap().unwrap().data);
        assert!(store.gate_attempt_unmerged(attempt, entry, task, end, None, "audit", reason, &data).await.unwrap());
    }
}

/// Seen live: a builder named the line where the test was wrong. The test had been doubted twice at that
/// step, so nobody looked, and nine more builders were sent after a fault that the product did not have.
#[tokio::test]
async fn a_builder_who_says_that_the_test_is_wrong_is_heard_before_the_next_is_sent() {
    let mut l = Loop::new(&["A"]).await;
    let first = l.look().await.remove(0).task.id;
    let used = Doubt { proof: 1, at: now_ms(), times: TIMES, ..Doubt::default() };
    used.keep(&l.kit.ctx, "A").await.unwrap();

    let why = "The test is wrong: it looks for a list named `plans`. /api answers {\"items\": []}, as the step says";
    l.hands_back(&first, why).await;
    l.doubts("it looks for `plans`");
    for _ in 0..3 {
        assert!(l.look().await.is_empty(), "nobody builds");
    }
    let read = l.kit.script.next_request().await;
    let seen = l.kit.script.seen();
    let asked = seen.last().expect("the doubt judge asked its model");
    assert_eq!(asked.system, andaime_agent::system_prompt(andaime_agent::Role::Doubt, None));
    assert!(asked.system.contains("# Role: judge of a wrong test"));
    assert!(!asked.system.contains("You review one task's change before it merges"));
    for part in [
        &format!("## What the builder of {first} says"),
        "    | The test is wrong: it looks for a list named `plans`. /api answers {\\\"items\\\": []}",
        "The last try on its own work: Step 1 was carried out",
    ] {
        assert!(read.contains(part) || read.contains(&part.replace("\\\"", "\"")), "{part}\n---\n{read}");
    }
    let doubt = l.doubt("A").await;
    assert_eq!((doubt.times, doubt.heard.len()), (TIMES, 1), "what a builder says is not counted");

    // The writer leaves the test as it is. The next builder says the same of the same product and test.
    let (_, caller) = l.writer("A").await;
    let right = json!({"outcome": "blocked", "reason": "the test is right: the names say `plans`"});
    assert!(l.finish(&caller, "w1", right).await.end);
    let second = l.look().await.remove(0).task.id;
    l.hands_back(&second, why).await;
    l.look().await;
    assert_eq!(asked_for(&l.look().await), ["A"], "it was heard");
    assert_eq!(l.kit.script.requests(), 1);
}

/// Seen live: an auditor listed three faults of the product and answered that the test is wrong. A right test was handed
/// on to be mended, and nobody built what was missing.
#[tokio::test]
async fn an_auditor_who_calls_the_test_wrong_and_means_the_product_is_asked_which() {
    let mut l = Loop::new(&["A"]).await;
    let first = l.look().await.remove(0).task.id;
    l.hands_back(&first, "The test is wrong: the game runs").await;
    let faults = json!(["src/door.rs starts a script of its own instead of the game"]);
    l.auditor_says(json!({"decision": "send_back", "reasons": faults}));
    l.auditor_says(json!({"decision": "approve", "remarks": faults}));
    for _ in 0..3 {
        l.look().await;
    }
    assert_eq!(l.kit.script.requests(), 2);
    assert!(l.doubt("A").await.wrong.is_empty());
    assert!(l.writers().await.is_empty(), "nobody mends a right test");
}

/// Seen live: a look found that no step asks for the certificate on a page. The owner said that the page shows it, and
/// the test was mended all the same.
#[tokio::test]
async fn the_owners_word_goes_before_what_a_look_found_without_it() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    let first = l.look().await.remove(0).task.id;
    l.hands_back(&first, "The test is wrong: no step says that the page names a plan").await;
    l.doubts("no step says that the page names a plan");
    for _ in 0..3 {
        assert!(l.look().await.is_empty(), "nobody builds");
    }
    let (mend, _) = l.writer("A").await;

    store.set_outcome_state("demo", "A", andaime_store::OutcomeState::Stuck, "its test is wrong").await.unwrap();
    assert!(store.answer_outcome("demo", "A", "The page names the plan.").await.unwrap());
    owner_decided(&l.kit.ctx, "A").await.unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"], "the product is worked on");
    assert!(l.writers().await.is_empty(), "the mend ends");
    assert_eq!(store.task(&mend).await.unwrap().unwrap().state, TaskState::Replaced);
}

/// Seen live: a goal waited for another one, and its test looked for two pages with one title on a site that had none.
/// Four builders in advance said so, nobody heard them, and a day later nobody had been at that goal again.
#[tokio::test]
async fn who_builds_before_what_a_goal_needs_is_heard_about_its_test() {
    let mut l = Loop::new(&[]).await;
    let ctx = l.kit.ctx.clone();
    let stands = brief::Brief { text: "What to build.".into(), stands: true, ..brief::Brief::default() };
    brief::keep(&ctx.store, "demo", stands).await.unwrap();
    l.tested("A", 1, &[]).await;
    l.tested("B", 2, &["A"]).await;
    l.bench.of.lock().unwrap().extend([("A", 0), ("B", 1)]);
    let of_b = |asked: &[Piece]| asked.iter().find(|p| p.outcome() == "B").map(|p| p.task.clone());
    for _ in 0..2 {
        let mut piece = of_b(&l.look().await);
        for _ in 0..2 {
            if piece.is_none() {
                piece = of_b(&l.look().await);
            }
        }
        let piece = piece.expect("B is built in advance");
        assert_eq!((piece.data.in_advance, piece.data.step), (true, Some(2)));
        l.hands_back(&piece.id, "The test is wrong: no two pages of its site have the same title").await;
    }
    l.doubts("its site has no two pages with the same title");
    for _ in 0..4 {
        // While its test is mended the step after that is built in advance.
        let piece = of_b(&l.look().await);
        assert!(piece.is_none_or(|t| t.data.step == Some(3)), "nobody builds that step");
    }
    let read = l.kit.script.next_request().await;
    assert!(read.contains("no two pages of its site have the same title"), "{read}");
    assert_eq!(l.doubt("B").await.wrong, ["its site has no two pages with the same title (test/a.py)"]);
    assert_eq!(l.writers().await.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["B"], "its test is mended");
}

/// Seen live in three projects: the recipe started the product in a folder where nothing can be written, from a
/// file that was not there, or waited for one that nobody makes. Builder after builder said so for four hours,
/// and nobody looked: no test had said anything yet.
#[tokio::test]
async fn a_recipe_by_which_nothing_starts_is_mended_once_a_builder_says_so() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    *l.bench.unbuilt.lock().unwrap() = true;
    let first = l.look().await.remove(0).task.id;
    l.hands_back(&first, "I do not know how to go on").await;
    assert!(l.look().await.is_empty(), "the first is taken back");
    let second = l.look().await.remove(0).task.id;
    assert_eq!(l.kit.script.requests(), 0, "a product that does not start is no reason to doubt its test");

    let why = "The start command writes to /usr/bin, which is read-only, so `prove` can never start it";
    l.hands_back(&second, why).await;
    l.doubts("`start` runs what nobody can install: it is to be `exec sh ./start.sh`");
    for _ in 0..3 {
        assert!(l.look().await.is_empty(), "nobody builds");
    }
    let read = l.kit.script.next_request().await;
    for part in
        ["which is read-only, so `prove` can never", "**The product did not start.**", "no builder can change them"]
    {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    assert!(l.doubt("A").await.starts);
    let told = store.recent_events(5).await.unwrap();
    assert!(told.iter().any(|e| e.title.contains("cannot start the way the recipe says")), "{told:?}");
    let (_, task) = l.writers().await.remove(0);
    let brief = tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    for part in
        ["how the recipe builds and starts the product seems to be wrong", "exec sh ./start.sh", "`recipe.json`"]
    {
        assert!(brief.contains(part), "{part}\n---\n{brief}");
    }

    // Once it starts, its test is not doubted any more, whoever mended the recipe.
    let (_, mut now) = crate::run::prove::recipe(&l.kit.ctx).await.unwrap().unwrap();
    now.start_secs += 1;
    store.put_proof("demo", None, serde_json::to_value(now).unwrap(), "the test of B").await.unwrap();
    store.set_task_state(&task.id, TaskState::Replaced, None).await.unwrap();
    *l.bench.unbuilt.lock().unwrap() = false;
    assert!(l.look().await.is_empty(), "it is tried first");
    assert_eq!(asked_for(&l.look().await), ["A"], "it is built");
    let doubt = l.doubt("A").await;
    assert!(doubt.wrong.is_empty() && !doubt.starts, "{doubt:?}");
}

#[tokio::test]
async fn only_a_builder_who_hands_its_work_back_and_speaks_of_the_test_blames_it() {
    let l = Loop::new(&["A"]).await;
    let id = l.add("A").await;
    let mut task = l.kit.ctx.store.task(&id).await.unwrap().unwrap();
    let mut blames = |cause: &str, reason: &str| {
        task.data.last_failure = Some(FailureInfo::now(cause, reason, now_ms(), None, None));
        blames_test(&task).is_some()
    };
    assert!(blames("blocked", "The test is wrong: it wants 200 and gets 201"));
    assert!(blames("blocked", "`prove` types a name where an address belongs"));
    assert!(!blames("blocked", "The page needs a server first, and the latest tests pass"));
    assert!(!blames("audit", "The test is wrong"), "it was not its builder who said so");
}

#[test]
fn a_builder_is_heard_once_for_a_product_and_a_test_and_not_all_day() {
    let now = 10 * DAY_MS;
    let heard = |list: &[(&str, u32, i64)]| Doubt {
        heard: list.iter().map(|(commit, proof, at)| ((*commit).to_owned(), *proof, *at)).collect(),
        ..Doubt::default()
    };
    assert!(heard(&[]).hears("c", 1, now));
    assert!(!heard(&[("c", 1, 0)]).hears("c", 1, now));
    assert!(heard(&[("c", 1, now)]).hears("c", 2, now) && heard(&[("c", 1, now)]).hears("d", 1, now));
    assert!(!heard(&[("c", 1, now), ("c", 2, now), ("c", 3, now)]).hears("c", 4, now));
    assert!(heard(&[("c", 1, now - DAY_MS), ("c", 2, now), ("c", 3, now)]).hears("c", 4, now));
}

#[tokio::test]
async fn a_step_whose_test_was_mended_twice_is_written_anew() {
    let mut l = Loop::new(&["A"]).await;
    let mut piece = l.look().await.remove(0).task.id;
    for n in 1..=3 {
        l.doubts("it types a name");
        l.merge(&piece).await;
        assert!(l.look().await.is_empty() && l.look().await.is_empty());
        let task = l.writers().await.remove(0).1;
        let told = tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
        assert_eq!(task.title.starts_with("Mend the test of A: "), n < 3, "{}", task.title);
        assert_eq!(told.contains("Do not mend step 1 once more"), n == 3, "{told}");
        if n == 3 {
            assert_eq!(task.title, "Write step 1 anew in the test of A: A works");
            assert!(told.contains("- it types a name"), "{told}");
        }
        l.new_test("A", 30 + n).await;
        l.kit.ctx.store.outcome_reached("demo", "A", 0).await.unwrap();
        l.kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
        piece = l.look().await.remove(0).task.id;
    }
    // What was written anew is mended first when it is wrong.
    l.doubts("it types a name");
    l.merge(&piece).await;
    l.look().await;
    assert_eq!(l.doubt("A").await.anew(), None);
}

/// Longer passwords were asked for, and the test of A types a short one. Nobody could land that, or the test
/// would have been taken for right and the change taken back.
#[tokio::test]
async fn a_change_whose_task_demands_another_test_is_heard_once_it_is_on_main() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    let store = l.kit.ctx.store.clone();
    let task = NewTask {
        key: "k".into(),
        cluster: "core".into(),
        title: "Longer passwords".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            result: Some(json!({"done": "Twelve. The test of A has to change: it types eight characters"})),
            ..TaskData::default()
        },
    };
    let id = store.add_tasks(l.kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
    l.merge(&id).await;
    *l.bench.green.lock().unwrap() = 1;
    round::ask_now(&l.kit.ctx).await.unwrap();
    l.doubts("it types eight characters");
    assert!(l.look().await.is_empty() && l.look().await.is_empty(), "nobody takes the change back");
    let read = l.kit.script.next_request().await;
    for part in [
        &format!("## What the builder of {id} says"),
        "This outcome worked until its work landed",
        "    | it types eight characters",
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    let writers = l.writers().await;
    assert!(writers.len() == 1 && writers[0].1.title.starts_with("Mend the test of A: "), "{writers:?}");

    // The writer finds nothing to mend: then the product is worked on, and nobody is asked again.
    let (_, caller) = l.writer("A").await;
    let right = json!({"outcome": "blocked", "reason": "the test is right"});
    assert!(l.finish(&caller, "w1", right).await.end);
    assert_eq!(asked_for(&l.look().await), ["A"]);
    assert_eq!(l.kit.script.requests(), 1);
}

/// Seen live: the overseer took the mends of two tests for duplicates of a repair of the product. Then the tests counted
/// as looked at, and builders were sent after faults that the product did not have.
#[tokio::test]
async fn the_mend_of_a_wrong_test_is_no_duplicate_and_is_made_again_when_it_is_taken_away() {
    let mut l = Loop::new(&["A"]).await;
    let piece = l.look().await.remove(0).task.id;
    l.doubts("it types a name");
    l.merge(&piece).await;
    assert!(l.look().await.is_empty() && l.look().await.is_empty());
    let first = l.writers().await.remove(0).1.id;
    let ctx = l.kit.ctx.clone();
    let told = digest(&ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(told.contains(&format!("its test is wrong there, not the product: {first} mends it")), "{told}");

    let overseer = Caller { agent: "overseer".into(), session: 1, role: Role::Overseer, task: None };
    let tool = RetireTask::new(LiveSessions::none());
    let args = json!({"task": first, "reason": "a repair of the backend covers it"});
    let answer = tool.call(&ctx, &overseer, "x", &args).await;
    assert!(answer.is_error && answer.content.contains("The test of A was compared"), "{}", answer.content);

    // The owner may.
    ctx.store.retire_task(ctx.run_id, &first, "not now").await.unwrap().unwrap();
    assert!(l.look().await.is_empty(), "nobody builds");
    let second = l.writers().await.remove(0).1;
    assert!(second.id != first && second.title.starts_with("Mend the test of A: "), "{second:?}");

    // One that an agent has can be taken from it, and has been looked at then.
    l.give(&second).await;
    ctx.store.start_agent_session("research-01", "task", Some(&second.id), "packet").await.unwrap();
    assert_eq!(waiting_mend(&ctx, &second).await.unwrap(), None);
    ctx.store.retire_task(ctx.run_id, &second.id, "it goes nowhere").await.unwrap().unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"]);
}

/// Seen live: from one change on somebody has to accept the terms of a game before it starts. The tests of four
/// outcomes start one and stopped in the same words, so three of them waited for the mend of the first, which helped
/// none of them.
#[tokio::test]
async fn tests_that_have_to_follow_one_change_are_mended_side_by_side() {
    let mut l = after_a_change_that_two_tests_have_to_follow().await;
    for _ in 0..2 {
        l.doubts("it ticks nothing");
    }
    for _ in 0..4 {
        assert!(l.look().await.is_empty(), "nobody takes the change back");
    }
    let mut mended: Vec<String> = l.writers().await.into_iter().map(|(_, task)| task.title).collect();
    mended.sort();
    assert!(mended.len() == 2 && mended[1].starts_with("Mend the test of B: "), "{mended:?}");
}

/// Two outcomes that need nothing of each other worked, and stop in the same words since a change landed whose builder
/// says that both tests have to change.
async fn after_a_change_that_two_tests_have_to_follow() -> Loop {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in (1..).zip(["A", "B"]) {
        l.tested(id, rank, &[]).await;
    }
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    let says = "Somebody accepts the terms. The test of A has to change: it ticks nothing. The test of B has to \
                change: it ticks nothing";
    let task = NewTask {
        key: "k".into(),
        cluster: "core".into(),
        title: "Accept the terms".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { result: Some(json!({ "done": says })), ..TaskData::default() },
    };
    let id = l.kit.ctx.store.add_tasks(l.kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
    l.merge(&id).await;
    *l.bench.green.lock().unwrap() = 1;
    round::ask_now(&l.kit.ctx).await.unwrap();
    l
}

/// Seen live: three outcomes broke when every form began to check its token. For one the product was at fault, and while
/// that was repaired nobody read that the test of another was found wrong, nor would have for eight hours.
#[tokio::test]
async fn a_test_in_question_does_not_wait_for_the_repair_of_what_broke_with_it() {
    let mut l = after_a_change_that_two_tests_have_to_follow().await;
    // Whichever is asked about first: of one the product is wrong, of the other the test.
    l.auditor_says(json!({"decision": "approve", "reasons": []}));
    l.doubts("it ticks nothing");
    let mut built = Vec::new();
    for _ in 0..4 {
        built.extend(l.look().await.iter().map(|piece| piece.outcome().to_owned()));
    }
    let mended: Vec<String> = l.writers().await.into_iter().map(|(_, task)| task.title).collect();
    assert!(built.len() == 1 && mended.len() == 1, "{built:?} {mended:?}");
    assert!(!mended[0].starts_with(&format!("Mend the test of {}: ", built[0])), "{built:?} {mended:?}");
    assert_eq!(l.kit.script.requests(), 2, "each is asked about once");
}

/// Both tests are right: one builder repairs what broke both, and the other outcome waits for it.
#[tokio::test]
async fn where_both_tests_are_right_one_repair_is_enough() {
    let mut l = after_a_change_that_two_tests_have_to_follow().await;
    let mut built = Vec::new();
    for _ in 0..4 {
        built.extend(l.look().await.iter().map(|piece| piece.outcome().to_owned()));
    }
    assert_eq!((built.len(), l.kit.script.requests()), (1, 2), "{built:?}");
    assert!(l.writers().await.is_empty());
}

/// Seen live: a test asked for an address that runs commands on a customer's machine. Its builders played that, for
/// nothing in the product could do it, and the auditors sent it back each time: seven hours for one step.
#[tokio::test]
async fn auditors_who_send_the_same_work_back_twice_are_heard_about_its_test() {
    let mut l = Loop::new(&["A"]).await;
    let piece = l.look().await.remove(0).task.id;
    l.auditors_send_back(&piece, "It plays the crash that the button asks for").await;
    l.look().await;
    assert_eq!(l.kit.script.requests(), 0, "once is no reason");

    l.auditors_send_back(&piece, "Nobody but a test would use the button 'Simulate crash'").await;
    l.doubts("it demands a button that plays a crash: end the product's process from behind instead");
    assert!(l.look().await.is_empty() && l.look().await.is_empty(), "nobody else builds for it");
    let read = l.kit.script.next_request().await;
    for part in [
        &format!("## What the auditors of {piece} say (quoted"),
        "    | Nobody but a test would use the button",
        "does not get past the auditors",
        "what only a test would use",
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    let writers = l.writers().await;
    assert!(writers.len() == 1 && writers[0].1.title.starts_with("Mend the test of A: "), "{writers:?}");

    // Seen live: five of these pieces in a night were ended there, after some eighty steps each.
    let task = l.kit.ctx.store.task(&piece).await.unwrap().unwrap();
    assert!(task.state.is_open(), "what is right of its work lands: {:?}", task.state);
    let packet = tell_builder(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(packet.contains("found the test wrong") && packet.contains("only to please it"), "{packet}");
}

#[tokio::test]
async fn auditors_are_heard_once_and_the_work_goes_on_where_the_test_is_right() {
    let mut l = Loop::new(&["A"]).await;
    let piece = l.look().await.remove(0).task.id;
    for why in ["The page is not linked", "It is still not linked"] {
        l.auditors_send_back(&piece, why).await;
    }
    l.auditor_says(json!({"decision": "approve", "reasons": []}));
    for _ in 0..3 {
        assert!(l.look().await.is_empty());
    }
    assert_eq!(l.kit.script.requests(), 1);
    let task = l.kit.ctx.store.task(&piece).await.unwrap().unwrap();
    assert!(task.state.is_open() && l.writers().await.is_empty(), "{:?}", task.state);
    assert_eq!(l.doubt("A").await.heard.len(), 1);
}
