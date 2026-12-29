//! A task in work and a worker that answers as told, for the tests of this folder.

use crate::run::Caller;
use crate::run::host::{LinkError, WorkerLink};
use crate::run::plan::testkit::Kit;
use andaime_core::ToolOutput;
use andaime_store::{LeaseMode, NewAgent, NewExec, NewTask, TaskData};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// A worker that reports the given committed files and changed files.
pub(super) struct CommitLink {
    files: Mutex<Vec<String>>,
    pub(super) left_out: Mutex<Vec<String>>,
    pub(super) too_big: Mutex<Value>,
    pub(super) commit: String,
    execs: Mutex<Vec<NewExec>>,
}

impl CommitLink {
    pub(super) fn new(files: &[&str]) -> Arc<Self> {
        Self::with_sha(files, "abc1234567890")
    }

    pub(super) fn with_sha(files: &[&str], commit: &str) -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::new(files.iter().map(|f| (*f).to_owned()).collect()),
            left_out: Mutex::default(),
            too_big: Mutex::new(json!([])),
            commit: commit.to_owned(),
            execs: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn set(&self, files: &[&str]) {
        *self.files.lock().unwrap() = files.iter().map(|f| (*f).to_owned()).collect();
    }

    pub(super) fn execs(&self) -> Vec<NewExec> {
        self.execs.lock().unwrap().clone()
    }
}

#[async_trait]
impl WorkerLink for CommitLink {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        self.execs.lock().unwrap().push(exec);
        let files = self.files.lock().unwrap().clone();
        let left_out = self.left_out.lock().unwrap().clone();
        let too_big = self.too_big.lock().unwrap().clone();
        let done = json!({"commit": self.commit, "committed": true, "files": files, "left_out": left_out,
                          "too_big": too_big, "max_file_bytes": 20 << 20});
        Ok(ToolOutput::ok(done.to_string()))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

pub(super) async fn claimed_task(kit: &Kit, files: &[&str], exclusive: &[&str], mode: LeaseMode) -> String {
    let task = NewTask {
        key: "a".into(),
        cluster: "core".into(),
        title: "Build it".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            done_test: "pytest".into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            exclusive: exclusive.iter().map(|f| (*f).to_owned()).collect(),
            lease_mode: mode,
            ..TaskData::default()
        },
    };
    let id = kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0);
    kit.ctx
        .store
        .upsert_agent(NewAgent {
            id: "builder-01".into(),
            run_id: kit.ctx.run_id,
            cluster: "core".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
    kit.ctx.store.set_agent_work("builder-01", None, None).await.unwrap();
    kit.ctx.store.set_agent_activity("builder-01", andaime_store::AgentState::Idle, "").await.unwrap();
    let data = TaskData {
        branch: format!("task/{id}"),
        worker: Some("w-1".into()),
        files: files.iter().map(|f| (*f).to_owned()).collect(),
        exclusive: exclusive.iter().map(|f| (*f).to_owned()).collect(),
        lease_mode: mode,
        ..TaskData::default()
    };
    assert!(kit.ctx.store.dispatch_task(&id, "builder-01", "w-1", data).await.unwrap());
    id
}

pub(super) fn builder_caller(task: &str) -> Caller {
    Caller { agent: "builder-01".into(), session: 1, role: andaime_agent::Role::Builder, task: Some(task.into()) }
}

pub(super) fn finish_args() -> Value {
    json!({"summary": "done", "done": "it", "confidence": "high", "tests": "1 passed, 0 failed"})
}
