//! Updates that are killed, meet a broken disk or are begun twice.

use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Runs an update to a version that `does` this with `fault` at each of its steps in turn, and
/// checks after each that the machine is sound. Returns how many steps there were.
fn at_every_step(does: &str, fault: Fault, after: impl Fn(&Bench, &mut Fake, &str)) -> usize {
    let mut step = 1;
    loop {
        let bench = Bench::new();
        let mut machine = bench.machine();
        bench.stage(NEW, does);
        machine.fault = Some((step, fault));
        let result = catch_unwind(AssertUnwindSafe(|| bench.run(&mut machine)));
        if machine.steps < step {
            // The update was over before this step: every one has had its turn.
            assert!(result.is_ok_and(|r| r.is_ok()));
            return step - 1;
        }
        // Not only at the end: at every moment it is one of the two, whole.
        let installed = bench.installed();
        assert!([binary(OLD, "[old]"), binary(NEW, does)].contains(&installed), "{does}, {fault:?} at {step}");
        let what = format!("{does}, {fault:?} at {step} ({:?})", machine.log.last());
        after(&bench, &mut machine, &what);
        step += 1;
    }
}

/// Kills an update to a version that `does` this at every step, lets the next run take over, with
/// and without a reboot between them, and checks what is left.
fn killed_at_every_step(does: &str, works: bool) {
    for reboot in [false, true] {
        let steps = at_every_step(does, Fault::Stop, |bench, machine, what| {
            machine.fault = None;
            if reboot {
                // systemd starts whatever is installed.
                machine.start();
            }
            let waiting = bench.has_journal() || bench.has_request();
            let report = bench.run(machine).unwrap();
            assert_eq!(report.is_some(), waiting, "{what}");
            bench.assert_sound(machine, what);
            let build = Identity::of_file(&bench.paths.binary).unwrap().unwrap().build;
            assert!(works || build == OLD, "{what}: a broken version stays");
            if let Some(report) = report {
                assert_eq!(report.outcome == Outcome::Installed, build == NEW, "{what}: {}", report.reason);
            }
            assert_eq!(bench.run(machine).unwrap(), None, "{what}: over is over");
        });
        assert!(steps > 15, "{steps}");
    }
}

#[test]
fn an_update_killed_at_any_step_is_finished_or_undone_by_the_next_run() {
    killed_at_every_step("[connects]", true);
}

#[test]
fn an_update_to_a_broken_version_killed_at_any_step_is_undone_by_the_next_run() {
    killed_at_every_step("[crashes]", false);
}

/// Every step of an update whose disk has `fault`, for a version that works and one that does not.
fn a_broken_disk_leaves_a_working_machine(fault: Fault) {
    for does in ["[connects]", "[crashes]"] {
        at_every_step(does, fault, |bench, machine, what| {
            // systemd starts the unit again only while something is left to do.
            let mut runs = 1;
            while bench.has_journal() || bench.has_request() {
                runs += 1;
                assert!(runs <= 3 && matches!(fault, Fault::Fail), "{what}: it goes on and on");
                let _ = bench.run(machine);
            }
            machine.fault = None;
            let leftover = beside(&bench.paths.binary, "new");
            if leftover.exists() {
                // The removal is what failed. The next update writes over it.
                fs::remove_file(leftover).unwrap();
            }
            bench.assert_sound(machine, what);
            if does == "[crashes]" {
                assert_eq!(bench.installed(), binary(OLD, "[old]"), "{what}");
            }
            bench.stage(NEW + 1, "[connects]");
            assert_eq!(bench.run(machine).unwrap().unwrap().outcome, Outcome::Installed, "{what}");
        });
    }
}

#[test]
fn a_disk_that_fails_once_at_any_step_leaves_a_working_machine() {
    a_broken_disk_leaves_a_working_machine(Fault::Fail);
}

#[test]
fn a_disk_that_fills_up_at_any_step_leaves_a_working_machine() {
    a_broken_disk_leaves_a_working_machine(Fault::Full);
}

#[test]
fn an_update_killed_during_the_trial_again_and_again_is_undone() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.stage(NEW, "[hangs]");
    let mut kills = 0;
    while machine.fault.is_none() || bench.has_journal() {
        // Each run gets a minute, and none ever sees the end of the trial.
        machine.fault = Some((machine.steps + 60, Fault::Stop));
        let _ = catch_unwind(AssertUnwindSafe(|| bench.run(&mut machine)));
        kills += 1;
        assert!(kills < 10);
    }
    let report = read_report(&bench.paths.state).unwrap().unwrap();
    assert_eq!(report.outcome, Outcome::RolledBack);
    assert!(report.reason.contains("could not be finished"), "{}", report.reason);
    bench.assert_sound(&machine, "undone");
}

