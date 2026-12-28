//! Updating workers over their own connection, whole: a real controller, real workers over mutual
//! TLS, and on each made-up machine the real `apply-update`, with only systemd replaced. The
//! machine's binary is a file that says which build it is; "running" it starts a worker in this
//! process that says it is that build. A proxy between them cuts or holds a download.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::hub::{Hub, Rollout, RolloutState, WorkerUpdate};
use andaime_controller::releases::Releases;
use andaime_controller::run::gate::{GateExec as _, HubExec};
use andaime_core::ToolOutput;
use andaime_pki::WorkerIdentity;
use andaime_release::apply::{Limits, Machine, Paths, UnitState, Updater};
use andaime_release::{Identity, Manifest, SecretKey, TARGET, sign_release};
use andaime_store::{AttemptCarry, GlobalRole, NewExec, NewTask, NewUser, Store, TaskData, WorkerState};
use andaime_worker::{UpdateSetup, WorkerConfig};
use serde_json::{Value, json};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(60);
const OLD: u64 = 1_000;
const NEW: u64 = 2_000;
/// Large enough that a download is under way for a while, and is told from the other connections.
const BINARY_BYTES: usize = 6 << 20;
const BROKEN: &str = "[never reaches the controller]";

/// A file that says it is this build, and `more`.
fn binary(version: &str, build: u64, more: &str) -> Vec<u8> {
    let mark = format!("andaime-build-mark-1|{version}|abc|{build}|{TARGET}|");
    let mut bytes = format!("{mark:192}{more}").into_bytes();
    bytes.resize(BINARY_BYTES, b'.');
    bytes
}

// ---- a worker's machine -----------------------------------------------------------------------------

/// The worker's unit.
#[derive(Default)]
struct Unit {
    process: Option<(CancellationToken, JoinHandle<()>)>,
    active: bool,
    starts: u32,
}

/// A machine with a worker: its files, its unit, and `andaime-update.path` watching for a release.
struct Vm {
    paths: Paths,
    cfg: WorkerConfig,
    unit: Mutex<Unit>,
    /// Its root takes its time with what is staged.
    root_waits: AtomicBool,
    off: CancellationToken,
}

