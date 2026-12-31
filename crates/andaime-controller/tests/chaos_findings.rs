//! Regression tests for what chaos runs found: workers that come online one
//! after another must get their share of the idle agents (finding 1), a crash around a dispatch
//! must not lose the task (finding 2), and agents on a task stay on the worker that has their
//! checkout.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{LadderConfig, Playbook, Role, Routes};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_proto::Sandbox;
use andaime_store::{AgentState, Level, NewExec, NewTask, Store, TaskData, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// No model: placement needs none.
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

/// Workers that come online one after another, as they do when a controller starts, and the
/// sandboxes they were asked to remove.
#[derive(Default)]
struct Workers {
    online: Mutex<Vec<String>>,
    removed: Mutex<Vec<(String, String)>>,
}

impl Workers {
    fn set_online(&self, ids: &[&str]) {
        *self.online.lock().unwrap() = ids.iter().map(|w| (*w).to_owned()).collect();
    }
}

#[async_trait]
impl WorkerLink for Workers {
    fn online(&self) -> Vec<String> {
        self.online.lock().unwrap().clone()
    }
    async fn run(
        &self,
        _exec: NewExec,
        _sandbox: Option<Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        Err(LinkError::Cancelled)
    }
    async fn remove_sandbox(&self, worker: &str, agent: &str) {
        self.removed.lock().unwrap().push((worker.to_owned(), agent.to_owned()));
    }
    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

fn settings(agents: u32) -> RunSettings {
    RunSettings {
        project: "chaosproj".into(),
        goal: "A toy package".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks: Vec::new(),
        clusters: vec![Cluster {
            id: "build".into(),
            role: Role::Builder,
            agents,
            playbook: Playbook { name: "build".into(), text: String::new() },
            network_profile: "open".into(),
        }],
        exclude_workers: Vec::new(),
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
    }
}

async fn run_ctx(dir: &Path, agents: u32) -> (Store, RunCtx) {
    let store = Store::open(&dir.join("andaime.db")).await.unwrap();
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let ctx = RunCtx {
        hub: Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone()),
        run_id: store.current_run("chaosproj").await.unwrap().id,
        names: andaime_controller::run::names::Names::default(),
        store: store.clone(),
        repos: Arc::new(Repos::new(dir).unwrap()),
        models: Arc::new(NoModels),
        settings: Arc::new(settings(agents)),
        events: broadcast::channel(64).0,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    (store, ctx)
}

/// Found by every chaos run with three workers: `Supervisor::place` puts each agent on the
/// online worker with the fewest agents, but it only moved agents whose worker was gone. When
/// the workers connect one after another (every start of a controller with several workers),
/// the first one to connect got every builder and the others got none, for good.
#[tokio::test]
async fn builders_spread_over_workers_that_come_online_one_after_another() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ctx) = run_ctx(dir.path(), 6).await;
    let workers = Arc::new(Workers::default());
    let link = Arc::clone(&workers) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();

    // The workers connect one by one; the dispatcher places the agents on every change.
    for w in ["w-01", "w-02", "w-03"] {
        workers.online.lock().unwrap().push(w.into());
        supervisor.place().await.unwrap();
    }

    let mut load: BTreeMap<String, u32> = BTreeMap::new();
    for a in store.agents(ctx.run_id).await.unwrap() {
        *load.entry(a.worker_id.unwrap_or_default()).or_default() += 1;
    }
    let want: BTreeMap<String, u32> = [("w-01".into(), 2), ("w-02".into(), 2), ("w-03".into(), 2)].into();
    assert_eq!(load, want, "six idle builders on three workers");

    // An agent that leaves an online worker has its sandbox removed there.
    let current: BTreeMap<String, String> =
        store.agents(ctx.run_id).await.unwrap().into_iter().map(|a| (a.id, a.worker_id.unwrap_or_default())).collect();
    let removed = workers.removed.lock().unwrap().clone();
    assert!(!removed.is_empty(), "agents moved between online workers");
    for (worker, agent) in &removed {
        assert_ne!(
            current.get(agent),
            Some(worker),
            "{agent} was moved off {worker} without its sandbox being removed"
        );
    }
}

