use super::*;
use crate::run::RunSettings;
use crate::run::plan::testkit::Kit;
use std::sync::Arc;

#[test]
fn a_line_says_how_long_its_part_took() {
    for (line, ms) in [
        ("TIME: tests/test_a5.py 145.20s", 145_200),
        ("  Ran 450 tests in 217.044s", 217_044),
        ("PASS src/cart.test.ts (5.2 s)", 5_200),
        ("test pays_once ... ok [850 ms]", 850),
        ("built in 2m13s", 133_000),
        ("built in 2m 13.5s.", 133_500),
        ("took 3 min 5 s", 185_000),
        ("took 3 minutes", 180_000),
        ("step 2 of 3: 0.01s, then 12 seconds", 12_000),
    ] {
        assert_eq!(spent(line), Some(ms), "{line}");
    }
    for line in ["", "ok 12 passed", "listening on 3000", "a cable of 5 m", "v1.2.3 is out", "s 5", "1.2.3s"] {
        assert_eq!(spent(line), None, "{line}");
    }
}

#[test]
fn the_longest_parts_come_first_without_the_whole_and_what_is_no_matter() {
    let output = "TIME: a 0.2s\nTIME: b 140.8s\nTIME: b 140.8s\nTIME: c 339s\nnothing\nTOTAL: 499s\n";
    assert_eq!(slowest(output, 500_000), ["TIME: c 339s", "TIME: b 140.8s"]);
    let many: String = (100..200).map(|n| format!("part{n} {n}s\n")).collect();
    let parts = slowest(&many, 500_000);
    assert_eq!((parts.len(), parts.first().map(String::as_str)), (PARTS, Some("part199 199s")));
    assert_eq!(
        (spelled(504_000), spelled(240_000), spelled(9_600)),
        ("8 min 24 s".into(), "4 min".into(), "10 s".into())
    );
}

async fn kit() -> Kit {
    let mut kit = Kit::new().await;
    let check = |name: &str| Check { name: name.into(), command: format!("sh ./{name}.sh"), ..Check::default() };
    let settings = RunSettings { checks: vec![check("ci"), check("lint")], ..(*kit.ctx.settings).clone() };
    kit.ctx.settings = Arc::new(settings);
    kit
}

async fn tasks(kit: &Kit) -> Vec<TaskRow> {
    let mut tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    tasks.retain(|t| t.data.created_by == FOR_PACE);
    tasks
}

async fn passed(kit: &Kit, name: &str, secs: u64, times: usize) {
    for _ in 0..times {
        note(&kit.ctx, name, secs * 1000, &ToolOutput::ok("TIME: the panel is built 140.10s")).await;
    }
}

#[tokio::test]
async fn what_takes_minutes_is_known_also_after_its_task() {
    let kit = kit().await;
    assert!(slow(&kit.ctx).await.is_empty());
    passed(&kit, "lint", 20, 3).await;
    passed(&kit, "ci", 900, 1).await;
    assert_eq!(slow(&kit.ctx).await, ["ci"]);
    let forgets = |book: &mut Book| {
        let ci = book.get_mut("ci").unwrap();
        (ci.runs, ci.before) = (Vec::new(), vec![900_000]);
    };
    change(&kit.ctx, forgets).await.unwrap();
    assert_eq!(slow(&kit.ctx).await, ["ci"], "no run is known since");
    passed(&kit, "ci", 60, 3).await;
    assert!(slow(&kit.ctx).await.is_empty(), "the task made it faster");
}

#[tokio::test]
async fn a_slow_check_becomes_one_task_at_a_time_and_is_measured_anew_after_it() {
    let kit = kit().await;
    passed(&kit, "ci", 504, RUNS - 1).await;
    passed(&kit, "lint", 20, RUNS).await;
    passed(&kit, "gone", 900, RUNS).await;
    go(&kit.ctx).await.unwrap();
    assert!(tasks(&kit).await.is_empty(), "too few runs of `ci`, `lint` is quick, and there is no `gone`");

    passed(&kit, "ci", 1020, 1).await;
    go(&kit.ctx).await.unwrap();
    go(&kit.ctx).await.unwrap();
    let first = tasks(&kit).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].title, "Make the check `ci` faster: it takes 8 min 24 s");
    let says = &first[0].data.description;
    for what in ["last 6 runs", "17 min at most", "`sh ./ci.sh`", "- `TIME: the panel is built 140.10s`", "under 4 min"]
    {
        assert!(says.contains(what), "{what}: {says}");
    }

    // It is merged: only what runs from now on counts.
    passed(&kit, "ci", 504, RUNS).await;
    kit.ctx.store.set_task_state(&first[0].id, TaskState::Merged, None).await.unwrap();
    go(&kit.ctx).await.unwrap();
    assert_eq!(tasks(&kit).await.len(), 1);
    passed(&kit, "ci", 200, RUNS).await;
    go(&kit.ctx).await.unwrap();
    assert_eq!(tasks(&kit).await.len(), 1, "it is fast enough now");

    // It grows again, and what does not help is not asked for for ever.
    for n in 2..=TELLS + 1 {
        passed(&kit, "ci", 600, KEPT).await;
        go(&kit.ctx).await.unwrap();
        let tasks = tasks(&kit).await;
        assert_eq!(tasks.len(), usize::try_from(n.min(TELLS)).unwrap());
        for task in &tasks {
            kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
        }
        go(&kit.ctx).await.unwrap();
    }

    // Half a day later it is, and whoever does it hears what the others brought.
    passed(&kit, "ci", 480, KEPT).await;
    change(&kit.ctx, |book| book.get_mut("ci").unwrap().at -= REST_MS).await.unwrap();
    go(&kit.ctx).await.unwrap();
    let tasks = tasks(&kit).await;
    assert_eq!(tasks.len(), usize::try_from(TELLS + 1).unwrap());
    let says = &tasks.last().unwrap().data.description;
    assert!(says.contains("asked for 3 times before when it took 8 min 24 s, then 10 min, then 10 min."), "{says}");
    assert!(!first[0].data.description.contains("before when"), "{}", first[0].data.description);
}

