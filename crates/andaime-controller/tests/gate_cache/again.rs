//! What failed runs once more, by itself, before anybody is sent back.

use crate::worker::shell_ok;
use crate::world::{World, WorldOpts, check, world};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::Step;
use andaime_core::ToolOutput;
use andaime_store::{AgentState, NewAgent, NewTask, TaskData, TaskState};
use serde_json::json;
use std::sync::atomic::Ordering;

/// What a suite says when its panel test failed.
pub(super) fn panel_test_failed() -> ToolOutput {
    let said = "PASS: tests/test_site.py\nFAIL: tests/test_panel.py (exit 1)\n  AssertionError: 1 != 0\n[exit code: 1]";
    shell_ok(said, 1)
}

/// Another task of the world in the gate, with a change of its own.
pub(super) async fn another_task(w: &World, name: &str) -> String {
    another_task_that_changed(w, name, &[]).await
}

/// The same, whose agent said at its finish which files it `changed`.
async fn another_task_that_changed(w: &World, name: &str, changed: &[&str]) -> String {
    let file = format!("{name}.py");
    let new = NewTask {
        key: name.into(),
        cluster: "core".into(),
        title: format!("task {name}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { files: vec![file.clone()], ..TaskData::default() },
    };
    let task = w.store.add_tasks(w.ctx.run_id, vec![new]).await.unwrap().unwrap().remove(0);
    let branch = format!("task/{task}");
    w.bare.commit_file(&branch, &w.main, &file, "print('c')\n");
    let agent = format!("builder-{name}");
    let row = NewAgent { id: agent.clone(), run_id: w.ctx.run_id, cluster: "core".into(), role: "builder".into() };
    w.store.upsert_agent(row).await.unwrap();
    w.store.set_agent_work(&agent, None, None).await.unwrap();
    w.store.set_agent_activity(&agent, AgentState::Idle, "").await.unwrap();
    // The first task of the world names no files, so while it is open it holds them all.
    w.store.set_task_state(&w.task, TaskState::Merged, None).await.unwrap();
    let data = TaskData { branch, worker: Some("w-01".into()), files: vec![file], ..TaskData::default() };
    assert!(w.store.dispatch_task(&task, &agent, "w-01", data).await.unwrap());
    let mut data = w.store.task(&task).await.unwrap().unwrap().data;
    data.actual_files = changed.iter().map(|file| (*file).to_owned()).collect();
    w.store.set_task_data(&task, &data).await.unwrap();
    w.store.gate_enter(w.ctx.run_id, &task).await.unwrap();
    task
}

/// The same test fails for two tasks that have nothing to do with each other. The first one is
/// blamed, for nothing speaks against it. The second one's check runs again on the same files and
/// passes: it lands. The machine has the test repaired by itself, and asks nobody.
#[tokio::test]
async fn a_check_that_fails_by_chance_runs_again_and_nobody_is_sent_back() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::SentBack);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 2, "the check, and main alone");

    for name in ["b", "c"] {
        let before = w.fake.shell_ids("cargo build").len();
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        let row = w.store.task(&task).await.unwrap().unwrap();
        assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0), "{name}");
        let ran = w.fake.shell_ids("cargo build");
        assert_eq!(ran.len(), before + 2, "the check, and once more: {ran:?}");
        assert!(ran.last().unwrap().contains(".again0."), "{ran:?}");
        let checks = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0).checks;
        let build = checks.iter().find(|c| c.name == "build").unwrap();
        assert!(build.state == "pass" && build.detail.contains("tests/test_panel.py"), "{build:?}");
    }
    let titles = w.store.recent_events(50).await.unwrap();
    assert_eq!(titles.iter().filter(|e| e.title == "A check failed by chance").count(), 2);
    let mut asked = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let andaime_controller::run::RunEvent::Escalation { agent, reason } = event
            && agent == "gate"
        {
            asked.push(reason);
        }
    }
    assert!(asked.is_empty(), "{asked:?}");
}