/// Agents on a task stay on their worker (their checkout is there), while the idle ones balance
/// over the online workers that can take them.
#[tokio::test]
async fn agents_on_a_task_stay_on_their_worker_while_idle_ones_balance() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ctx) = run_ctx(dir.path(), 4).await;
    let workers = Arc::new(Workers { online: Mutex::new(vec!["w-01".into()]), removed: Mutex::default() });
    let link = Arc::clone(&workers) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = NewTask {
        key: "k1".into(),
        cluster: "build".into(),
        title: "A unit".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let id = store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
    assert!(store.dispatch_task(&id, "builder-01", "w-01", TaskData::default()).await.unwrap());

    // A second worker comes online: the idle builders spread, the one on a task stays.
    workers.online.lock().unwrap().push("w-02".into());
    let moved = supervisor.place().await.unwrap();
    assert!(!moved.contains(&"builder-01".to_owned()), "builder-01 left its task's worker: {moved:?}");
    let worker_of = |id: &str, agents: &[andaime_store::AgentRow]| -> Option<String> {
        agents.iter().find(|a| a.id == id).and_then(|a| a.worker_id.clone())
    };
    let agents = store.agents(ctx.run_id).await.unwrap();
    assert_eq!(worker_of("builder-01", &agents).as_deref(), Some("w-01"), "the task's worker");
    let on_w01 = agents.iter().filter(|a| a.worker_id.as_deref() == Some("w-01")).count();
    let on_w02 = agents.iter().filter(|a| a.worker_id.as_deref() == Some("w-02")).count();
    assert_eq!((on_w01, on_w02), (2, 2), "two agents on each worker");

    // w-01 goes offline: the idle agent there moves, the agent on its task waits for it.
    workers.set_online(&["w-02"]);
    supervisor.place().await.unwrap();
    let agents = store.agents(ctx.run_id).await.unwrap();
    assert_eq!(worker_of("builder-01", &agents).as_deref(), Some("w-01"), "still waiting for its checkout's worker");
    let idle_offline: Vec<String> = agents
        .iter()
        .filter(|a| a.id != "builder-01" && a.worker_id.as_deref() != Some("w-02"))
        .map(|a| a.id.clone())
        .collect();
    assert!(idle_offline.is_empty(), "idle agents left on an offline worker: {idle_offline:?}");
}

/// Found by `restart-controller` (the controller killed with `kill -9` as the first tasks were
/// dispatched): the dispatcher used to claim a task (`claim_task`: running, owned by the agent)
/// and give it to the agent (`set_agent_work`) in two writes. A crash between them left the task
/// running under an agent that did not hold it, and the start-up after the crash never looked at
/// it: nobody worked on it again, and the tasks that depended on it never became ready. The claim
/// and the agent's task are now one write (`dispatch_task`), and start-up releases any running
/// task no agent holds.
#[tokio::test]
async fn a_task_claimed_just_before_a_crash_is_not_lost() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ctx) = run_ctx(dir.path(), 1).await;
    let workers = Arc::new(Workers { online: Mutex::new(vec!["w-01".into()]), removed: Mutex::default() });
    let link = Arc::clone(&workers) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = NewTask {
        key: "k1".into(),
        cluster: "build".into(),
        title: "Chaos unit c0001".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { done_test: "python3 check.py".into(), ..TaskData::default() },
    };
    let id = store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);

    // The task is running under builder-01, but builder-01 holds no task: a crash between the
    // old dispatcher's two writes (or a running task whose agent is gone).
    let data = TaskData { claims: 1, worker: Some("w-01".into()), ..TaskData::default() };
    assert!(store.claim_task(&id, "builder-01", data).await.unwrap());

    // The start-up after the crash.
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.resume_all().await.unwrap();

    let t = store.task(&id).await.unwrap().unwrap();
    let holder = store.agent("builder-01").await.unwrap().unwrap().task_id;
    assert!(
        t.state != TaskState::Running || holder.as_deref() == Some(id.as_str()),
        "{id} is {:?} under {:?}, but builder-01 holds {holder:?}: nobody will work on it",
        t.state,
        t.owner
    );
    assert_eq!((t.state, t.owner.as_deref()), (TaskState::Ready, None), "{id} went back to the queue");
    assert!(store.claim_task(&id, "builder-01", t.data).await.unwrap(), "{id} can be claimed again");
}

