//! Whole updates on a made-up machine: real files in a temporary folder, and a worker whose
//! binaries say in plain text how they behave. Its clock moves only when the updater sleeps.

mod broken_off;
mod refused;
mod works;

use super::journal::{ABANDONED_FILE, JOURNAL_FILE};
#[cfg(unix)]
use super::result::RESULT_FILE;
use super::*;
use crate::identity::mark_of;
use crate::manifest::sign_release;
use crate::{Identity, SecretKey, Staging};
use std::cell::Cell;
use std::panic::resume_unwind;
use std::sync::LazyLock;
use std::time::Duration;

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
