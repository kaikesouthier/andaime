//! A run with a task at the gate, checked by one worker.

use crate::bare::{Bare, git};
use crate::models::{Answer, models};
use crate::worker::Fake;
use andaime_agent::LadderConfig;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{ExecCall, Gate, GateExec, GateWorker};
use andaime_controller::run::{Check, RunCtx, RunSettings};
use andaime_store::{NewTask, Store, TaskData, TaskState};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) fake: Arc<Fake>,
    pub(super) bare: Bare,
    pub(super) gate_id: i64,
    pub(super) task_commit: String,
}

pub(super) async fn world(
    audit: Option<Vec<Answer>>,
    project_done_test: Option<&str>,
    worker_info: Option<GateWorker>,
    merged: bool,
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
    let main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home };
    let task_commit =
        if merged { String::new() } else { bare.commit_file("task/T-001", &main, "a.txt", "the work of T-001\n") };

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
    let gate_id = if merged {
        store.add_tasks(run_id, vec![new("a", &[])]).await.unwrap().unwrap();
        store.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
        0
    } else {
        store.add_tasks(run_id, vec![new("a", &[]), new("b", &["a"])]).await.unwrap().unwrap();
        let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
        assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
        store.gate_enter(run_id, "T-001").await.unwrap()
    };

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: project_done_test.map(str::to_owned),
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
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: andaime_controller::config::CriticSection::default(),
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events_tx, _events) = broadcast::channel(256);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: models(audit),
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events: events_tx,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone());
    *fake.worker.lock().unwrap() = worker_info;
    World { _dir: dir, ctx, fake, bare, gate_id, task_commit }
}

impl World {
    pub(super) fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    pub(super) fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    pub(super) fn ran(&self) -> Vec<ExecCall> {
        self.fake.ran.lock().unwrap().clone()
    }

    /// The steps that ran, a check's without its fingerprint or env tag, a verify's without its
    /// env tag.
    pub(super) fn steps(&self) -> Vec<String> {
        self.ran()
            .iter()
            .map(|c| {
                let step = c.id.splitn(5, '.').nth(4).unwrap_or_default();
                if step == "verify" || step.starts_with("verify.") {
                    return "verify".to_owned();
                }
                let check = step.strip_prefix("check").and_then(|rest| rest.split_once('-'));
                check.map_or_else(|| step.to_owned(), |(i, _)| format!("check{i}"))
            })
            .collect()
    }
}