impl Vm {
    /// Sets one up as `install-worker.sh --release-key` leaves it, and starts its worker.
    fn new(rig: &Rig, name: &str, token: String) -> Arc<Self> {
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

    fn installed(&self) -> u64 {
        Identity::of_file(&self.paths.binary).unwrap().unwrap().build
    }

    fn start(&self) {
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

    async fn stop(&self) {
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

    async fn turn_off(&self) {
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

// ---- the way between --------------------------------------------------------------------------------

/// What the proxy does with a connection that has brought the worker this many bytes: only a
/// download does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    Open,
    HoldAt(usize),
    /// Once.
    CutAt(usize),
}

struct Proxy {
    address: SocketAddr,
    controller: watch::Sender<SocketAddr>,
    link: watch::Sender<Link>,
    held: watch::Sender<bool>,
    /// Bytes brought to workers.
    brought: AtomicU64,
    cuts: AtomicU32,
}

impl Proxy {
    async fn start(controller: SocketAddr) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let this = Arc::new(Self {
            address: listener.local_addr().unwrap(),
            controller: watch::Sender::new(controller),
            link: watch::Sender::new(Link::Open),
            held: watch::Sender::new(false),
            brought: AtomicU64::new(0),
            cuts: AtomicU32::new(0),
        });
        let proxy = Arc::clone(&this);
        tokio::spawn(async move {
            while let Ok((worker, _)) = listener.accept().await {
                let proxy = Arc::clone(&proxy);
                tokio::spawn(async move { proxy.connection(worker).await });
            }
        });
        this
    }

    async fn connection(&self, worker: TcpStream) {
        let to = *self.controller.borrow();
        let Ok(controller) = TcpStream::connect(to).await else { return };
        let (mut from_worker, mut to_worker) = worker.into_split();
        let (mut from_controller, mut to_controller) = controller.into_split();
        let up = async {
            let _ = tokio::io::copy(&mut from_worker, &mut to_controller).await;
        };
        let down = async {
            let (mut brought, mut buffer) = (0, vec![0; 16 << 10]);
            while let Ok(n) = from_controller.read(&mut buffer).await {
                brought += n;
                let link = *self.link.borrow();
                match link {
                    Link::HoldAt(at) if brought >= at => {
                        self.held.send_replace(true);
                        self.link.subscribe().wait_for(|l| !matches!(l, Link::HoldAt(_))).await.unwrap();
                    }
                    Link::CutAt(at) if brought >= at => {
                        self.cuts.fetch_add(1, Ordering::SeqCst);
                        self.link.send_replace(Link::Open);
                        return;
                    }
                    _ => {}
                }
                if n == 0 || to_worker.write_all(&buffer[..n]).await.is_err() {
                    return;
                }
                self.brought.fetch_add(n as u64, Ordering::SeqCst);
            }
        };
        // Either side's end is the connection's.
        tokio::select! { () = up => {}, () = down => {} }
    }

    /// Waits until a download is held.
    async fn holds(&self) {
        let mut held = self.held.subscribe();
        tokio::time::timeout(PATIENCE, held.wait_for(|h| *h)).await.expect("no download was held").unwrap();
    }
}

// ---- the controller ---------------------------------------------------------------------------------

struct Rig {
    dir: tempfile::TempDir,
    public_key: PathBuf,
    key: SecretKey,
    proxy: Arc<Proxy>,
    /// `None` only while it restarts.
    ctl: Option<Controller>,
    shutdown: CancellationToken,
    vms: Vec<Arc<Vm>>,
}

async fn start(dir: &Path) -> (Controller, CancellationToken) {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.controller.release_key = dir.join("release.pub");
    let shutdown = CancellationToken::new();
    let cfg = cfg.validated().unwrap();
    (andaime_controller::start(cfg, Env::default(), shutdown.clone()).await.unwrap(), shutdown)
}

/// Waits until `ok` holds, checking again after every hub event.
async fn until(hub: &Hub, what: &str, ok: impl AsyncFn(&Hub) -> bool) {
    let mut events = hub.subscribe();
    let wait = async {
        while !ok(hub).await {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the hub closed while waiting for {what}"),
            }
        }
    };
    let waited = tokio::time::timeout(PATIENCE, wait).await;
    assert!(waited.is_ok(), "timed out waiting for {what}: {:?}", hub.rollout().await);
}

impl Rig {
    /// A controller with `workers` connected through the proxy, all on the old build.
    async fn new(workers: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::create(&dir.path().join("release.key")).unwrap();
        let public_key = dir.path().join("release.pub");
        fs::write(&public_key, key.public().to_string()).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&public_key, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let (ctl, shutdown) = start(dir.path()).await;
        let proxy = Proxy::start(ctl.worker_addr).await;
        let mut rig = Self { dir, public_key, key, proxy, ctl: Some(ctl), shutdown, vms: Vec::new() };
        for n in 1..=workers {
            let (_, token) = rig.post("/api/tokens", None, json!({"uses": 1, "ttl_hours": 1})).await;
            let vm = Vm::new(&rig, &format!("vm-{n}"), token["token"].as_str().unwrap().to_owned());
            rig.vms.push(vm);
            until(&rig.ctl().hub, "a new worker", async |h| h.live_workers().len() == n).await;
        }
        assert_eq!(rig.builds(), vec![OLD; workers]);
        rig
    }

    /// Signs a release and stores it, as `andaime release sign` and `add` do.
    fn release(&self, version: &str, build: u64, more: &str) -> Manifest {
        let built = self.dir.path().join(format!("built-{build}"));
        fs::write(&built, binary(version, build, more)).unwrap();
        let out = self.dir.path().join(format!("signed-{build}"));
        sign_release(&self.key, &built, &out, build).unwrap();
        Releases::new(&self.ctl().data_dir, &self.public_key).add(&out).unwrap()
    }

    /// The build each connected worker says it runs, by id.
    fn builds(&self) -> Vec<u64> {
        self.ctl().hub.live_workers().iter().map(|w| w.capabilities.build.build).collect()
    }

    async fn restart_controller(&mut self) {
        self.stop_controller().await;
        self.start_controller().await;
    }

    async fn start_controller(&mut self) {
        let (ctl, shutdown) = start(self.dir.path()).await;
        // It has another port now: the workers find it through the proxy.
        self.proxy.controller.send_replace(ctl.worker_addr);
        (self.ctl, self.shutdown) = (Some(ctl), shutdown);
    }

    async fn stop_controller(&mut self) {
        self.shutdown.cancel();
        tokio::time::timeout(PATIENCE, self.ctl.take().unwrap().join()).await.unwrap();
    }

    fn ctl(&self) -> &Controller {
        self.ctl.as_ref().unwrap()
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(self.ctl().ca_pem.as_bytes()).unwrap()])
            .build()
            .unwrap();
        let request = http.request(method, format!("https://127.0.0.1:{}{path}", self.ctl().panel_addr.port()));
        let request = match cookie {
            Some(cookie) => request.header("cookie", cookie),
            None => request.header("authorization", format!("Bearer {}", self.ctl().owner_token)),
        };
        let request = if let Some(body) = body { request.json(&body) } else { request };
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> Value {
        let (status, answer) = self.call(reqwest::Method::GET, path, None, None).await;
        assert_eq!(status, 200, "{path}: {answer}");
        answer
    }

    async fn post(&self, path: &str, cookie: Option<&str>, body: Value) -> (u16, Value) {
        self.call(reqwest::Method::POST, path, cookie, Some(body)).await
    }

    async fn update(&self, body: Value) {
        let (status, answer) = self.post("/api/updates", None, body).await;
        assert_eq!(status, 200, "{answer}");
    }

    /// The roll-out, once it has ended.
    async fn ended(&self) -> Rollout {
        until(&self.ctl().hub, "the end of the roll-out", async |h| {
            h.rollout().await.unwrap().is_some_and(|r| r.ended_at.is_some())
        })
        .await;
        self.ctl().hub.rollout().await.unwrap().unwrap()
    }

    async fn in_service(&self, worker: &str) {
        until(&self.ctl().hub, "the worker to be back in service", async |h| {
            let row = self.ctl().store.worker(worker).await.unwrap().unwrap();
            !row.draining && row.state == WorkerState::Online && h.live_workers().iter().any(|w| w.id == worker)
        })
        .await;
    }

    /// Asks the worker port for a release's binary with `vm`'s certificate.
    async fn fetch(&self, vm: &Vm, sha256: &str) -> Result<u16, reqwest::Error> {
        let identity = WorkerIdentity::load(&vm.paths.worker_data).unwrap().unwrap();
        let pem = format!("{}{}", identity.cert_pem, identity.key_pem);
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(self.ctl().ca_pem.as_bytes()).unwrap()])
            .identity(reqwest::Identity::from_pem(pem.as_bytes()).unwrap())
            .build()
            .unwrap();
        let url = format!("https://127.0.0.1:{}/v1/release/{sha256}", self.ctl().worker_addr.port());
        Ok(http.get(url).send().await?.status().as_u16())
    }

    async fn end(mut self) {
        for vm in &self.vms {
            vm.turn_off().await;
        }
        self.stop_controller().await;
    }
}

