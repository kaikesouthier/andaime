//! A new test counts once it noticed every fault.

use super::{Loop, asked_for, data, draft_of_b};
use crate::run::ControllerTool;
use crate::run::gate::{ExecCall, GateError, GateExec};
use crate::run::host::{LinkError, WorkerLink};
use crate::run::prove::round::Site;
use crate::run::prove::write::TryTestTool;
use crate::run::prove::*;
use andaime_core::ToolOutput;
use andaime_store::TaskState;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn a_test_counts_once_it_noticed_every_fault_and_the_auditor_agrees() {
    let mut l = Loop::new(&["A"]).await;
    l.bench.of.lock().unwrap().push(("A", 3));
    l.untested("B", 2, &["A"]).await;
    l.look().await;
    let store = l.kit.ctx.store.clone();
    let (id, caller) = l.writer("B").await;
    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    let branch = format!("task/{id}");
    let commit = |files: &[(&str, &str)]| {
        *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &branch, files);
    };
    let tool = TryTestTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let try_it = async |exec: &str| tool.call(&l.kit.ctx, &caller, exec, &json!({})).await;

    commit(&files[1..]);
    let r = try_it("c1").await;
    assert!(r.is_error && r.content.contains("there is no `test.json` yet"), "{}", r.content);

    // It believes a payment that counts twice: neither the tool nor `finish` takes that.
    commit(&files);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1)];
    let r = try_it("c2").await;
    assert!(!r.is_error && r.content.contains("[NOT RIGHT] the fault `twice`"), "{}", r.content);
    assert!(!r.content.contains("on main"), "{}", r.content);
    let r = l.finish(&caller, "c3", json!({})).await;
    assert!(r.is_error && !r.end && r.content.contains("[NOT RIGHT] the fault `twice`"), "{}", r.content);

    l.bench.notices.lock().unwrap().push(("twice", 2));
    let r = try_it("c4").await;
    for part in [
        "[ok] the good pretend product: every step works",
        "[ok] the fault `twice` (it is twice): step 3 says wrong",
        "[ok] the good pretend product with `pay` switched off: step 1 says wrong",
        "[ok] A (\"A works\"), which works today",
        "[ok] the product as it is on main today: step 1 says wrong",
        "All of it is right",
    ] {
        assert!(r.content.contains(part), "{part}\n---\n{}", r.content);
    }

    // The auditor reads what was tried, sends it back once, and then agrees.
    l.auditor_says(json!({"decision": "send_back", "reasons": ["step 2 never looks at the balance"]}));
    l.bench.calls();
    let r = l.finish(&caller, "c5", json!({})).await;
    assert!(r.is_error && r.content.contains("- step 2 never looks at the balance"), "{}", r.content);
    assert!(!l.bench.calls().iter().any(|c| c.contains(".exam")), "what was tried is not tried again");
    let read = l.kit.script.next_request().await;
    assert!(read.contains("[ok] the fault `twice`") && read.contains("B works"), "{read}");
    assert_eq!(l.kit.ctx.store.proof("demo", Some("B")).await.unwrap().map(|_| ()), None);

    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "c6", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert_eq!(store.task(&id).await.unwrap().unwrap().state, TaskState::Merged);
    assert!(store.gate_rows(l.kit.ctx.run_id, 10).await.unwrap().is_empty() && l.git.rev(&branch).is_none());
    let row = l.row("B").await;
    assert_eq!(
        (&row.data.steps[1].names[..], &row.data.not_here[..]),
        (&["Button Pay".to_owned()][..], &["real cards".to_owned()][..])
    );
    let (version, recipe) = recipe(&l.kit.ctx).await.unwrap().unwrap();
    assert_eq!((version, recipe.stand_ins.len(), recipe.start.len()), (2, 1, 1));
    assert_eq!(proof(&l.kit.ctx, "B").await.unwrap().unwrap().1.pretend.unwrap().faults.len(), 3);
    let told = store.recent_events(10).await.unwrap();
    assert!(told.iter().any(|e| e.title == "B has a test now: it noticed 3 of 3 wrong products"), "{told:?}");

    // Now the machine can work on it. The task that wrote the test is no try at the product.
    assert_eq!(asked_for(&l.look().await), ["B"]);
    let shown = shown::shown(&store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((shown.list[1].faults, shown.list[1].tries, shown.list[1].writing.is_none()), (3, 0, true));
}

