//! Runs with agents on two workers, for the tests of this folder.

use crate::run::host::WorkerLink;
use crate::run::supervisor::Supervisor;
use andaime_proto::SandboxCaps;
use andaime_store::{AgentState, Store};
use futures::stream::BoxStream;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct EvacLink {
    online: std::sync::Mutex<Vec<String>>,
    pub(super) execs: std::sync::Mutex<Vec<andaime_store::NewExec>>,
    /// The branch whose work is not saved before `goes_on`.
    pub(super) hangs: std::sync::Mutex<&'static str>,
    pub(super) goes_on: tokio::sync::Notify,
    /// The branch whose work cannot be saved, and what the worker says of it.
    pub(super) fails: std::sync::Mutex<(&'static str, &'static str)>,
}

impl EvacLink {
    /// Makes `worker` online in the fake link (another worker connected).
    pub(super) fn add_online(&self, worker: &str) {
        self.online.lock().unwrap().push(worker.to_owned());
    }
}

#[async_trait::async_trait]
impl WorkerLink for EvacLink {
    fn online(&self) -> Vec<String> {
        self.online.lock().unwrap().clone()
    }
    fn sandbox_caps(&self) -> Vec<(String, SandboxCaps)> {
        self.online().into_iter().map(|w| (w, SandboxCaps::default())).collect()
    }
    async fn run(
        &self,
        exec: andaime_store::NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<andaime_core::ToolOutput, crate::run::host::LinkError> {
        if cancel.is_cancelled() {
            return Err(crate::run::host::LinkError::Cancelled);
        }
        self.execs.lock().unwrap().push(exec.clone());
        let action = exec.input.get("action").and_then(serde_json::Value::as_str).unwrap_or_default();
        if action == "commit" {
            let hangs = exec.input["branch"] == *self.hangs.lock().unwrap();
            if hangs {
                self.goes_on.notified().await;
            }
            let (branch, says) = *self.fails.lock().unwrap();
            if exec.input["branch"] == branch {
                return Ok(andaime_core::ToolOutput::error(says));
            }
        }
        let out = match (exec.tool.as_str(), action) {
            ("repo", "commit") => andaime_core::ToolOutput::ok(
                serde_json::json!({"commit": "c0ffee", "committed": true, "files": []}).to_string(),
            ),
            ("repo", "checkout") => andaime_core::ToolOutput::ok(
                serde_json::json!({"dir": exec.input["dir"], "head": "c0ffee", "from": "base"}).to_string(),
            ),
            ("repo", "sync") => {
                andaime_core::ToolOutput::ok(serde_json::json!({"merged": true, "conflicts": []}).to_string())
            }
            ("shell", _) => {
                andaime_core::ToolOutput::ok(format!("/work/{}\n[exit code 0]", exec.cwd.clone().unwrap_or_default()))
            }
            _ => andaime_core::ToolOutput::ok("done"),
        };
        Ok(out)
    }
    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

struct EvacModels;

impl crate::run::Models for EvacModels {
    fn routes(&self, role: crate::run::ModelRole) -> Result<andaime_agent::Routes, crate::run::Unavailable> {
        Err(crate::run::Unavailable::NotConfigured(role))
    }
    fn usage(
        &self,
        _role: andaime_core::UsageRole,
        _provider: &str,
        _model: &str,
        _key: Option<&str>,
        _usage: &andaime_core::Usage,
    ) {
    }
    fn spend(&self) -> Vec<crate::run::Spend> {
        Vec::new()
    }
}

pub(super) async fn evac_world(
    online: &[&str],
    agent_paused: bool,
) -> (tempfile::TempDir, Supervisor, Arc<EvacLink>, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    store
        .ensure_configured_agent(andaime_store::NewAgent {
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
            vec![andaime_store::NewTask {
                key: "a".into(),
                cluster: "build".into(),
                title: "task a".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: andaime_store::TaskData::default(),
            }],
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .claim_task(
                "T-001",
                "builder-01",
                andaime_store::TaskData { branch: "task/T-001".into(), ..Default::default() }
            )
            .await
            .unwrap()
    );
    store.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
    if agent_paused {
        store.set_agent_hold("builder-01", AgentState::Paused, "held for test").await.unwrap();
    } else {
        store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
    }
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = crate::hub::Hub::new(store.clone(), ca, std::time::Duration::from_secs(10), shutdown.clone());
    let (events, _) = tokio::sync::broadcast::channel(64);
    let settings = crate::run::RunSettings {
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
        review_every: std::time::Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: andaime_agent::LadderConfig::default(),
        sandbox: None,
        flow: crate::run::FlowSettings::default(),
    };
    let ctx = crate::run::RunCtx {
        store: store.clone(),
        hub,
        repos: Arc::new(crate::git::Repos::new(dir.path()).unwrap()),
        models: Arc::new(EvacModels) as Arc<dyn crate::run::Models>,
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let link = Arc::new(EvacLink {
        online: std::sync::Mutex::new(online.iter().map(|w| (*w).to_owned()).collect()),
        ..EvacLink::default()
    });
    let sup = Supervisor::new(ctx, Arc::clone(&link) as Arc<dyn WorkerLink>, Vec::new());
    (dir, sup, link, store)
}

/// Another builder of the run of `sup`, on a task of its own on `w-1`. Returns the two.
pub(super) async fn joins(sup: &Supervisor, n: u32) -> (String, String) {
    let ctx = &sup.inner.ctx;
    let id = ctx.names.worker_agent(andaime_agent::Role::Builder, n);
    let agent =
        andaime_store::NewAgent { id: id.clone(), run_id: ctx.run_id, cluster: "build".into(), role: "builder".into() };
    assert!(ctx.store.ensure_configured_agent(agent).await.unwrap());
    let task = andaime_store::NewTask {
        key: "a".into(),
        cluster: "build".into(),
        title: format!("task {n}"),
        kind: "build".into(),
        priority: "normal".into(),
        ..andaime_store::NewTask::default()
    };
    let task = ctx.store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
    let data = andaime_store::TaskData { branch: format!("task/{task}"), ..Default::default() };
    assert!(ctx.store.claim_task(&task, &id, data).await.unwrap());
    ctx.store.set_agent_work(&id, Some(&task), Some("w-1")).await.unwrap();
    ctx.store.set_agent_activity(&id, AgentState::Idle, "").await.unwrap();
    (id, task)
}

/// The supervisor of a second project's run on the same hub and store, with `builder-01` of it on
/// a task on `w-1`.
pub(super) async fn beside(first: &Supervisor, link: &Arc<EvacLink>) -> Supervisor {
    let store = first.inner.ctx.store.clone();
    let run_id = store.current_run("shop").await.unwrap().id;
    let names = crate::run::names::Names::new(store.agent_prefix("shop").await.unwrap());
    let id = names.worker_agent(andaime_agent::Role::Builder, 1);
    let agent = andaime_store::NewAgent { id: id.clone(), run_id, cluster: "build".into(), role: "builder".into() };
    assert!(store.ensure_configured_agent(agent).await.unwrap());
    let task = andaime_store::NewTask { key: "a".into(), cluster: "build".into(), ..andaime_store::NewTask::default() };
    let task = store.add_tasks(run_id, vec![task]).await.unwrap().unwrap().remove(0);
    store.set_agent_work(&id, Some(&task), Some("w-1")).await.unwrap();
    let settings = crate::run::RunSettings { project: "shop".into(), ..(*first.inner.ctx.settings).clone() };
    let ctx = crate::run::RunCtx {
        store: store.for_run(run_id),
        settings: Arc::new(settings),
        run_id,
        names,
        shutdown: CancellationToken::new(),
        ..first.inner.ctx.clone()
    };
    Supervisor::new(ctx, Arc::clone(link) as Arc<dyn WorkerLink>, Vec::new())
}
