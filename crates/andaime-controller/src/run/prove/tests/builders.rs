//! A builder tries its own work, so often as it gets further.

use super::{Loop, Piece, asked_for};
use crate::run::host::WorkerLink;
use crate::run::prove::next::{TRIES, lost};
use crate::run::prove::tool::{PROVE, ProveTool, RUNS};
use crate::run::prove::*;
use crate::run::{Caller, ControllerTool};
use andaime_agent::Role;
use andaime_store::{BatchOptions, NewTask, TaskData, TaskState, now_ms};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn a_builder_tries_its_own_work_six_times_and_never_changes_how_main_stands() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let store = &l.kit.ctx.store;
    l.kit.add_agent("builder-01").await;
    store.set_agent_work("builder-01", None, None).await.unwrap();
    store.set_agent_activity("builder-01", andaime_store::AgentState::Idle, "").await.unwrap();
    let work = TaskData {
        branch: format!("task/{id}"),
        worker: Some("w-1".into()),
        outcome: Some("A".into()),
        ..TaskData::default()
    };
    assert!(store.dispatch_task(&id, "builder-01", "w-1", work).await.unwrap());
    *l.bench.head.lock().unwrap() = "a".repeat(40);
    let task = store.task(&id).await.unwrap().unwrap();
    let packet = tool::tell_builder(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(packet.contains("you get 6 runs"), "{packet}");

    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    assert_eq!(tool.spec().name, PROVE);
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some(id.clone()) };
    *l.bench.green.lock().unwrap() = 1;
    let r = tool.call(&l.kit.ctx, &caller, "c1", &json!({})).await;
    assert!(
        !r.is_error && r.content.contains("Step 1 works now") && r.content.contains("5 runs left"),
        "{}",
        r.content
    );
    assert!(r.content.contains("    | it says 404"), "{}", r.content);
    for n in 2..=RUNS {
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{n}"), &json!({})).await.is_error);
    }
    let r = tool.call(&l.kit.ctx, &caller, "c7", &json!({})).await;
    assert!(r.is_error && r.content.contains("used its 6 runs"), "{}", r.content);
    assert!(tool::tell_builder(&l.kit.ctx, &task).await.unwrap().unwrap().contains("you get 0 runs"));
    assert_eq!(l.row("A").await.best, 0, "only main counts");
    assert_eq!(store.last_proof_runs("demo").await.unwrap()["A"].run.green, 0);

    let other = l.kit.add_task("no outcome").await;
    let caller = Caller { task: Some(other), ..caller };
    assert!(tool.call(&l.kit.ctx, &caller, "x", &json!({})).await.is_error);
}

