//! A run with tasks at the gate, the workers that check them, and the scheduler over it.

use crate::bare::{Bare, git};
use crate::batch_kit::build_check;
use crate::worker::{ParallelFake, WorkerCfg};
use andaime_agent::LadderConfig;
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{Gate, GateControl, GateExec, GateMetrics, GateScheduler};
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable, repo};
use andaime_core::UsageRole;
use andaime_store::{
    AttemptCarry, AttemptTimings, BatchState, GateAttemptRow, GateBatchRow, GateCheck, NewAgent, NewProofRun, NewTask,
    OutcomeData, OutcomeStep, ProofResult, Store, TaskData, TaskState, TestCounts,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

// ---- the world -------------------------------------------------------------------------------------

pub(super) struct World {
    pub(super) dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) fake: Arc<ParallelFake>,
    pub(super) bare: Bare,
    pub(super) run_id: i64,
}

pub(super) async fn world_with(
    parallelism: u32,
    checks: Vec<Check>,
    done_test: Option<&str>,
    workers: Vec<WorkerCfg>,
) -> World {
    world_full(parallelism, checks, done_test, workers, Arc::new(NoModels)).await
}

pub(super) async fn world_batch(
    parallelism: u32,
    batch_size: u32,
    checks: Vec<Check>,
    done_test: Option<&str>,
    workers: Vec<WorkerCfg>,
) -> World {
    world_settings(parallelism, batch_size, checks, done_test, workers, Arc::new(NoModels)).await
}

pub(super) async fn world_full(
    parallelism: u32,
    checks: Vec<Check>,
    done_test: Option<&str>,
    workers: Vec<WorkerCfg>,
    models: Arc<dyn Models>,
) -> World {
    world_settings(parallelism, 1, checks, done_test, workers, models).await
}

pub(super) async fn world_settings(
    parallelism: u32,
    batch_size: u32,
    checks: Vec<Check>,
    done_test: Option<&str>,
    workers: Vec<WorkerCfg>,
    models: Arc<dyn Models>,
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
        done_test: done_test.map(str::to_owned),
        checks,
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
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
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events, _) = broadcast::channel(4096);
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
    let fake = ParallelFake::new(bare.clone(), workers);
    World { dir, ctx, fake, bare, run_id }
}

