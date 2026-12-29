//! What fails on main too is not held against the writer.

use crate::link::{PROBE, shell_ok};
use crate::world::{World, check, gate, world};
use andaime_controller::run::{CacheMode, ControllerTool};
use andaime_store::{Preflight, PreflightState, TaskState};

/// Whose failure it is needs one run on main: a writer who repairs one thing after another does
/// not wait for the same answer each time.
#[tokio::test]
async fn main_is_not_asked_again_what_it_just_passed() {
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("lint", "lint all", true)], "").await;
    w.link.set_on_main("lint all", shell_ok("ok", 0));
    for (call, said) in [("builder-01.1.1.72", "a.py: unused json"), ("builder-01.1.1.73", "a.py: unused sys")] {
        w.link.set_command("lint all", shell_ok(&format!("{said}\n[exit code: 1]"), 1));
        let r = w.tool().call(&w.ctx, &w.caller(), call, &World::finish_args()).await;
        assert!(r.is_error && !r.end && r.content.contains(said), "{}", r.content);
        assert!(!r.content.contains("fails on"), "main passes it: {}", r.content);
    }
    assert_eq!(w.link.commands_at(&w.main), ["lint all"]);
}

/// A check that can run a part of its tests has main run those that failed. What main says of them is no word
/// about the others, and one that fails there too is not the writer's fault, whatever paths it prints.
#[tokio::test]
async fn main_is_asked_about_the_tests_that_failed_alone() {
    let quick = "run ${CHECK_ONLY:-all}";
    let on = |file: &str| format!("export CHECK_ONLY='{file}'\n{quick}");
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("quick", quick, true)], "").await;
    let file = w.bare.git(&["ls-tree", "--name-only", &w.main]).lines().next().unwrap().to_owned();
    let says = |dir: &str| format!("FAIL: {file} (exit 1)\n  File \"/tmp/{dir}/{file}\", line 3\n[exit code: 1]");
    w.link.set_command(quick, shell_ok(&says("tmp.aBc"), 1));
    for (call, on_main, goes_on) in [
        ("builder-01.1.1.74", shell_ok("ok", 0), false),
        ("builder-01.1.1.75", shell_ok("ok", 0), false),
        ("builder-01.1.1.76", shell_ok(&says("tmp.xYz"), 1), true),
    ] {
        w.link.set_on_main(&on(&file), on_main);
        let r = w.tool().call(&w.ctx, &w.caller(), call, &World::finish_args()).await;
        assert_eq!((r.is_error, r.end), (!goes_on, goes_on), "{}", r.content);
        assert!(goes_on || !r.content.contains("fails on"), "main passes it: {}", r.content);
    }
    assert_eq!(w.link.commands_at(&w.main), vec![on(&file); 3], "never all of it");
}

/// A check that fails on main in the same way is not the writer's fault: it hears nothing of it
/// and its work goes on to the gate.
#[tokio::test]
async fn what_main_already_fails_does_not_hold_the_writer() {
    let checks = vec![check("lint", "lint all", true), check("unit", "unit all", true)];
    let w = world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), checks, "cargo test").await;
    w.link.set_command("lint all", shell_ok("a.py:12: undefined name\nRan in 0.31s\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py:9: undefined name\nRan in 0.28s\n[exit code: 1]", 1));

    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.69", &World::finish_args()).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Gate, 0));
    let passed_on = task.data.preflight.unwrap();
    assert_eq!(passed_on.state, PreflightState::Unknown, "nothing here is a pass");
    assert_eq!(passed_on.detail, "main fails `lint` as well");
    let states: Vec<_> = passed_on.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(states, [("lint", "fail"), ("unit", "pass")], "the other checks still ran");
}

