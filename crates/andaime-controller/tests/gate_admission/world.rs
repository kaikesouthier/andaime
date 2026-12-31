//! A run with tasks at the gate, and the scheduler over it.

use crate::bare::{Bare, git};
use crate::worker::{Fake, WorkerCfg};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{Gate, GateControl, GateExec, GateMetrics, GateScheduler};
use andaime_controller::run::repo;
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::UsageRole;
use andaime_store::{
    AttemptCarry, EnvIdentity, GateAttemptRow, GateBatchRow, LeaseMode, LeasePolicy, NewTask, Store, TaskData, TaskRow,
    TaskState,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) fake: Arc<Fake>,
    pub(super) bare: Bare,
    run_id: i64,
}

pub(super) async fn world(
    parallelism: u32,
    batch_size: u32,
    lease_policy: LeasePolicy,
    workers: Vec<WorkerCfg>,
    exclude_workers: &[&str],
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    git(&src, &home, &["add", "."]);
    git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let _main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home };
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks: vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 300,
            ..Check::default()
        }],
        clusters: Vec::new(),
        exclude_workers: exclude_workers.iter().map(|w| (*w).to_owned()).collect(),
        max_send_backs: 3,
        lease_policy,
        max_conflict_send_backs: 0,
        gate_parallelism: parallelism,
        gate_batch_size: batch_size,
        gate_per_worker: 1,
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: andaime_controller::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: andaime_agent::LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events, _) = broadcast::channel(4096);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: Arc::new(NoModels),
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone(), workers);
    World { _dir: dir, ctx, fake, bare, run_id }
}

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<andaime_agent::Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &andaime_core::Usage) {
    }

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

impl World {
    pub(super) fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    fn env_tag(&self, worker: &str) -> String {
        let info = self.fake.worker_info(worker).expect("worker info");
        EnvIdentity {
            project: "demo".into(),
            worker_id: info.id,
            boot_id: info.boot_id,
            os: info.os,
            arch: info.arch,
            shell_env_digest: info.shell_env_digest,
            toolchain_digest: String::new(),
        }
        .tag()
    }

    pub(super) async fn add_task(
        &self,
        key: &str,
        files: &[&str],
        file: &str,
        text: &str,
        lease_mode: LeaseMode,
    ) -> (String, String, i64) {
        let main = self.bare.rev("refs/heads/main");
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        let data = TaskData { files, lease_mode, ..TaskData::default() };
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: data.clone(),
        };
        let ids = self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap();
        let id = ids[0].clone();
        let branch = format!("task/{id}");
        let commit = self.bare.commit_file(&branch, &main, file, text);
        let mut data = data;
        data.branch = branch;
        assert!(self.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        let gate_id = self.ctx.store.gate_enter(self.run_id, &id).await.unwrap();
        (id, commit, gate_id)
    }

    /// Adds a task already Running under `builder-01` (not in the gate) with the given lease.
    pub(super) async fn add_running_task(&self, key: &str, files: &[&str], lease_mode: LeaseMode) -> String {
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        let data = TaskData { files, lease_mode, ..TaskData::default() };
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: data.clone(),
        };
        let ids = self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap();
        let id = ids[0].clone();
        assert!(self.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        id
    }

    pub(super) async fn task_state(&self, id: &str) -> TaskState {
        self.ctx.store.task(id).await.unwrap().unwrap().state
    }

    async fn task(&self, id: &str) -> TaskRow {
        self.ctx.store.task(id).await.unwrap().unwrap()
    }

    /// Adds a task for each of `keys` that changes a file of its own. Returns the tasks, their
    /// gate entries and the heads of their branches.
    pub(super) async fn add_tasks(&self, keys: &[&str]) -> (Vec<String>, Vec<i64>, Vec<String>) {
        let mut added = (Vec::new(), Vec::new(), Vec::new());
        for key in keys {
            let file = format!("{key}.txt");
            let (task, commit, entry) = self.add_task(key, &[&file], &file, "x\n", LeaseMode::Serial).await;
            added.0.push(task);
            added.1.push(entry);
            added.2.push(commit);
        }
        added
    }

    /// Whether every one of `tasks` is merged.
    pub(super) async fn merged(&self, tasks: &[String]) -> bool {
        for task in tasks {
            if self.task_state(task).await != TaskState::Merged {
                return false;
            }
        }
        true
    }

    /// The batches so far, the oldest first.
    pub(super) async fn batches(&self) -> Vec<GateBatchRow> {
        let mut batches = self.ctx.store.gate_batches_for_run(self.run_id).await.unwrap();
        batches.sort_by_key(|b| b.id);
        batches
    }

    /// The tasks a batch lands, in order.
    pub(super) async fn members(&self, batch: i64) -> Vec<String> {
        self.ctx.store.gate_batch_entries(batch).await.unwrap().into_iter().map(|e| e.task_id).collect()
    }

    pub(super) async fn claim_running_attempt(
        &self,
        gate_id: i64,
        slot: u32,
        worker: &str,
        tag: &str,
    ) -> GateAttemptRow {
        let entry = self.ctx.store.gate_row(gate_id).await.unwrap().unwrap();
        let task = self.task(&entry.task_id).await;
        let fp = repo::plan_fingerprint(&self.ctx.settings, &task);
        let env_tag = self.env_tag(worker);
        let dir = format!("gate-attempts/demo/{tag}");
        let branch = format!("gate/{}.{gate_id}.0.{tag}", task.id);
        self.ctx
            .store
            .claim_gate_attempt(gate_id, 0, slot, worker, &dir, &branch, &fp, &env_tag, AttemptCarry::default())
            .await
            .unwrap()
            .expect("claimed running attempt")
    }
}

pub(super) fn spawn_scheduler(w: &World) -> (JoinHandle<()>, Arc<GateMetrics>) {
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let fake = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let gate = Gate::with_control(w.ctx.clone(), fake, control, metrics.clone());
    let scheduler =
        GateScheduler::new(gate).with_cleanup_every(Duration::from_secs(3600)).with_gc_every(Duration::from_secs(3600));
    (tokio::spawn(scheduler.run()), metrics)
}

pub(super) async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // Only a hang takes this long: on a loaded machine git alone can take most of a minute.
    tokio::time::timeout(Duration::from_secs(150), async {
        loop {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}