/// The dispatcher no longer writes the claim and the agent's task separately: `dispatch_task`
/// makes both at once, so there is no moment at which a task is running and no agent holds it.
#[tokio::test]
async fn a_dispatch_write_leaves_the_task_and_the_agent_together() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ctx) = run_ctx(dir.path(), 1).await;
    let workers = Arc::new(Workers { online: Mutex::new(vec!["w-01".into()]), removed: Mutex::default() });
    let link = Arc::clone(&workers) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let task = NewTask {
        key: "k1".into(),
        cluster: "build".into(),
        title: "Chaos unit c0002".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let id = store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
    let data = TaskData { claims: 1, worker: Some("w-01".into()), ..TaskData::default() };
    assert!(store.dispatch_task(&id, "builder-01", "w-01", data).await.unwrap());
    let t = store.task(&id).await.unwrap().unwrap();
    let a = store.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    assert_eq!(a.task_id.as_deref(), Some(id.as_str()));
    assert_eq!(a.worker_id.as_deref(), Some("w-01"));
}

/// Two build tasks with overlapping serial leases, each claimed through the legacy low-level
/// path (no claim rows yet) and held by its agent.
async fn two_conflicting_running_tasks(store: &Store, run: i64) -> (String, String) {
    let task = |key: &str, files: &[&str]| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("Chaos unit {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            done_test: "pytest".into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        },
    };
    let ids = store.add_tasks(run, vec![task("a", &["src/**"]), task("b", &["src/a.rs"])]).await.unwrap().unwrap();
    for (id, agent) in [(&ids[0], "builder-01"), (&ids[1], "builder-02")] {
        let data = store.task(id).await.unwrap().unwrap().data;
        assert!(store.claim_task(id, agent, data).await.unwrap());
        store.set_agent_work(agent, Some(id), Some("w-01")).await.unwrap();
    }
    (ids[0].clone(), ids[1].clone())
}

