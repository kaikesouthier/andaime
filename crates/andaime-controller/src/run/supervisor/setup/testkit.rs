//! A supervisor and a worker that answers as told, for the tests of this folder.

use crate::git::Repos;
use crate::hub::Hub;
use crate::run::host::{LinkError, Place, WorkerLink};
use crate::run::supervisor::{Supervisor, TASK_SESSION};
use crate::run::{ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_agent::{LadderConfig, Routes};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_proto::{Sandbox, SandboxCaps};
use andaime_store::{AgentOrigin, AgentRow, AgentState, NewAgent, NewExec, NewTask, Store, TaskData, TaskRow};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(in crate::run::supervisor) struct SetupLink {
    pub(in crate::run::supervisor) calls: Mutex<Vec<NewExec>>,
    done: Mutex<HashMap<String, ToolOutput>>,
    pub(in crate::run::supervisor) fail_checkout_once: AtomicBool,
    /// The next checkout fails because the worker's disk is full.
    pub(in crate::run::supervisor) fail_checkout_disk_once: AtomicBool,
    pub(in crate::run::supervisor) pwd_missing_once: AtomicBool,
    pub(in crate::run::supervisor) pwd_always_error: Mutex<Option<String>>,
    pub(in crate::run::supervisor) status: Mutex<Option<Value>>,
    pub(in crate::run::supervisor) status_seq: Mutex<std::collections::VecDeque<Value>>,
    pub(in crate::run::supervisor) recover: Mutex<Option<Value>>,
    /// What a checkout answers instead of a new one.
    pub(in crate::run::supervisor) checkout: Mutex<Option<Value>>,
    pub(in crate::run::supervisor) fail_commit: AtomicBool,
    pub(in crate::run::supervisor) fail_aside: AtomicBool,
    /// Whose task it was when work was committed: read from here.
    store: OnceLock<Store>,
    committed: Mutex<Vec<String>>,
}

impl SetupLink {
    pub(in crate::run::supervisor) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(in crate::run::supervisor) fn ids(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect()
    }

    pub(in crate::run::supervisor) fn committed(&self) -> Vec<String> {
        self.committed.lock().unwrap().clone()
    }
}

#[async_trait]
impl WorkerLink for SetupLink {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        Vec::new()
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.calls.lock().unwrap().push(exec.clone());
        let id = exec.id.clone().unwrap_or_default();
        if let Some(out) = self.done.lock().unwrap().get(&id).cloned() {
            return Ok(out);
        }
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (exec.tool.as_str(), action) {
            ("repo", "checkout") => {
                if self.fail_checkout_disk_once.swap(false, Ordering::SeqCst) {
                    ToolOutput::error("fatal: No space left on device")
                        .with_metadata(json!({"code": "fs_full", "worker_fault": true}))
                } else if self.fail_checkout_once.swap(false, Ordering::SeqCst) {
                    ToolOutput::error(
                        "The worker stopped before this call finished. It was not run again, because a half-run \
                         call may already have changed files; check its effects before retrying.",
                    )
                } else if let Some(answer) = self.checkout.lock().unwrap().clone() {
                    ToolOutput::ok(answer.to_string())
                } else {
                    ToolOutput::ok(json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string())
                }
            }
            ("repo", "checkout_status") => {
                if let Some(v) = self.status_seq.lock().unwrap().pop_front() {
                    ToolOutput::ok(v.to_string())
                } else {
                    match self.status.lock().unwrap().clone() {
                        Some(v) => ToolOutput::ok(v.to_string()),
                        None => ToolOutput::error("Error: bad repo input: unknown variant `checkout_status`"),
                    }
                }
            }
            ("repo", "repair_workspace") => {
                ToolOutput::ok(json!({"quarantined": 1, "masters_removed": 0, "errors": []}).to_string())
            }
            ("repo", "recover_checkout") => {
                let v = self
                    .recover
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| json!({"restored": 0, "exists": false, "held": false}));
                ToolOutput::ok(v.to_string())
            }
            ("repo", "commit") => {
                let task = self.store.get().unwrap().task("T-001").await.unwrap().unwrap();
                let (branch, message) = (exec.input["branch"].as_str(), exec.input["message"].as_str());
                self.committed.lock().unwrap().push(format!(
                    "{} {} | {} | {}",
                    task.state,
                    task.owner.unwrap_or_default(),
                    branch.unwrap_or_default(),
                    message.unwrap_or_default()
                ));
                if self.fail_commit.load(Ordering::SeqCst) {
                    ToolOutput::error("Error: git push failed")
                } else {
                    ToolOutput::ok(json!({"head": "c0ffee"}).to_string())
                }
            }
            ("repo", "sync") => ToolOutput::ok(json!({"merged": true, "conflicts": []}).to_string()),
            ("shell", _) if exec.input.get("command").and_then(Value::as_str) == Some("pwd") => {
                if let Some(error) = self.pwd_always_error.lock().unwrap().clone() {
                    ToolOutput::error(error)
                } else if self.pwd_missing_once.swap(false, Ordering::SeqCst) {
                    ToolOutput::error("Error: the working directory agents/builder-01/T-001 does not exist.")
                } else {
                    ToolOutput::ok("/work/agents/builder-01/T-001\n[exit code 0]")
                }
            }
            _ if id.contains(".aside") && self.fail_aside.load(Ordering::SeqCst) => {
                ToolOutput::error("Error: no space left")
            }
            _ => ToolOutput::ok("done"),
        };
        self.done.lock().unwrap().insert(id, out.clone());
        Ok(out)
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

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

pub(in crate::run::supervisor) struct SetupWorld {
    _dir: tempfile::TempDir,
    pub(in crate::run::supervisor) store: Store,
    pub(in crate::run::supervisor) ctx: RunCtx,
    pub(in crate::run::supervisor) sup: Supervisor,
    pub(in crate::run::supervisor) agent: AgentRow,
    pub(in crate::run::supervisor) task: TaskRow,
    pub(in crate::run::supervisor) place: Place,
}

pub(in crate::run::supervisor) async fn setup_world(link: Arc<SetupLink>) -> SetupWorld {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    store
        .ensure_configured_agent(NewAgent {
            id: "builder-01".into(),
            run_id,
            cluster: "build".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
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
                data: TaskData::default(),
            }],
        )
        .await
        .unwrap()
        .unwrap();
    let data = TaskData { branch: "task/T-001".into(), ..TaskData::default() };
    assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
    let task = store.task("T-001").await.unwrap().unwrap();
    let agent = AgentRow {
        id: "builder-01".into(),
        run_id,
        cluster: "build".into(),
        role: "builder".into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: Some("w-1".into()),
        task_id: Some("T-001".into()),
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: Value::Null,
        origin: AgentOrigin::Configured,
    };
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let (events, _) = broadcast::channel(64);
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: crate::run::pages::Pages::default(),
        done_test: None,
        checks: Vec::new(),
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: crate::run::GateSettings::default(),
        pool: crate::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: crate::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: crate::run::FlowSettings::default(),
    };
    let ctx = RunCtx {
        store: store.clone(),
        hub,
        repos: Arc::new(Repos::new(dir.path()).unwrap()),
        models: Arc::new(NoModels) as Arc<dyn Models>,
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let sup = Supervisor::new(ctx.clone(), Arc::clone(&link) as Arc<dyn WorkerLink>, Vec::new());
    let place = Place::new("w-1", "builder-01", "T-001");
    link.store.get_or_init(|| store.clone());
    SetupWorld { _dir: dir, store, ctx, sup, agent, task, place }
}

/// A session of `builder-01` on `T-001`, on `worker`.
pub(in crate::run::supervisor) async fn session_on(w: &SetupWorld, worker: &str) -> u32 {
    w.store.set_agent_work("builder-01", Some("T-001"), Some(worker)).await.unwrap();
    w.store.start_agent_session("builder-01", TASK_SESSION, Some("T-001"), "{}").await.unwrap()
}