fn states(rollout: &Rollout) -> Vec<WorkerUpdate> {
    rollout.workers.iter().map(|w| w.state).collect()
}

fn texts(rollout: &Rollout) -> Vec<&str> {
    rollout.workers.iter().map(|w| w.text.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_good_release_reaches_two_workers_in_turn() {
    let rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");

    // Watches the whole time: never two at once, and the second only once the first is back.
    let (hub, mut events) = (Arc::clone(&rig.ctl().hub), rig.ctl().hub.subscribe());
    let watch = tokio::spawn(async move {
        let mut seen: Vec<Vec<WorkerUpdate>> = Vec::new();
        while events.recv().await.is_ok() || !hub.live_workers().is_empty() {
            let Some(rollout) = hub.rollout().await.unwrap() else { continue };
            if rollout.workers[1].state == WorkerUpdate::Updating {
                let first = &hub.live_workers()[0];
                assert!(!first.draining && first.capabilities.build.build == NEW);
            }
            if seen.last() != Some(&states(&rollout)) {
                seen.push(states(&rollout));
            }
            if rollout.ended_at.is_some() {
                break;
            }
        }
        seen
    });

    rig.update(json!({})).await;
    let (status, second) = rig.post("/api/updates", None, json!({})).await;
    assert_eq!(status, 409, "{second}");
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, rollout.build), (RolloutState::Done, NEW), "{rollout:?}");
    let order = watch.await.unwrap();
    for wrong in [WorkerUpdate::Updating, WorkerUpdate::Waiting] {
        assert!(!order.contains(&vec![wrong, WorkerUpdate::Updating]), "{order:?}");
    }
    assert_eq!(order.last().unwrap(), &[WorkerUpdate::Done, WorkerUpdate::Done]);

    assert_eq!(rig.builds(), [NEW, NEW]);
    for (vm, worker) in rig.vms.iter().zip(["w-01", "w-02"]) {
        assert_eq!(vm.installed(), NEW);
        rig.in_service(worker).await;
        assert!(!vm.paths.worker_data.join("update/andaime").exists(), "what was staged is gone");
        let ops = rig.ctl().hub.worker_operations(worker).await.unwrap();
        assert_eq!((ops[0]["kind"].as_str(), ops[0]["state"].as_str()), (Some("update"), Some("done")));
    }

    // Nothing is left to do, and the page says the same as the hub.
    let (status, again) = rig.post("/api/updates", None, json!({})).await;
    assert_eq!(status, 409, "{again}");
    let page = rig.get("/api/updates").await;
    assert_eq!((page["key"].as_bool(), page["rollout"]["state"].as_str()), (Some(true), Some("done")));
    assert_eq!(page["releases"][0]["sha256"], release.sha256);
    let audit = rig.ctl().store.audit_recent(10).await.unwrap();
    let row = audit.iter().find(|r| r.action == "worker.update").unwrap();
    assert!(row.detail.contains(&release.sha256), "{}", row.detail);

    // Both restarted for it, which is no news. One that goes away by itself is.
    let left = async || {
        let events = rig.ctl().store.recent_events(50).await.unwrap();
        events.into_iter().map(|e| e.title).filter(|title| title.contains("went offline")).collect::<Vec<_>>()
    };
    assert!(left().await.is_empty(), "{:?}", left().await);
    rig.vms[1].turn_off().await;
    until(&rig.ctl().hub, "it is gone", async |_| !left().await.is_empty()).await;
    assert_eq!(left().await, ["Worker w-02 went offline"]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn six_workers_get_it_one_first_and_then_three_at_a_time() {
    let rig = Rig::new(6).await;
    rig.release("0.1.0", NEW, "");
    let (hub, mut events) = (Arc::clone(&rig.ctl().hub), rig.ctl().hub.subscribe());
    let watch = tokio::spawn(async move {
        let mut most = 0;
        while !matches!(events.recv().await, Err(RecvError::Closed)) {
            let Some(rollout) = hub.rollout().await.unwrap() else { continue };
            let count = |state| states(&rollout).iter().filter(|s| **s == state).count();
            let under_way = count(WorkerUpdate::Updating);
            most = most.max(under_way);
            assert!(under_way <= if count(WorkerUpdate::Done) == 0 { 1 } else { 3 }, "{rollout:?}");
            let at_work = hub.live_workers().iter().filter(|w| !w.draining).count();
            assert!(at_work >= 3, "{at_work} at work: {rollout:?}");
            if rollout.ended_at.is_some() {
                break;
            }
        }
        most
    });
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, states(&rollout)), (RolloutState::Done, vec![WorkerUpdate::Done; 6]), "{rollout:?}");
    assert_eq!(watch.await.unwrap(), 3);
    assert_eq!(rig.builds(), [NEW; 6]);
    for vm in &rig.vms {
        assert_eq!(vm.unit.lock().unwrap().starts, 2, "each restarted once");
    }
    rig.end().await;
}

