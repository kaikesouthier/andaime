//! Tools, a journal and routes for a session, and the session run to its end.

use crate::script::Script;
use andaime_agent::{
    Activity, Bad, Breaker, BreakerConfig, Ctl, Ended, HostCall, HostResult, Journal, JournalError, LadderConfig,
    ModelRoute, PathRules, Priority, Resolution, Role, Routes, Saved, Scheduler, Session, Spec, Streaming, Ticket,
    ToolHost,
};
use andaime_core::{ChatMessage, ChatRequest, Picture, StreamEvent, ToolSpec, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError, ProviderLoad};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ---- a tool host and a journal that remember everything -----------------------------------------

#[derive(Default)]
pub(super) struct Host {
    pub(super) calls: Mutex<Vec<(String, String, Value)>>,
    /// While set, calls wait for this token before answering.
    pub(super) hold: Mutex<Option<CancellationToken>>,
    running: Mutex<u32>,
    pub(super) max_running: Mutex<u32>,
}

impl Host {
    pub(super) fn names(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|(_, n, _)| n.clone()).collect()
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|(id, _, _)| id.clone()).collect()
    }
}

#[async_trait]
impl ToolHost for Host {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        self.calls.lock().unwrap().push((call.exec_id.clone(), call.name.to_owned(), call.args.clone()));
        {
            let mut r = self.running.lock().unwrap();
            *r += 1;
            let mut m = self.max_running.lock().unwrap();
            *m = (*m).max(*r);
        }
        let hold = self.hold.lock().unwrap().clone();
        if let Some(h) = hold {
            tokio::select! {
                () = h.cancelled() => {}
                () = call.cancel.cancelled() => {}
            }
        }
        *self.running.lock().unwrap() -= 1;
        if call.name == "finish" {
            return HostResult { end: true, ..HostResult::ok("Finished.") };
        }
        if call.name == "look" {
            let page = call.args["page"].as_str().unwrap_or("/");
            let images = [375, 1440].map(|w| Picture {
                file: Some(format!("{w}.jpg")),
                ..Picture::new(format!("{page} at {w} px"), "image/jpeg", "")
            });
            return HostResult { images: images.to_vec(), ..HostResult::ok(format!("looked at {page}")) };
        }
        HostResult::ok(format!("ran {}", call.name))
    }
}

#[derive(Default)]
pub(super) struct Book {
    pub(super) messages: Mutex<Vec<(u64, ChatMessage)>>,
    pub(super) checkpoints: Mutex<Vec<(u64, String)>>,
    pub(super) bad: Mutex<Vec<(Vec<andaime_agent::BadKind>, Resolution)>>,
    pub(super) usage: Mutex<Vec<(String, String, Usage)>>,
    /// The role of each entry of `usage`.
    pub(super) roles: Mutex<Vec<UsageRole>>,
    /// The key of each entry of `usage`; `None` for a legacy provider.
    pub(super) keys: Mutex<Vec<Option<String>>>,
    /// What streamed in, and when an answer was stored: `start`, `text`, `call read`, `dropped`, `stored`.
    pub(super) streamed: Mutex<Vec<String>>,
    /// What it was said to do: `queued`, `thinking`, `tool`.
    pub(super) doing: Mutex<Vec<&'static str>>,
}

impl Book {
    pub(super) fn saved(&self) -> Saved {
        let cp = self.checkpoints.lock().unwrap().last().cloned();
        let first = cp.as_ref().map_or(0, |(s, _)| *s);
        let messages = self.messages.lock().unwrap().iter().filter(|(s, _)| *s == 0 || *s >= first).cloned().collect();
        Saved { messages, checkpoint: cp, compactions: u32::try_from(self.checkpoints.lock().unwrap().len()).unwrap() }
    }

    pub(super) fn tool_results(&self) -> Vec<String> {
        self.messages
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, m)| match m {
                ChatMessage::Tool { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }
}

#[async_trait]
impl Journal for Book {
    async fn message(&self, seq: u64, message: &ChatMessage, _model: Option<&str>) -> Result<(), JournalError> {
        let mut m = self.messages.lock().unwrap();
        if m.is_empty() {
            m.push((0, ChatMessage::user_text("packet")));
        }
        m.push((seq, message.clone()));
        if matches!(message, ChatMessage::Assistant { .. }) {
            self.streamed.lock().unwrap().push("stored".into());
        }
        Ok(())
    }

    async fn checkpoint(&self, first_kept: u64, text: &str) -> Result<(), JournalError> {
        self.checkpoints.lock().unwrap().push((first_kept, text.to_owned()));
        Ok(())
    }

    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution) {
        self.bad.lock().unwrap().push((bad.iter().map(|b| b.kind).collect(), resolution));
    }