/// Seen live: of 48 hours that a check of twenty minutes ran, 20 were second runs, to hear again of one file.
/// A check that can run a part of its tests is told which ones, on the same files as on main.
#[tokio::test]
async fn only_the_test_files_that_failed_run_again() {
    let all = "sh ./ci.sh";
    let part = "export CHECK_ONLY='test_panel.py'\nsh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let script = "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t || exit 1; done\n";
    let main = w.bare.commit_file(MAIN, &w.main, "ci.sh", script);
    w.bare.commit_file(MAIN, &main, "test_panel.py", "pass\n");
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let fails = |file: &str| {
        let said = format!("PASS: test_site.py\nFAIL: {file} (exit 1)\n  AssertionError: 1 != 0\n[exit code: 1]");
        w.fake.set_attempt_command(all, shell_ok(&said, 1));
    };
    let ran = || (w.fake.shell_ids(all).len(), w.fake.shell_ids(part).len());
    let state = async |task: &str| w.store.task(task).await.unwrap().unwrap().state;

    fails("test_panel.py");
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&w.task).await, TaskState::SentBack);
    assert_eq!(ran(), (1, 1), "main is asked about that file alone");
    assert!(w.fake.shell_ids(part)[0].contains(".base0."));

    // Main cannot fail a test that it does not have.
    fails("test_own.py");
    let own = another_task(&w, "test_own").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&own).await, TaskState::SentBack);
    assert_eq!(ran(), (2, 1));

    // Where nobody can tell which file it is, all of the check says what main does. What it did with a part
    // of it is no answer.
    w.fake.set_attempt_command(all, shell_ok("error: the types do not fit\n[exit code: 1]", 1));
    let types = another_task(&w, "types").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&types).await, TaskState::SentBack);
    assert_eq!(ran(), (4, 1));

    fails("test_panel.py");
    let lucky = another_task(&w, "lucky").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&lucky).await, TaskState::Merged, "that failed with others too, and passed the second time");
    assert_eq!(ran(), (5, 2));
    assert!(w.fake.shell_ids(part)[1].contains(".again0."));
}

/// Seen live: a change broke the start of the server, and with it the tests of forty files. All of a check of
/// fifteen minutes ran on main, to hear whose fault that was. A few of the files say it, if main passes them.
#[tokio::test]
async fn main_is_asked_for_a_few_files_where_very_many_failed() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let script = "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t || exit 1; done\n";
    let mut main = w.bare.commit_file(MAIN, &w.main, "ci.sh", script);
    let files: Vec<String> = ('a'..='z').map(|c| format!("test_page_{c}.py")).collect();
    for file in &files {
        main = w.bare.commit_file(MAIN, &main, file, "pass\n");
    }
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let failed: String = files.iter().map(|file| format!("FAIL: {file} (exit 1)\n  no server\n")).collect();
    w.fake.set_attempt_command(all, shell_ok(&format!("{failed}[exit code: 1]"), 1));
    let few = format!("export CHECK_ONLY='{}'\n{all}", files[..6].join(" "));
    let ran = || (w.fake.shell_ids(all).len(), w.fake.shell_ids(&few).len());
    let state = async |task: &str| w.store.task(task).await.unwrap().unwrap().state;

    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&w.task).await, TaskState::SentBack);
    assert_eq!(ran(), (1, 1), "main passes the first six of them");
    assert!(w.fake.shell_ids(&few)[0].contains(".base0s."));

    // Main fails one of these too: that says nothing of the twenty others.
    w.fake.set_command(&few, shell_ok("FAIL: test_page_c.py (exit 1)\n[exit code: 1]", 1));
    let next = another_task(&w, "next").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&next).await, TaskState::SentBack);
    assert_eq!(ran(), (3, 2), "so all of it runs there");
}

/// Seen live: of 80 failed runs of a check of twenty minutes, 58 named only tests that the change had not
/// touched. To run those alone once more takes seconds, and the change stays in the gate if they pass. One that
/// fails a test it wrote itself, or fails both times, is to blame.
#[tokio::test]
async fn a_failure_in_a_file_that_the_change_did_not_touch_is_tried_again() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let mut main =
        w.bare.commit_file(MAIN, &w.main, "ci.sh", "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t; done\n");
    for file in ["test_door.py", "test_lamp.py", "test_stair.py", "test_roof.py"] {
        main = w.bare.commit_file(MAIN, &main, file, "pass\n");
    }
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done, "the first task passes");
    for (name, file, changed, twice, merged, again) in [
        ("lucky", "test_door.py", &["lucky.py"][..], false, true, 1),
        ("own", "test_lamp.py", &["own.py", "test_lamp.py"][..], false, false, 0),
        ("unknown", "test_stair.py", &[][..], false, false, 0),
        ("broken", "test_roof.py", &["broken.py"][..], true, false, 1),
    ] {
        let part = format!("export CHECK_ONLY='{file}'\n{all}");
        let failed =
            shell_ok(&format!("PASS: test_site.py\nFAIL: {file} (exit 1)\n  said by {name}\n[exit code: 1]"), 1);
        w.fake.set_attempt_command(all, failed.clone());
        w.fake.set_attempt_command(&part, failed);
        w.fake.fails_twice.store(twice, Ordering::SeqCst);
        let before = w.fake.shell_ids(&part).iter().filter(|id| id.contains(".again0.")).count();
        let task = another_task_that_changed(&w, name, changed).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        let state = w.store.task(&task).await.unwrap().unwrap().state;
        assert_eq!(state, if merged { TaskState::Merged } else { TaskState::SentBack }, "{name}");
        let ran = w.fake.shell_ids(&part).iter().filter(|id| id.contains(".again0.")).count();
        assert_eq!(ran - before, again, "{name}");
        if twice {
            let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
            assert!(reason.contains("failed both times"), "{reason}");
        }
    }
}

