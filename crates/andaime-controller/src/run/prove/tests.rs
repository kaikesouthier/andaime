//! The loop on a pretend worker: what is tried, what it leads to, and what a restart keeps.

#[path = "tests/builders.rs"]
mod builders;
#[path = "tests/doubts.rs"]
mod doubts;
#[path = "tests/drafts.rs"]
mod drafts;
#[path = "tests/given_back.rs"]
mod given_back;
#[path = "tests/order.rs"]
mod order;
#[path = "tests/steps.rs"]
mod steps;
#[path = "tests/writers.rs"]
mod writers;

use super::round::Prover;
use super::*;
use crate::run::gate::{ExecCall, GateError, GateExec, GateWorker};
use crate::run::host::{LinkError, WorkerLink};
use crate::run::plan::testkit::Kit;
use crate::run::testkit::call_answer;
use crate::run::tools::FinishTool;
use crate::run::tools::testgit::TestGit;
use crate::run::{Caller, ControllerTool, repo};
use andaime_agent::{HostResult, Role};
use andaime_core::ToolOutput;
use andaime_store::{NewExec, NewTask, OutcomeData, OutcomeStep, TaskData, TaskRow, TaskState};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A worker on which a product has as many working steps as `green` says.
#[derive(Default)]
pub(in crate::run::prove) struct Bench {
    pub(in crate::run::prove) green: Mutex<u32>,
    /// How many steps there are; 0: three.
    pub(in crate::run::prove) steps: Mutex<u32>,
    /// The product cannot be built.
    pub(in crate::run::prove) unbuilt: Mutex<bool>,
    /// Something that the product starts answers for a program that is switched off.
    pub(in crate::run::prove) instead: Mutex<bool>,
    /// What the proof says of the step after those.
    pub(in crate::run::prove) says: Mutex<&'static str>,
    /// What the proof of one outcome says there, where that is not `says`.
    pub(in crate::run::prove) says_of: Mutex<Vec<(&'static str, &'static str)>>,
    /// Workers beside the first, and the one on which nothing works.
    pub(in crate::run::prove) more: Mutex<&'static [&'static str]>,
    pub(in crate::run::prove) ill: Mutex<&'static str>,
    /// The worker on which no build ends in time.
    pub(in crate::run::prove) slow: Mutex<&'static str>,
    /// For these calls the build does not end in time.
    pub(in crate::run::prove) timed_out: Mutex<&'static [&'static str]>,
    /// The worker that is gone once a test is to run there.
    pub(in crate::run::prove) gone: Mutex<&'static str>,
    /// So much waits on every worker that nothing long is begun there.
    pub(in crate::run::prove) strained: Mutex<bool>,
    /// The commit an agent's work gets.
    pub(in crate::run::prove) head: Mutex<String>,
    calls: Mutex<Vec<String>>,
    pub(in crate::run::prove) away: Mutex<bool>,
    /// The stand-in `pay` does not start.
    pub(in crate::run::prove) pay_down: Mutex<bool>,
    /// The controller stops in the middle of this call.
    pub(in crate::run::prove) stops_in: Mutex<&'static str>,
    /// For these calls the worker's answer says nothing about the product.
    pub(in crate::run::prove) silent: Mutex<&'static [&'static str]>,
    /// These builds go well although the product is `unbuilt`.
    pub(in crate::run::prove) builds: Mutex<&'static [&'static str]>,
    /// In these calls no step works.
    pub(in crate::run::prove) fails: Mutex<&'static [&'static str]>,
    /// This call has no end before it is told to go on.
    pub(in crate::run::prove) stuck: Mutex<&'static str>,
    pub(in crate::run::prove) goes_on: tokio::sync::Notify,
    /// The steps of one outcome that work, where that is not `green`.
    pub(in crate::run::prove) of: Mutex<Vec<(&'static str, u32)>>,
    /// The files that main and the agent's work both changed; nothing: the merge gives `merged`.
    pub(in crate::run::prove) both_changed: Mutex<&'static [&'static str]>,
    pub(in crate::run::prove) merged: Mutex<Option<String>>,
    /// For a fault of the pretend product, the steps before the one that notices it.
    pub(in crate::run::prove) notices: Mutex<Vec<(&'static str, u32)>>,
    /// The test does not take the right product of an outsider: it stops at the first step.
    pub(in crate::run::prove) refuses_outsider: Mutex<bool>,
    /// The commits that were checked out, the newest last.
    pub(in crate::run::prove) checked_out: Mutex<Vec<String>>,
}

