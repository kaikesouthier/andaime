//! Settings with a paid account, a provider that answers from a script, and a plan master that asks it.

use andaime_agent::{
    Activity, Bad, Ended, HostCall, HostResult, Journal, JournalError, LadderConfig, PathRules, Priority, Resolution,
    Role, Saved, Session, Spec, Ticket, ToolHost,
};
use andaime_controller::config::{Config, Env};
use andaime_controller::run::budget::{Budget, Clock, ManualClock};
use andaime_controller::run::models::ProviderModels;
use andaime_controller::run::{ModelRole, Models};
use andaime_core::{ChatMessage, ChatRequest, FinishReason, StreamEvent, ToolSpec, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// 2026-12-18T12:00:00Z.
pub(super) const NOON: i64 = 1_797_552_000_000 + 43_200_000;

/// DeepSeek for the control roles at $1 per million uncached input and $2 per million output,
/// a $5 daily cap; driftwood for the workers. Limits are wide so the tests do not wait.
pub(super) const CONFIG: &str = r#"
    [providers.deepseek]
    base_url = "http://127.0.0.1:9"
    model = "deepseek-flash"
    lane = "control"
    streams = 4
    context_window = 128000
    max_tokens = 8000
    [providers.deepseek.limits]
    max_rps = 1000
    burst = 100
    [providers.deepseek.prices]
    input_cache_hit = 0.1
    input_cache_miss = 1.0
    output = 2.0

    [providers.driftwood]
    base_url = "http://127.0.0.1:9"
    model = "qwen"
    streams = 24
    context_window = 50000
    max_tokens = 8000
    [providers.driftwood.limits]
    max_rps = 1000
    burst = 100

    [budget.deepseek]
    target_dollars_per_day = 2.0
    cap_dollars_per_day = 5.0

    [roles]
    overseer = { provider = "deepseek", model = "deepseek-flash" }
    master = { provider = "deepseek", model = "deepseek-flash" }
    watchdog = { provider = "deepseek", model = "deepseek-flash" }
    worker = { provider = "driftwood", model = "qwen" }
"#;

pub(super) type Events = Vec<Result<StreamEvent, ProviderError>>;

/// A provider that answers from a script, then repeats its last answer forever.
pub(super) struct Script {
    id: String,
    answers: Mutex<VecDeque<Events>>,
    last: Mutex<Option<Events>>,
    requests: AtomicUsize,
}

impl Script {
    pub(super) fn new(id: &str, answers: Vec<Events>) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            answers: Mutex::new(answers.into()),
            last: Mutex::new(None),
            requests: AtomicUsize::new(0),
        })
    }

    pub(super) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// A copy of `events`, for the repeat.
fn copy(events: &Events) -> Events {
    events.clone()
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let next = self.answers.lock().unwrap().pop_front();
        let events = match next {
            Some(events) => {
                *self.last.lock().unwrap() = Some(copy(&events));
                events
            }
            None => copy(self.last.lock().unwrap().as_ref().expect("the script is empty")),
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// An answer that calls `note`, reporting `usage`.
pub(super) fn note_call(usage: Usage) -> Events {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "note".into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"text": "x"}).to_string() }),
        Ok(StreamEvent::Usage { usage }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

/// The models of `CONFIG` on scripted clients, with a budget on a manual clock.
pub(super) fn models(config: &Config, clients: &[&Arc<Script>]) -> (Arc<ProviderModels>, Arc<ManualClock>) {
    let clock = ManualClock::new(NOON);
    let budget = Arc::new(Budget::new(config, &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>));
    let clients: BTreeMap<String, Arc<dyn Provider>> =
        clients.iter().map(|c| (c.id.clone(), Arc::clone(*c) as Arc<dyn Provider>)).collect();
    (Arc::new(ProviderModels::with_clients(config, clients, &[], budget).unwrap()), clock)
}

/// A journal that books usage the way the controller's journals do (`StoreJournal::usage`).
struct BookingJournal {
    models: Arc<dyn Models>,
}

#[async_trait]
impl Journal for BookingJournal {
    async fn message(&self, _seq: u64, _message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        Ok(())
    }
    async fn checkpoint(&self, _first_kept: u64, _text: &str) -> Result<(), JournalError> {
        Ok(())
    }
    async fn bad_turns(&self, _bad: &[Bad], _resolution: Resolution) {}
    async fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.models.usage(role, provider, model, key, usage);
    }
    async fn activity(&self, _activity: Activity<'_>) {}
}

struct NoteHost;

#[async_trait]
impl ToolHost for NoteHost {
    async fn call(&self, _call: HostCall<'_>) -> HostResult {
        HostResult::ok("noted")
    }
}

/// A plan-master-like session: `max_turns` turns of `note` calls, never `finish`.
pub(super) async fn run_master(models: &Arc<ProviderModels>, max_turns: u32) -> Ended {
    run_master_with(models, max_turns, &andaime_agent::Ctl::default()).await
}

/// [`run_master`], stopped or aborted through `ctl`.
pub(super) async fn run_master_with(models: &Arc<ProviderModels>, max_turns: u32, ctl: &andaime_agent::Ctl) -> Ended {
    let routes = models.routes(ModelRole::Master).unwrap();
    let spec = Spec {
        agent: "master-plan".into(),
        session: 1,
        role: Role::Planner,
        system: "Plan.".into(),
        tools: vec![ToolSpec {
            name: "note".into(),
            description: "Write a note.".into(),
            parameters: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        }],
        parallel: std::collections::HashSet::new(),
        rules: PathRules::default(),
        ladder: LadderConfig::default(),
        compact_at_pct: 60,
        max_turns,
        ticket: Ticket { agent: "master-plan".into(), what: "plan".into(), priority: Priority::Control, unblocks: 0 },
    };
    let models_dyn: Arc<dyn Models> = models.clone();
    let journal = Arc::new(BookingJournal { models: models_dyn });
    let session = Session::new(spec, routes, Arc::new(NoteHost), journal, Saved::new("Plan the project."));
    let (_tx, mut rx) = mpsc::channel(1);
    tokio::time::timeout(Duration::from_secs(60), session.run(&mut rx, ctl)).await.expect("the session hung")
}

pub(super) fn deepseek_dollars(models: &ProviderModels) -> f64 {
    models.spend().iter().find(|s| s.provider == "deepseek").unwrap().dollars
}