/// Seen live: a piece was built in 32 minutes and then stood 47 in the merge gate, while nobody worked
/// on the next step of its outcome.
#[tokio::test]
async fn the_next_step_is_built_while_the_last_is_in_the_gate() {
    let mut l = Loop::new(&["A"]).await;
    // Side by side, as in a new project.
    let mut settings = (*l.kit.ctx.settings).clone();
    settings.lease_policy = andaime_store::LeasePolicy::Optimistic;
    l.kit.ctx.settings = Arc::new(settings);
    l.restart();
    let ctx = l.kit.ctx.clone();
    let prove = async |l: &Loop, id: &str, green: u32| {
        let caller = l.build(id, &[("src/a.rs", &format!("{id} = {green}\n"))]).await;
        l.bench.of.lock().unwrap().push(("A", green));
        let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
        let said = tool.call(&ctx, &caller, &format!("{id}.{green}"), &json!({})).await;
        assert!(!said.is_error, "{}", said.content);
        said.content
    };
    let set = async |id: &str, state| ctx.store.set_task_state(id, state, None).await.unwrap();
    let task = async |id: &str| ctx.store.task(id).await.unwrap().unwrap();

    let first = l.look().await.remove(0).task.id;
    prove(&l, &first, 1).await;
    assert!(l.look().await.is_empty(), "it is not finished");
    set(&first, TaskState::Gate).await;
    let next = l.look().await.remove(0);
    assert_eq!(next.task.data.builds_on.as_deref(), Some(&*first));
    assert!(next.task.title.starts_with("A step 2: "), "{}", next.task.title);
    for part in [
        format!("Your branch starts from the work of {first}"),
        format!("### The last try, on the work of {first}"),
        "1. [works]".into(),
        "2. [does not work]".into(),
        format!("- {first} (not on main yet)"),
    ] {
        assert!(next.text.contains(&part), "{part} is not in: {}", next.text);
    }
    let second = next.task.id;
    assert_eq!(ahead::starts_from(&ctx, &task(&second).await).await.unwrap(), format!("task/{first}"));
    let open = ctx.store.open_tasks(ctx.run_id).await.unwrap();
    assert!(ahead::waits(&task(&second).await, &open) && !ahead::waits(&task(&first).await, &open));
    assert!(l.look().await.is_empty(), "one is being built");

    // What did not get further is no ground for the next.
    let said = prove(&l, &second, 1).await;
    assert!(said.contains("Step 2 is what this task is for"), "{said}");
    set(&second, TaskState::Gate).await;
    assert!(l.look().await.is_empty());

    // Sent back and mended, the first one lands: the second goes on from main.
    set(&first, TaskState::SentBack).await;
    assert!(l.look().await.is_empty(), "nobody builds on what is being mended");
    l.merge(&first).await;
    assert!(l.look().await.is_empty());
    assert_eq!(ahead::starts_from(&ctx, &task(&second).await).await.unwrap(), "main");
    assert!(!ahead::waits(&task(&second).await, &ctx.store.open_tasks(ctx.run_id).await.unwrap()));
    let packet = tool::tell_builder(&ctx, &task(&second).await).await.unwrap().unwrap();
    assert!(packet.contains("### The last try, on main") && !packet.contains("Your branch starts"), "{packet}");
}

/// Seen live: 48 of 72 tasks used all of six runs in a night, most of them on one obstacle after the
/// other, while the machines had time.
#[tokio::test]
async fn a_builder_who_gets_further_has_runs_again_but_not_for_ever() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let mut runs = 0;
    for (says, left) in [
        ("wrong the page is missing", 5),
        ("wrong the page is missing", 4),
        ("wrong the button is missing", 5),
        ("stuck it asks for a code", 5),
        ("wrong the page is missing", 4),
    ] {
        *l.bench.says.lock().unwrap() = says;
        runs += 1;
        let r = tool.call(&l.kit.ctx, &caller, &format!("c{runs}"), &json!({})).await;
        assert!(r.content.contains(&format!("You have {left} runs left")), "after {says}: {}", r.content);
    }
    let more = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"];
    for says in more.map(|word| &*format!("wrong {word} is missing").leak()) {
        *l.bench.says.lock().unwrap() = says;
        runs += 1;
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{runs}"), &json!({})).await.is_error);
    }
    while runs < tool::MOST_RUNS {
        runs += 1;
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{runs}"), &json!({})).await.is_error, "run {runs}");
    }
    *l.bench.says.lock().unwrap() = "wrong thirteen is missing";
    let r = tool.call(&l.kit.ctx, &caller, "last", &json!({})).await;
    assert!(r.is_error && r.content.contains("used its 20 runs"), "{}", r.content);
}

/// Seen live: 62 pieces of work went through the gate that the machine had seen not working. They took 76
/// hours, and main had one more step of 2 of them.
#[tokio::test]
async fn work_that_brings_its_outcome_no_further_is_not_handed_in() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    let state = async |l: &Loop| l.kit.ctx.store.task(&id).await.unwrap().unwrap().state;
    let tries = async |l: &Loop| l.kit.ctx.store.proof_runs_of_task(&id).await.unwrap().len();

    // As far as main: it is tried twice, for chance may have had a part in it.
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(r.is_error && !r.end && r.content.contains("gets no further"), "{}", r.content);
    assert!(
        r.content.contains("step 1 still does not work") && r.content.contains("4 runs of `prove`"),
        "{}",
        r.content
    );
    assert_eq!((state(&l).await, tries(&l).await), (TaskState::Running, 2));
    let r = l.finish(&caller, "f2", json!({})).await;
    assert!(r.is_error && r.content.contains("gets no further"), "{}", r.content);
    assert_eq!(tries(&l).await, 2, "the same work is not tried again");

    // It stops somewhere new: that is a step forward, though not the whole step.
    let main = l.git.rev("main").unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &[("src/a.rs", "x = 3\n")]);
    *l.bench.says.lock().unwrap() = "wrong the button is missing";
    let r = l.finish(&caller, "f3", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!((state(&l).await, tries(&l).await), (TaskState::Gate, 3));
}