/// Whether the command `script` starts the program `name`.
fn starts(script: &str, name: &str) -> bool {
    script.contains(&format!("> \"$W/do/{name}\""))
}

impl Bench {
    fn answer(&self, worker: &str, id: &str, tool: &str, input: &Value, cwd: Option<&str>) -> ToolOutput {
        self.calls.lock().unwrap().push(id.to_owned());
        if id.ends_with(".pwd") || id.ends_with(".workspace") {
            return ToolOutput::ok(cwd.map_or("/ws".to_owned(), |dir| format!("/ws/{dir}")));
        }
        let field = |name: &str| input.get(name).and_then(Value::as_str).unwrap_or_default().to_owned();
        if tool == "repo" {
            if field("action") == "checkout_commit" {
                self.checked_out.lock().unwrap().push(field("commit"));
            }
            return ToolOutput::ok(match field("action").as_str() {
                "commit" => {
                    json!({"commit": *self.head.lock().unwrap(), "committed": true, "files": ["a"]}).to_string()
                }
                "sync" => {
                    let both = *self.both_changed.lock().unwrap();
                    if both.is_empty() {
                        *self.head.lock().unwrap() =
                            self.merged.lock().unwrap().clone().expect("a merge nobody expects");
                    }
                    let head = self.head.lock().unwrap().clone();
                    json!({"merged": both.is_empty(), "conflicts": both, "head": head, "clean": true}).to_string()
                }
                "checkout_status" => json!({"head": *self.head.lock().unwrap(), "clean": true}).to_string(),
                "diff" => json!({"patch": "@@ -0,0 +1 @@\n+# Found\n", "truncated": false}).to_string(),
                _ => json!({"head": field("commit"), "clean": true}).to_string(),
            });
        }
        if self.silent.lock().unwrap().iter().any(|end| id.ends_with(end)) {
            return ToolOutput::error("no space left on device");
        }
        let mark = repo::fingerprint(cwd.unwrap());
        if field("command").contains(&format!("@@{mark} build")) {
            if self.timed_out.lock().unwrap().iter().any(|end| id.ends_with(end)) {
                return ToolOutput::error("compiling the product\n").with_metadata(json!({"timed_out": true}));
            }
            let builds = self.builds.lock().unwrap().iter().any(|end| id.ends_with(end));
            let unbuilt = (*self.unbuilt.lock().unwrap() || *self.slow.lock().unwrap() == worker) && !builds;
            let said = if unbuilt { "127\nsh: ./build.sh: not found" } else { "0" };
            return ToolOutput::ok(format!("@@{mark} build {said}\n"));
        }
        if field("command").contains(" -newer ") {
            return ToolOutput::ok("./data/prices.json\n[exit code: 0]");
        }
        if *self.pay_down.lock().unwrap() {
            return ToolOutput::ok(format!("@@{mark} stand_in pay\nit ended\n@@{mark} end\n"));
        }
        let script = field("command");
        let mut green = *self.green.lock().unwrap();
        let all = match *self.steps.lock().unwrap() {
            0 => 3,
            all => all,
        };
        if let Some((_, own)) = self.of.lock().unwrap().iter().rfind(|(o, _)| id.contains(&format!(".{o}."))) {
            green = *own;
        }
        if starts(&script, PRETEND) {
            let at = script.split_once("export FAULT='\\''").unwrap().1;
            let fault = at.split_once('\'').unwrap().0;
            green = match self.notices.lock().unwrap().iter().find(|(name, _)| *name == fault) {
                Some((_, before)) => *before,
                None if fault.is_empty() && script.contains("made/") && *self.refuses_outsider.lock().unwrap() => 0,
                None => all,
            };
        }
        for (setting, stand_in) in [("PAY_URL", "pay"), ("MAIL_URL", "mail")] {
            if script.contains(setting) && !starts(&script, stand_in) {
                green = 0;
            }
        }
        if *self.ill.lock().unwrap() == worker || self.fails.lock().unwrap().iter().any(|end| id.ends_with(end)) {
            green = 0;
        }
        let mut steps: String = (1..=green).map(|n| format!("STEP {n} ok\n")).collect();
        if green < all {
            let own =
                self.says_of.lock().unwrap().iter().rfind(|(o, _)| id.contains(&format!(".{o}."))).map(|(_, s)| *s);
            steps += &format!("STEP {} {}\n", green + 1, own.unwrap_or(*self.says.lock().unwrap()));
        }
        let instead = script.contains(&format!("@@{mark} instead app")) && *self.instead.lock().unwrap();
        let instead = if instead { format!("@@{mark} instead app\n") } else { String::new() };
        ToolOutput::ok(format!(
            "@@{mark} steps 0\n{steps}@@{mark} err\n{instead}@@{mark} log app\nlistening\n@@{mark} end\n"
        ))
    }

