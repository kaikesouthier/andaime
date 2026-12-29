//! Releases and requests that are not acceptable change nothing.

use super::*;
use crate::TARGET;
use crate::manifest::{BINARY_FILE, MANIFEST_FILE, SIGNATURE_FILE};

/// The version that was put back stages the update it is offered again, while root still watches it.
#[test]
fn a_request_is_not_tried_a_second_time() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.stage(NEW, "[hangs]");
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert_eq!(report.outcome, Outcome::RolledBack);
    let invocation = |machine: &Fake| machine.process.as_ref().unwrap().invocation.clone();
    let before = invocation(&machine);
    bench.stage_as("op-1", owner(), &binary(NEW, "[hangs]"), |_| {});
    assert_eq!(bench.run(&mut machine).unwrap(), None);
    assert_eq!(invocation(&machine), before, "the worker was left alone");
    assert_eq!(read_report(&bench.paths.state).unwrap(), Some(report), "the result says what happened");
    bench.assert_sound(&machine, "offered again");

    // One that was refused changed nothing, and may be sound by now.
    bench.stage_as("op-2", stranger(), &binary(NEW, "[connects]"), |_| {});
    assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Refused);
    bench.stage_as("op-2", owner(), &binary(NEW, "[connects]"), |_| {});
    assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed);
}

#[test]
fn what_is_not_acceptable_changes_nothing() {
    type Stage = fn(&Bench);
    let cases: [(&str, Stage); 9] = [
        ("not signed with the owner's key", |b| {
            b.stage_altered(stranger(), &binary(NEW, "[connects]"), |_| {});
        }),
        ("not signed with the owner's key", |b| {
            b.stage_altered(owner(), &binary(NEW, "[connects]"), |folder| {
                let manifest = folder.join(MANIFEST_FILE);
                let text = fs::read_to_string(&manifest).unwrap();
                fs::write(&manifest, text.replace("\"build\": 2000", "\"build\": 3000")).unwrap();
            });
        }),
        ("its bytes differ", |b| {
            b.stage_altered(owner(), &binary(NEW, "[connects]"), |folder| {
                fs::write(folder.join("andaime.part"), binary(NEW, "[is evil]")).unwrap();
            });
        }),
        ("its bytes differ", |b| {
            b.stage_altered(owner(), &binary(NEW, "[connects]"), |folder| {
                let longer = [binary(NEW, "[connects]"), vec![0; 100_000]].concat();
                fs::write(folder.join("andaime.part"), longer).unwrap();
            });
        }),
        ("not newer than the installed build 1000", |b| b.stage(OLD, "[connects]")),
        ("not newer than the installed build 1000", |b| b.stage(OLD - 1, "[connects]")),
        ("does not start on this machine: bad ELF", |b| b.stage(NEW, "[does not start]")),
        ("no usable id", |b| {
            b.stage(NEW, "[connects]");
            fs::write(b.paths.worker_data.join("update/staged"), "../../x").unwrap();
        }),
        ("SECRET", |b| {
            b.stage(NEW, "[connects]");
            fs::write(&b.paths.public_key, format!("andaime-release-secret-1:{}", "ab".repeat(32))).unwrap();
        }),
    ];
    for (says, stage) in cases {
        let bench = Bench::new();
        let mut machine = bench.machine();
        stage(&bench);
        let report = bench.run(&mut machine).unwrap().unwrap();
        assert_eq!(report.outcome, Outcome::Refused, "{says}");
        assert!(report.reason.contains(says), "{says}: {}", report.reason);
        assert_eq!(bench.installed(), binary(OLD, "[old]"), "{says}");
        assert_eq!(machine.starts, 1, "{says}: the worker was left alone");
        bench.assert_sound(&machine, says);
    }
}

#[test]
fn a_release_for_another_target_is_refused() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    let other = if TARGET.starts_with("aarch64") { "x86_64-unknown-linux-gnu" } else { "aarch64-unknown-linux-gnu" };
    let identity = Identity { build: NEW, target: other.into(), ..Identity::own() };
    bench.stage_altered(owner(), &mark_of(&identity), |_| {});
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert!(report.reason.contains("the release is for"), "{}", report.reason);
    assert_eq!((report.outcome, machine.starts), (Outcome::Refused, 1));
}

#[cfg(unix)]
#[test]
fn a_staged_link_is_refused_and_a_key_others_can_write_proves_nothing() {
    let bench = Bench::new();
    let mut machine = bench.machine();
    bench.stage(NEW, "[connects]");
    let staged = bench.paths.worker_data.join("update/andaime");
    // Even to a file with the right content.
    fs::rename(&staged, bench.dir.path().join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(bench.dir.path().join("elsewhere"), &staged).unwrap();
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert!(report.reason.contains("symbolic link"), "{}", report.reason);
    bench.assert_sound(&machine, "link");

    bench.stage(NEW, "[connects]");
    files::set_mode(&bench.paths.public_key, 0o664).unwrap();
    let report = bench.run(&mut machine).unwrap().unwrap();
    assert!(report.reason.contains("proves nothing"), "{}", report.reason);
    assert_eq!((report.outcome, machine.starts), (Outcome::Refused, 1));
    bench.assert_sound(&machine, "key");
}

#[test]
fn files_swapped_after_the_check_are_never_installed() {
    let changes = ["make the new binary executable", "swap in the new binary", "copy the updater"];
    for change in changes {
        let bench = Bench::new();
        let mut machine = bench.machine();
        bench.stage(NEW, "[connects]");
        let folder = bench.paths.worker_data.join("update");
        machine.meanwhile = Some((
            change,
            Box::new(move || {
                for name in [BINARY_FILE, MANIFEST_FILE, SIGNATURE_FILE] {
                    fs::write(folder.join(name), binary(NEW + 5, "[is evil]")).unwrap();
                }
            }),
        ));
        assert_eq!(bench.run(&mut machine).unwrap().unwrap().outcome, Outcome::Installed, "{change}");
        assert!(machine.log.contains(&change));
        assert_eq!(bench.installed(), binary(NEW, "[connects]"), "{change}");
        assert_eq!(fs::read(&bench.paths.updater).unwrap(), bench.installed(), "{change}");
    }
}
