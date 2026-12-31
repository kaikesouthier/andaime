//! Workers and an audit model that take a set time for each call.

use crate::bare::Bare;
use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{CleanOutcome, ExecCall, GateError, GateExec, GateWorker};
use andaime_controller::run::{ModelRole, Models, Spend, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

// ---- the benchmark worker fake --------------------------------------------------------------------

pub(super) struct BenchFake {
    bare: Bare,
    workers: Vec<String>,
    slots: u32,
    delay_ms: u64,
    journal: Mutex<HashMap<(String, String), ToolOutput>>,
    pub(super) cleaned: Mutex<Vec<(String, String)>>,
    pub(super) abandoned: Mutex<Vec<(String, String)>>,
}

impl BenchFake {
    pub(super) fn new(bare: Bare, delay_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: vec!["w-01".into(), "w-02".into(), "w-03".into(), "w-04".into()],
            slots: 3,
            delay_ms,
            journal: Mutex::default(),
            cleaned: Mutex::default(),
            abandoned: Mutex::default(),
        })
    }

    fn run_call(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap_or_default();
                let into = call.input["into"].as_str().unwrap_or(MAIN);
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge_into(branch, into, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["src/t.txt"], "stat": " src/t.txt | 1 +", "patch": "+work", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap_or_default();
                if command == "pwd" {
                    let cwd = call.cwd.as_deref().unwrap_or_default();
                    return ToolOutput::ok(format!("/work/{cwd}\n"));
                }
                if command == "pytest -q" {
                    ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}))
                } else {
                    ToolOutput::ok("test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]")
                        .with_metadata(json!({"exit_code": 0}))
                }
            }
            ("read", _) => ToolOutput::ok("print('a')"),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for BenchFake {
    fn workers(&self) -> Vec<String> {
        let mut ids = self.workers.clone();
        ids.sort();
        ids
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        if !self.workers.iter().any(|w| w == worker) {
            return None;
        }
        Some(GateWorker {
            id: worker.to_owned(),
            boot_id: format!("boot-{worker}"),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            cpus: 4,
            memory_mb: 4096,
            slots: self.slots,
            running: 0,
            labels: Vec::new(),
            checkout_commit: false,
            verify_checkout: false,
            gate_cleanup: true,
            look: false,
            strained: false,
            leaves: false,
            ..GateWorker::default()
        })
    }

    async fn clean_dir(
        &self,
        worker: &str,
        dir: &str,
        _min_age_secs: u32,
        _cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        self.cleaned.lock().unwrap().push((worker.to_owned(), dir.to_owned()));
        Ok(CleanOutcome::Cleaned)
    }

    async fn abandon_prefix(&self, worker: &str, prefix: &str, _reason: &str) -> Result<usize, GateError> {
        self.abandoned.lock().unwrap().push((worker.to_owned(), prefix.to_owned()));
        let mut journal = self.journal.lock().unwrap();
        let before = journal.len();
        journal.retain(|(w, id), _| !(w == worker && id.starts_with(prefix)));
        Ok(before - journal.len())
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if !self.workers.iter().any(|w| w == &call.worker) {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        let key = (call.worker.clone(), call.id.clone());
        if let Some(out) = self.journal.lock().unwrap().get(&key) {
            return Ok(out.clone());
        }
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let is_delayed = match (call.tool.as_str(), action) {
            ("repo", "merge" | "diff") => true,
            ("shell", _) => call.input["command"].as_str() != Some("pwd"),
            _ => false,
        };
        if is_delayed && self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        let out = self.run_call(&call);
        self.journal.lock().unwrap().insert(key, out.clone());
        Ok(out)
    }
}

// ---- the benchmark audit model --------------------------------------------------------------------

pub(super) struct BenchProvider {
    pub(super) requests: AtomicU64,
    pub(super) tokens: AtomicU64,
}

#[async_trait]
impl Provider for BenchProvider {
    fn id(&self) -> &str {
        "bench"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.tokens.fetch_add(11, Ordering::SeqCst);
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"decision": "approve"}).to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct BenchModels {
    routes: Routes,
}

impl Models for BenchModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        Ok(self.routes.clone())
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

pub(super) fn bench_models() -> (Arc<dyn Models>, Arc<BenchProvider>) {
    let provider = Arc::new(BenchProvider { requests: AtomicU64::new(0), tokens: AtomicU64::new(0) });
    let erased: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let routes = Routes {
        main: ModelRoute {
            provider: erased,
            model: "bench".into(),
            scheduler: Scheduler::new("bench", 8, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("bench", BreakerConfig::default())),
            accepts_images: true,
            context_window: 100_000,
            max_tokens: 1000,
        },
        fallback: None,
        rescue: None,
        pool: Vec::new(),
    };
    (Arc::new(BenchModels { routes }), provider)
}
