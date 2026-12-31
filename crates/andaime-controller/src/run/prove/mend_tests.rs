//! What a builder hears who mends what somebody found by using the product.

use super::super::trial::tests::{Closed, FAULT, FINE, SHOWS, recipe};
use super::*;
use crate::run::ControllerTool;
use crate::run::plan::testkit::Kit;
use crate::run::prove::loop_tests::Loop;
use crate::run::prove::tool::ProveTool;
use andaime_store::{FOR_LOOKS, NewTask, TaskData};
use serde_json::json;

const FIRST: &str = "0123456789abcdef0123456789abcdef01234567";
const SECOND: &str = "89abcdef0123456789abcdef0123456789abcdef";

/// What the critic remembers when `task` is to mend a finding of the red team.
async fn found(kit: &Kit, task: &str, other: &str) {
    let probe = json!({"says": "Ben reads the notes of Ana.\nAll of them.", "script": FAULT});
    let judged = json!({"task": task, "probes": [probe]});
    let memory = json!({"parts": {"The project red-team": judged, "The project words": {"task": other}}});
    kit.ctx.store.set_meta(&format!("critic.{}", kit.ctx.run_id), &memory.to_string()).await.unwrap();
}

/// A task that mends what the red team found, and one that somebody else suggested.
async fn tasks() -> (Kit, TaskRow, TaskRow) {
    let kit = Kit::new().await;
    let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
    let task = |title: &str| NewTask {
        title: title.into(),
        cluster: "core".into(),
        data: TaskData { created_by: FOR_LOOKS.into(), ..TaskData::default() },
        ..NewTask::default()
    };
    let ids = store.add_tasks(run, vec![task("Close the notes"), task("Mend a page")]).await.unwrap().unwrap();
    store.put_proof("demo", None, serde_json::to_value(recipe()).unwrap(), "owner").await.unwrap();
    found(&kit, &ids[0], &ids[1]).await;
    let (mends, other) = (store.task(&ids[0]).await.unwrap().unwrap(), store.task(&ids[1]).await.unwrap().unwrap());
    (kit, mends, other)
}

fn as_exec(exec: &Arc<Closed>) -> Arc<dyn GateExec> {
    Arc::clone(exec) as Arc<dyn GateExec>
}

#[tokio::test]
async fn a_builder_sees_whether_it_is_gone_before_the_merge() {
    let (kit, task, other) = tasks().await;
    let ctx = &kit.ctx;
    assert!(mends(ctx, &task).await.unwrap() && !mends(ctx, &other).await.unwrap());
    let closed = Arc::new(Closed::default().plays(FAULT, &[SHOWS, FINE]));
    let exec = as_exec(&closed);
    let faults = faults_of(ctx, &task).await.unwrap().unwrap();
    assert_eq!((faults.probes.len(), faults.secs), (1, 120));

    let said = answer(ctx, &exec, (&task, FIRST, "c1"), &faults).await.unwrap();
    assert!(!said.is_error, "{}", said.content);
    for part in [
        "1. STILL HAPPENS: Ben reads the notes of Ana.\n",
        "7 runs are left",
        "The machine builds it with `make` and starts `",
    ] {
        assert!(said.content.contains(part), "{part} missing from:\n{}", said.content);
    }
    let said = answer(ctx, &exec, (&task, SECOND, "c2"), &faults).await.unwrap();
    assert!(said.content.contains("1. Gone: Ben") && said.content.contains("call `finish`"), "{}", said.content);

    // On the same commit nothing is run again.
    let ran = closed.calls.lock().unwrap().len();
    assert!(refused(ctx, &exec, (&task, SECOND, "f1")).await.unwrap().is_none());
    assert_eq!(closed.calls.lock().unwrap().len(), ran);
    let dirs: Vec<String> = closed.calls.lock().unwrap().iter().filter(|c| c.0).map(|c| c.2.clone()).collect();
    assert!(dirs.iter().all(|dir| dir.starts_with(&format!("preflight/demo/{}/", task.id))), "{dirs:?}");
    assert_eq!(dirs.len(), 3, "once for what is there, twice for what is gone");
}