pub(super) async fn world(parallelism: u32, workers: Vec<WorkerCfg>) -> World {
    world_with(
        parallelism,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        workers,
    )
    .await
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

    pub(super) fn env_tag(&self, worker: &str) -> String {
        let info = self.fake.worker_info(worker).expect("worker info");
        andaime_store::EnvIdentity {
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

    pub(super) fn has_branch(&self, branch: &str) -> bool {
        self.bare.git(&["branch", "--list", branch]).contains(branch)
    }

    pub(super) fn gate_branches(&self) -> String {
        self.bare.git(&["branch", "--list", "gate/*"])
    }

    pub(super) async fn add_task(
        &self,
        key: &str,
        files: &[&str],
        file: &str,
        text: &str,
        done_test: &str,
    ) -> (String, String, i64) {
        let main = self.bare.rev("refs/heads/main");
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: files.clone(), done_test: done_test.into(), ..TaskData::default() },
        };
        let ids = self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap();
        let id = ids[0].clone();
        let branch = format!("task/{id}");
        let commit = self.bare.commit_file(&branch, &main, file, text);
        let data = TaskData { branch, files, done_test: done_test.into(), ..TaskData::default() };
        assert!(self.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        let gate_id = self.ctx.store.gate_enter(self.run_id, &id).await.unwrap();
        (id, commit, gate_id)
    }

    /// A task in the gate whose branch starts from the work of `below`, which is there too.
    pub(super) async fn add_task_on(&self, below: &str, key: &str) -> (String, String, i64) {
        let file = format!("{key}.txt");
        let (id, _, gate) = self.add_task(key, &[&file], &file, key, "").await;
        let head = self.bare.rev(&format!("refs/heads/task/{below}"));
        let commit = self.bare.commit_file(&format!("task/{id}"), &head, &file, key);
        let task = self.ctx.store.task(&id).await.unwrap().unwrap();
        let data = TaskData { builds_on: Some(below.to_owned()), ..task.data };
        self.ctx.store.set_task_data(&id, &data).await.unwrap();
        (id, commit, gate)
    }

    pub(super) async fn task_state(&self, id: &str) -> TaskState {
        self.ctx.store.task(id).await.unwrap().unwrap().state
    }

    /// Adds a Ready task (no gate entry) to this run, with the given file lease.
    pub(super) async fn add_ready_task(&self, key: &str, files: &[&str]) -> String {
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
        };
        self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap()[0].clone()
    }

    /// Adds one idle agent of `cluster` placed on `worker`.
    pub(super) async fn add_idle_agent(&self, id: &str, cluster: &str, worker: &str) {
        self.ctx
            .store
            .upsert_agent(NewAgent {
                id: id.into(),
                run_id: self.run_id,
                cluster: cluster.into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
        self.ctx.store.set_agent_work(id, None, Some(worker)).await.unwrap();
    }

    /// Adds a waiting task that depends on `dep`; it becomes ready when `dep` merges.
    pub(super) async fn add_dependent_task(&self, key: &str, dep: &str) -> String {
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: vec![dep.into()],
            data: TaskData::default(),
        };
        self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap()[0].clone()
    }

    /// Claims an attempt for a gate entry and takes it all the way to `ready` by merging the
    /// task branch into main with the real bare repository (for batch tests that need ready
    /// attempts without running the attempt driver).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn manual_ready_attempt(
        &self,
        gate_id: i64,
        task_id: &str,
        attempt_no: u32,
        slot: u32,
        worker: &str,
        checks: Vec<GateCheck>,
        task_tests: Option<TestCounts>,
        audits: u32,
    ) -> (GateAttemptRow, String, String, String) {
        let task = self.ctx.store.task(task_id).await.unwrap().unwrap();
        let task_head = self.bare.rev(&format!("refs/heads/task/{task_id}"));
        let base = self.main();
        let branch = format!("gate/{task_id}.{gate_id}.{attempt_no}.manual");
        let (merged_base, merged) = self.bare.merge_into(&format!("task/{task_id}"), MAIN, &branch);
        assert_eq!(merged_base, base);
        let tree = self.bare.rev(&format!("{merged}^{{tree}}"));
        let dir = format!("gate-attempts/demo/{gate_id}.{attempt_no}.manual");
        let fp = repo::plan_fingerprint(&self.ctx.settings, &task);
        let env_tag = self.env_tag(worker);
        let attempt = self
            .ctx
            .store
            .claim_gate_attempt(
                gate_id,
                attempt_no,
                slot,
                worker,
                &dir,
                &branch,
                &fp,
                &env_tag,
                AttemptCarry::default(),
            )
            .await
            .unwrap()
            .expect("claimed manual attempt");
        assert!(self.ctx.store.attempt_record_candidate(attempt.id, &base, &task_head, &merged, &tree).await.unwrap());
        if audits > 0 {
            assert!(
                self.ctx
                    .store
                    .attempt_progress(attempt.id, &checks, audits, 0, &AttemptTimings::default())
                    .await
                    .unwrap()
            );
        }
        assert!(
            self.ctx
                .store
                .attempt_ready(attempt.id, &checks, task_tests, None, None, &AttemptTimings::default())
                .await
                .unwrap()
        );
        (self.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap(), base, merged, tree)
    }

    /// Every one of `tasks` (with their gate entries) passed its checks, and then main moved:
    /// they have to be checked together once more. Returns main as it is now.
    pub(super) async fn ready_on_an_older_main(&self, tasks: &[(&str, i64)]) -> String {
        for ((task, gate), slot) in tasks.iter().zip(0..) {
            let worker = format!("w-0{}", slot % 4 + 1);
            self.manual_ready_attempt(*gate, task, 0, slot, &worker, vec![build_check()], None, 0).await;
        }
        self.bare.commit_on(MAIN, &self.main(), "someone else's merge")
    }

    /// The batches so far, the oldest first.
    pub(super) async fn batches(&self) -> Vec<GateBatchRow> {
        let mut batches = self.ctx.store.gate_batches_for_run(self.run_id).await.unwrap();
        batches.sort_by_key(|b| b.id);
        batches
    }

    /// How each batch ended and whose work was in it, the oldest first.
    pub(super) async fn batches_of(&self) -> Vec<(BatchState, Vec<String>)> {
        let mut of = Vec::new();
        for batch in self.batches().await {
            let entries = self.ctx.store.gate_batch_entries(batch.id).await.unwrap();
            of.push((batch.state, entries.into_iter().map(|e| e.task_id).collect()));
        }
        of
    }

    /// How often `batch` ran `command`.
    pub(super) fn runs_in(&self, batch: i64, command: &str) -> usize {
        let of = format!("batch.{batch}.");
        let ran = self.fake.ran();
        ran.iter().filter(|c| c.id.starts_with(&of) && c.input["command"] == command).count()
    }

    pub(super) async fn send_backs(&self, task: &str) -> u32 {
        self.ctx.store.task(task).await.unwrap().unwrap().data.send_backs
    }

    /// The finished product does `outcomes` for a customer, as the last round on main found.
    pub(super) async fn works(&self, outcomes: &[&str]) {
        let store = &self.ctx.store;
        let recipe = json!({"build": "make", "build_secs": 60, "start_secs": 10,
            "start": [{"name": "app", "start": "run", "ready": "true"}]});
        store.put_proof("demo", None, recipe, "owner").await.unwrap();
        for (rank, id) in (0..).zip(outcomes) {
            let step = |says: &str| OutcomeStep { says: says.into(), ..OutcomeStep::default() };
            let data = OutcomeData {
                says: "They sign up".into(),
                kind: "journey".into(),
                steps: vec![step("they open the form"), step("they have an account")],
                ..OutcomeData::default()
            };
            store.put_outcome("demo", id, rank, data).await.unwrap();
            store.put_proof("demo", Some(id), json!({"run": "prove", "secs": 30}), "owner").await.unwrap();
            let run = NewProofRun {
                project: "demo".into(),
                outcome: (*id).to_owned(),
                proof: 1,
                recipe: 1,
                commit: self.main(),
                worker: "w-01".into(),
                task: None,
                result: ProofResult::Green,
                green: 2,
                detail: String::new(),
                log: String::new(),
                began: 1,
                ms: 1,
            };
            store.add_proof_run(run).await.unwrap();
        }
    }

    /// The only attempt of a gate entry.
    pub(super) async fn only_attempt(&self, gate: i64) -> GateAttemptRow {
        let mut attempts = self.ctx.store.gate_attempts(gate).await.unwrap();
        assert_eq!(attempts.len(), 1, "it was checked by itself once: {attempts:?}");
        attempts.remove(0)
    }

    pub(super) async fn batch_events(&self) -> Vec<andaime_store::EventRow> {
        self.ctx.store.recent_events(200).await.unwrap()
    }
}

pub(super) fn spawn_scheduler(
    w: &World,
    ctx: RunCtx,
    grace: Option<Duration>,
    cleanup: Option<Duration>,
    gc: Option<Duration>,
) -> (JoinHandle<()>, Arc<GateMetrics>, Arc<GateControl>) {
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let gate = Gate::with_control(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>, control.clone(), metrics.clone());
    let mut scheduler = GateScheduler::new(gate);
    if let Some(grace) = grace {
        scheduler = scheduler.with_dir_grace(grace);
    }
    if let Some(cleanup) = cleanup {
        scheduler = scheduler.with_cleanup_every(cleanup);
    }
    if let Some(gc) = gc {
        scheduler = scheduler.with_gc_every(gc);
    }
    (tokio::spawn(scheduler.run()), metrics, control)
}

pub(super) async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // Every step runs git several times, which takes seconds each on a machine that builds beside this.
    tokio::time::timeout(Duration::from_secs(600), async {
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

pub(super) fn fresh_ctx(w: &World) -> RunCtx {
    let (events, _rx) = broadcast::channel(4096);
    RunCtx { shutdown: CancellationToken::new(), events, ..w.ctx.clone() }
}
