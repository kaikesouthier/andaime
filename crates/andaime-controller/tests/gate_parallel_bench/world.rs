//! A run with that many tasks at the gate.

use crate::bare::{Bare, git};
use crate::fakes::{BenchFake, BenchProvider, bench_models};
use andaime_agent::LadderConfig;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::{Check, GateSettings, RunCtx, RunSettings};
use andaime_store::{NewTask, Store, TaskData};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) struct BenchWorld {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) fake: Arc<BenchFake>,
    pub(super) bare: Bare,
    pub(super) run_id: i64,
    pub(super) provider: Arc<BenchProvider>,
}

pub(super) async fn bench_world(k: usize, parallelism: u32, batch_size: u32, delay_ms: u64) -> BenchWorld {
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
        goal: "a benchmark".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: Some("pytest -q".into()),
        checks: vec![
            Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() },
            Check { name: "clippy".into(), command: "cargo clippy".into(), timeout_secs: 600, ..Check::default() },
        ],
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: parallelism,
        gate_batch_size: batch_size,
        gate_per_worker: 1,
        gate: GateSettings::default(),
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
    let (events, _) = broadcast::channel(4096);
    let (models, provider) = bench_models();
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models,
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = BenchFake::new(bare.clone(), delay_ms);
    let main = bare.rev("refs/heads/main");
    for i in 0..k {
        let file = format!("src/t{i}.txt");
        let new = NewTask {
            key: format!("t{i}"),
            cluster: "build".into(),
            title: format!("task {i}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: vec![file.clone()], done_test: "cargo test".into(), ..TaskData::default() },
        };
        let id = ctx.store.add_tasks(run_id, vec![new]).await.unwrap().unwrap()[0].clone();
        let branch = format!("task/{id}");
        bare.commit_src_file(&branch, &main, &format!("t{i}.txt"), &format!("t{i}\n"));
        let data = TaskData { branch, files: vec![file], done_test: "cargo test".into(), ..TaskData::default() };
        assert!(ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        ctx.store.gate_enter(run_id, &id).await.unwrap();
    }
    BenchWorld { _dir: dir, ctx, fake, bare, run_id, provider }
}