    async fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.usage.lock().unwrap().push((provider.into(), model.into(), *usage));
        self.roles.lock().unwrap().push(role);
        self.keys.lock().unwrap().push(key.map(str::to_owned));
    }

    async fn activity(&self, activity: Activity<'_>) {
        let doing = match activity {
            Activity::Queued => "queued",
            Activity::Thinking { .. } => "thinking",
            Activity::Tool { .. } => "tool",
        };
        self.doing.lock().unwrap().push(doing);
    }

    fn streaming(&self, streaming: Streaming<'_>) {
        let line = match streaming {
            Streaming::Started => "start".to_owned(),
            Streaming::Dropped => "dropped".to_owned(),
            Streaming::Event(StreamEvent::TextDelta { .. }) => "text".to_owned(),
            Streaming::Event(StreamEvent::ReasoningDelta { .. }) => "reasoning".to_owned(),
            Streaming::Event(StreamEvent::ToolCallStart { name, .. }) => format!("call {name}"),
            Streaming::Event(StreamEvent::ToolCallArgsDelta { .. }) => "args".to_owned(),
            Streaming::Event(StreamEvent::Usage { .. } | StreamEvent::Finish { .. }) => return,
        };
        self.streamed.lock().unwrap().push(line);
    }
}

// ---- the setup ----------------------------------------------------------------------------------

pub(super) const WS: &str = "/work/linkshort/builder-01";

pub(super) fn tool(name: &str) -> ToolSpec {
    ToolSpec { name: name.into(), description: name.into(), parameters: json!({"type": "object"}) }
}

pub(super) fn route(p: &Arc<Script>, model: &str, window: u32) -> ModelRoute {
    ModelRoute {
        provider: Arc::clone(p) as Arc<dyn Provider>,
        model: model.into(),
        scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
        breaker: Arc::new(Breaker::new(p.id().to_owned(), BreakerConfig::default())),
        accepts_images: true,
        context_window: window,
        max_tokens: 1000,
    }
}

pub(super) fn route_on(provider: Arc<dyn Provider>, model: &str, window: u32, streams: u32) -> ModelRoute {
    let id = provider.id().to_owned();
    ModelRoute {
        provider,
        model: model.into(),
        scheduler: Scheduler::new("pool", streams.max(1), Duration::from_secs(60)),
        breaker: Arc::new(Breaker::new(id, BreakerConfig::default())),
        accepts_images: true,
        context_window: window,
        max_tokens: 1000,
    }
}

/// A provider wrapper whose reported load can be set by the test.
pub(super) struct LoadProv {
    inner: Arc<Script>,
    pub(super) in_use: AtomicU32,
    pub(super) paused_ms: AtomicU64,
    capacity: AtomicU32,
    /// The measured pace, in ms; zero for none.
    pub(super) pace_ms: AtomicU64,
}

impl LoadProv {
    pub(super) fn new(inner: Arc<Script>, capacity: u32) -> Arc<Self> {
        Arc::new(Self {
            inner,
            in_use: AtomicU32::new(0),
            paused_ms: AtomicU64::new(0),
            capacity: AtomicU32::new(capacity),
            pace_ms: AtomicU64::new(0),
        })
    }
}

#[async_trait]
impl Provider for LoadProv {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn load(&self) -> ProviderLoad {
        ProviderLoad {
            in_use: self.in_use.load(Ordering::Relaxed),
            queued: 0,
            paused_ms: self.paused_ms.load(Ordering::Relaxed),
            start_wait_ms: self.paused_ms.load(Ordering::Relaxed),
            requests: 0,
            capacity: self.capacity.load(Ordering::Relaxed),
        }
    }

    fn pace(&self, _model: &str) -> Option<Duration> {
        let ms = self.pace_ms.load(Ordering::Relaxed);
        (ms > 0).then(|| Duration::from_millis(ms))
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.inner.stream(req, cancel).await
    }
}

pub(super) fn spec(lease: &[&str]) -> Spec {
    Spec {
        agent: "builder-01".into(),
        session: 3,
        role: Role::Builder,
        system: "system".into(),
        tools: ["read", "list", "write", "shell", "finish"].map(tool).to_vec(),
        parallel: ["read", "list"].map(String::from).into_iter().collect(),
        rules: PathRules::new(Some(WS.into()), &lease.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap(),
        ladder: LadderConfig::default(),
        compact_at_pct: 60,
        max_turns: 50,
        ticket: Ticket { agent: "builder-01".into(), what: "T-001".into(), priority: Priority::Normal, unblocks: 0 },
    }
}

pub(super) struct Run {
    pub(super) host: Arc<Host>,
    pub(super) book: Arc<Book>,
    pub(super) ended: Ended,
}

pub(super) async fn run_with(routes: Routes, spec: Spec, saved: Saved, book: Arc<Book>, host: Arc<Host>) -> Run {
    let session = Session::new(
        spec,
        routes,
        Arc::clone(&host) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        saved,
    );
    let (_tx, mut rx) = mpsc::channel(4);
    let ended = session.run(&mut rx, &Ctl::default()).await;
    Run { host, book, ended }
}

pub(super) async fn run(main: &Arc<Script>) -> Run {
    let routes = Routes { main: route(main, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    run_with(routes, spec(&[]), Saved::new("Make the tests pass."), Arc::default(), Arc::default()).await
}

pub(super) fn assistant_texts(book: &Book) -> Vec<String> {
    book.messages
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(_, m)| match m {
            ChatMessage::Assistant { text: Some(t), .. } => Some(t.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn named(p: &Arc<Script>, model: &str, window: u32, accepts_images: bool) -> ModelRoute {
    let mut route = route(p, model, window);
    route.accepts_images = accepts_images;
    route
}