/// Where main fails a check in another way, part of the failure may be the writer's. The writer
/// hears it once, and the same commit goes on to the gate the next time.
#[tokio::test]
async fn a_failure_that_differs_from_mains_is_told_once() {
    let checks = vec![check("lint", "lint all", true), check("unit", "unit all", true)];
    let w = world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), checks, "cargo test").await;
    w.link.set_command("lint all", shell_ok("a.py: undefined name\nb.py: unused import\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));

    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.70", &World::finish_args()).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    let short: String = w.main.chars().take(8).collect();
    for part in ["`lint` failed", "b.py: unused import", "part of this may be yours", &short, "call `finish` again"] {
        assert!(r.content.contains(part), "{part} is missing in: {}", r.content);
    }
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Running, 0));
    let told = task.data.preflight.unwrap();
    assert_eq!((told.state, told.on_base.as_slice()), (PreflightState::Failed, &["lint".to_owned()][..]));

    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.71", &World::finish_args()).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    let passed_on = task.data.preflight.unwrap();
    assert_eq!(passed_on.state, PreflightState::Unknown, "nothing here is a pass");
    assert_eq!(passed_on.detail, "main fails `lint` as well");
    let states: Vec<_> = passed_on.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(states, [("lint", "fail"), ("unit", "pass")], "the other checks still ran");
    assert_eq!(w.link.commands_at(&w.main), ["lint all"], "main is asked once");
}

/// An agent cannot fetch: when main moved on from a commit that fails a check, the latest one is
/// merged into its branch for it, and it hears so.
#[tokio::test]
async fn the_writer_gets_the_main_that_may_have_the_repair() {
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("lint", "lint all", true)], "").await;
    w.link.set_command("lint all", shell_ok("b.py: unused import\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));
    let synced = || w.link.ids().into_iter().filter(|id| id.ends_with(".newmain")).collect::<Vec<_>>();
    let checked = || w.link.commands_run().len();
    let call = async |id: &str| w.tool().call(&w.ctx, &w.caller(), id, &World::finish_args()).await;

    let r = call("builder-01.1.1.75").await;
    assert!(r.is_error && r.content.contains("`lint` failed"), "{}", r.content);
    assert_eq!(synced(), Vec::<String>::new(), "main is the commit the branch started from");

    w.store.record_preflight(&w.task, "builder-01", &Preflight::default()).await.unwrap();
    w.bare.commit_file("main", &w.main, "a.py", "print('repaired')\n");
    let r = call("builder-01.1.1.76").await;
    assert!(r.is_error && r.content.contains("`lint` failed"), "{}", r.content);
    let before = checked();
    w.link.conflicts.lock().unwrap().push("a.py".into());
    let r = call("builder-01.1.1.77").await;
    assert!(r.is_error && r.content.contains("both changed: a.py"), "{}", r.content);
    assert_eq!(checked(), before, "nothing is checked that does not fit main");
    assert_eq!(synced(), ["builder-01.1.1.76.newmain", "builder-01.1.1.77.newmain"]);
}

/// Being told that main fails a check opens no door for the checks main passes.
#[tokio::test]
async fn a_broken_main_does_not_excuse_what_the_writer_broke() {
    let checks = vec![check("lint", "lint all", true), check("unit", "unit all", true)];
    let w = world(gate(true, false, 300, CacheMode::Off, None), checks, "cargo test").await;
    w.link.set_command("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));
    w.link.set_command("unit all", shell_ok("1 failed\n[exit code: 1]", 1));
    let call = async |id: &str| w.tool().call(&w.ctx, &w.caller(), id, &World::finish_args()).await;

    for id in ["builder-01.1.1.81", "builder-01.1.1.82"] {
        let r = call(id).await;
        assert!(r.is_error && r.content.contains("`unit` failed"), "{}", r.content);
        assert!(r.content.contains("Fix the failure") && !r.content.contains("may be yours"), "{}", r.content);
        let task = w.store.task(&w.task).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Running);
        assert_eq!(task.data.preflight.unwrap().on_base, ["lint"], "what main fails is not forgotten");
    }
}
