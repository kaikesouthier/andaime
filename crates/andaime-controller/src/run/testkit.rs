//! Test doubles the control agents' tests share: a scripted provider, models with a budget
//! switch, an agent control that records, and a run context on a temporary store.

use super::ModelRole;
use super::overseer::{AgentControl, Overseer, Told};
use super::plan::{PlanAsk, REPLAN_QUEUE};
use super::{Cluster, LiveSessions, Models, RoleModel, RunCtx, RunSettings, Spend, SpendState, Unavailable};
use crate::git::Repos;
use crate::hub::Hub;
use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Playbook, Role, Routes, Scheduler};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{NewAgent, NewTask, Store, TaskData};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

pub(crate) struct Answer(Vec<Result<StreamEvent, ProviderError>>);

/// An answer that calls these tools: (call id, name, arguments).
pub(crate) fn call_answer(calls: &[(&str, &str, Value)]) -> Answer {
    let mut events = Vec::new();
    for (i, (id, name, args)) in calls.iter().enumerate() {
        let index = u32::try_from(i).unwrap();
        events.push(Ok(StreamEvent::ToolCallStart { index, id: (*id).into(), name: (*name).into() }));
        events.push(Ok(StreamEvent::ToolCallArgsDelta { index, delta: args.to_string() }));
    }
    events.push(Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }));
    events.push(Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }));
    Answer(events)
}

/// A provider that answers from a script, in order, and tells the test about each request.
pub(crate) struct Script {
    answers: Mutex<VecDeque<Answer>>,
    /// What is answered once the script has run out.
    otherwise: Mutex<Option<fn() -> Answer>>,
    seen: Mutex<Vec<ChatRequest>>,
    tx: mpsc::UnboundedSender<ChatRequest>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<ChatRequest>>,
}

impl Script {
    fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            answers: Mutex::new(VecDeque::new()),
            otherwise: Mutex::new(None),
            seen: Mutex::new(Vec::new()),
            tx,
            rx: tokio::sync::Mutex::new(rx),
        })
    }

    pub(crate) fn push(&self, answer: Answer) {
        self.answers.lock().unwrap().push_back(answer);
    }

    pub(crate) fn otherwise(&self, answer: fn() -> Answer) {
        *self.otherwise.lock().unwrap() = Some(answer);
    }

    pub(crate) fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub(crate) fn seen(&self) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().clone()
    }

    /// Waits for the next request and returns its first message's text.
    pub(crate) async fn next_request(&self) -> String {
        let req = self.rx.lock().await.recv().await.unwrap();
        text(req.messages.first().unwrap())
    }
}

/// The text of a message, whatever its kind.
pub(crate) fn text(m: &ChatMessage) -> String {
    match m {
        ChatMessage::User { content } => content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::Image { .. } | ContentPart::Picture(_) => None,
            })
            .collect(),
        ChatMessage::Assistant { text, .. } => text.clone().unwrap_or_default(),
        ChatMessage::Tool { content, .. } => content.clone(),
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.seen.lock().unwrap().push(req.clone());
        let _ = self.tx.send(req);
        let next = self.answers.lock().unwrap().pop_front();
        let otherwise = *self.otherwise.lock().unwrap();
        let Some(Answer(events)) = next.or_else(|| otherwise.map(|answer| answer())) else {
            panic!("the script ran out");
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Models on the script, with a switch for the paid provider's budget.
pub(crate) struct TestModels {
    script: Arc<Script>,
    over: Mutex<HashMap<ModelRole, u32>>,
    spend: Mutex<Vec<Spend>>,
    role_model: Mutex<Option<RoleModel>>,
    schedulers: Mutex<Vec<andaime_agent::SchedulerSnapshot>>,
    pub(crate) used: Mutex<Vec<(UsageRole, String, String, Usage)>>,
}

impl TestModels {
    /// The next `times` requests for `role`'s routes find the budget used up.
    pub(crate) fn over_budget(&self, role: ModelRole, times: u32) {
        self.over.lock().unwrap().insert(role, times);
    }

    /// What `role_model` answers: the role's provider, model and budget state.
    pub(crate) fn set_role_model(&self, role: RoleModel) {
        *self.role_model.lock().unwrap() = Some(role);
    }

    pub(crate) fn set_spend(&self, state: SpendState) {
        *self.spend.lock().unwrap() = vec![Spend {
            provider: "deepseek".into(),
            day: "2026-12-18".into(),
            dollars: 1.0,
            target: 2.0,
            cap: 3.0,
            balance: None,
            balance_shared: true,
            balance_floor: Some(15.0),
            state,
        }];
    }

    /// What `schedulers` answers for the digest's provider queue section.
    pub(crate) fn set_schedulers(&self, pools: Vec<andaime_agent::SchedulerSnapshot>) {
        *self.schedulers.lock().unwrap() = pools;
    }
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        if let Some(n) = self.over.lock().unwrap().get_mut(&role).filter(|n| **n > 0) {
            *n -= 1;
            return Err(Unavailable::OverBudget { provider: "deepseek".into() });
        }
        let provider: Arc<dyn Provider> = self.script.clone();
        let main = ModelRoute {
            provider,
            model: format!("{role:?}").to_lowercase(),
            scheduler: Scheduler::new("scripted", 4, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("scripted", BreakerConfig::default())),
            accepts_images: true,
            context_window: 128_000,
            max_tokens: 4096,
        };
        Ok(Routes { main, fallback: None, rescue: None, pool: Vec::new() })
    }

    fn usage(&self, role: UsageRole, provider: &str, model: &str, _key: Option<&str>, usage: &Usage) {
        self.used.lock().unwrap().push((role, provider.into(), model.into(), *usage));
    }

    fn spend(&self) -> Vec<Spend> {
        self.spend.lock().unwrap().clone()
    }

    fn role_model(&self, _role: ModelRole) -> Option<RoleModel> {
        self.role_model.lock().unwrap().clone()
    }

    fn schedulers(&self) -> Vec<andaime_agent::SchedulerSnapshot> {
        self.schedulers.lock().unwrap().clone()
    }
}

