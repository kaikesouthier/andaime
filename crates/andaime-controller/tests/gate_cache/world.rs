//! A run with a task at the gate, and what the cache should know of it.

use crate::bare::{Bare, git};
use crate::worker::{Fake, PROBE, gate_worker};
use andaime_agent::{LadderConfig, Routes};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{Gate, GateExec, GateWorker};
use andaime_controller::run::{
    CacheMode, Check, GateSettings, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable,
};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_store::{
    AgentState, CheckCacheEntry, CheckKey, EnvIdentity, GATE_CACHE_SCHEMA, GATE_CACHE_TTL_MS, NewAgent, NewTask, Store,
    TaskData, TaskState, TestCounts, now_ms,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

// ---- models (no audit model: the gate merges on its checks alone) ---------------------------------

struct NoAudit;

impl Models for NoAudit {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

// ---- the world -------------------------------------------------------------------------------------

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
    pub(super) store: Store,
    pub(super) fake: Arc<Fake>,
    pub(super) bare: Bare,
    pub(super) gate_id: i64,
    pub(super) task: String,
    task_commit: String,
    pub(super) main: String,
}

pub(super) struct WorldOpts {
    pub(super) gate: GateSettings,
    checks: Vec<Check>,
    project_done_test: Option<String>,
    task_done_test: String,
    pub(super) worker: Option<GateWorker>,
    /// Running and waiting in the gate (false: left running for a FinishTool preflight call).
    pub(super) in_gate: bool,
    /// Task already merged, nothing in the gate (for settle).
    pub(super) merged: bool,
}

impl WorldOpts {
    pub(super) fn gate(checks: Vec<Check>, project_done_test: Option<&str>, task_done_test: &str) -> Self {
        Self {
            gate: GateSettings {
                cache: CacheMode::Run,
                toolchain_probe: Some(PROBE.into()),
                ..GateSettings::default()
            },
            checks,
            project_done_test: project_done_test.map(str::to_owned),
            task_done_test: task_done_test.to_owned(),
            worker: Some(gate_worker("boot-a")),
            in_gate: true,
            merged: false,
        }
    }
}

pub(super) async fn world(opts: WorldOpts) -> World {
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
    let task_commit = bare.commit_file("task/T-001", &main, "app.py", "print('b')\n");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let task = store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "core".into(),
                title: "task a".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: opts.task_done_test.clone(), files: Vec::new(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let gate_id = if opts.merged {
        store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
        0
    } else {
        store
            .upsert_agent(NewAgent { id: "builder-01".into(), run_id, cluster: "core".into(), role: "builder".into() })
            .await
            .unwrap();
        store.set_agent_work("builder-01", None, None).await.unwrap();
        store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
        let data = TaskData {
            branch: "task/T-001".into(),
            worker: Some("w-01".into()),
            files: Vec::new(),
            done_test: opts.task_done_test.clone(),
            ..TaskData::default()
        };
        assert!(store.dispatch_task(&task, "builder-01", "w-01", data).await.unwrap());
        if opts.in_gate { store.gate_enter(run_id, &task).await.unwrap() } else { 0 }
    };

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: opts.project_done_test,
        checks: opts.checks,
        clusters: Vec::new(),
        exclude_workers: vec!["controller-box".into()],
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: opts.gate,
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
    let (events, _) = broadcast::channel(256);
    let ctx = RunCtx {
        store: store.clone(),
        hub,
        repos,
        models: Arc::new(NoAudit),
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone(), &task_commit);
    *fake.worker.lock().unwrap() = opts.worker;
    World { _dir: dir, ctx, store, fake, bare, gate_id, task, task_commit, main }
}

impl World {
    pub(super) fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    pub(super) fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    pub(super) fn task_tree(&self) -> String {
        self.bare.rev(&format!("{}^{{tree}}", self.task_commit))
    }

    pub(super) fn key(
        &self,
        slot: &str,
        command: &str,
        timeout_secs: u32,
        tree: &str,
        base: &str,
        env: &EnvIdentity,
    ) -> CheckKey {
        CheckKey {
            schema: GATE_CACHE_SCHEMA,
            run_id: self.ctx.run_id,
            project: "demo".into(),
            slot: slot.into(),
            tree_oid: tree.into(),
            base_oid: base.into(),
            command: command.into(),
            timeout_secs,
            env: env.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn seed(
        &self,
        slot: &str,
        command: &str,
        timeout_secs: u32,
        tree: &str,
        base: &str,
        env: &EnvIdentity,
        tests: Option<TestCounts>,
        detail: &str,
    ) -> CheckKey {
        let key = self.key(slot, command, timeout_secs, tree, base, env);
        let now = now_ms();
        let entry = CheckCacheEntry {
            key: key.key(),
            project: "demo".into(),
            run_id: self.ctx.run_id,
            slot: slot.into(),
            tree_oid: tree.into(),
            base_oid: base.into(),
            command: command.into(),
            timeout_secs,
            worker_id: env.worker_id.clone(),
            boot_id: env.boot_id.clone(),
            os: env.os.clone(),
            arch: env.arch.clone(),
            shell_env_digest: env.shell_env_digest.clone(),
            toolchain_digest: env.toolchain_digest.clone(),
            tests,
            detail: detail.into(),
            created_at: now,
            expires_at: now + GATE_CACHE_TTL_MS,
        };
        self.store.gate_cache_put(&entry).await.unwrap();
        key
    }
}

pub(super) fn expected_env(boot_id: &str, probe_out: &ToolOutput) -> EnvIdentity {
    EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: boot_id.into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: toolchain_digest(PROBE, probe_out),
    }
}

fn toolchain_digest(probe: &str, out: &ToolOutput) -> String {
    let max = 64 * 1024;
    let content = if out.content.len() <= max {
        &out.content
    } else {
        let mut at = max;
        while !out.content.is_char_boundary(at) {
            at -= 1;
        }
        out.content.get(..at).unwrap_or_default()
    };
    let exit_code = 0;
    let canonical = format!("probe1\0{probe}\0{exit_code}\0{content}");
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

pub(super) fn check(name: &str, command: &str, timeout_secs: u32) -> Check {
    Check { name: name.into(), command: command.into(), timeout_secs, ..Check::default() }
}

pub(super) fn finish_args() -> Value {
    json!({"summary": "done", "done": "it", "confidence": "high", "tests": "1 passed, 0 failed"})
}
