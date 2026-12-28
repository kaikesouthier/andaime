//! Whole updates on a made-up machine: real files in a temporary folder, and a worker whose
//! binaries say in plain text how they behave. Its clock moves only when the updater sleeps.

use super::*;
use crate::identity::mark_of;
use crate::manifest::sign_release;
use crate::{SecretKey, Staging};
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::LazyLock;

const OLD: u64 = 1_000;
const NEW: u64 = 2_000;

/// What goes wrong at one step of an update.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The updater is killed there.
    Stop,
    /// That one change to the disk fails.
    Fail,
    /// From there on the disk is full: whatever needs space fails, renames and removals work.
    Full,
}

/// The unwinding of a killed updater. (No panic: it is part of the test.)
struct Stopped;

type Meanwhile = Box<dyn Fn()>;

struct Process {
    binary: Vec<u8>,
    since: Duration,
    invocation: String,
    connected: bool,
}

struct Fake {
    paths: Paths,
    clock: Duration,
    process: Option<Process>,
    starts: u32,
    crashes: u32,
    steps: usize,
    fault: Option<(usize, Fault)>,
    /// Every change so far.
    log: Vec<&'static str>,
    /// Runs right before a change.
    meanwhile: Option<(&'static str, Meanwhile)>,
}

impl Fake {
    fn start(&mut self) {
        self.starts += 1;
        let binary = fs::read(&self.paths.binary).unwrap();
        self.process =
            Some(Process { binary, since: self.clock, invocation: format!("run{}", self.starts), connected: false });
    }

    /// Lets the worker do what it would have done by now.
    fn catch_up(&mut self) {
        let Some(process) = &mut self.process else { return };
        let up = self.clock.saturating_sub(process.since).as_secs();
        let does = |what: &str| String::from_utf8_lossy(&process.binary).contains(what);
        if (does("[connects]") || does("[connects, then crashes]")) && up >= 2 && !process.connected {
            process.connected = true;
            let build = Identity::find(&process.binary[..]).unwrap().unwrap().unwrap().build;
            Staging::new(&self.paths.worker_data).mark_healthy(build, &process.invocation).unwrap();
        }
        if (does("[crashes]") && up >= 1) || (does("[connects, then crashes]") && up >= 4) {
            self.crashes += 1;
            self.start();
        }
    }

    fn step(&mut self, writes: bool) -> io::Result<()> {
        self.steps += 1;
        match self.fault {
            Some((at, Fault::Stop)) if at == self.steps => resume_unwind(Box::new(Stopped)),
            Some((at, Fault::Fail)) if at == self.steps => Err(io::Error::other("the disk failed")),
            Some((at, Fault::Full)) if at <= self.steps && writes => Err(io::ErrorKind::StorageFull.into()),
            _ => Ok(()),
        }
    }
}

impl Machine for Fake {
    fn restart_worker(&mut self) -> Result<(), String> {
        self.crashes = 0;
        self.start();
        Ok(())
    }

    fn worker_state(&mut self) -> Result<UnitState, String> {
        self.catch_up();
        let process = self.process.as_ref().ok_or("nothing runs")?;
        Ok(UnitState { active: true, failed: false, crashes: self.crashes, invocation: process.invocation.clone() })
    }

    fn try_out(&mut self, binary: &Path) -> Result<(), String> {
        let text = fs::read(binary).unwrap();
        if String::from_utf8_lossy(&text).contains("[does not start]") { Err("bad ELF".into()) } else { Ok(()) }
    }

    fn now(&self) -> Duration {
        self.clock
    }

    fn sleep(&mut self, time: Duration) {
        self.clock += time;
        self.catch_up();
        // Only being killed can happen here: the disk is not touched.
        if matches!(self.fault, Some((_, Fault::Stop))) {
            self.step(false).unwrap_or_default();
        }
    }

    fn before(&mut self, change: &'static str) -> io::Result<()> {
        self.log.push(change);
        if let Some((at, run)) = &self.meanwhile
            && *at == change
        {
            run();
        }
        self.step(change.starts_with("write") || change.starts_with("copy"))
    }
}

struct Bench {
    dir: tempfile::TempDir,
    paths: Paths,
    /// How many requests it staged.
    requests: Cell<u32>,
}

/// The owner's key and a stranger's, made once: closing a key file to others takes Windows a while.
static KEYS: LazyLock<[SecretKey; 2]> = LazyLock::new(|| {
    let dir = tempfile::tempdir().unwrap();
    ["owner", "stranger"].map(|name| SecretKey::create(&dir.path().join(name)).unwrap())
});

fn owner() -> &'static SecretKey {
    &KEYS[0]
}

