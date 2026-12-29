//! A release that works stays, and one that does not is undone.

use super::*;

#[test]
fn a_good_release_is_installed_and_does_the_next_update() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    assert_eq!(bench.run(&mut machine).unwrap(), None);
    bench.stage(NEW, "[connects]");
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert_eq!((report.outcome, report.reason.as_str()), (Outcome::Installed, ""));
    assert_eq!((report.request.as_str(), report.build), ("op-1", Some(NEW)));
    assert_eq!(read_report(&bench.paths.state).unwrap(), Some(report));
    assert_eq!(bench.installed(), binary(NEW, "[connects]"));
    assert_eq!(fs::read(&bench.paths.updater).unwrap(), bench.installed());
    assert_eq!(fs::read(beside(&bench.paths.binary, "previous")).unwrap(), binary(OLD, "[old]"));
    bench.assert_sound(&machine, "installed");
    #[cfg(unix)]
    for (path, mode) in
        [(&bench.paths.binary, 0o755), (&bench.paths.updater, 0o755), (&bench.paths.state.join(RESULT_FILE), 0o644)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, mode, "{}", path.display());
    }

    // The next one goes on from there, and the one after may not go back.
    bench.stage(NEW + 1, "[connects]");
    assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed);
    bench.stage(NEW, "[connects]");
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert_eq!(report.outcome, Outcome::Refused);
    assert!(report.reason.contains("not newer than the installed build 2001"), "{}", report.reason);
}

#[test]
fn a_version_that_does_not_work_is_undone() {
    for (does, says, at_most) in [
        ("[crashes]", "keeps crashing", 30),
        ("[connects, then crashes]", "keeps crashing", 60),
        ("[hangs]", "did not reach the controller, and stay up, within 180 s", 200),
    ] {
        let bench = Bench::new();
        let mut machine = bench.machine();
        bench.stage(NEW, does);
        // A mark that an earlier try of the same build left proves nothing.
        Staging::new(&bench.paths.worker_data).mark_healthy(NEW, "run0").unwrap();
        let before = machine.clock;
        let report = bench.run(&mut machine).unwrap().unwrap();
        assert_eq!(report.outcome, Outcome::RolledBack, "{does}");
        assert!(report.reason.contains(says), "{does}: {}", report.reason);
        assert_eq!(bench.installed(), binary(OLD, "[old]"), "{does}");
        assert_eq!(fs::read(&bench.paths.updater).unwrap(), binary(OLD, "[old]"), "{does}");
        assert!((machine.clock - before).as_secs() <= at_most, "{does}: {:?}", machine.clock - before);
        bench.assert_sound(&machine, does);
        // It may be tried again: a controller that was down is no fault of the version.
        bench.stage(NEW, "[connects]");
        assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed, "{does}");
    }
}
