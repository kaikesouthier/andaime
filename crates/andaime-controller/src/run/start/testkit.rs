//! A worker that reads as told, for the tests of this folder.

use crate::git::{MAIN, Repos};
use crate::hub::Hub;
use crate::run::host::{LinkError, WorkerLink};
use crate::run::{GateSettings, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_agent::{LadderConfig, Routes};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_proto::{Capabilities, Sandbox, SandboxCaps};
use andaime_store::{EnrollOutcome, Enrollment, LeasePolicy, NewExec, NewToken, Store};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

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

pub(super) struct ReadLink {
    pub(super) online: Vec<String>,
    pub(super) caps: Mutex<HashMap<String, Capabilities>>,
    pub(super) answers: Mutex<HashMap<(String, String), ToolOutput>>,
    pub(super) execs: Mutex<Vec<NewExec>>,
}

impl ReadLink {
    pub(super) fn new(online: &[&str], caps: &[&str], answers: Vec<(&str, &str, ToolOutput)>) -> Arc<Self> {
        let mut map = HashMap::new();
        for (worker, action, answer) in answers {
            map.insert((worker.to_owned(), action.to_owned()), answer);
        }
        let caps = caps
            .iter()
            .map(|w| {
                (
                    (*w).to_owned(),
                    Capabilities {
                        tools: vec!["repo".into()],
                        checkout_commit: true,
                        verify_checkout: true,
                        ..Capabilities::default()
                    },
                )
            })
            .collect();
        Arc::new(Self {
            online: online.iter().map(|w| (*w).to_owned()).collect(),
            caps: Mutex::new(caps),
            answers: Mutex::new(map),
            execs: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn actions(&self) -> Vec<(String, String)> {
        self.execs
            .lock()
            .unwrap()
            .iter()
            .map(|e| {
                (e.worker_id.clone(), e.input.get("action").and_then(Value::as_str).unwrap_or_default().to_owned())
            })
            .collect()
    }
}

#[async_trait]
impl WorkerLink for ReadLink {
    fn online(&self) -> Vec<String> {
        self.online.clone()
    }
    fn worker_caps(&self, worker: &str) -> Option<Capabilities> {
        self.caps.lock().unwrap().get(worker).cloned()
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
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default().to_owned();
        let key = (exec.worker_id.clone(), action.clone());
        self.execs.lock().unwrap().push(exec);
        match self.answers.lock().unwrap().get(&key).cloned() {
            Some(out) => Ok(out),
            None => Ok(ToolOutput::error(format!("Error: bad repo input: unknown variant `{action}`"))),
        }
    }
    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) ctx: RunCtx,
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

async fn enroll(store: &Store, name: &str) -> String {
    let token = format!("t-{name}");
    store
        .create_token(NewToken { id: &token, secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(60) })
        .await
        .unwrap();
    let req = Enrollment { token_id: token, secret: "s".into(), name: name.into(), capabilities: json!({}) };
    match store.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap() {
        EnrollOutcome::Enrolled { worker_id, .. } => worker_id,
        EnrollOutcome::Refused(p) => panic!("refused: {p:?}"),
    }
}

pub(super) async fn world(workers: &[&str]) -> (World, Vec<String>, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('hi')\n").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "--quiet", "-m", "first"]);
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let repos = Repos::new(&data).unwrap();
    repos.init("demo").await.unwrap();
    repos.import("demo", &src).await.unwrap();
    let main = repos.rev("demo", MAIN).await.unwrap().unwrap();
    let tree = repos.tree("demo", &main).await.unwrap();
    let store = Store::open(&data.join("andaime.db")).await.unwrap();
    let mut ids = Vec::new();
    for w in workers {
        ids.push(enroll(&store, w).await);
    }
    let run_id = store.current_run("demo").await.unwrap().id;
    let shutdown = CancellationToken::new();
    let hub = Hub::new(
        store.clone(),
        Arc::new(andaime_pki::Ca::generate().unwrap()),
        Duration::from_secs(10),
        shutdown.clone(),
    );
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
        lease_policy: LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: GateSettings::default(),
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
        store,
        hub,
        repos: Arc::new(repos),
        models: Arc::new(NoModels) as Arc<dyn Models>,
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    (World { _dir: dir, ctx }, ids, main, tree)
}