fn stranger() -> &'static SecretKey {
    &KEYS[1]
}

fn binary(build: u64, does: &str) -> Vec<u8> {
    let own = Identity::own();
    let identity = Identity { version: format!("0.0.{build}"), commit: "abc1234".into(), build, ..own };
    [does.as_bytes(), &mark_of(&identity)].concat()
}

impl Bench {
    /// A machine that runs the old version.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let paths = Paths {
            binary: at("bin/andaime"),
            updater: at("lib/updater"),
            public_key: at("release.pub"),
            worker_data: at("worker"),
            state: at("state"),
        };
        for folder in ["bin", "lib", "worker"] {
            fs::create_dir(at(folder)).unwrap();
        }
        fs::write(&paths.binary, binary(OLD, "[old]")).unwrap();
        fs::write(&paths.updater, binary(OLD, "[old]")).unwrap();
        files::replace(&paths.public_key, owner().public().to_string().as_bytes(), 0o644).unwrap();
        Self { dir, paths, requests: Cell::new(0) }
    }

    fn machine(&self) -> Fake {
        let mut fake = Fake {
            paths: self.paths.clone(),
            clock: Duration::from_secs(1_000),
            process: None,
            starts: 0,
            crashes: 0,
            steps: 0,
            fault: None,
            log: Vec::new(),
            meanwhile: None,
        };
        fake.start();
        fake
    }

    /// The worker's part: puts a release in the staging folder. `alter` changes what lies there
    /// before the request appears.
    fn stage_altered(&self, signer: &SecretKey, bytes: &[u8], alter: impl Fn(&Path)) {
        self.requests.set(self.requests.get() + 1);
        self.stage_as(&format!("op-{}", self.requests.get()), signer, bytes, alter);
    }

    fn stage_as(&self, request: &str, signer: &SecretKey, bytes: &[u8], alter: impl Fn(&Path)) {
        let out = tempfile::tempdir_in(self.dir.path()).unwrap();
        let built = out.path().join("built");
        fs::write(&built, bytes).unwrap();
        let release = sign_release(signer, &built, &out.path().join("release"), NEW * 10).unwrap();
        let staging = Staging::new(&self.paths.worker_data);
        staging.begin(&release.manifest_bytes, &release.signature).unwrap();
        fs::copy(&release.binary, staging.partial()).unwrap();
        alter(&self.paths.worker_data.join("update"));
        staging.commit(request).unwrap();
    }

    fn stage(&self, build: u64, does: &str) {
        self.stage_altered(owner(), &binary(build, does), |_| {});
    }

    fn run(&self, machine: &mut Fake) -> Result<Option<Report>, ReleaseError> {
        #[cfg(unix)]
        let key_owner = std::os::unix::fs::MetadataExt::uid(&fs::metadata(self.dir.path()).unwrap());
        #[cfg(not(unix))]
        let key_owner = 0;
        let limits = Limits { settle: Duration::from_secs(3), ..Limits::default() };
        Updater { paths: &self.paths, limits, machine, key_owner }.run()
    }

    fn installed(&self) -> Vec<u8> {
        fs::read(&self.paths.binary).unwrap()
    }

    fn has_journal(&self) -> bool {
        self.paths.state.join(JOURNAL_FILE).exists()
    }

    fn has_request(&self) -> bool {
        self.paths.worker_data.join("update/staged").exists()
    }

    /// What must hold whenever the updater has finished.
    #[track_caller]
    fn assert_sound(&self, machine: &Fake, what: &str) {
        let running = &machine.process.as_ref().unwrap().binary;
        assert_eq!(*running, self.installed(), "{what}: the worker runs what is installed");
        assert!(!self.has_journal() && !self.has_request(), "{what}: nothing starts the unit again");
        assert!(!beside(&self.paths.binary, "new").exists(), "{what}: no copy is left");
        let updater = Identity::of_file(&self.paths.updater).unwrap().unwrap();
        assert!([OLD, NEW].contains(&updater.build), "{what}: the updater is whole");
    }
}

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