const RUNS_NEW: &str = "Runs 0.1.0 (build 2000)";
const INSTALLS: &str = "Installing: its machine checks the release and restarts the worker";
const CHECKS: &str = "Waits for its check to end";
const WAITS: &str = "Waits for its turn";

/// Six workers in the middle of an update: the first has the release, the second installs it for as
/// long as its root waits, the next two have a check that must end, and two have not started. Says
/// which checks they are, with those of the last two.
async fn in_the_middle(rig: &Rig) -> Vec<i64> {
    rig.release("0.1.0", NEW, "");
    let mut checks = Vec::new();
    for (n, worker) in (0..).zip(["w-03", "w-04", "w-05", "w-05", "w-06", "w-06"]) {
        checks.push(merge_check(&rig.ctl().store, worker, n).await);
    }
    rig.vms[1].root_waits.store(true, Ordering::SeqCst);
    rig.update(json!({})).await;
    still_in_the_middle(rig).await;
    checks
}

async fn still_in_the_middle(rig: &Rig) {
    until(&rig.ctl().hub, "the middle of the update", async |h| {
        texts(&h.rollout().await.unwrap().unwrap()) == [RUNS_NEW, INSTALLS, CHECKS, CHECKS, WAITS, WAITS]
    })
    .await;
}

/// One that is past stopping when another fails goes on, and is told of as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_stops_the_others_that_can_still_be_stopped() {
    let rig = Rig::new(6).await;
    in_the_middle(&rig).await;
    assert_eq!(rig.post("/api/workers/w-03/revoke", None, Value::Null).await.0, 200);
    let stopped = "Stopped before it was installed: w-03 failed";
    let not_started = "Not started: w-03 failed";
    until(&rig.ctl().hub, "the others to stop", async |h| {
        texts(&h.rollout().await.unwrap().unwrap())
            == [RUNS_NEW, INSTALLS, "The worker was revoked", stopped, not_started, not_started]
    })
    .await;
    let page = rig.get("/api/updates").await;
    assert_eq!(page["rollout"]["state"], "stopping", "one is still under way");

    rig.vms[1].root_waits.store(false, Ordering::SeqCst);
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, texts(&rollout)[1]), (RolloutState::Failed, RUNS_NEW), "{rollout:?}");
    for worker in ["w-02", "w-04", "w-05", "w-06"] {
        rig.in_service(worker).await;
    }
    assert_eq!(rig.builds(), [NEW, NEW, OLD, OLD, OLD]);
    let events = rig.ctl().store.recent_events(30).await.unwrap();
    for title in ["The update of worker w-03 failed", "Worker w-02 was updated"] {
        assert!(events.iter().any(|e| e.title == title), "the owner is told: {title}");
    }
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_ends_what_can_still_be_stopped() {
    let rig = Rig::new(6).await;
    in_the_middle(&rig).await;
    assert_eq!(rig.post("/api/updates/stop", None, Value::Null).await.0, 200);
    let stopped = "Stopped before it was installed";
    let not_started = "Not started: the update was stopped";
    until(&rig.ctl().hub, "the others to stop", async |h| {
        texts(&h.rollout().await.unwrap().unwrap()) == [RUNS_NEW, INSTALLS, stopped, stopped, not_started, not_started]
    })
    .await;
    rig.vms[1].root_waits.store(false, Ordering::SeqCst);
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, texts(&rollout)[1]), (RolloutState::Stopped, RUNS_NEW), "{rollout:?}");
    assert_eq!(rig.builds(), [NEW, NEW, OLD, OLD, OLD, OLD]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_reaches_every_download_under_way() {
    let rig = Rig::new(4).await;
    rig.release("0.1.0", NEW, "");
    // The first has its download behind it when the next ones are held.
    rig.vms[0].root_waits.store(true, Ordering::SeqCst);
    rig.update(json!({})).await;
    until(&rig.ctl().hub, "the first to install", async |h| texts(&h.rollout().await.unwrap().unwrap())[0] == INSTALLS)
        .await;
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.vms[0].root_waits.store(false, Ordering::SeqCst);
    until(&rig.ctl().hub, "two downloads", async |h| {
        texts(&h.rollout().await.unwrap().unwrap()).iter().filter(|t| t.starts_with("Downloading: ")).count() == 2
    })
    .await;
    assert_eq!(rig.post("/api/updates/stop", None, Value::Null).await.0, 200);
    let rollout = rig.ended().await;
    let stopped = "Stopped before it was installed";
    assert_eq!(texts(&rollout), [RUNS_NEW, stopped, stopped, "Not started: the update was stopped"]);
    for (vm, worker) in rig.vms[1..3].iter().zip(["w-02", "w-03"]) {
        rig.in_service(worker).await;
        assert!(!vm.paths.worker_data.join("update/andaime.part").exists(), "what had arrived is gone");
    }
    assert_eq!(rig.builds(), [NEW, OLD, OLD, OLD]);
    rig.proxy.link.send_replace(Link::Open);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_controller_restart_finds_every_worker_where_it_was() {
    let mut rig = Rig::new(6).await;
    let checks = in_the_middle(&rig).await;
    rig.restart_controller().await;
    still_in_the_middle(&rig).await;
    until(&rig.ctl().hub, "all to be back", async |h| h.live_workers().len() == 6).await;
    let rollout = rig.ctl().hub.rollout().await.unwrap().unwrap();
    let under_way = states(&rollout).iter().filter(|s| **s == WorkerUpdate::Updating).count();
    assert_eq!((rollout.state, under_way), (RolloutState::Running, 3), "{rollout:?}");

    rig.vms[1].root_waits.store(false, Ordering::SeqCst);
    for check in checks {
        rig.ctl().store.attempt_supersede(check, "done", "it ended", 0, 0, 0).await.unwrap().unwrap();
    }
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, texts(&rollout)), (RolloutState::Done, vec![RUNS_NEW; 6]), "{rollout:?}");
    for vm in &rig.vms {
        assert_eq!((vm.installed(), vm.unit.lock().unwrap().starts), (NEW, 2), "each restarted once");
    }
    rig.end().await;
}