#[tokio::test]
async fn work_that_used_up_its_runs_goes_to_the_next_builder() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    for n in 1..=RUNS {
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{n}"), &json!({})).await.is_error);
    }
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let task = l.kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Paused, "it is handed back, and not to the gate");
    let why = task.data.last_failure.clone().unwrap().reason;
    assert!(why.contains("used all its runs") && why.contains("it says 404"), "{why}");

    // What comes back from the gate is asked for something new, and may be tried again.
    let store = &l.kit.ctx.store;
    let entry = store.gate_enter(l.kit.ctx.run_id, &id).await.unwrap();
    store.gate_sent_back(entry, &id, &[], "style", &task.data).await.unwrap();
    let task = store.task(&id).await.unwrap().unwrap();
    assert!(tool::tell_builder(&l.kit.ctx, &task).await.unwrap().unwrap().contains("you get 6 runs"));
}

/// Seen live: 77 pieces were sent back because main had changed the same file while they were built. By then
/// their builders were at work on something else.
#[tokio::test]
async fn work_is_handed_in_on_main_as_it_is_now() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    l.git.land("src/a.rs", "x = 7\n").await;
    *l.bench.both_changed.lock().unwrap() = &["src/a.rs"];
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(r.is_error && r.content.contains("both changed: src/a.rs"), "{}", r.content);
    assert!(l.kit.ctx.store.proof_runs_of_task(&id).await.unwrap().is_empty(), "it is not tried before that");

    let main = l.git.rev("main").unwrap();
    let merged = l.git.commit_all_on(&main, &format!("task/{id}"), &[("src/a.rs", "x = 9\n")]);
    *l.bench.both_changed.lock().unwrap() = &[];
    *l.bench.merged.lock().unwrap() = Some(merged.clone());
    *l.bench.green.lock().unwrap() = 1;
    // The agent's own commit still stands on the main of before.
    let r = l.finish(&caller, "f2", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let runs = l.kit.ctx.store.proof_runs_of_task(&id).await.unwrap();
    assert_eq!(runs.iter().map(|r| r.run.commit.as_str()).collect::<Vec<_>>(), [merged.as_str()]);
}

/// Seen live: the sign-in of the staff was given up after six tries, and five outcomes stood still for
/// it all night.
#[tokio::test]
async fn what_others_wait_for_is_not_given_up_so_soon() {
    let mut l = Loop::new(&["A", "B"]).await;
    assert_eq!(asked_for(&l.look().await), ["A"]);
    for n in 1..=2 * TRIES {
        l.land("A").await;
        assert_eq!(asked_for(&l.look().await), ["A"], "after {n} pieces of work");
    }
    assert_eq!((l.row("A").await.state, l.row("A").await.approach), (OutcomeState::Active, 3));
}

/// Seen live: seven outcomes stood still behind one whose piece of work was paused for 36 minutes.
#[tokio::test]
async fn what_others_wait_for_is_never_left_to_one_who_gets_nowhere() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let paused = l.look().await.remove(0).task;
    store.set_task_state(&paused.id, TaskState::Paused, None).await.unwrap();
    assert!(l.look().await.is_empty(), "it may be taken up again soon");
    l.prover.patience.paused = 0;
    assert!(l.look().await.is_empty());
    assert_eq!(store.task(&paused.id).await.unwrap().unwrap().state, TaskState::Replaced);
    let slow = l.look().await.remove(0).task;

    l.give(&slow).await;
    assert!(l.look().await.is_empty(), "it has just begun");
    l.prover.patience.slow = 0;
    let mut second = l.look().await;
    assert_eq!(asked_for(&second), ["A"]);
    let Piece { task: second, text } = second.remove(0);
    assert_eq!((second.data.beside.as_ref(), second.title.as_str()), (Some(&slow.id), slow.title.as_str()));
    assert!(text.contains("in another way") && text.contains(&slow.id), "{text}");
    assert!(l.look().await.is_empty(), "two are enough");

    // The second one is on main first, and its step works.
    l.bench.of.lock().unwrap().push(("A", 1));
    l.merge(&second.id).await;
    assert!(l.look().await.is_empty());
    assert_eq!(store.task(&slow.id).await.unwrap().unwrap().state, TaskState::Replaced);
    let next = l.look().await;
    assert_eq!(next.iter().map(|p| p.task.title.as_str()).collect::<Vec<_>>(), ["A step 2: the account is made"]);
}

