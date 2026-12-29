//! A worker's machine: its files, its updater, and a systemd that starts it in this process.

use crate::rig::Rig;
use andaime_release::apply::{Limits, Machine, Paths, UnitState, Updater};
use andaime_release::{Identity, TARGET};
use andaime_worker::{UpdateSetup, WorkerConfig};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(super) const OLD: u64 = 1_000;
pub(super) const NEW: u64 = 2_000;
/// Large enough that a download is under way for a while, and is told from the other connections.
pub(super) const BINARY_BYTES: usize = 6 << 20;
pub(super) const BROKEN: &str = "[never reaches the controller]";

/// A file that says it is this build, and `more`.
pub(super) fn binary(version: &str, build: u64, more: &str) -> Vec<u8> {
    let mark = format!("andaime-build-mark-1|{version}|abc|{build}|{TARGET}|");
    let mut bytes = format!("{mark:192}{more}").into_bytes();
    bytes.resize(BINARY_BYTES, b'.');
    bytes
}

// ---- a worker's machine -----------------------------------------------------------------------------

/// The worker's unit.
#[derive(Default)]
pub(super) struct Unit {
    process: Option<(CancellationToken, JoinHandle<()>)>,
    active: bool,
    pub(super) starts: u32,
}

/// A machine with a worker: its files, its unit, and `andaime-update.path` watching for a release.
pub(super) struct Vm {
    pub(super) paths: Paths,
    pub(super) cfg: WorkerConfig,
    pub(super) unit: Mutex<Unit>,
    /// Its root takes its time with what is staged.
    pub(super) root_waits: AtomicBool,
    off: CancellationToken,
}

impl Vm {
    /// Sets one up as `install-worker.sh --release-key` leaves it, and starts its worker.
    pub(super) fn new(rig: &Rig, name: &str, token: String) -> Arc<Self> {
        let root = rig.dir.path().join(name);
        let paths = Paths {
            binary: root.join("bin/andaime"),
            updater: root.join("lib/updater"),
            public_key: rig.public_key.clone(),
            worker_data: root.join("data"),
            state: root.join("state"),
        };
        for path in [&paths.binary, &paths.updater] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, binary("0.1.0", OLD, "")).unwrap();
        }
        let cfg = WorkerConfig {
            controller: rig.proxy.address.to_string(),
            token: Some(token),
            data_dir: paths.worker_data.clone(),
            workspace: root.join("workspace"),
            name: name.to_owned(),
            labels: vec![],
            slots: 2,
            services_port: 0,
        };
        let vm = Arc::new(Self {
            paths,
            cfg,
            unit: Mutex::default(),
            root_waits: AtomicBool::new(false),
            off: CancellationToken::new(),
        });
        vm.start();
        tokio::spawn(Arc::clone(&vm).watch());
        vm
    }

    pub(super) fn installed(&self) -> u64 {
        Identity::of_file(&self.paths.binary).unwrap().unwrap().build
    }

    pub(super) fn start(&self) {
        let mut unit = self.unit.lock().unwrap();
        unit.starts += 1;
        unit.active = true;
        let identity = Identity::of_file(&self.paths.binary).unwrap().unwrap();
        if String::from_utf8_lossy(&fs::read(&self.paths.binary).unwrap()).contains(BROKEN) {
            return;
        }
        let setup = UpdateSetup { paths: self.paths.clone(), identity, invocation: Some(unit.starts.to_string()) };
        let (cfg, stop) = (self.cfg.clone(), CancellationToken::new());
        let running = stop.clone();
        let task = tokio::spawn(async move {
            // Ends with an error once it was revoked.
            let _ = andaime_worker::run_with(cfg, setup, running).await;
        });
        unit.process = Some((stop, task));
    }

    pub(super) async fn stop(&self) {
        let process = {
            let mut unit = self.unit.lock().unwrap();
            unit.active = false;
            unit.process.take()
        };
        if let Some((stop, task)) = process {
            stop.cancel();
            task.await.unwrap();
        }
    }

    /// `andaime-update.path` and `andaime-update.service`.
    async fn watch(self: Arc<Self>) {
        while !self.off.is_cancelled() {
            let wanted = [self.paths.worker_data.join("update/staged"), self.paths.state.join("journal.json")];
            if !self.root_waits.load(Ordering::SeqCst) && wanted.iter().any(|p| p.exists()) {
                let mut machine = Systemd { vm: Arc::clone(&self), started: std::time::Instant::now() };
                tokio::task::spawn_blocking(move || {
                    let paths = machine.vm.paths.clone();
                    let limits = Limits { health: Duration::from_secs(4), settle: Duration::from_millis(100) };
                    Updater { key_owner: owner(&paths.public_key), paths: &paths, limits, machine: &mut machine }
                        .run()
                        .unwrap();
                })
                .await
                .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(super) async fn turn_off(&self) {
        self.off.cancel();
        self.stop().await;
    }
}

#[cfg(unix)]
fn owner(path: &Path) -> u32 {
    std::os::unix::fs::MetadataExt::uid(&fs::metadata(path).unwrap())
}

#[cfg(not(unix))]
fn owner(_: &Path) -> u32 {
    0
}

struct Systemd {
    vm: Arc<Vm>,
    started: std::time::Instant,
}

impl Machine for Systemd {
    fn restart_worker(&mut self) -> Result<(), String> {
        let handle = tokio::runtime::Handle::current();
        handle.block_on(self.vm.stop());
        let _in_runtime = handle.enter();
        self.vm.start();
        Ok(())
    }

    fn worker_state(&mut self) -> Result<UnitState, String> {
        let unit = self.vm.unit.lock().unwrap();
        Ok(UnitState { active: unit.active, failed: false, crashes: 0, invocation: unit.starts.to_string() })
    }

    fn try_out(&mut self, _: &Path) -> Result<(), String> {
        Ok(())
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&mut self, _: Duration) {
        std::thread::sleep(Duration::from_millis(20));
    }
}