    pub(in crate::run::prove) fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl GateExec for Bench {
    fn workers(&self) -> Vec<String> {
        ["w-1"].iter().chain(*self.more.lock().unwrap()).map(|w| (*w).to_owned()).collect()
    }

    fn worker_info(&self, _worker: &str) -> Option<GateWorker> {
        self.strained.lock().unwrap().then(|| GateWorker { strained: true, ..GateWorker::default() })
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if *self.away.lock().unwrap() {
            return Err(GateError::WorkerGone("away".into()));
        }
        if *self.gone.lock().unwrap() == call.worker && call.id.ends_with(".1") {
            return Err(GateError::WorkerGone(call.worker));
        }
        let stops_in = *self.stops_in.lock().unwrap();
        if !stops_in.is_empty() && call.id.ends_with(stops_in) {
            return Err(GateError::Stopped);
        }
        let stuck = *self.stuck.lock().unwrap();
        if !stuck.is_empty() && call.id.ends_with(stuck) {
            self.calls.lock().unwrap().push(call.id.clone());
            tokio::select! {
                () = cancel.cancelled() => return Err(GateError::Stopped),
                () = self.goes_on.notified() => {}
            }
        }
        Ok(self.answer(&call.worker, &call.id, &call.tool, &call.input, call.cwd.as_deref()))
    }
}

#[async_trait]
impl WorkerLink for Bench {
    fn online(&self) -> Vec<String> {
        vec!["w-1".into()]
    }