/// Seen live: a piece was split, and one part was handed back for it waited for another. That landed, and the part stood
/// still for hours after it with the outcome, which nobody else was given.
#[tokio::test]
async fn a_part_of_a_piece_that_nobody_gets_on_with_does_not_hold_its_outcome() {
    let mut l = Loop::new(&["A", "B"]).await;
    let (store, run) = (l.kit.ctx.store.clone(), l.kit.ctx.run_id);
    let whole = l.look().await.remove(0).task;
    let part = |key: &str, waits_for: &[&str]| NewTask {
        key: key.into(),
        cluster: whole.cluster.clone(),
        title: format!("The {key} of the door"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: waits_for.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData { files: vec!["src/**".into()], created_by: "overseer-01".into(), ..TaskData::default() },
    };
    let split = BatchOptions { replaces: Some(whole.id.clone()), ..BatchOptions::default() };
    store.add_tasks_with(run, vec![part("frame", &[]), part("handle", &["frame"])], split).await.unwrap().unwrap();
    let parts = store.outcome_tasks(run, "A").await.unwrap();
    let of = |title: &str| parts.iter().find(|t| t.title.starts_with(title)).unwrap().id.clone();
    let (frame, handle) = (of("The frame"), of("The handle"));
    store.set_task_state(&frame, TaskState::Paused, None).await.unwrap();
    assert!(l.look().await.is_empty(), "the overseer decides about it");
    let mut stuck = store.task(&frame).await.unwrap().unwrap();
    stuck.data.recovery_escalated = true;
    assert!(!lost(&stuck, now_ms()) && lost(&stuck, now_ms() + 45 * 60_000));

    l.prover.patience.paused = 0;
    assert!(l.look().await.is_empty());
    let now = async |id: &str| store.task(id).await.unwrap().unwrap().state;
    assert_eq!((now(&frame).await, now(&handle).await), (TaskState::Replaced, TaskState::Ready));
    l.merge(&handle).await;
    assert_eq!(asked_for(&l.look().await), ["A"], "its next piece");
}

/// The outcomes that `calls` tried, in their order.
pub(super) fn tried(calls: &[String]) -> Vec<&str> {
    let of = |id: &String| ["A", "B", "C"].into_iter().find(|o| id.contains(&format!(".{o}.")));
    calls.iter().filter_map(of).collect()
}

/// Seen live: every test that was kept made a new recipe, and after each one nobody got work before all
/// outcomes were tried once more.
#[tokio::test]
async fn a_new_recipe_does_not_stop_the_work() {
    let mut l = Loop::new(&["A"]).await;
    let task = l.look().await.remove(0).task;
    l.new_recipe().await;
    l.kit.ctx.store.set_task_state(&task.id, TaskState::Replaced, None).await.unwrap();
    *l.bench.away.lock().unwrap() = true;
    assert_eq!(asked_for(&l.look().await), ["A"], "its first step is as wrong as before");
}

/// Work that gets no further is told so also while main was not tried with the new recipe yet.
#[tokio::test]
async fn finish_compares_with_what_a_step_showed_before_the_recipe_changed() {
    let mut l = Loop::new(&["A"]).await;
    let task = l.look().await.remove(0).task;
    l.new_recipe().await;
    let caller = l.build(&task.id, &[("src/a.rs", "x = 7\n")]).await;
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(r.is_error && r.content.contains("gets no further than before it"), "{}", r.content);
}