#[tokio::test]
async fn restart_rebuilds_missing_claims_and_releases_the_later_conflicting_task() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ctx) = run_ctx(dir.path(), 2).await;
    let workers = Arc::new(Workers { online: Mutex::new(vec!["w-01".into()]), removed: Mutex::default() });
    let link = Arc::clone(&workers) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let (first, second) = two_conflicting_running_tasks(&store, ctx.run_id).await;
    assert!(store.claim_rows(ctx.run_id).await.unwrap().is_empty(), "pre-claim rows: no persisted claims");
    // Let carry_on launch without doing work: the cancelled shutdown aborts every session at once.
    ctx.shutdown.cancel();
    let resumed = supervisor.resume_all().await.unwrap();
    assert_eq!(resumed, ["builder-01"], "only the accepted holder is carried on");
    let t1 = store.task(&first).await.unwrap().unwrap();
    assert_eq!((t1.state, t1.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    let t2 = store.task(&second).await.unwrap().unwrap();
    assert_eq!((t2.state, t2.owner.as_deref()), (TaskState::Ready, None), "the later conflicting task went back");
    let a2 = store.agent("builder-02").await.unwrap().unwrap();
    assert_eq!((a2.state, a2.task_id.as_deref()), (AgentState::Idle, None));
    let claims = store.claim_rows(ctx.run_id).await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(
        (claims[0].task_id.as_str(), claims[0].agent_id.as_str(), claims[0].generation),
        (first.as_str(), "builder-01", 0),
        "the accepted running task's claim is rewritten from its row"
    );
    let events = store.recent_events(30).await.unwrap();
    assert!(
        events.iter().any(|e| e.kind == "lease"
            && e.level == Level::Warn
            && e.subject == second
            && e.title == format!("{second} went back to the queue on restart")
            && e.detail == format!("its lease overlaps {first}'s")),
        "{events:?}"
    );

    // Repeating resume_all is idempotent: no second release and no extra claim row.
    supervisor.resume_all().await.unwrap();
    assert_eq!(store.task(&second).await.unwrap().unwrap().state, TaskState::Ready);
    assert_eq!(store.claim_rows(ctx.run_id).await.unwrap().len(), 1);
    let after = store.recent_events(30).await.unwrap();
    assert_eq!(
        after.iter().filter(|e| e.title.contains("went back to the queue on restart")).count(),
        1,
        "a retry does not release the task twice"
    );
    supervisor.stop_all().await;
}

#[tokio::test]
async fn paused_restart_validates_and_releases_conflicting_claims_before_unpause() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ctx) = run_ctx(dir.path(), 2).await;
    let workers = Arc::new(Workers { online: Mutex::new(vec!["w-01".into()]), removed: Mutex::default() });
    let link = Arc::clone(&workers) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let (first, second) = two_conflicting_running_tasks(&store, ctx.run_id).await;
    store.set_run_paused(ctx.run_id, true).await.unwrap();
    let resumed = supervisor.resume_all().await.unwrap();
    assert!(resumed.is_empty(), "a paused run starts no session on a restart");
    assert_eq!(store.task(&first).await.unwrap().unwrap().state, TaskState::Running);
    assert_eq!(
        store.task(&second).await.unwrap().unwrap().state,
        TaskState::Ready,
        "claim validation still runs while the run is paused"
    );
    assert_eq!(store.claim_rows(ctx.run_id).await.unwrap().len(), 1);

    // On unpause only the holder is carried on; the released task stays ready until dispatched.
    store.set_run_paused(ctx.run_id, false).await.unwrap();
    ctx.shutdown.cancel();
    let resumed = supervisor.resume_waiting().await.unwrap();
    assert_eq!(resumed, ["builder-01"]);
    assert_eq!(store.task(&second).await.unwrap().unwrap().state, TaskState::Ready);
    assert_eq!(store.claim_rows(ctx.run_id).await.unwrap().len(), 1);
    supervisor.stop_all().await;
}

#[tokio::test]
async fn restart_ignores_a_paused_owners_running_task_as_a_holder() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ctx) = run_ctx(dir.path(), 2).await;
    let workers = Arc::new(Workers { online: Mutex::new(vec!["w-01".into()]), removed: Mutex::default() });
    let link = Arc::clone(&workers) as Arc<dyn WorkerLink>;
    let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link), agent_tools(Arc::clone(&link)));
    supervisor.ensure_agents().await.unwrap();
    supervisor.place().await.unwrap();
    let (first, second) = two_conflicting_running_tasks(&store, ctx.run_id).await;
    store.set_agent_hold("builder-01", AgentState::Paused, "owner paused").await.unwrap();
    ctx.shutdown.cancel();
    let resumed = supervisor.resume_all().await.unwrap();
    assert_eq!(resumed, ["builder-02"], "an active running task resumes");
    assert_eq!(store.task(&first).await.unwrap().unwrap().state, TaskState::Running);
    assert_eq!(store.task(&second).await.unwrap().unwrap().state, TaskState::Running);
    let claims = store.claim_rows(ctx.run_id).await.unwrap();
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!(claims[0].task_id, second, "the paused owner's running task holds no claim");
    supervisor.stop_all().await;
}
