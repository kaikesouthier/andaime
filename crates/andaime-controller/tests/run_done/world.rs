//! A run whose last tasks are at the gate.

use crate::bare::{Bare, seed};
use crate::worker::Fake;
use andaime_agent::{LadderConfig, Routes};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{Gate, GateExec};
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_core::{Usage, UsageRole};
use andaime_store::{NewTask, Store, TaskData, TaskState};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) const PATIENCE: Duration = Duration::from_secs(60);

// ---- the world ------------------------------------------------------------------------------------

/// No audit model: changes merge on their checks alone.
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
}

/// Project `demo` with one commit on main and one task, T-001: in the gate, or (`merged`)
/// merged already by an older controller, which recorded no verdict on main.
pub(super) async fn world(done_test: Option<&str>, merged: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let src = seed(dir.path());
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home: dir.path().join("home") };

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let task = NewTask {
        key: "a".into(),
        cluster: "build".into(),
        title: "Parse the links".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
    };
    store.add_tasks(run_id, vec![task]).await.unwrap().unwrap();
    if merged {
        store.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    } else {
        bare.commit_on("task/T-001", &main, "work");
        let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
        assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
        store.gate_enter(run_id, "T-001").await.unwrap();
    }

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: done_test.map(str::to_owned),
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
    let (events, _) = broadcast::channel(256);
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
    let fake = Fake::new(bare.clone());
    World { _dir: dir, ctx, fake, bare }
}

impl World {
    pub(super) fn exec(&self) -> Arc<dyn GateExec> {
        Arc::clone(&self.fake) as Arc<dyn GateExec>
    }

    pub(super) fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), self.exec())
    }

    pub(super) fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    /// The same run, as a controller started again would have it.
    pub(super) fn restarted(&self) -> RunCtx {
        RunCtx { shutdown: CancellationToken::new(), ..self.ctx.clone() }
    }

    pub(super) async fn run(&self) -> andaime_store::RunRow {
        self.ctx.store.run_by_id(self.ctx.run_id).await.unwrap().unwrap()
    }

    pub(super) async fn ends(&self) -> Vec<andaime_store::EventRow> {
        self.ctx.store.recent_events(50).await.unwrap().into_iter().filter(|e| e.title == "Run done").collect()
    }
}

pub(super) fn escalations(events: &mut broadcast::Receiver<RunEvent>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(e) = events.try_recv() {
        if let RunEvent::Escalation { agent, reason } = e {
            assert_eq!(agent, "gate");
            out.push(reason);
        }
    }
    out
}