/// Seen live: a test took an agent an hour and a half, noticed every wrong product, and was given up
/// over three details. The next agent began with an empty folder.
#[tokio::test]
async fn the_next_writer_goes_on_from_a_test_that_was_nearly_good() {
    let mut l = Loop::new(&["A"]).await;
    l.untested("B", 2, &["A"]).await;
    l.look().await;
    let (id, caller) = l.writer("B").await;
    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    let commit = |l: &Loop, id: &str| {
        *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    };
    commit(&l, &id);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    for n in 1..=5 {
        l.auditor_says(json!({"decision": "send_back", "reasons": [format!("detail {n} of step 2")]}));
        let r = l.finish(&caller, &format!("c{n}"), json!({})).await;
        assert_eq!(r.end, n == 5, "{}", r.content);
        let read = l.kit.script.next_request().await;
        assert_eq!(read.contains(&format!("- detail {} of step 2", n - 1)), n > 1, "it sees what was asked before");
    }

    l.look().await;
    let (next, caller) = l.writer("B").await;
    assert_ne!(next, id);
    let task = l.kit.ctx.store.task(&next).await.unwrap().unwrap();
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(told.contains(&format!("What {id} made lies in your folder")) && told.contains("detail 5"), "{told}");
    assert!(!told.contains("Others tried before you"), "it is said once: {told}");
    let laid = write::lay(&l.kit.ctx, &task).await.unwrap().concat();
    assert!(laid.contains("test/b.py") && laid.contains("given/robot.py"), "{laid}");

    commit(&l, &next);
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "d1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert!(l.kit.script.next_request().await.contains("- detail 5 of step 2"));
    assert!(proof(&l.kit.ctx, "B").await.unwrap().is_some());
}

/// The owner said what an outcome is in other words. Its test goes, and who writes the next has it.
#[tokio::test]
async fn a_test_whose_outcome_says_something_else_is_written_again_from_the_old_one() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let old = Proof {
        run: "prove".into(),
        secs: 30,
        files: [("b.py".to_owned(), "asks_for_a_form()".to_owned())].into(),
        ..Proof::default()
    };
    store.put_proof("demo", Some("B"), serde_json::to_value(old).unwrap(), "owner").await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 3)]);
    assert!(l.look().await.is_empty(), "both work");
    store.put_outcome("demo", "B", 2, data("B works without asking", &["A"])).await.unwrap();
    store.drop_proof("demo", "B", "owner").await.unwrap();
    let shown = shown::shown(&store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert!(shown.list.iter().any(|o| o.id == "B" && o.state == Standing::Untested), "{:?}", shown.list);

    l.look().await;
    let (id, _) = l.writer("B").await;
    let task = store.task(&id).await.unwrap().unwrap();
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(
        told.contains("B works without asking") && told.contains("The outcome says something else since then"),
        "{told}"
    );
    let laid = write::lay(&l.kit.ctx, &task).await.unwrap().concat();
    assert!(laid.contains("test/b.py"), "{laid}");
}

/// Main does not build, and that is nobody's test's fault.
#[tokio::test]
async fn a_broken_main_does_not_hold_up_a_test() {
    let mut l = Loop::new(&["A"]).await;
    l.bench.of.lock().unwrap().push(("A", 3));
    l.untested("B", 2, &["A"]).await;
    l.look().await;
    let (id, caller) = l.writer("B").await;
    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    *l.bench.unbuilt.lock().unwrap() = true;
    let tool = TryTestTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let r = tool.call(&l.kit.ctx, &caller, "c1", &json!({})).await;
    assert!(r.content.contains("main does not build with the old recipe either"), "{}", r.content);
    assert!(r.content.contains("All of it is right"), "{}", r.content);
}

#[tokio::test]
async fn what_works_without_a_program_it_goes_through_only_pretends() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    let proof = Proof { run: "prove".into(), secs: 30, through: vec!["app".into()], ..Proof::default() };
    store.put_proof("demo", Some("A"), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    *l.bench.green.lock().unwrap() = 3;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"]);
    let told = "although `app` is switched off, and nothing answers at its address";
    assert!(asked[0].text.contains(told), "{}", asked[0].text);
    assert_eq!(store.last_proof_runs("demo").await.unwrap()["A"].run.green, 2);
}

