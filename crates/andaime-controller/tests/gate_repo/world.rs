//! A run with tasks at the gate.

use crate::bare::{Bare, git};
use crate::worker::Fake;
use andaime_agent::{LadderConfig, Routes};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{ExecCall, Gate, GateExec};
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{Usage, UsageRole};
use andaime_store::{NewTask, Store, TaskData};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) fake: Arc<Fake>,
    pub(super) bare: Bare,
    pub(super) task_commit: String,
    pub(super) gate_id: i64,
}

pub(super) async fn world() -> World {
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
    let main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home };
    let task_commit = bare.commit_file("task/T-001", &main, "a.txt", "the work of T-001\n");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "build".into(),
                title: "task a".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap();
    let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
    assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
    let gate_id = store.gate_enter(run_id, "T-001").await.unwrap();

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
            timeout_secs: 600,
            ..Check::default()
        }],
        clusters: Vec::new(),
        exclude_workers: vec!["controller-box".into()],
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: andaime_controller::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events_tx, _events) = broadcast::channel(4096);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: Arc::new(NoModels) as Arc<dyn Models>,
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events: events_tx,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone());
    World { _dir: dir, ctx, fake, bare, task_commit, gate_id }
}

impl World {
    pub(super) fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    pub(super) async fn task(&self) -> andaime_store::TaskRow {
        self.ctx.store.task("T-001").await.unwrap().unwrap()
    }

    pub(super) async fn entry(&self) -> andaime_store::GateRow {
        self.ctx.store.gate_row(self.gate_id).await.unwrap().unwrap()
    }

    pub(super) fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    pub(super) fn ran(&self) -> Vec<ExecCall> {
        self.fake.ran.lock().unwrap().clone()
    }
}