/// The controller itself is often updated while its workers are: what the version before stored has
/// one worker under way, as `step`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_roll_out_of_the_version_before_is_finished() {
    let mut rig = Rig::new(4).await;
    let release = rig.release("0.1.0", NEW, "");
    rig.ctl().hub.drain("w-01", true).await.unwrap();
    rig.stop_controller().await;
    let worker = |id: &str, state: &str, text: &str| json!({"id": id, "state": state, "text": text});
    let before = json!({
        "id": "000001", "state": "running", "version": "0.1.0", "commit": "abc", "build": NEW,
        "sha256": release.sha256, "started_at": 1, "ended_at": null,
        "workers": [
            worker("w-01", "updating", "Downloading"),
            worker("w-02", "waiting", WAITS),
            worker("w-03", "waiting", WAITS),
            worker("w-04", "waiting", WAITS),
        ],
        "step": {
            "worker": "w-01", "request": "wup_before", "phase": "download", "drained_before": false,
            "known": {"problems": [], "count": 0}, "sandboxes": false,
        },
    });
    let store = Store::open(&rig.dir.path().join("controller/andaime.db")).await.unwrap();
    store.set_meta("update.rollout.000001", &before.to_string()).await.unwrap();
    store.close().await;
    rig.start_controller().await;

    let rollout = rig.ended().await;
    assert_eq!((rollout.id.as_str(), rollout.state), ("000001", RolloutState::Done), "{rollout:?}");
    assert_eq!(texts(&rollout), [RUNS_NEW; 4]);
    assert_eq!(rig.builds(), [NEW; 4]);
    rig.in_service("w-01").await;
    let ops = rig.ctl().hub.worker_operations("w-01").await.unwrap();
    assert_eq!((ops[0]["id"].as_str(), ops[0]["state"].as_str()), (Some("wup_before"), Some("done")));
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_release_is_undone_and_goes_no_further() {
    let rig = Rig::new(2).await;
    rig.release("0.1.0", NEW, BROKEN);
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Failed);
    assert_eq!(states(&rollout), [WorkerUpdate::Failed, WorkerUpdate::Skipped]);
    assert!(rollout.workers[0].text.contains("did not reach the controller"), "{rollout:?}");

    // Both work on with the version before.
    rig.in_service("w-01").await;
    assert_eq!(rig.builds(), [OLD, OLD]);
    assert_eq!((rig.vms[0].installed(), rig.vms[1].installed()), (OLD, OLD));
    assert_eq!(rig.vms[1].unit.lock().unwrap().starts, 1, "the second worker was left alone");
    let events = rig.ctl().store.recent_events(20).await.unwrap();
    assert!(events.iter().any(|e| e.title == "The update of worker w-01 failed"), "the owner is told");
    rig.end().await;
}

