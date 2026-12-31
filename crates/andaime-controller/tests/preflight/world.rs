//! A run whose agent is about to finish its task, and what a preflight of it should be known by.

use crate::link::{Bare, FakeLink, PROBE, git};
use andaime_agent::LadderConfig;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::tools::FinishTool;
use andaime_controller::run::{
    CacheMode, Caller, Check, GateSettings, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable,
};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_store::{AgentState, EnvIdentity, NewAgent, NewTask, Store, TaskData};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<andaime_agent::Routes, Unavailable> {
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
    pub(super) store: Store,
    pub(super) bare: Bare,
    pub(super) link: Arc<FakeLink>,
    pub(super) task: String,
    pub(super) sha: String,
    pub(super) main: String,
}

pub(super) async fn world(gate: GateSettings, checks: Vec<Check>, done_test: &str) -> World {
    world_of("build", Vec::new(), gate, checks, done_test).await
}

pub(super) async fn world_of(
    kind: &str,
    files: Vec<String>,
    gate: GateSettings,
    checks: Vec<Check>,
    done_test: &str,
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
    let sha = bare.commit_file("task/T-001", &main, "app.py", "print('b')\n");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let task = store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "core".into(),
                title: "Build it".into(),
                kind: kind.into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: done_test.into(), files: files.clone(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    store
        .upsert_agent(NewAgent { id: "builder-01".into(), run_id, cluster: "core".into(), role: "builder".into() })
        .await
        .unwrap();
    store.set_agent_work("builder-01", None, None).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
    let data = TaskData {
        branch: "task/T-001".into(),
        worker: Some("w-01".into()),
        files,
        done_test: done_test.into(),
        ..TaskData::default()
    };
    assert!(store.dispatch_task(&task, "builder-01", "w-01", data).await.unwrap());

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks,
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate,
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
        models: Arc::new(NoModels),
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let link = FakeLink::new(bare.clone(), &sha);
    World { _dir: dir, ctx, store, bare, link, task, sha, main }
}

impl World {
    pub(super) fn tool(&self) -> FinishTool {
        FinishTool::new(Arc::clone(&self.link) as Arc<dyn WorkerLink>)
    }

    pub(super) fn caller(&self) -> Caller {
        Caller {
            agent: "builder-01".into(),
            session: 1,
            role: andaime_agent::Role::Builder,
            task: Some(self.task.clone()),
        }
    }

    pub(super) fn finish_args() -> Value {
        json!({"summary": "done", "done": "it", "confidence": "high", "tests": "1 passed, 0 failed"})
    }

    pub(super) fn tree(&self) -> String {
        self.bare.rev(&format!("{}^{{tree}}", self.sha))
    }
}

/// `command` without what is put around a check: where the change starts, and that the agent's own files are out
/// of its way.
pub(super) fn plain(command: &str) -> String {
    let told = command.split_once('\n').filter(|(first, _)| first.starts_with("export CHECK_BASE="));
    let check = |around: &str| Some(around.split_once("\n(\n")?.1.rsplit_once("\n)\nCODE=")?.0.to_owned());
    told.and_then(|(_, around)| check(around)).unwrap_or_else(|| command.to_owned())
}

pub(super) fn check(name: &str, command: &str, pre_gate: bool) -> Check {
    Check { name: name.into(), command: command.into(), timeout_secs: 60, pre_gate, ..Check::default() }
}

pub(super) fn gate(
    pre_gate: bool,
    done_test: bool,
    timeout_secs: u32,
    cache: CacheMode,
    probe: Option<&str>,
) -> GateSettings {
    GateSettings {
        pre_gate,
        pre_gate_done_test: done_test,
        pre_gate_timeout_secs: timeout_secs,
        cache,
        toolchain_probe: probe.map(str::to_owned),
        ..GateSettings::default()
    }
}

fn test_toolchain_digest(probe: &str, out: &ToolOutput) -> String {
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

pub(super) fn expected_env(_w: &World, boot_id: &str, probe_out: &ToolOutput) -> EnvIdentity {
    EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: boot_id.into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: test_toolchain_digest(PROBE, probe_out),
    }
}