#[tokio::test]
async fn a_product_that_brings_its_own_copy_of_a_service_is_told_to_leave_it_out() {
    let mut l = Loop::new(&["A"]).await;
    let proof = Proof { run: "prove".into(), secs: 30, through: vec!["app".into()], ..Proof::default() };
    l.kit.ctx.store.put_proof("demo", Some("A"), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    *l.bench.green.lock().unwrap() = 3;
    *l.bench.instead.lock().unwrap() = true;
    let asked = l.look().await;
    for part in ["answers at its address in its place", "It goes from the start", "The test is not wrong because of it"]
    {
        assert!(asked[0].text.contains(part), "{part}\n---\n{}", asked[0].text);
    }
}

#[tokio::test]
async fn a_draft_is_read_from_its_own_folder_and_only_up_to_a_size() {
    let l = Loop::new(&[]).await;
    let main = l.git.rev("main").unwrap();
    let files = [
        ("outcome-test/B/test/b.py", "1\n"),
        ("outcome-test/B/é.md", "2\n"),
        ("outcome-test/B2/x", "3\n"),
        ("b.py", "4\n"),
    ];
    let commit = l.git.commit_all_on(&main, "task/T-1", &files);
    let read = async |max: usize| l.kit.ctx.repos.files("demo", &commit, "outcome-test/B", max).await;
    let found = read(100).await.unwrap();
    assert_eq!(found.keys().map(String::as_str).collect::<Vec<_>>(), ["test/b.py", "é.md"]);
    assert_eq!(found["test/b.py"], b"1\n");
    assert!(read(3).await.unwrap_err().to_string().contains("more than 3 bytes"));
    assert!(l.kit.ctx.repos.files("demo", "main", "outcome-test/B", 100).await.is_err(), "a commit, not a name");
}

/// Seen live after each update: a trial that the restart had cut short asked for a newer command under the id
/// of the older one, was refused, and an agent's try or a round on main was lost.
#[tokio::test]
async fn a_trial_goes_on_after_an_update_that_asks_for_something_else() {
    #[derive(Default)]
    struct Journal(Mutex<Vec<(String, Value)>>, Mutex<Vec<String>>);

    #[async_trait]
    impl GateExec for Journal {
        fn workers(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        async fn abandon_prefix(&self, _worker: &str, prefix: &str, _reason: &str) -> Result<usize, GateError> {
            self.1.lock().unwrap().push(prefix.to_owned());
            Ok(1)
        }

        async fn asked_before(&self, call: &ExecCall) -> Option<Value> {
            self.0.lock().unwrap().iter().find(|(id, _)| *id == call.id).map(|(_, input)| input.clone())
        }

        async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
            assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
            let mut had = self.0.lock().unwrap();
            match had.iter().find(|(id, _)| *id == call.id) {
                Some((_, input)) if *input != call.input => {
                    let refused = LinkError::Refused(StoreError::Refused(andaime_store::OTHER_CALL).into());
                    return Err(GateError::Worker(format!("the worker call failed: {refused}")));
                }
                Some(_) => return Ok(ToolOutput::ok("from the journal")),
                None => had.push((call.id, call.input)),
            }
            Ok(ToolOutput::ok("ran"))
        }
    }

    let (journal, cancel) = (Journal::default(), CancellationToken::new());
    let site = Site { exec: &journal, cancel: &cancel, worker: "w-1", dir: "here", ids: "e.1.prove" };
    let ask = async |command: &str| {
        site.ask("lay.0", "shell", json!({"command": command}), Duration::from_secs(5)).await.unwrap().content
    };
    assert_eq!(ask("as it was").await, "ran");
    assert_eq!(ask("as it was").await, "from the journal");
    assert!(journal.1.lock().unwrap().is_empty());
    assert_eq!(ask("as the new version says it").await, "ran");
    assert_eq!(*journal.1.lock().unwrap(), ["e.1.prove.lay.0"], "the older one does not run on beside it");
    assert_eq!(ask("as the new version says it").await, "from the journal", "and once more it is the same one");
    assert_eq!(ask("as it was").await, "from the journal");

    // Where only the robot is a newer one, what began with the older goes on: with it an exam of ninety minutes
    // began anew at each update.
    let (site, stopped) = (Site { ids: "e.2.prove", ..site }, journal.1.lock().unwrap().len());
    let try_with = async |robot: &str, rest: &str| {
        let command = format!("mkdir -p t\nlaid 'robot.py' {robot} H4sI\nlaid 'test/a.py' aa H4sJ\n{rest}\n");
        let input = json!({"command": command});
        site.ask("A.1", "shell", input, Duration::from_secs(5)).await.unwrap().content
    };
    assert_eq!(try_with("01", "sh run").await, "ran");
    assert_eq!(try_with("02", "sh run").await, "from the journal");
    assert_eq!(journal.1.lock().unwrap().len(), stopped, "it is not stopped");
    assert_eq!(try_with("02", "sh other").await, "ran", "anything else is another command");
}