#[test]
fn a_new_version_already_at_work_is_not_restarted_when_the_updater_comes_back() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.stage(NEW, "[connects]");
    machine.meanwhile = Some(("write the result", Box::new(|| resume_unwind(Box::new(Stopped)))));
    assert!(catch_unwind(AssertUnwindSafe(|| bench.run(&mut machine))).is_err());
    machine.meanwhile = None;
    let starts = machine.starts;
    assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed);
    assert_eq!(machine.starts, starts, "its calls would have been lost");
}

#[test]
fn an_undo_that_cannot_succeed_is_given_up_after_a_few_runs() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.stage(NEW, "[crashes]");
    // Somebody deletes the kept binary.
    let kept = beside(&bench.paths.binary, "previous");
    machine.meanwhile = Some(("sync the new binary", Box::new(move || fs::remove_file(&kept).unwrap())));
    let mut runs = 0;
    while runs == 0 || bench.has_journal() {
        let report = bench.run(&mut machine).unwrap().unwrap();
        assert_eq!(report.outcome, Outcome::Failed);
        assert!(report.reason.contains("missing or damaged"), "{}", report.reason);
        runs += 1;
        // Fewer than the unit's start limit allows, or systemd would stop watching for good.
        assert!(runs < 10);
    }
    assert!(bench.paths.state.join(ABANDONED_FILE).exists());
    assert_eq!(bench.run(&mut machine).unwrap(), None);
    // A better version can still come.
    bench.stage(NEW + 1, "[connects]");
    assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed);
}

#[test]
fn a_failed_undo_is_retried_and_does_not_install_a_newly_staged_release() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.stage(NEW, "[crashes]");
    // Somebody deletes the kept binary: the version before cannot be put back.
    let kept = beside(&bench.paths.binary, "previous");
    machine.meanwhile = Some(("sync the new binary", Box::new(move || fs::remove_file(&kept).unwrap())));
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report.reason.contains("missing or damaged"), "{}", report.reason);
    assert!(bench.has_journal());
    assert_eq!(bench.installed(), binary(NEW, "[crashes]"));

    // A valid release is staged while the undo still fails. Every resumed run retries the undo,
    // leaves the journal where it is and does not touch the staged release; on the run that
    // gives up it is set aside, still without installing anything.
    bench.stage(NEW + 1, "[connects]");
    let mut failed = 0;
    while bench.has_journal() {
        let report = bench.run(&mut machine).unwrap().unwrap();
        assert_eq!(report.outcome, Outcome::Failed);
        assert!(report.reason.contains("missing or damaged"), "{}", report.reason);
        assert_eq!(report.request, "op-1", "the report is the failed update's");
        assert_eq!(bench.installed(), binary(NEW, "[crashes]"), "the staged release was not installed");
        assert!(bench.has_request(), "the staged request was left alone");
        failed += 1;
        assert!(failed < 10);
    }
    assert!(bench.paths.state.join(ABANDONED_FILE).exists());
    assert_eq!(bench.installed(), binary(NEW, "[crashes]"));
    assert!(bench.has_request(), "the staged request was left alone");

    // The documented recovery stands: once the journal is set aside, a newer release can come.
    assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed);
    assert_eq!(bench.installed(), binary(NEW + 1, "[connects]"));
}

#[test]
fn a_binary_installed_by_hand_during_the_trial_is_left_alone() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.stage(NEW, "[hangs]");
    machine.fault = Some((40, Fault::Stop));
    let _ = catch_unwind(AssertUnwindSafe(|| bench.run(&mut machine)));
    assert!(bench.has_journal());
    fs::write(&bench.paths.binary, binary(NEW + 7, "[by hand]")).unwrap();
    machine.fault = None;
    machine.start();
    let starts = machine.starts;
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert!(report.reason.contains("installed by hand"), "{}", report.reason);
    assert_eq!(bench.installed(), binary(NEW + 7, "[by hand]"));
    assert_eq!(machine.starts, starts);
    bench.assert_sound(&machine, "by hand");
}

#[test]
fn two_updaters_never_work_at_once() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.run(&mut machine).unwrap();
    bench.stage(NEW, "[connects]");
    let held = File::options().write(true).open(bench.paths.state.join(LOCK_FILE)).unwrap();
    held.lock().unwrap();
    let error = bench.run(&mut machine).unwrap_err().to_string();
    assert!(error.contains("another update is running"), "{error}");
    drop(held);
    assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed);
}

#[test]
fn a_journal_that_makes_no_sense_is_set_aside() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    fs::create_dir(&bench.paths.state).unwrap();
    fs::write(bench.paths.state.join(JOURNAL_FILE), "{").unwrap();
    assert_eq!(bench.run(&mut machine).unwrap(), None);
    assert!(!bench.has_journal());
    assert_eq!(bench.installed(), binary(OLD, "[old]"));
}