    async fn run(
        &self,
        exec: NewExec,
        _sandbox: Option<andaime_proto::Sandbox>,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        Ok(self.answer("w-1", &exec.id.unwrap(), &exec.tool, &exec.input, exec.cwd.as_deref()))
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

fn data(says: &str, needs: &[&str]) -> OutcomeData {
    let step = |says: &str| OutcomeStep { says: says.into(), ..OutcomeStep::default() };
    OutcomeData {
        says: says.into(),
        kind: "journey".into(),
        needs: needs.iter().map(|n| (*n).to_owned()).collect(),
        steps: vec![step("the page opens"), step("the account is made"), step("they are signed in")],
        ..OutcomeData::default()
    }
}

pub(in crate::run::prove) struct Loop {
    pub(in crate::run::prove) kit: Kit,
    pub(in crate::run::prove) git: TestGit,
    pub(in crate::run::prove) bench: Arc<Bench>,
    pub(in crate::run::prove) prover: Prover,
}

/// A piece of work the prover handed out, and all its builder reads about it.
#[derive(Debug)]
pub(in crate::run::prove) struct Piece {
    pub(in crate::run::prove) task: TaskRow,
    pub(in crate::run::prove) text: String,
}

impl Piece {
    pub(in crate::run::prove) fn outcome(&self) -> &str {
        self.task.data.outcome.as_deref().unwrap()
    }
}

impl Loop {
    /// A project with the outcomes `ids`, each with a proof, and nothing of them working.
    pub(in crate::run::prove) async fn new(ids: &[&str]) -> Self {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        let bench = Arc::new(Bench { says: Mutex::new("wrong it says 404"), ..Bench::default() });
        let recipe = Recipe {
            build: "make".into(),
            build_secs: 60,
            start: vec![Service { name: "app".into(), start: "run".into(), ready: "true".into() }],
            start_secs: 10,
            ..Recipe::default()
        };
        let store = &kit.ctx.store;
        store.put_proof("demo", None, serde_json::to_value(recipe).unwrap(), "owner").await.unwrap();
        for (i, id) in ids.iter().enumerate() {
            let needs: Vec<&str> = ids.iter().take(i).copied().collect();
            let words = data(&format!("{id} works"), &needs);
            store.put_outcome("demo", id, i64::try_from(i).unwrap(), words).await.unwrap();
            let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
            store.put_proof("demo", Some(id), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
        }
        // Whoever compares a test with the product finds the test right, unless a test says otherwise.
        kit.script.otherwise(|| call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
        let prover = Prover::new(kit.ctx.clone(), Arc::clone(&bench) as Arc<dyn GateExec>);
        Self { kit, git, bench, prover }
    }

    /// A project with the brief `text` and nothing else, as it is when it was just started.
    pub(in crate::run::prove) async fn of_brief(brief: crate::brief::Brief) -> Self {
        let kit = Kit::new().await;
        let (store, repos) = (&kit.ctx.store, &kit.ctx.repos);
        repos.init("demo").await.unwrap();
        crate::brief::keep(store, "demo", brief).await.unwrap();
        crate::brief::lay(store, repos, None, "demo").await.unwrap();
        let git = TestGit::there(&kit).await;
        let bench = Arc::new(Bench { says: Mutex::new("wrong it says 404"), ..Bench::default() });
        let prover = Prover::new(kit.ctx.clone(), Arc::clone(&bench) as Arc<dyn GateExec>);
        Self { kit, git, bench, prover }
    }

    /// The controller starts again: only what the store holds is left.
    pub(in crate::run::prove) fn restart(&mut self) {
        self.prover = Prover::new(self.kit.ctx.clone(), Arc::clone(&self.bench) as Arc<dyn GateExec>);
    }

    /// What the prover does until it waits for somebody else. Returns the pieces of work that came of it.
    pub(in crate::run::prove) async fn look(&mut self) -> Vec<Piece> {
        let before: HashSet<String> = self.pieces().await.into_iter().map(|t| t.id).collect();
        for _ in 0..500 {
            let done = self.prover.look().await;
            assert!(matches!(done, Ok(()) | Err(GateError::Stopped)), "{done:?}");
            if self.prover.looking.is_empty() {
                break;
            }
            // The auditor compares a test with the product meanwhile.
            while !self.prover.looking.values().all(doubt::Looking::answered) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        let mut new = Vec::new();
        for task in self.pieces().await.into_iter().filter(|t| !before.contains(&t.id)) {
            let packet = tool::tell_builder(&self.kit.ctx, &task).await.unwrap().unwrap();
            new.push(Piece { text: format!("{}\n{packet}", task.data.description), task });
        }
        new
    }

    /// The pieces of work that the prover handed out so far.
    async fn pieces(&self) -> Vec<TaskRow> {
        let mut tasks = self.kit.ctx.store.tasks(self.kit.ctx.run_id).await.unwrap();
        tasks.retain(TaskRow::own_piece);
        tasks
    }

    /// The piece of work on `outcome` that is open, or another, is merged: main moves.
    pub(in crate::run::prove) async fn land(&self, outcome: &str) -> String {
        let open = |t: &TaskRow| t.state.is_open() && t.data.outcome.as_deref() == Some(outcome);
        let id = match self.pieces().await.into_iter().find(open) {
            Some(task) => task.id,
            None => self.add(outcome).await,
        };
        self.merge(&id).await;
        id
    }

    pub(in crate::run::prove) async fn merge(&self, id: &str) {
        self.git.land(&format!("src/{id}.rs"), "x = 2\n").await;
        self.kit.ctx.store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }

    pub(in crate::run::prove) async fn add(&self, outcome: &str) -> String {
        let task = NewTask {
            key: "k".into(),
            cluster: "core".into(),
            title: "Connect the page".into(),
            kind: "build".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: TaskData { outcome: Some(outcome.into()), done_test: "pytest".into(), ..TaskData::default() },
        };
        self.kit.ctx.store.add_tasks(self.kit.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
    }

    pub(in crate::run::prove) async fn row(&self, id: &str) -> OutcomeRow {
        self.kit.ctx.store.outcomes("demo").await.unwrap().into_iter().find(|o| o.id == id).unwrap()
    }
}

impl Loop {
    /// The outcome `id` without a proof.
    pub(in crate::run::prove) async fn untested(&self, id: &str, rank: i64, needs: &[&str]) {
        self.kit.ctx.store.put_outcome("demo", id, rank, data(&format!("{id} works"), needs)).await.unwrap();
    }

    /// The same with a proof.
    pub(in crate::run::prove) async fn tested(&self, id: &str, rank: i64, needs: &[&str]) {
        self.untested(id, rank, needs).await;
        self.new_test(id, 30).await;
    }

    /// Another recipe, as a test that is kept may bring one.
    pub(in crate::run::prove) async fn new_recipe(&self) {
        let mut recipe = recipe(&self.kit.ctx).await.unwrap().unwrap().1;
        recipe.start_secs += 1;
        let recipe = serde_json::to_value(recipe).unwrap();
        self.kit.ctx.store.put_proof("demo", None, recipe, "a writer").await.unwrap();
    }

    /// Another test for `id`, which may take `secs` seconds.
    pub(in crate::run::prove) async fn new_test(&self, id: &str, secs: u32) {
        let proof = Proof { run: "prove".into(), secs, ..Proof::default() };
        let proof = serde_json::to_value(proof).unwrap();
        self.kit.ctx.store.put_proof("demo", Some(id), proof, "owner").await.unwrap();
    }

    /// The open tasks that write a test: their outcome and themselves.
    pub(in crate::run::prove) async fn writers(&self) -> Vec<(String, TaskRow)> {
        let mut found = Vec::new();
        for row in self.kit.ctx.store.outcomes("demo").await.unwrap() {
            let tasks = self.kit.ctx.store.outcome_tasks(self.kit.ctx.run_id, &row.id).await.unwrap();
            found.extend(
                tasks
                    .into_iter()
                    .filter(|t| t.writes_test().is_some() && t.state.is_open())
                    .map(|t| (row.id.clone(), t)),
            );
        }
        found
    }

    /// The task that writes the test of `outcome`, given to an agent.
    pub(in crate::run::prove) async fn writer(&self, outcome: &str) -> (String, Caller) {
        let task = self.writers().await.into_iter().find(|(id, _)| id == outcome).unwrap().1;
        self.give(&task).await
    }

    /// Gives `task` to an agent.
    pub(in crate::run::prove) async fn give(&self, task: &TaskRow) -> (String, Caller) {
        let store = &self.kit.ctx.store;
        self.kit.add_agent("research-01").await;
        store.set_agent_work("research-01", None, None).await.unwrap();
        store.set_agent_activity("research-01", andaime_store::AgentState::Idle, "").await.unwrap();
        let data = TaskData { branch: format!("task/{}", task.id), worker: Some("w-1".into()), ..task.data.clone() };
        assert!(store.dispatch_task(&task.id, "research-01", "w-1", data).await.unwrap());
        let caller =
            Caller { agent: "research-01".into(), session: 1, role: Role::Researcher, task: Some(task.id.clone()) };
        (task.id.clone(), caller)
    }

    pub(in crate::run::prove) async fn finish(&self, caller: &Caller, exec: &str, more: Value) -> HostResult {
        let mut args = json!({"summary": "s", "done": "d", "confidence": "high", "tests": ""});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let tool = FinishTool::new(Arc::clone(&self.bench) as Arc<dyn WorkerLink>);
        tool.call(&self.kit.ctx, caller, exec, &args).await
    }

    /// The auditor's next answer.
    pub(in crate::run::prove) fn auditor_says(&self, verdict: Value) {
        self.kit.script.push(call_answer(&[("v", "verdict", verdict)]));
    }
}

pub(in crate::run::prove) fn asked_for(asked: &[Piece]) -> Vec<&str> {
    asked.iter().map(Piece::outcome).collect()
}

/// What a writer has in its folder: a test for B that goes through `pay`.
pub(in crate::run::prove) fn draft_of_b() -> Vec<(&'static str, String)> {
    let fault = |name: &str, step: u32| json!({"name": name, "step": step, "says": format!("it is {name}")});
    let about = json!({
        "run": "python3 \"$PROOF/b.py\"",
        "secs": 60,
        "names": [["Page /pay"], ["Button Pay"], []],
        "not_here": ["real cards"],
        "through": ["app", "pay"],
        "pretend": {
            "start": "python3 \"$PROOF/small.py\"",
            "ready": "true",
            "faults": [fault("no-page", 1), fault("lost", 2), fault("twice", 3)],
        },
    });
    let recipe = json!({
        "stand_ins": [{"name": "pay", "start": "python3 \"$PROOF/pay.py\"", "ready": "true"}],
        "env": {"PAY_URL": "http://127.0.0.1:8910"},
    });
    vec![
        ("outcome-test/B/test.json", about.to_string()),
        ("outcome-test/B/recipe.json", recipe.to_string()),
        ("outcome-test/B/test/b.py", "import robot\n".into()),
        ("outcome-test/B/stand-ins/pay.py", "serve()\n".into()),
        ("outcome-test/B/pretend/small.py", "serve()\n".into()),
    ]
}

impl Loop {
    /// Gives the piece of work `id` to a builder, whose work is `files`.
    pub(in crate::run::prove) async fn build(&self, id: &str, files: &[(&str, &str)]) -> Caller {
        let store = &self.kit.ctx.store;
        self.kit.add_agent("builder-01").await;
        store.set_agent_work("builder-01", None, None).await.unwrap();
        store.set_agent_activity("builder-01", andaime_store::AgentState::Idle, "").await.unwrap();
        let task = store.task(id).await.unwrap().unwrap();
        let data = TaskData { branch: format!("task/{id}"), worker: Some("w-1".into()), ..task.data };
        let policy = self.kit.ctx.settings.lease_policy;
        let given = store.dispatch_task_leased(id, "builder-01", "w-1", data, policy).await.unwrap();
        assert!(matches!(given, andaime_store::DispatchOutcome::Claimed), "{given:?}");
        let main = self.git.rev("main").unwrap();
        *self.bench.head.lock().unwrap() = self.git.commit_all_on(&main, &format!("task/{id}"), files);
        Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some(id.to_owned()) }
    }

    /// The auditor finds the test wrong the next time it is asked.
    pub(in crate::run::prove) fn doubts(&self, why: &str) {
        self.auditor_says(json!({"decision": "send_back", "reasons": [format!("{why} (test/a.py)")]}));
    }
}