/// An agent left a folder that is no checkout: the doctor has complained since, and the worker
/// works. Neither a good release nor one that is undone changes that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_wrong_before_an_update_is_not_held_against_it() {
    let rig = Rig::new(1).await;
    fs::create_dir_all(rig.vms[0].cfg.workspace.join("agents/builder-01/scratch")).unwrap();
    let (_, report) = rig.post("/api/workers/w-01/doctor", None, Value::Null).await;
    assert!(report.to_string().contains("agents/builder-01/scratch: no usable git directory"), "{report}");

    rig.release("0.1.0", NEW, BROKEN);
    rig.update(json!({})).await;
    assert_eq!(rig.ended().await.state, RolloutState::Failed);
    rig.in_service("w-01").await;
    assert_eq!(rig.builds(), [OLD]);

    rig.release("0.1.0", NEW + 1, "");
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Done, "{rollout:?}");
    rig.in_service("w-01").await;
    assert_eq!(rig.builds(), [NEW + 1]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_goes_on_after_a_cut_and_holds_up_nothing() {
    let rig = Rig::new(1).await;
    let release = rig.release("0.1.0", NEW, "");
    let before = rig.proxy.brought.load(Ordering::SeqCst);
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({"worker": "w-01"})).await;
    rig.proxy.holds().await;

    // The download stands still, and the worker answers and reports as ever.
    let connected = rig.ctl().hub.live_workers()[0].clone();
    let (status, report) = rig.post("/api/workers/w-01/doctor", None, Value::Null).await;
    assert_eq!(status, 200, "{report}");
    until(&rig.ctl().hub, "progress to show", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text.starts_with("Downloading: ")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let now = rig.ctl().hub.live_workers()[0].clone();
    assert!(now.connected_secs >= connected.connected_secs + 2 && now.last_heartbeat_secs <= 2, "{now:?}");

    rig.proxy.link.send_replace(Link::CutAt(BINARY_BYTES * 3 / 4));
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Done, "{rollout:?}");
    assert_eq!((rig.vms[0].installed(), rig.proxy.cuts.load(Ordering::SeqCst)), (NEW, 1));
    let brought = rig.proxy.brought.load(Ordering::SeqCst) - before;
    assert!(brought < release.size * 5 / 4, "it started over: {brought} bytes for {}", release.size);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_controller_restart_in_the_middle_changes_nothing() {
    let mut rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");
    let before = rig.proxy.brought.load(Ordering::SeqCst);
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    rig.restart_controller().await;
    rig.proxy.link.send_replace(Link::Open);

    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Done, "{rollout:?}");
    assert_eq!(states(&rollout), [WorkerUpdate::Done, WorkerUpdate::Done]);
    assert_eq!(rig.builds(), [NEW, NEW]);
    let brought = rig.proxy.brought.load(Ordering::SeqCst) - before;
    assert!(brought < release.size * 9 / 4, "a download started over: {brought} bytes for 2 x {}", release.size);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_worker_gets_nothing_more_and_ends_the_roll_out() {
    let rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");
    assert_eq!(rig.fetch(&rig.vms[0], &release.sha256).await.unwrap(), 403, "before its turn");
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    assert_eq!(rig.fetch(&rig.vms[0], &release.sha256).await.unwrap(), 200, "at its turn");
    assert_eq!(rig.fetch(&rig.vms[0], &"ab".repeat(32)).await.unwrap(), 403, "another file");
    assert_eq!(rig.fetch(&rig.vms[1], &release.sha256).await.unwrap(), 403, "another worker");

    assert_eq!(rig.post("/api/workers/w-01/revoke", None, Value::Null).await.0, 200);
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Failed);
    assert_eq!(states(&rollout), [WorkerUpdate::Failed, WorkerUpdate::Skipped]);
    assert_eq!(rollout.workers[0].text, "The worker was revoked");
    assert!(!matches!(rig.fetch(&rig.vms[0], &release.sha256).await, Ok(200)), "a revoked worker");
    assert_eq!((rig.vms[0].installed(), rig.vms[1].installed()), (OLD, OLD));
    rig.proxy.link.send_replace(Link::Open);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_update_leaves_the_worker_as_it_was() {
    let rig = Rig::new(2).await;
    rig.release("0.1.0", NEW, "");
    assert_eq!(rig.post("/api/updates/stop", None, Value::Null).await.0, 409, "nothing to stop");
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    let (status, answer) = rig.post("/api/updates/stop", None, Value::Null).await;
    assert_eq!((status, answer["rollout"]["state"].as_str()), (200, Some("stopping")));
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Stopped, "{rollout:?}");
    assert_eq!(states(&rollout), [WorkerUpdate::Skipped, WorkerUpdate::Skipped]);
    rig.in_service("w-01").await;
    assert_eq!((rig.builds(), rig.vms[0].installed()), (vec![OLD, OLD], OLD));
    assert!(!rig.vms[0].paths.worker_data.join("update/andaime.part").exists(), "what had arrived is gone");
    rig.proxy.link.send_replace(Link::Open);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_an_admin_updates_workers() {
    let rig = Rig::new(1).await;
    rig.release("0.1.0", NEW, "");
    let user = async |name: &str, role| {
        let new =
            NewUser { id: name, username: name, display_name: name, email: None, global_role: role, metadata: "{}" };
        rig.ctl().store.create_user(new).await.unwrap();
        let session = format!("{name}-session");
        let ttl = Duration::from_secs(600);
        rig.ctl().store.create_session_for_user(name, &session, ttl, "password", "password").await.unwrap();
        format!("andaime_session={session}")
    };
    let member = user("member", GlobalRole::Member).await;
    let auditor = user("auditor", GlobalRole::Auditor).await;
    for (who, reads) in [(member.as_str(), 403), (auditor.as_str(), 200), ("andaime_session=nobody", 401)] {
        let changes = if reads == 401 { 401 } else { 403 };
        assert_eq!(rig.call(reqwest::Method::GET, "/api/updates", Some(who), None).await.0, reads, "{who}");
        assert_eq!(rig.post("/api/updates", Some(who), json!({})).await.0, changes, "{who}");
        assert_eq!(rig.post("/api/updates/stop", Some(who), json!({})).await.0, changes, "{who}");
    }
    assert_eq!(rig.ctl().hub.rollout().await.unwrap(), None);
    assert_eq!(rig.builds(), [OLD]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_is_not_set_up_works_on_and_is_left_out() {
    let rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");
    // As before `install-worker.sh --release-key`.
    let bare = &rig.vms[1];
    fs::remove_file(&bare.paths.updater).unwrap();
    bare.stop().await;
    bare.start();
    until(&rig.ctl().hub, "the worker to say so", async |h| {
        h.live_workers().iter().any(|w| w.id == "w-02" && !w.capabilities.build.updates)
    })
    .await;

    let (status, refused) = rig.post("/api/updates", None, json!({"worker": "w-02"})).await;
    assert_eq!(status, 409);
    assert!(refused["error"].as_str().unwrap().contains("needs a manual update once"), "{refused}");
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, rollout.workers.len()), (RolloutState::Done, 1), "{rollout:?}");
    assert_eq!(rig.builds(), [NEW, OLD]);
    let call = json!({"tool": "list", "input": {}, "wait": true});
    let (status, listed) = rig.post("/api/workers/w-02/exec", None, call).await;
    assert_eq!((status, listed["output"]["is_error"].as_bool()), (200, Some(false)), "{listed}");

    // And nobody goes back, whoever asks for it.
    let older = rig.release("0.1.0", OLD + 1, "");
    for body in [json!({"worker": "w-01", "sha256": older.sha256}), json!({"worker": "w-01", "sha256": release.sha256})]
    {
        assert_eq!(rig.post("/api/updates", None, body).await.0, 409);
    }
    rig.end().await;
}

/// Has the `n`th merge check run on `worker`, and says which it is.
async fn merge_check(store: &Store, worker: &str, n: u32) -> i64 {
    let run = store.current_run("p").await.unwrap().id;
    let task = NewTask {
        key: format!("change-{n}"),
        cluster: "core".into(),
        title: "A change".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let task = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
    let gate = store.gate_enter(run, &task).await.unwrap();
    let (dir, branch) = (format!("dir-{n}"), format!("branch-{n}"));
    let claimed =
        store.claim_gate_attempt(gate, 0, n, worker, &dir, &branch, "plan", "", AttemptCarry::default()).await;
    claimed.unwrap().unwrap().id
}

/// Moved to another worker, a check of a change or of main starts over: an update used to throw away up to a quarter
/// of an hour of each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_lets_the_checks_of_a_worker_end_first() {
    let rig = Rig::new(1).await;
    rig.release("0.1.0", NEW, "");
    let store = rig.ctl().store.clone();
    let attempt = merge_check(&store, "w-01", 0).await;
    let exec = HubExec::new(Arc::clone(&rig.ctl().hub));
    let walk = exec.keep("w-01");

    rig.update(json!({})).await;
    until(&rig.ctl().hub, "the update to wait for both", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text == "Waits for its 2 checks to end"
    })
    .await;
    drop(walk);
    until(&rig.ctl().hub, "the update to wait for the merge check", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text == "Waits for its check to end"
    })
    .await;
    assert!(!store.worker("w-01").await.unwrap().unwrap().draining, "what the check still needs can run there");
    assert_eq!(rig.vms[0].unit.lock().unwrap().starts, 1);

    store.attempt_supersede(attempt, "done", "it ended", 0, 0, 0).await.unwrap().unwrap();
    assert_eq!(rig.ended().await.state, RolloutState::Done);
    assert_eq!(rig.builds(), [NEW]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_waits_for_running_calls_and_leaves_a_drained_worker_drained() {
    let rig = Rig::new(1).await;
    rig.release("0.1.0", NEW, "");
    // A call the worker has and has not answered.
    let store = rig.ctl().store.clone();
    let call = NewExec {
        id: None,
        worker_id: "w-01".into(),
        tool: "list".into(),
        input: json!({}),
        cwd: None,
        timeout_secs: 600,
        requested_by: "owner".into(),
    };
    let call = store.create_exec(call).await.unwrap().0.id;
    assert!(store.mark_exec_sent(&call).await.unwrap());
    assert_eq!(rig.post("/api/workers/w-01/drain", None, json!({"on": true})).await.0, 200);

    rig.update(json!({})).await;
    until(&rig.ctl().hub, "the update to wait for the call", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text == "Waits for 1 running call to end"
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(rig.vms[0].unit.lock().unwrap().starts, 1);

    assert!(store.finish_exec(&call, &ToolOutput::ok("done"), 1).await.unwrap());
    assert_eq!(rig.ended().await.state, RolloutState::Done);
    assert_eq!(rig.builds(), [NEW]);
    assert!(store.worker("w-01").await.unwrap().unwrap().draining, "it was drained before");
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_takes_only_the_bytes_the_owner_signed() {
    let rig = Rig::new(1).await;
    let release = rig.release("0.1.0", NEW, "");
    // Someone on the controller puts another binary in its place, of the same size.
    let stored = rig.ctl().data_dir.join("releases").join(&release.sha256).join("andaime");
    fs::write(&stored, binary("0.1.0", NEW, "[someone else's]")).unwrap();
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Failed, "{rollout:?}");
    assert_eq!((rig.vms[0].installed(), rig.vms[0].unit.lock().unwrap().starts), (OLD, 1));
    rig.in_service("w-01").await;
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_away_at_its_turn_is_updated_when_it_comes_back() {
    let rig = Rig::new(2).await;
    rig.release("0.1.0", NEW, "");
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    rig.vms[1].stop().await;
    rig.proxy.link.send_replace(Link::Open);
    until(&rig.ctl().hub, "the roll-out to wait for the second worker", async |h| {
        h.rollout().await.unwrap().unwrap().workers[1].text == "Offline: waits for it to come back"
    })
    .await;
    rig.vms[1].start();
    let rollout = rig.ended().await;
    assert_eq!(states(&rollout), [WorkerUpdate::Done, WorkerUpdate::Done], "{rollout:?}");
    assert_eq!(rig.builds(), [NEW, NEW]);
    rig.end().await;
}