/// Seen live: a test failed in half of all runs of a long check, and passed by itself. Once it had failed three
/// second runs, nobody's work got another: main passed it, and each change in turn was to blame. Nothing landed
/// for three hours. Now each is asked what main is asked. What fails beside one that main fails is chance too.
#[tokio::test]
async fn what_main_passes_by_itself_a_change_may_pass_by_itself() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let mut main =
        w.bare.commit_file(MAIN, &w.main, "ci.sh", "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t; done\n");
    for file in ["test_door.py", "test_lamp.py"] {
        main = w.bare.commit_file(MAIN, &main, file, "pass\n");
    }
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done, "the first task passes");
    let failing = |files: &[&str]| {
        let named: Vec<_> = files.iter().map(|f| format!("FAIL: {f} (exit 1)\n  RuntimeError: not ready")).collect();
        shell_ok(&format!("{}\n[exit code: 1]", named.join("\n")), 1)
    };
    let now = andaime_store::now_ms();
    let book = format!("chance.{}", w.ctx.settings.project);
    let seconds = || w.fake.ran.lock().unwrap().iter().filter(|c| c.id.contains(".again0.run")).count();

    let known = json!({"FAIL: test_door.py (exit #)": {"failed": 5, "at": now}});
    w.store.set_meta(&book, &known.to_string()).await.unwrap();
    w.fake.set_attempt_command(all, failing(&["test_door.py"]));
    let task = another_task_that_changed(&w, "lucky", &["lucky.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, seconds()), (TaskState::Merged, 1));

    // Main fails the lamp. The door fails as well the first time, and only then.
    let red = json!({"since": now, "check": "ci", "passes": 0, "said": "FAIL: test_lamp.py (exit 1)\n  RuntimeError: not ready"});
    let known = json!({"FAIL: test_lamp.py (exit #)": {"failed": 3, "at": now, "red": red}});
    w.store.set_meta(&book, &known.to_string()).await.unwrap();
    w.fake.set_attempt_command(all, failing(&["test_door.py", "test_lamp.py"]));
    *w.fake.second_answer.lock().unwrap() = Some(failing(&["test_lamp.py"]));
    let task = another_task_that_changed(&w, "beside", &["beside.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, seconds()), (TaskState::Merged, 2));
    let checks = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0).checks;
    let ci = checks.iter().find(|c| c.name == "ci").unwrap();
    assert!(ci.detail.contains("test_lamp.py") && !ci.detail.contains("test_door.py"), "{ci:?}");
}

/// Seen live: a test failed in the first run by itself, which was slow, main passed it in the next one on the same
/// worker, and the change was to blame. What failed for others too gets such a run before main is asked.
#[tokio::test]
async fn a_change_gets_the_quick_run_that_main_would_get() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let main = w.bare.commit_file(MAIN, &w.main, "ci.sh", "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t; done\n");
    w.bare.commit_file(MAIN, &main, "test_door.py", "pass\n");
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done, "the first task passes");
    let failing = shell_ok("FAIL: test_door.py (exit 1)\n  AssertionError: nobody opens\n[exit code: 1]", 1);
    w.fake.set_attempt_command(all, failing.clone());
    *w.fake.second_answer.lock().unwrap() = Some(failing);
    *w.fake.third_answer.lock().unwrap() = Some(shell_ok("PASS: test_door.py\n[exit code: 0]", 0));
    let runs = || {
        let ran = w.fake.ran.lock().unwrap();
        ["0.run", "0b.run"].map(|end| ran.iter().filter(|c| c.id.contains(&format!(".again{end}"))).count())
    };
    let book = format!("chance.{}", w.ctx.settings.project);
    let known = |passed: u32| json!({"FAIL: test_door.py (exit #)": {"failed": 4, "passed": passed, "at": andaime_store::now_ms()}});

    // Nobody else ever had it: it is this change's.
    let task = another_task_that_changed(&w, "first", &["first.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, runs()), (TaskState::SentBack, [1, 0]));

    w.store.set_meta(&book, &known(1).to_string()).await.unwrap();
    let task = another_task_that_changed(&w, "second", &["second.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, runs()), (TaskState::Merged, [2, 1]));
    let now: serde_json::Value = serde_json::from_str(&w.store.meta(&book).await.unwrap().unwrap()).unwrap();
    let door = &now["FAIL: test_door.py (exit #)"];
    assert_eq!((&door["passed"], &door["failed"]), (&json!(2), &json!(4)), "it fails by chance: {door}");

    *w.fake.third_answer.lock().unwrap() = None;
    w.store.set_meta(&book, &known(1).to_string()).await.unwrap();
    let task = another_task_that_changed(&w, "third", &["third.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, runs()), (TaskState::SentBack, [3, 2]));
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("three times on the same files"), "{reason}");
}