/// The script shows what happens, not that it is wrong: whoever says so gets through.
#[tokio::test]
async fn finish_refuses_once_while_it_still_happens() {
    let (kit, task, other) = tasks().await;
    let exec = as_exec(&Arc::new(Closed::default().plays(FAULT, &[SHOWS])));
    let said = refused(&kit.ctx, &exec, (&task, FIRST, "f1")).await.unwrap().unwrap();
    assert!(said.is_error && !said.end && said.content.contains("STILL HAPPENS: Ben"), "{}", said.content);
    assert!(refused(&kit.ctx, &exec, (&task, FIRST, "f2")).await.unwrap().is_none());
    assert!(refused(&kit.ctx, &exec, (&other, FIRST, "f3")).await.unwrap().is_none());
}

/// One of two is mended, and the script of the other convinces nobody: the work lands all the same.
#[tokio::test]
async fn who_mended_a_part_of_it_is_asked_once_not_to_give_it_back() {
    let (kit, task, other) = tasks().await;
    let ctx = &kit.ctx;
    let second = format!("{FAULT}# the other one\n");
    let probe = |says: &str, script: &str| Probe { says: says.into(), script: script.into(), ..Probe::default() };
    let faults = Faults { probes: vec![probe("One.", FAULT), probe("Two.", &second)], secs: 120 };
    let exec = as_exec(&Arc::new(Closed::default().plays(FAULT, &[FINE]).plays(&second, &[SHOWS])));
    assert!(gives_up(ctx, &task).await.unwrap().is_none(), "nothing of it is known to be mended");
    let said = answer(ctx, &exec, (&task, FIRST, "c1"), &faults).await.unwrap();
    assert!(said.content.contains("1. Gone: One.") && said.content.contains("2. STILL HAPPENS: Two."), "{said:?}");
    let told = gives_up(ctx, &task).await.unwrap().unwrap();
    assert!(told.is_error && !told.end && told.content.contains("`outcome` = `done`"), "{}", told.content);
    assert!(gives_up(ctx, &task).await.unwrap().is_none() && gives_up(ctx, &other).await.unwrap().is_none());

    assert!(!stands_by_it(ctx, &task).await.unwrap());
    let exec = as_exec(&Arc::new(Closed::default().plays(FAULT, &[SHOWS])));
    assert!(refused(ctx, &exec, (&task, SECOND, "f1")).await.unwrap().is_some());
    assert!(stands_by_it(ctx, &task).await.unwrap(), "handed in all the same");
}

#[tokio::test]
async fn what_cannot_be_tried_holds_nobody_up() {
    let (kit, task, _) = tasks().await;
    let ctx = &kit.ctx;
    let faults = faults_of(ctx, &task).await.unwrap().unwrap();
    let down = as_exec(&Arc::new(Closed::down("could not bind")));
    assert!(refused(ctx, &down, (&task, FIRST, "f1")).await.unwrap().is_none());
    let said = answer(ctx, &down, (&task, FIRST, "c1"), &faults).await.unwrap();
    assert!(said.is_error && said.content.contains("could not bind"), "{}", said.content);
    // No worker closes anything off.
    let none: Arc<dyn GateExec> = Arc::new(HubExec::of_run(ctx));
    assert!(refused(ctx, &none, (&task, FIRST, "f2")).await.unwrap().is_none());
    let said = answer(ctx, &none, (&task, FIRST, "c2"), &faults).await.unwrap();
    assert!(said.is_error && said.content.contains("costs no run"), "{}", said.content);
    assert_eq!(kept(ctx, &task).await.unwrap(), Kept::default());
}

/// `prove` is the same tool for them: it commits their work, and `finish` takes it where no worker can try it.
#[tokio::test]
async fn who_mends_it_calls_prove() {
    let l = Loop::new(&["A"]).await;
    let store = &l.kit.ctx.store;
    let task = l.kit.add_task("Close the notes").await;
    let caller = l.build(&task, &[("src/notes.py", "def notes(): ...\n")]).await;
    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let said = tool.call(&l.kit.ctx, &caller, "p1", &json!({})).await;
    assert!(said.is_error && said.content.contains("belongs to no outcome"), "{}", said.content);

    let mut data = store.task(&task).await.unwrap().unwrap().data;
    data.created_by = FOR_LOOKS.into();
    store.set_task_data(&task, &data).await.unwrap();
    found(&l.kit, &task, "T-999").await;
    let said = tool.call(&l.kit.ctx, &caller, "p2", &json!({})).await;
    assert!(said.is_error && said.content.contains("costs no run"), "{}", said.content);
    let said = l.finish(&caller, "f1", json!({})).await;
    assert!(said.end && !said.is_error, "{}", said.content);
}
