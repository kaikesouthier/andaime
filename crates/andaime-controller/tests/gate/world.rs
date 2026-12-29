//! A run with a task at the gate.

use crate::bare::{Bare, git};
use crate::models::{TestModels, models};
use crate::worker::Fake;
use andaime_agent::LadderConfig;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{Gate, GateExec};
use andaime_controller::run::{Check, Models, RunCtx, RunEvent, RunSettings};
use andaime_core::StreamEvent;
use andaime_provider::ProviderError;
use andaime_store::{NewTask, Store, TaskData};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) fake: Arc<Fake>,
    pub(super) bare: Bare,
    pub(super) events: broadcast::Receiver<RunEvent>,
    pub(super) models: Arc<TestModels>,
    pub(super) gate_id: i64,
    pub(super) task_commit: String,
}

/// Project `demo` with one commit on main; T-001 finished on `task/T-001` and in the gate;
/// T-002 waits for it.
pub(super) async fn world(audit: Option<Vec<Vec<Result<StreamEvent, ProviderError>>>>, max_send_backs: u32) -> World {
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
    let task_commit = bare.commit_on("task/T-001", &main, "work");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let new = |key: &str, deps: &[&str]| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
    };
    store.add_tasks(run_id, vec![new("a", &[]), new("b", &["a"])]).await.unwrap().unwrap();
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
        checks: vec![
            Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() },
            Check { name: "lint".into(), command: "cargo clippy".into(), timeout_secs: 600, ..Check::default() },
        ],
        clusters: Vec::new(),
        exclude_workers: vec!["controller-box".into()],
        max_send_backs,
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
    let (events_tx, events) = broadcast::channel(256);
    let models = models(audit);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: Arc::clone(&models) as Arc<dyn Models>,
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events: events_tx,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone());
    World { _dir: dir, ctx, fake, bare, events, models, gate_id, task_commit }
}

impl World {
    pub(super) fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    pub(super) async fn task(&self, id: &str) -> andaime_store::TaskRow {
        self.ctx.store.task(id).await.unwrap().unwrap()
    }

    pub(super) async fn entry(&self) -> andaime_store::GateRow {
        self.ctx.store.gate_rows(self.ctx.run_id, 10).await.unwrap().into_iter().find(|r| r.id == self.gate_id).unwrap()
    }

    pub(super) fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    pub(super) fn has_branch(&self, branch: &str) -> bool {
        self.bare.git(&["branch", "--list", branch]).contains(branch)
    }

    pub(super) fn seen(&mut self) -> Vec<RunEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    pub(super) fn id(&self, round: u32, step: &str) -> String {
        format!("gate.T-001.{}.{round}.{step}", self.gate_id)
    }
}
