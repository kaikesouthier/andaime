//! A run with two tasks at the gate.

use crate::bare::{Bare, git};
use crate::models::{Answer, TestModels, models};
use crate::worker::Fake;
use andaime_agent::LadderConfig;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{Gate, GateExec};
use andaime_controller::run::{Check, Models, RunCtx, RunEvent, RunSettings};
use andaime_store::{NewTask, Store, TaskData};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) fake: Arc<Fake>,
    pub(super) bare: Bare,
    events: broadcast::Receiver<RunEvent>,
    pub(super) models: Arc<TestModels>,
    pub(super) asked: Arc<Mutex<Vec<String>>>,
    pub(super) task_commit: String,
    pub(super) gate_id: i64,
}

/// Project `demo` with one commit on main; T-001 finished on `task/T-001` (it adds `a.txt`)
/// and in the gate; T-002 waits for it.
pub(super) async fn world(audit: Option<Vec<Answer>>, max_send_backs: u32, max_turns: u32) -> World {
    world_of(audit, max_send_backs, max_turns, 1, "cargo build").await
}

/// The same with the landing lane on (`gate_batch_size > 1`) and the check `check`.
pub(super) async fn world_batch(batch_size: u32, check: &str) -> World {
    world_of(None, 3, 50, batch_size, check).await
}

async fn world_of(
    audit: Option<Vec<Answer>>,
    max_send_backs: u32,
    max_turns: u32,
    gate_batch_size: u32,
    check: &str,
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
    let task_commit = bare.commit_file("task/T-001", &main, "a.txt", "the work of T-001\n");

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
    store.add_tasks(run_id, vec![new("a", &[]), new("b", &["a"]), new("c", &[])]).await.unwrap().unwrap();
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
        checks: vec![Check { name: "build".into(), command: check.into(), timeout_secs: 600, ..Check::default() }],
        clusters: Vec::new(),
        exclude_workers: vec!["controller-box".into()],
        max_send_backs,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: if gate_batch_size > 1 { 2 } else { 1 },
        gate_batch_size,
        gate_per_worker: 1,
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: andaime_controller::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events_tx, events) = broadcast::channel(4096);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let models = models(audit, Arc::clone(&asked));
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
    World { _dir: dir, ctx, fake, bare, events, models, asked, task_commit, gate_id }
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

    pub(super) fn merges(&self) -> u32 {
        self.fake.merges.load(Ordering::SeqCst)
    }

    /// The escalations since the last look: (agent, reason).
    pub(super) fn escalations(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let RunEvent::Escalation { agent, reason } = e {
                out.push((agent, reason));
            }
        }
        out
    }

    /// T-003 (independent of T-001) finished on `task/T-003` and queued behind T-001.
    pub(super) async fn second_entry(&self) {
        let main = self.main();
        self.bare.commit_file("task/T-003", &main, "c.txt", "the work of T-003\n");
        let data = TaskData { branch: "task/T-003".into(), done_test: "cargo test".into(), ..TaskData::default() };
        assert!(self.ctx.store.claim_task("T-003", "builder-02", data).await.unwrap());
        self.ctx.store.gate_enter(self.ctx.run_id, "T-003").await.unwrap();
    }
}
