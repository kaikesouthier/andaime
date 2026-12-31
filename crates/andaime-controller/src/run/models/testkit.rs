//! A pretend client that answers as it is told, and a pool of them, for the tests of this folder.

use super::ProviderModels;
use crate::config::{Config, Env};
use crate::run::budget::{Budget, ManualClock};
use andaime_core::{ChatRequest, StreamEvent, Usage};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use futures::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use tokio_util::sync::CancellationToken;

pub(super) const NOON: i64 = 1_797_552_000_000 + 43_200_000;

pub(super) const CONFIG: &str = r#"
        [providers.deepseek]
        base_url_env = "T1_MODELS_DS_URL"
        api_key_env = "T1_MODELS_DS_KEY"
        model = "deepseek-v4-pro"
        lane = "control"
        streams = 4
        context_window = 128000
        max_tokens = 16000
        [providers.deepseek.prices]
        input_cache_hit = 0.1
        input_cache_miss = 1.0
        output = 2.0

        [providers.driftwood]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen-3.8-max"
        streams = 24
        context_window = 50000
        max_tokens = 8000

        [providers.driftwood2]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen-4-max"
        account = "driftwood"
        streams = 24
        context_window = 50000
        max_tokens = 8000

        [budget.deepseek]
        target_dollars_per_day = 2.0
        cap_dollars_per_day = 5.0

        [roles]
        overseer = { provider = "deepseek", model = "deepseek-v4-pro" }
        watchdog = { provider = "deepseek", model = "deepseek-flash" }
        [roles.master]
        provider = "deepseek"
        model = "deepseek-flash"
        fallback = { provider = "driftwood", model = "qwen-4-max" }
        [roles.worker]
        provider = "driftwood"
        model = "qwen-3.8-max"
        fallback = { provider = "driftwood2", model = "qwen-4-max" }
        rescue = { provider = "driftwood", model = "kimi-k3" }
    "#;

pub(super) fn env() -> Env {
    Env::new(HashMap::from([
        ("T1_MODELS_DS_URL".to_owned(), "http://127.0.0.1:9".to_owned()),
        ("T1_MODELS_DS_KEY".to_owned(), "sk-t1-models".to_owned()),
    ]))
}

// ---- Explicit provider key pools -------------------------------------------------------

pub(super) const POOL_CONFIG: &str = r#"
        [providers.driftwood]
        base_url = "http://127.0.0.1:9/v1"
        model = "qwen"
        streams = 10
        [providers.driftwood.limits]
        max_rps = 1000
        max_concurrency = 64
        [[providers.driftwood.keys]]
        id = "k1"
        api_key_env = "K1"
        streams = 10
        [[providers.driftwood.keys]]
        id = "k2"
        api_key_env = "K2"
        streams = 6
        [roles]
        worker = { provider = "driftwood", model = "qwen" }
    "#;

pub(super) enum Reply {
    Events(Vec<StreamEvent>),
    Error(ProviderError),
    Held(futures::channel::mpsc::UnboundedReceiver<Result<StreamEvent, ProviderError>>),
}

pub(super) struct KeyClient {
    calls: AtomicU32,
    replies: std::sync::Mutex<std::collections::VecDeque<Reply>>,
    sends_reasoning: bool,
}

impl KeyClient {
    pub(super) fn new(replies: Vec<Reply>) -> Arc<Self> {
        Self::with_reasoning(replies, false)
    }

    pub(super) fn with_reasoning(replies: Vec<Reply>, sends_reasoning: bool) -> Arc<Self> {
        Arc::new(Self { calls: AtomicU32::new(0), replies: std::sync::Mutex::new(replies.into()), sends_reasoning })
    }

    pub(super) fn calls(&self) -> u32 {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for KeyClient {
    fn id(&self) -> &str {
        "driftwood"
    }

    fn sends_reasoning(&self) -> bool {
        self.sends_reasoning
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let reply = self.replies.lock().unwrap().pop_front().expect("an answer for every call");
        match reply {
            Reply::Events(events) => Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed()),
            Reply::Error(error) => Err(error),
            Reply::Held(rx) => Ok(rx.boxed()),
        }
    }
}

pub(super) fn ok_events() -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta { text: "hi".into() },
        StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 2, ..Usage::default() } },
        StreamEvent::Finish { reason: andaime_core::FinishReason::Stop },
    ]
}

pub(super) fn simple_req() -> ChatRequest {
    ChatRequest {
        model: "qwen".into(),
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: Some(100),
        temperature: None,
        tool_choice: andaime_core::ToolChoice::Auto,
    }
}

pub(super) fn pool_models(config_text: &str, keys: &[(&str, Arc<KeyClient>)]) -> (ProviderModels, Arc<Budget>) {
    let config = Config::parse(config_text).unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON)));
    let clients: BTreeMap<(String, String), Arc<dyn Provider>> = keys
        .iter()
        .map(|(id, c)| (("driftwood".to_owned(), (*id).to_owned()), Arc::clone(c) as Arc<dyn Provider>))
        .collect();
    let m = ProviderModels::with_pool_clients(&config, &clients, &[], Arc::clone(&budget)).unwrap();
    (m, budget)
}

pub(super) fn answers(n: usize) -> Vec<Reply> {
    (0..n).map(|_| Reply::Events(ok_events())).collect()
}

pub(super) struct Held;

impl andaime_provider::SlotGuard for Held {}