#[tokio::test]
async fn what_a_check_left_running_is_told_and_is_none_of_its_parts() {
    let kit = kit().await;
    let left = |more: &str| format!("TIME: the panel is built 140.10s\nok\n{LEFT_RUNNING}{more}]\n");
    let greedy = "; the greediest of them: next-server (v1) (562 s of processor time, 4727 MB)";
    for (more, named) in [(greedy, true), ("", false)] {
        for _ in 0..RUNS {
            note(&kit.ctx, "ci", 900_000, &ToolOutput::ok(left(more))).await;
        }
        let book: Book =
            serde_json::from_str(&kit.ctx.store.meta(&book_key(&kit.ctx)).await.unwrap().unwrap()).unwrap();
        assert_eq!(book["ci"].parts, ["TIME: the panel is built 140.10s"]);
        let ci = kit.ctx.settings.checks.iter().find(|c| c.name == "ci").unwrap();
        let says = told(ci, 900_000, &book["ci"]);
        let tells = says.contains("had to be killed: `next-server (v1) (562 s of processor time, 4727 MB)`");
        assert_eq!(tells, named, "{says}");
    }
}

#[tokio::test]
async fn one_that_was_put_behind_others_keeps_nobody_from_being_asked() {
    let kit = kit().await;
    passed(&kit, "ci", 504, RUNS).await;
    go(&kit.ctx).await.unwrap();
    let first = tasks(&kit).await[0].id.clone();
    kit.ctx.store.set_task_state(&first, TaskState::Waiting, None).await.unwrap();
    go(&kit.ctx).await.unwrap();
    assert_eq!(tasks(&kit).await.len(), 1, "it is measured anew first");
    passed(&kit, "ci", 504, RUNS).await;
    go(&kit.ctx).await.unwrap();
    go(&kit.ctx).await.unwrap();
    assert_eq!(tasks(&kit).await.len(), 2);
}

/// Seen live: a check of a quarter of an hour ran twice more for each test that failed.
#[tokio::test]
async fn one_that_always_runs_in_full_is_asked_to_run_what_failed_alone() {
    for (command, asked) in [("make test", true), ("make test ONLY=\"$CHECK_ONLY\"", false)] {
        let mut kit = kit().await;
        let check = Check { name: "ci".into(), command: command.into(), ..Check::default() };
        kit.ctx.settings = Arc::new(RunSettings { checks: vec![check], ..(*kit.ctx.settings).clone() });
        passed(&kit, "ci", 504, RUNS).await;
        go(&kit.ctx).await.unwrap();
        let says = tasks(&kit).await.remove(0).data.description;
        assert_eq!(says.contains("`CHECK_ONLY`, a list of test files"), asked, "{says}");
    }
}

#[test]
fn a_check_that_does_not_name_its_parts_is_asked_to() {
    let check = Check { name: "ci".into(), command: "make test".into(), ..Check::default() };
    let text = told(&check, 300_000, &Pace { runs: vec![300_000; RUNS], ..Pace::default() });
    assert!(text.contains("the last line says which part it was") && text.contains("`set -e`"), "{text}");
    assert!(text.contains("Have it print that first") && !text.contains("in its own words"), "{text}");
}

#[test]
fn a_run_that_failed_ran_all_its_tests_if_it_says_so() {
    let seen = |text: &str, cut: bool| Seen::of(&ToolOutput { truncated: cut, ..ToolOutput::ok(text) });
    let (cargo, one) = ("test result: ok. 90 passed; 0 failed", "test result: FAILED. 89 passed; 1 failed");
    let docs = "test result: ok. 4 passed; 0 failed";
    let whole = seen(&format!("{cargo}\n{docs}"), false).unwrap();
    assert!(seen(&format!("{one}\n{docs}"), false).unwrap().is_all_of(whole));
    assert!(!seen(one, false).unwrap().is_all_of(whole), "it stopped at the first that failed");
    assert_eq!(seen("FAIL: a_test.py", false), None);
    // Of a long output the start and the end are there, and what failed takes some of the room.
    let whole = seen(&format!("{cargo}\n{cargo}\n{docs}"), true).unwrap();
    assert!(seen(&format!("{one}\n{one}\n{docs}"), true).unwrap().is_all_of(whole));
    assert!(!seen(&format!("{one}\n{docs}"), true).unwrap().is_all_of(whole), "half of it is missing");
    let early = format!("{cargo}\n{cargo}\ntest result: FAILED. 1 passed; 1 failed");
    assert!(!seen(&early, true).unwrap().is_all_of(whole), "it ended in other tests");
}