/// Records what the control agents asked of the supervisor.
#[derive(Default)]
pub(crate) struct TestControl {
    calls: Mutex<Vec<String>>,
}

impl TestControl {
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentControl for TestControl {
    async fn pause(&self, agent: &str, reason: &str) {
        self.calls.lock().unwrap().push(format!("pause {agent} {reason}"));
    }

    async fn resume(&self, agent: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("resume {agent}"));
        Ok(())
    }

    async fn message(&self, agent: &str, text: &str) -> Told {
        self.calls.lock().unwrap().push(format!("message {agent} {text}"));
        Told::Now
    }

    async fn release(&self, agent: &str, task: &str) {
        self.calls.lock().unwrap().push(format!("release {agent} {task}"));
    }
}

pub(crate) struct Kit {
    _dir: tempfile::TempDir,
    pub(crate) ctx: RunCtx,
    pub(crate) script: Arc<Script>,
    pub(crate) models: Arc<TestModels>,
    pub(crate) control: Arc<TestControl>,
}

impl Kit {
    pub(crate) async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let run = store.current_run("demo").await.unwrap();
        let shutdown = CancellationToken::new();
        let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
        let hub = Hub::new(store.clone(), ca, Duration::from_secs(30), shutdown.clone());
        let repos = Arc::new(Repos::new(dir.path()).unwrap());
        let script = Script::new();
        let models = Arc::new(TestModels {
            script: Arc::clone(&script),
            over: Mutex::new(HashMap::new()),
            spend: Mutex::new(Vec::new()),
            role_model: Mutex::new(None),
            schedulers: Mutex::new(Vec::new()),
            used: Mutex::new(Vec::new()),
        });
        let cluster = |id: &str, role: Role| Cluster {
            id: id.into(),
            role,
            agents: 2,
            playbook: Playbook { name: id.into(), text: String::new() },
            network_profile: "open".into(),
        };
        let settings = RunSettings {
            project: "demo".into(),
            goal: "A link shortener with tests.".into(),
            standards: None,
            pages: crate::run::pages::Pages::default(),
            done_test: Some("pytest".into()),
            checks: Vec::new(),
            clusters: vec![cluster("core", Role::Builder), cluster("study", Role::Researcher)],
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
            max_turns: 20,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: None,
            flow: crate::run::FlowSettings::default(),
        };
        let (events, _) = broadcast::channel(256);
        let models_dyn: Arc<dyn Models> = models.clone();
        let ctx = RunCtx {
            store,
            hub,
            repos,
            models: models_dyn,
            settings: Arc::new(settings),
            run_id: run.id,
            names: crate::run::names::Names::default(),
            events,
            shutdown,
            live: Arc::default(),
            known: Arc::default(),
        };
        Self { _dir: dir, ctx, script, models, control: Arc::new(TestControl::default()) }
    }

    pub(crate) fn overseer(&self) -> (Overseer, mpsc::Receiver<PlanAsk>) {
        let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
        let control: Arc<dyn AgentControl> = self.control.clone();
        let phases = ["discover", "build", "harden", "run"].map(String::from).to_vec();
        (Overseer { control, replan: tx, phases, live: LiveSessions::none() }, rx)
    }

    pub(crate) async fn add_task(&self, title: &str) -> String {
        let task = NewTask {
            key: "k".into(),
            cluster: "core".into(),
            title: title.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: vec!["src/**".into()], done_test: "pytest".into(), ..TaskData::default() },
        };
        self.ctx.store.add_tasks(self.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
    }

    pub(crate) async fn add_agent(&self, id: &str) {
        let agent = NewAgent { id: id.into(), run_id: self.ctx.run_id, cluster: "core".into(), role: "builder".into() };
        self.ctx.store.upsert_agent(agent).await.unwrap();
    }
}
