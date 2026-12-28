//! The loop on a pretend worker: what is tried, what it leads to, and what a restart keeps.

use super::next::TRIES;
use super::round::{Prover, Site, memory, order};
use super::tool::{PROVE, ProveTool, RUNS};
use super::write::{TryTestTool, WRITE_TRIES};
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
use andaime_store::{
    NewExec, NewProofRun, NewTask, OutcomeData, OutcomeStep, ProofResult, TaskData, TaskRow, TaskState,
};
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
    /// What the proof says of the step after those.
    pub(in crate::run::prove) says: Mutex<&'static str>,
    /// What the proof of one outcome says there, where that is not `says`.
    pub(in crate::run::prove) says_of: Mutex<Vec<(&'static str, &'static str)>>,
    /// Workers beside the first, and the one on which nothing works.
    pub(in crate::run::prove) more: Mutex<&'static [&'static str]>,
    pub(in crate::run::prove) ill: Mutex<&'static str>,
    /// The worker on which no build ends in time.
    slow: Mutex<&'static str>,
    /// So much waits on every worker that nothing long is begun there.
    pub(in crate::run::prove) strained: Mutex<bool>,
    /// The commit an agent's work gets.
    pub(in crate::run::prove) head: Mutex<String>,
    calls: Mutex<Vec<String>>,
    pub(in crate::run::prove) away: Mutex<bool>,
    /// The stand-in `pay` does not start.
    pub(in crate::run::prove) pay_down: Mutex<bool>,
    /// The controller stops in the middle of this call.
    stops_in: Mutex<&'static str>,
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
                    json!({"merged": both.is_empty(), "conflicts": both}).to_string()
                }
                "diff" => json!({"patch": "@@ -0,0 +1 @@\n+# Found\n", "truncated": false}).to_string(),
                _ => json!({"head": field("commit"), "clean": true}).to_string(),
            });
        }
        if self.silent.lock().unwrap().iter().any(|end| id.ends_with(end)) {
            return ToolOutput::error("no space left on device");
        }
        let mark = repo::fingerprint(cwd.unwrap());
        if field("command").contains(&format!("@@{mark} build")) {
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
        ToolOutput::ok(format!("@@{mark} steps 0\n{steps}@@{mark} err\n@@{mark} log app\nlistening\n@@{mark} end\n"))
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

#[tokio::test]
async fn a_red_outcome_gets_one_piece_of_work_and_waits_for_it() {
    let mut l = Loop::new(&["A", "B"]).await;
    let mut asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"], "the first alone");
    let Piece { task, text } = asked.remove(0);
    assert_eq!(
        (task.title.as_str(), task.kind.as_str(), task.cluster.as_str(), task.priority.as_str()),
        ("A step 1: the page opens", "build", "core", "path")
    );
    for part in ["| it says 404", "| listening", "step 1 of the outcome A works on the finished product"] {
        assert!(text.contains(part), "{part}\n---\n{text}");
    }
    let calls = l.bench.calls();
    let of = |end: &str| calls.iter().filter(|c| c.ends_with(end)).count();
    assert_eq!((of(".checkout"), of(".build"), of(".A.1"), of(".B.1")), (1, 1, 1, 1), "one build for all: {calls:?}");

    // Nothing moved, and it is on its way: nothing is tried or handed out again.
    assert!(l.look().await.is_empty() && l.bench.calls().is_empty());
    l.restart();
    assert!(l.look().await.is_empty());

    // It lands and brings the first step: main is tried at once, and the next piece is handed out.
    l.merge(&task.id).await;
    *l.bench.green.lock().unwrap() = 1;
    let asked = l.look().await;
    assert_eq!((asked.len(), asked[0].task.title.as_str()), (1, "A step 2: the account is made"));
    assert!(asked[0].text.contains("1. [works] the page opens"), "{}", asked[0].text);
    assert!(asked[0].text.contains(&format!("- {} (merged)", task.id)), "{}", asked[0].text);
    assert_eq!((l.row("A").await.best, next::tries(&l.row("A").await, &[])), (1, 0));
    assert_eq!(l.kit.script.requests(), 0, "it got further, so nobody doubts its test");
}

#[tokio::test]
async fn what_needs_another_outcome_comes_after_it_and_a_step_back_is_looked_at_twice() {
    let mut l = Loop::new(&["A", "B"]).await;
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty(), "both work");
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((shown.works, shown.total, shown.resting), (2, 2, false));
    assert_eq!(
        all_work(&l.kit.ctx, &memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap().main).await.unwrap(),
        Some(Ok(Tally { works: 2, looks: 0, total: 2 }))
    );
    assert_eq!(all_work(&l.kit.ctx, "another commit").await.unwrap(), Some(Err("A, B".into())));

    l.bench.calls();
    l.land("A").await;
    *l.bench.green.lock().unwrap() = 1;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"], "B waits for A");
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".A.2")) && calls.iter().any(|c| c.ends_with(".B.2")), "{calls:?}");
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(shown.list[0].state, Standing::Broke);
    let told = l.kit.ctx.store.recent_events(20).await.unwrap();
    assert!(told.iter().any(|e| e.title == "A does not work any more: step 2 of 3"), "{told:?}");
}

/// Seen live: the same commit was green on one worker and red on the next, and builders looked for a fault
/// that nobody had made.
#[tokio::test]
async fn what_worked_on_this_very_commit_is_asked_of_another_worker_before_it_counts_as_broken() {
    let mut l = Loop::new(&["A"]).await;
    let last = async |l: &Loop| {
        let run = l.kit.ctx.store.last_proof_runs("demo").await.unwrap().remove("A").unwrap().run;
        (run.worker, run.green)
    };
    *l.bench.more.lock().unwrap() = &["w-2"];
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    assert_eq!(last(&l).await, ("w-1".into(), 3));

    *l.bench.ill.lock().unwrap() = "w-1";
    ask_now(&l.kit.ctx).await.unwrap();
    assert!(l.look().await.is_empty(), "nothing broke");
    assert_eq!(last(&l).await, ("w-2".into(), 3));

    // The other one says the same: then it counts.
    *l.bench.green.lock().unwrap() = 1;
    ask_now(&l.kit.ctx).await.unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"]);
    assert_eq!(last(&l).await, ("w-2".into(), 1));

    // On another commit nothing speaks for the product.
    l.land("A").await;
    l.look().await;
    assert_eq!(last(&l).await, ("w-1".into(), 0));
}

/// Seen live: twice within ten minutes an outcome counted as lost on main, for the one tried before it had left
/// a price behind.
#[tokio::test]
async fn what_worked_and_fails_after_others_is_tried_in_another_checkout_before_it_counts_as_lost() {
    let mut l = Loop::new(&["A", "B"]).await;
    *l.bench.more.lock().unwrap() = &["w-2"];
    *l.bench.green.lock().unwrap() = 3;
    l.look().await;
    *l.bench.ill.lock().unwrap() = "w-1";
    l.land("A").await;
    let work = l.look().await;
    let last = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    let found = |id: &str| (last[id].run.worker.as_str(), last[id].run.green);
    assert_eq!((found("A"), found("B")), (("w-1", 0), ("w-2", 3)), "nothing was tried there before A");
    let repair = l.kit.ctx.store.tasks(l.kit.ctx.run_id).await.unwrap();
    let repair = repair.iter().find(|t| t.title == "Repair what works only sometimes: B").unwrap();
    assert!(repair.data.description.contains("- `data/prices.json`"), "{}", repair.data.description);
    assert_eq!(asked_for(&work), ["A"]);
}

/// Seen live: a slow line kept a build from ending in time, 27 outcomes counted as lost, and the next two
/// changes landed untried and broke 7 of them.
#[tokio::test]
async fn a_product_that_started_before_is_asked_of_another_worker_before_nothing_works() {
    let mut l = Loop::new(&["A", "B"]).await;
    let last = async |l: &Loop, id: &str| {
        let run = l.kit.ctx.store.last_proof_runs("demo").await.unwrap().remove(id).unwrap().run;
        (run.worker, run.result)
    };
    let builds = |l: &Loop| l.bench.calls().iter().filter(|c| c.ends_with(".build")).count();
    *l.bench.more.lock().unwrap() = &["w-2"];
    *l.bench.green.lock().unwrap() = 3;
    assert!(l.look().await.is_empty());
    assert_eq!((last(&l, "A").await, builds(&l)), (("w-1".into(), ProofResult::Green), 1));

    *l.bench.slow.lock().unwrap() = "w-1";
    l.land("A").await;
    assert!(l.look().await.is_empty(), "nothing broke");
    for id in ["A", "B"] {
        assert_eq!(last(&l, id).await, ("w-2".into(), ProofResult::Green), "{id}");
    }
    assert_eq!(builds(&l), 2, "once on each");

    // It starts nowhere: then it counts, and as long as it stays so nobody else is asked.
    *l.bench.unbuilt.lock().unwrap() = true;
    for (asked, worker) in [(2, "w-2"), (1, "w-1")] {
        l.land("A").await;
        l.look().await;
        for id in ["A", "B"] {
            assert_eq!(last(&l, id).await, (worker.into(), ProofResult::NotStarted), "{id}");
        }
        assert_eq!(builds(&l), asked);
    }
}

#[tokio::test]
async fn six_pieces_of_work_without_a_new_step_end_it_for_a_while() {
    let mut l = Loop::new(&["A"]).await;
    assert_eq!(l.look().await.len(), 1);
    for n in 1..=2 * TRIES {
        l.land("A").await;
        let asked = l.look().await;
        let (approach, last) = (if n < TRIES { 1 } else { 2 }, n == 2 * TRIES);
        assert_eq!(asked.len(), usize::from(!last), "after {n} pieces of work");
        assert_eq!(l.row("A").await.approach, approach, "after {n} pieces of work");
        assert_eq!(asked.iter().any(|a| a.text.contains("Take another way")), approach == 2 && !last);
    }
    assert_eq!(l.row("A").await.state, OutcomeState::Stuck);
    let cards = l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].title, "\"A works\" does not work yet after 6 tries");
    assert!(cards[0].details.contains("tries it again by itself in 30 minutes"), "{}", cards[0].details);
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert!(shown.resting, "it rests, and nothing else is left");
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().len(), 1, "said once");
    let told = l.kit.ctx.store.recent_events(50).await.unwrap();
    let rests = |e: &&andaime_store::EventRow| e.title == "Nothing is worked on for now: 0 of 1 outcomes work";
    assert_eq!(told.iter().filter(rests).count(), 1, "said once: {told:?}");

    // Work from elsewhere makes it work after all.
    l.git.land("src/other.rs", "x = 3\n").await;
    *l.bench.green.lock().unwrap() = 3;
    ask_now(&l.kit.ctx).await.unwrap();
    assert!(l.look().await.is_empty());
    assert_eq!(l.row("A").await.state, OutcomeState::Active);
}

#[tokio::test]
async fn a_proof_that_fails_by_itself_asks_for_no_work_on_the_product() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.says.lock().unwrap() = "perhaps";
    assert!(l.look().await.is_empty());
    assert!(l.bench.calls().iter().any(|c| c.ends_with(".A.2")), "it is looked at twice");
    let told = l.kit.ctx.store.recent_events(5).await.unwrap();
    assert!(told.iter().any(|e| e.title == "The test of A failed by itself"), "{told:?}");
}

/// Seen live: three agents mended tests that typed a code of six digits, for the page took only a digit and a six
/// since the last change. What the same test could type before is the product's to take.
#[tokio::test]
async fn a_field_that_refuses_what_it_took_before_is_the_products_fault() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.says.lock().unwrap() = "refused The field 'Code' takes only digits.";
    let last = async |l: &Loop| l.kit.ctx.store.last_proof_runs("demo").await.unwrap().remove("A").unwrap().run;
    assert!(l.look().await.is_empty(), "nobody knows of a time when it took that");
    assert_eq!(last(&l).await.result, ProofResult::Broken);

    *l.bench.green.lock().unwrap() = 3;
    ask_now(&l.kit.ctx).await.unwrap();
    l.look().await;
    assert_eq!(last(&l).await.result, ProofResult::Green);
    l.land("A").await;
    *l.bench.green.lock().unwrap() = 1;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"], "a builder is sent");
    assert!(asked[0].text.contains("takes only digits. The same test typed that before"), "{}", asked[0].text);
    for _ in 0..2 {
        ask_now(&l.kit.ctx).await.unwrap();
        l.look().await;
        let run = last(&l).await;
        assert_eq!((run.result, run.green), (ProofResult::Wrong, 1), "it stays so: {}", run.detail);
    }
}

/// Seen live: a project had its plan and nothing else. All its tests were tried on that again and again, fell
/// over, and 24 agents mended them for 18 hours; one passed, and its goal counted as reached.
#[tokio::test]
async fn nothing_is_tried_while_nothing_is_there() {
    let text = crate::brief::check("# Shop\n\nA shop on the web.\n").unwrap();
    let mut l = Loop::of_brief(crate::brief::Brief { text, ..crate::brief::Brief::default() }).await;
    let recipe = Recipe {
        start: vec![Service { name: "app".into(), start: "run".into(), ready: "true".into() }],
        ..Recipe::default()
    };
    l.kit.ctx.store.put_proof("demo", None, serde_json::to_value(recipe).unwrap(), "owner").await.unwrap();
    l.tested("A", 1, &[]).await;
    l.tested("B", 2, &["A"]).await;
    *l.bench.says.lock().unwrap() = "perhaps";
    let tried = |l: &Loop| l.bench.calls().iter().any(|c| c.ends_with(".A.1"));
    let pieces = l.look().await;
    assert_eq!(asked_for(&pieces), ["A"], "it is built all the same");
    assert!(pieces[0].text.contains("Nothing of the product is on main yet."), "{}", pieces[0].text);
    assert!(!tried(&l) && l.writers().await.is_empty(), "no test is mended");

    l.merge(&pieces[0].task.id).await;
    l.look().await;
    assert!(tried(&l), "now there is something to try");
    l.look().await;
    assert_eq!(l.writers().await.len(), 2, "and what the tests do is their own fault");
}

/// Seen live: one stand-in did not start, all tests that share it failed in the same minute, and each got
/// an agent of its own to mend it.
#[tokio::test]
async fn what_several_tests_share_is_mended_once() {
    let mut l = Loop::new(&["A", "B", "C", "D"]).await;
    let store = l.kit.ctx.store.clone();
    l.look().await;
    let ran = |id: &str, detail: &str| NewProofRun {
        project: "demo".into(),
        outcome: id.into(),
        proof: 1,
        recipe: 1,
        commit: l.git.rev("main").unwrap(),
        worker: "w-1".into(),
        task: None,
        result: ProofResult::Broken,
        green: 0,
        detail: detail.into(),
        log: String::new(),
        began: 1,
        ms: 5,
    };
    let runs = [
        ran("A", "The stand-in `pay` did not start: it ended with 1."),
        ran("B", "The stand-in `pay` did not start: it was not ready after 20 s."),
        ran("C", "The stand-in `mail` did not start: it ended with 1."),
        ran("D", "it types a name where an address belongs"),
    ];
    for run in runs {
        store.add_proof_run(run).await.unwrap();
    }
    l.look().await;
    let on = async |l: &Loop| l.writers().await.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(on(&l).await, ["A", "C", "D"], "one for each cause");
    l.look().await;
    assert_eq!(on(&l).await, ["A", "C", "D"]);

    // It is mended for all of them: B is tried again before anybody looks for a fault in its test.
    let (_, now) = recipe(&l.kit.ctx).await.unwrap().unwrap();
    store.put_proof("demo", None, serde_json::to_value(now).unwrap(), "the test of A").await.unwrap();
    for (_, task) in l.writers().await {
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    l.look().await;
    assert!(!on(&l).await.contains(&"B".to_owned()), "{:?}", on(&l).await);
}

#[tokio::test]
async fn one_that_cannot_be_tried_does_not_keep_the_others_from_it() {
    let mut l = Loop::new(&["A", "B", "C"]).await;
    *l.bench.silent.lock().unwrap() = &[".A.1"];
    l.look().await;
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".B.1")) && calls.iter().any(|c| c.ends_with(".C.1")), "{calls:?}");
    let tried = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    assert!(!tried.contains_key("A") && tried.contains_key("C"), "{tried:?}");

    // Two in a row are the worker's fault: the others are left for another round.
    *l.bench.silent.lock().unwrap() = &[".A.1", ".B.1"];
    l.restart();
    ask_now(&l.kit.ctx).await.unwrap();
    l.look().await;
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".B.1")) && !calls.iter().any(|c| c.ends_with(".C.1")), "{calls:?}");
}

#[tokio::test]
async fn a_round_goes_on_after_a_restart_with_the_same_calls() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.away.lock().unwrap() = true;
    assert!(l.look().await.is_empty());
    let after = memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap();
    assert!(after.round.is_none(), "a worker that went away ends the round: {after:?}");

    // A stop in the middle leaves it where it was.
    *l.bench.away.lock().unwrap() = false;
    *l.bench.stops_in.lock().unwrap() = ".A.1";
    l.restart();
    assert!(l.look().await.is_empty());
    let left = memory(&l.kit.ctx.store, l.kit.ctx.run_id).await.unwrap().round.unwrap();
    assert_eq!(left.now.unwrap().0, "A");
    let before = l.bench.calls();
    assert_eq!(before.len(), 2, "{before:?}");

    *l.bench.stops_in.lock().unwrap() = "";
    l.restart();
    assert_eq!(l.look().await.len(), 1);
    let calls = l.bench.calls();
    assert_eq!((calls.len(), &calls[..2]), (3, &before[..]), "the worker's journal answers what ran");
}

#[tokio::test]
async fn a_builder_tries_its_own_work_six_times_and_never_changes_how_main_stands() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let store = &l.kit.ctx.store;
    l.kit.add_agent("builder-01").await;
    store.set_agent_work("builder-01", None, None).await.unwrap();
    store.set_agent_activity("builder-01", andaime_store::AgentState::Idle, "").await.unwrap();
    let work = TaskData {
        branch: format!("task/{id}"),
        worker: Some("w-1".into()),
        outcome: Some("A".into()),
        ..TaskData::default()
    };
    assert!(store.dispatch_task(&id, "builder-01", "w-1", work).await.unwrap());
    *l.bench.head.lock().unwrap() = "a".repeat(40);
    let task = store.task(&id).await.unwrap().unwrap();
    let packet = tool::tell_builder(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(packet.contains("you get 6 runs"), "{packet}");

    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    assert_eq!(tool.spec().name, PROVE);
    let caller = Caller { agent: "builder-01".into(), session: 1, role: Role::Builder, task: Some(id.clone()) };
    *l.bench.green.lock().unwrap() = 1;
    let r = tool.call(&l.kit.ctx, &caller, "c1", &json!({})).await;
    assert!(
        !r.is_error && r.content.contains("Step 1 works now") && r.content.contains("5 runs left"),
        "{}",
        r.content
    );
    assert!(r.content.contains("    | it says 404"), "{}", r.content);
    for n in 2..=RUNS {
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{n}"), &json!({})).await.is_error);
    }
    let r = tool.call(&l.kit.ctx, &caller, "c7", &json!({})).await;
    assert!(r.is_error && r.content.contains("used its 6 runs"), "{}", r.content);
    assert!(tool::tell_builder(&l.kit.ctx, &task).await.unwrap().unwrap().contains("you get 0 runs"));
    assert_eq!(l.row("A").await.best, 0, "only main counts");
    assert_eq!(store.last_proof_runs("demo").await.unwrap()["A"].run.green, 0);

    let other = l.kit.add_task("no outcome").await;
    let caller = Caller { task: Some(other), ..caller };
    assert!(tool.call(&l.kit.ctx, &caller, "x", &json!({})).await.is_error);
}

/// Seen live: a piece was built in 32 minutes and then stood 47 in the merge gate, while nobody worked
/// on the next step of its outcome.
#[tokio::test]
async fn the_next_step_is_built_while_the_last_is_in_the_gate() {
    let mut l = Loop::new(&["A"]).await;
    // Side by side, as in a new project.
    let mut settings = (*l.kit.ctx.settings).clone();
    settings.lease_policy = andaime_store::LeasePolicy::Optimistic;
    l.kit.ctx.settings = Arc::new(settings);
    l.restart();
    let ctx = l.kit.ctx.clone();
    let prove = async |l: &Loop, id: &str, green: u32| {
        let caller = l.build(id, &[("src/a.rs", &format!("{id} = {green}\n"))]).await;
        l.bench.of.lock().unwrap().push(("A", green));
        let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
        let said = tool.call(&ctx, &caller, &format!("{id}.{green}"), &json!({})).await;
        assert!(!said.is_error, "{}", said.content);
        said.content
    };
    let set = async |id: &str, state| ctx.store.set_task_state(id, state, None).await.unwrap();
    let task = async |id: &str| ctx.store.task(id).await.unwrap().unwrap();

    let first = l.look().await.remove(0).task.id;
    prove(&l, &first, 1).await;
    assert!(l.look().await.is_empty(), "it is not finished");
    set(&first, TaskState::Gate).await;
    let next = l.look().await.remove(0);
    assert_eq!(next.task.data.builds_on.as_deref(), Some(&*first));
    assert!(next.task.title.starts_with("A step 2: "), "{}", next.task.title);
    for part in [
        format!("Your branch starts from the work of {first}"),
        format!("### The last try, on the work of {first}"),
        "1. [works]".into(),
        "2. [does not work]".into(),
        format!("- {first} (not on main yet)"),
    ] {
        assert!(next.text.contains(&part), "{part} is not in: {}", next.text);
    }
    let second = next.task.id;
    assert_eq!(ahead::starts_from(&ctx, &task(&second).await).await.unwrap(), format!("task/{first}"));
    let open = ctx.store.open_tasks(ctx.run_id).await.unwrap();
    assert!(ahead::waits(&task(&second).await, &open) && !ahead::waits(&task(&first).await, &open));
    assert!(l.look().await.is_empty(), "one is being built");

    // What did not get further is no ground for the next.
    let said = prove(&l, &second, 1).await;
    assert!(said.contains("Step 2 is what this task is for"), "{said}");
    set(&second, TaskState::Gate).await;
    assert!(l.look().await.is_empty());

    // Sent back and mended, the first one lands: the second goes on from main.
    set(&first, TaskState::SentBack).await;
    assert!(l.look().await.is_empty(), "nobody builds on what is being mended");
    l.merge(&first).await;
    assert!(l.look().await.is_empty());
    assert_eq!(ahead::starts_from(&ctx, &task(&second).await).await.unwrap(), "main");
    assert!(!ahead::waits(&task(&second).await, &ctx.store.open_tasks(ctx.run_id).await.unwrap()));
    let packet = tool::tell_builder(&ctx, &task(&second).await).await.unwrap().unwrap();
    assert!(packet.contains("### The last try, on main") && !packet.contains("Your branch starts"), "{packet}");
}

/// Seen live: 48 of 72 tasks used all of six runs in a night, most of them on one obstacle after the
/// other, while the machines had time.
#[tokio::test]
async fn a_builder_who_gets_further_has_runs_again_but_not_for_ever() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let mut runs = 0;
    for (says, left) in [
        ("wrong the page is missing", 5),
        ("wrong the page is missing", 4),
        ("wrong the button is missing", 5),
        ("stuck it asks for a code", 5),
        ("wrong the page is missing", 4),
    ] {
        *l.bench.says.lock().unwrap() = says;
        runs += 1;
        let r = tool.call(&l.kit.ctx, &caller, &format!("c{runs}"), &json!({})).await;
        assert!(r.content.contains(&format!("You have {left} runs left")), "after {says}: {}", r.content);
    }
    let more = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"];
    for says in more.map(|word| &*format!("wrong {word} is missing").leak()) {
        *l.bench.says.lock().unwrap() = says;
        runs += 1;
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{runs}"), &json!({})).await.is_error);
    }
    while runs < tool::MOST_RUNS {
        runs += 1;
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{runs}"), &json!({})).await.is_error, "run {runs}");
    }
    *l.bench.says.lock().unwrap() = "wrong thirteen is missing";
    let r = tool.call(&l.kit.ctx, &caller, "last", &json!({})).await;
    assert!(r.is_error && r.content.contains("used its 20 runs"), "{}", r.content);
}

/// Seen live: 62 pieces of work went through the gate that the machine had seen not working. They took 76
/// hours, and main had one more step of 2 of them.
#[tokio::test]
async fn work_that_brings_its_outcome_no_further_is_not_handed_in() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    let state = async |l: &Loop| l.kit.ctx.store.task(&id).await.unwrap().unwrap().state;
    let tries = async |l: &Loop| l.kit.ctx.store.proof_runs_of_task(&id).await.unwrap().len();

    // As far as main: it is tried twice, for chance may have had a part in it.
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(r.is_error && !r.end && r.content.contains("gets no further"), "{}", r.content);
    assert!(
        r.content.contains("step 1 still does not work") && r.content.contains("4 runs of `prove`"),
        "{}",
        r.content
    );
    assert_eq!((state(&l).await, tries(&l).await), (TaskState::Running, 2));
    let r = l.finish(&caller, "f2", json!({})).await;
    assert!(r.is_error && r.content.contains("gets no further"), "{}", r.content);
    assert_eq!(tries(&l).await, 2, "the same work is not tried again");

    // It stops somewhere new: that is a step forward, though not the whole step.
    let main = l.git.rev("main").unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &[("src/a.rs", "x = 3\n")]);
    *l.bench.says.lock().unwrap() = "wrong the button is missing";
    let r = l.finish(&caller, "f3", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!((state(&l).await, tries(&l).await), (TaskState::Gate, 3));
}

#[tokio::test]
async fn work_that_used_up_its_runs_goes_to_the_next_builder() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    let tool = ProveTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    for n in 1..=RUNS {
        assert!(!tool.call(&l.kit.ctx, &caller, &format!("c{n}"), &json!({})).await.is_error);
    }
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let task = l.kit.ctx.store.task(&id).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Paused, "it is handed back, and not to the gate");
    let why = task.data.last_failure.clone().unwrap().reason;
    assert!(why.contains("used all its runs") && why.contains("it says 404"), "{why}");

    // What comes back from the gate is asked for something new, and may be tried again.
    let store = &l.kit.ctx.store;
    let entry = store.gate_enter(l.kit.ctx.run_id, &id).await.unwrap();
    store.gate_sent_back(entry, &id, &[], "style", &task.data).await.unwrap();
    let task = store.task(&id).await.unwrap().unwrap();
    assert!(tool::tell_builder(&l.kit.ctx, &task).await.unwrap().unwrap().contains("you get 6 runs"));
}

/// Seen live: 77 pieces were sent back because main had changed the same file while they were built. By then
/// their builders were at work on something else.
#[tokio::test]
async fn work_is_handed_in_on_main_as_it_is_now() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/a.rs", "x = 2\n")]).await;
    l.git.land("src/a.rs", "x = 7\n").await;
    *l.bench.both_changed.lock().unwrap() = &["src/a.rs"];
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(r.is_error && r.content.contains("both changed: src/a.rs"), "{}", r.content);
    assert!(l.kit.ctx.store.proof_runs_of_task(&id).await.unwrap().is_empty(), "it is not tried before that");

    let main = l.git.rev("main").unwrap();
    let merged = l.git.commit_all_on(&main, &format!("task/{id}"), &[("src/a.rs", "x = 9\n")]);
    *l.bench.both_changed.lock().unwrap() = &[];
    *l.bench.merged.lock().unwrap() = Some(merged.clone());
    *l.bench.green.lock().unwrap() = 1;
    // The agent's own commit still stands on the main of before.
    let r = l.finish(&caller, "f2", json!({})).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let runs = l.kit.ctx.store.proof_runs_of_task(&id).await.unwrap();
    assert_eq!(runs.iter().map(|r| r.run.commit.as_str()).collect::<Vec<_>>(), [merged.as_str()]);
}

/// Seen live: the sign-in of the staff was given up after six tries, and five outcomes stood still for
/// it all night.
#[tokio::test]
async fn what_others_wait_for_is_not_given_up_so_soon() {
    let mut l = Loop::new(&["A", "B"]).await;
    assert_eq!(asked_for(&l.look().await), ["A"]);
    for n in 1..=2 * TRIES {
        l.land("A").await;
        assert_eq!(asked_for(&l.look().await), ["A"], "after {n} pieces of work");
    }
    assert_eq!((l.row("A").await.state, l.row("A").await.approach), (OutcomeState::Active, 3));
}

/// Seen live: seven outcomes stood still behind one whose piece of work was paused for 36 minutes.
#[tokio::test]
async fn what_others_wait_for_is_never_left_to_one_who_gets_nowhere() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let paused = l.look().await.remove(0).task;
    store.set_task_state(&paused.id, TaskState::Paused, None).await.unwrap();
    assert!(l.look().await.is_empty(), "it may be taken up again soon");
    l.prover.patience.paused = 0;
    assert!(l.look().await.is_empty());
    assert_eq!(store.task(&paused.id).await.unwrap().unwrap().state, TaskState::Replaced);
    let slow = l.look().await.remove(0).task;

    l.give(&slow).await;
    assert!(l.look().await.is_empty(), "it has just begun");
    l.prover.patience.slow = 0;
    let mut second = l.look().await;
    assert_eq!(asked_for(&second), ["A"]);
    let Piece { task: second, text } = second.remove(0);
    assert_eq!((second.data.beside.as_ref(), second.title.as_str()), (Some(&slow.id), slow.title.as_str()));
    assert!(text.contains("in another way") && text.contains(&slow.id), "{text}");
    assert!(l.look().await.is_empty(), "two are enough");

    // The second one is on main first, and its step works.
    l.bench.of.lock().unwrap().push(("A", 1));
    l.merge(&second.id).await;
    assert!(l.look().await.is_empty());
    assert_eq!(store.task(&slow.id).await.unwrap().unwrap().state, TaskState::Replaced);
    let next = l.look().await;
    assert_eq!(next.iter().map(|p| p.task.title.as_str()).collect::<Vec<_>>(), ["A step 2: the account is made"]);
}

/// The outcomes that `calls` tried, in their order.
fn tried(calls: &[String]) -> Vec<&str> {
    let of = |id: &String| ["A", "B", "C"].into_iter().find(|o| id.contains(&format!(".{o}.")));
    calls.iter().filter_map(of).collect()
}

/// Seen live: every test that was kept made a new recipe, and after each one nobody got work before all
/// outcomes were tried once more.
#[tokio::test]
async fn a_new_recipe_does_not_stop_the_work() {
    let mut l = Loop::new(&["A"]).await;
    let task = l.look().await.remove(0).task;
    l.new_recipe().await;
    l.kit.ctx.store.set_task_state(&task.id, TaskState::Replaced, None).await.unwrap();
    *l.bench.away.lock().unwrap() = true;
    assert_eq!(asked_for(&l.look().await), ["A"], "its first step is as wrong as before");
}

/// Work that gets no further is told so also while main was not tried with the new recipe yet.
#[tokio::test]
async fn finish_compares_with_what_a_step_showed_before_the_recipe_changed() {
    let mut l = Loop::new(&["A"]).await;
    let task = l.look().await.remove(0).task;
    l.new_recipe().await;
    let caller = l.build(&task.id, &[("src/a.rs", "x = 7\n")]).await;
    let r = l.finish(&caller, "f1", json!({})).await;
    assert!(r.is_error && r.content.contains("gets no further than before it"), "{}", r.content);
}

/// Seen live: a round of twelve outcomes took a quarter of an hour, and nothing was handed out meanwhile.
#[tokio::test]
async fn work_is_handed_out_while_a_round_goes_on() {
    for (patience, handed_out) in [(Duration::from_secs(600), 0), (Duration::ZERO, 1)] {
        let mut l = Loop::new(&["A", "B"]).await;
        l.prover.patience.round = patience;
        *l.bench.stuck.lock().unwrap() = ".B.1";
        let bench = Arc::clone(&l.bench);
        let at_b = async {
            while !bench.calls().iter().any(|call| call.ends_with(".B.1")) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::select! {
            done = l.prover.look() => panic!("B is still being tried: {done:?}"),
            () = at_b => {}
        }
        assert_eq!(l.pieces().await.len(), handed_out, "A does not work, and its round goes on: {patience:?}");
    }
}

#[tokio::test]
async fn a_round_begins_with_what_somebody_waits_for() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "A"), (2, "B"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    l.look().await;
    assert_eq!(tried(&l.bench.calls()), ["A", "B", "C"]);
    l.land("C").await;
    l.look().await;
    assert_eq!(tried(&l.bench.calls()), ["C", "A", "B"]);
}

/// One line broke A and C, and the repair is asked for by A. B never worked.
#[tokio::test]
async fn after_a_repair_all_that_broke_is_tried_first() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "B"), (2, "A"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    let bench = Arc::clone(&l.bench);
    let says = |a: u32, b: u32, c: u32| *bench.of.lock().unwrap() = vec![("A", a), ("B", b), ("C", c)];
    says(3, 1, 3);
    l.look().await;
    says(1, 1, 1);
    l.land("B").await;
    l.look().await;
    l.bench.calls();
    says(3, 1, 3);
    l.land("A").await;
    l.look().await;
    assert_eq!(tried(&l.bench.calls())[..3], ["A", "C", "B"]);
}

/// Seen live: what did not work yet was tried last 80 minutes ago, while main moved all the time.
#[tokio::test]
async fn what_does_not_work_and_waited_longest_is_tried_before_the_rest() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "A"), (2, "B"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    l.look().await;
    let mut cases = l.prover.cases().await.unwrap();
    for case in &mut cases {
        let last = case.last.as_mut().unwrap();
        (last.at, last.run.result) = match case.row.id.as_str() {
            "A" => (30, ProofResult::Wrong),
            "B" => (10, ProofResult::Green),
            _ => (20, ProofResult::Wrong),
        };
    }
    for (landed, first) in [(None, ["C", "A", "B"]), (Some("B"), ["B", "C", "A"])] {
        order(&mut cases, &landed.into_iter().map(str::to_owned).collect());
        assert_eq!(cases.iter().map(|c| c.row.id.as_str()).collect::<Vec<_>>(), first);
    }
}

/// Seen live: twelve outcomes in a row waited a minute each for the same program.
#[tokio::test]
async fn what_does_not_start_is_waited_for_by_two_and_not_by_all() {
    let mut l = Loop::new(&[]).await;
    for (rank, id) in [(1, "A"), (2, "B"), (3, "C")] {
        l.tested(id, rank, &[]).await;
    }
    *l.bench.pay_down.lock().unwrap() = true;
    l.look().await;
    assert_eq!(tried(&l.bench.calls()), ["A", "A", "B", "B"], "each looks twice");
    let last = l.kit.ctx.store.last_proof_runs("demo").await.unwrap();
    assert_eq!(last.len(), 3);
}

/// Seen live: writers mended tests for an hour that worked again since somebody else had mended the stand-in.
#[tokio::test]
async fn a_test_that_does_not_fail_by_itself_any_more_is_mended_no_further() {
    let mut l = Loop::new(&["A"]).await;
    *l.bench.pay_down.lock().unwrap() = true;
    l.look().await;
    l.look().await;
    assert_eq!(l.writers().await.len(), 1);
    l.look().await;
    assert_eq!(l.writers().await.len(), 1, "it is as wrong as before");

    l.new_recipe().await;
    *l.bench.pay_down.lock().unwrap() = false;
    l.look().await;
    l.look().await;
    assert!(l.writers().await.is_empty());
}

/// Seen live: a test was kept while the prover looked which are missing, and another agent wrote it again.
#[tokio::test]
async fn a_test_that_was_kept_meanwhile_is_not_written_again() {
    let l = Loop::new(&["A"]).await;
    let ctx = &l.kit.ctx;
    l.untested("B", 1, &[]).await;
    assert!(!write::kept_since(ctx, "B", None).await.unwrap());
    l.new_test("B", 30).await;
    assert!(write::kept_since(ctx, "B", None).await.unwrap());
    assert!(!write::kept_since(ctx, "A", Some(1)).await.unwrap());
}

#[tokio::test]
async fn what_nobody_waits_for_has_one_builder_and_the_time_it_takes() {
    let mut l = Loop::new(&["A"]).await;
    let task = l.look().await.remove(0).task;
    (l.prover.patience.paused, l.prover.patience.slow) = (0, 0);
    l.give(&task).await;
    assert!(l.look().await.is_empty());
    l.kit.ctx.store.set_task_state(&task.id, TaskState::Paused, None).await.unwrap();
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.ctx.store.task(&task.id).await.unwrap().unwrap().state, TaskState::Paused);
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

#[tokio::test]
async fn what_needs_nothing_open_is_built_side_by_side() {
    let mut l = Loop::new(&["A"]).await;
    let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
    let store = l.kit.ctx.store.clone();
    for (rank, id) in (2..).zip(["B", "C", "D", "E", "F", "G"]) {
        l.untested(id, rank, if id == "C" { &["B"] } else { &["A"] }).await;
        store.put_proof("demo", Some(id), serde_json::to_value(&proof).unwrap(), "owner").await.unwrap();
    }
    assert_eq!(asked_for(&l.look().await), ["A"], "the first is what the others stand on");

    l.bench.of.lock().unwrap().push(("A", 3));
    l.land("A").await;
    assert_eq!(asked_for(&l.look().await), ["B", "D", "E", "F", "G"], "C needs B");
    l.restart();
    assert!(l.look().await.is_empty(), "each gets one piece of work at a time");

    // A second one works: what needs it can start.
    l.bench.of.lock().unwrap().push(("B", 3));
    l.land("B").await;
    assert_eq!(asked_for(&l.look().await), ["C"]);

    // The first breaks: that comes before everything else again.
    l.bench.of.lock().unwrap().push(("A", 1));
    l.git.land("src/x.rs", "x = 9\n").await;
    ask_now(&l.kit.ctx).await.unwrap();
    assert_eq!(asked_for(&l.look().await), ["A"]);
}

/// Most of a product often stands on the first steps of one outcome, and its last ones take days.
#[tokio::test]
async fn what_needs_only_the_first_steps_of_another_starts_when_these_work() {
    let mut l = Loop::new(&["A", "B"]).await;
    let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
    for (rank, id, need) in [(3, "C", "B:2"), (4, "D", "B")] {
        l.untested(id, rank, &[need]).await;
        l.kit.ctx.store.put_proof("demo", Some(id), serde_json::to_value(&proof).unwrap(), "owner").await.unwrap();
    }
    // Of E, only the second step needs B.
    let mut e = data("E works", &["A"]);
    e.steps[1].needs = vec!["B".into()];
    l.kit.ctx.store.put_outcome("demo", "E", 5, e).await.unwrap();
    l.kit.ctx.store.put_proof("demo", Some("E"), serde_json::to_value(&proof).unwrap(), "owner").await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 1)]);
    assert_eq!(asked_for(&l.look().await), ["B", "E"]);
    l.bench.of.lock().unwrap().extend([("B", 2), ("E", 1)]);
    l.land("B").await;
    l.land("E").await;
    assert_eq!(asked_for(&l.look().await), ["B", "C"], "D needs all of B, and so does the rest of E");
    l.bench.of.lock().unwrap().push(("B", 3));
    l.land("B").await;
    assert_eq!(asked_for(&l.look().await), ["D", "E"]);
}

#[test]
fn the_first_outcome_is_built_alone() {
    assert_eq!([0, 1, 2, 3, 20].map(next::at_once), [1, 24, 24, 24, 24]);
}

#[tokio::test]
async fn outcomes_without_a_test_get_one_written_in_order_and_never_too_many() {
    let mut l = Loop::new(&["A"]).await;
    for (rank, id) in (2..).zip(["B", "C", "D", "E"]) {
        l.untested(id, rank, if id == "E" { &["D"] } else { &["A"] }).await;
    }
    l.look().await;
    let ids = |w: &[(String, TaskRow)]| w.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
    let open = l.writers().await;
    assert_eq!(ids(&open), ["B", "C", "D"], "two researchers, and the builder whom A does not need");
    assert_eq!(open.iter().map(|(_, t)| t.cluster.as_str()).collect::<Vec<_>>(), ["study", "study", "core"]);
    let task = &open[0].1;
    assert_eq!((task.kind.as_str(), task.cluster.as_str(), task.priority.as_str()), ("research", "study", "path"));
    assert_eq!(
        (task.title.as_str(), &task.data.files[..]),
        ("Write the test of B: B works", &["outcome-test/B/**".to_owned()][..])
    );
    l.look().await;
    assert_eq!(l.writers().await.len(), 3, "each is asked for once");
    let shown = shown::shown(&l.kit.ctx.store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(shown.list[1].writing.as_ref().map(|w| w.id.as_str()), Some(task.id.as_str()));
    assert!(!shown.resting && shown.list[1].slice.is_none(), "it is no piece of work on the product");

    // The first works. E needs D, which has no test to learn from.
    *l.bench.green.lock().unwrap() = 3;
    l.land("A").await;
    l.look().await;
    l.look().await;
    assert_eq!(ids(&l.writers().await), ["B", "C", "D"]);
    assert_eq!(next::tries(&l.row("B").await, &[]), 0);
}

/// A and B are worked on for hours. The tests of what stands on them are written meanwhile, so that all of
/// it can start when they work.
#[tokio::test]
async fn tests_are_written_for_what_waits_for_another_outcome() {
    let mut l = Loop::new(&["A", "B"]).await;
    for (rank, id) in (2..).zip(["C", "D", "E", "F", "G", "H"]) {
        l.untested(id, rank, &["A"]).await;
        let proof = Proof { run: "prove".into(), secs: 30, ..Proof::default() };
        l.kit.ctx.store.put_proof("demo", Some(id), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    }
    l.untested("I", 9, &["A"]).await;
    for (rank, id) in (10..).zip(["J", "K"]) {
        l.untested(id, rank, &["B"]).await;
    }
    l.look().await;
    let ids = l.writers().await.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids, ["I", "J", "K"], "I can start once A works, and J and K once B does");
}

#[tokio::test]
async fn a_builder_whom_an_outcome_with_a_test_needs_writes_none() {
    let mut l = Loop::new(&["A"]).await;
    for (rank, id) in (2..).zip(["B", "C", "D", "E"]) {
        l.untested(id, rank, &["A"]).await;
    }
    assert_eq!(asked_for(&l.look().await), ["A"]);
    let on: Vec<String> = l.writers().await.into_iter().map(|(_, task)| task.cluster).collect();
    assert_eq!(on, ["study", "study", "core", "study"], "one of the two builders is for A");
}

/// Who wrote the test of an outcome knows what its builders must not know, and the other way round.
#[tokio::test]
async fn nobody_builds_for_an_outcome_whose_test_they_wrote() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    l.bench.of.lock().unwrap().push(("A", 3));
    assert!(l.look().await.is_empty(), "A works");
    for (rank, id) in (2..).zip(["B", "C", "D", "E"]) {
        l.untested(id, rank, &["A"]).await;
    }
    l.look().await;
    let open = l.writers().await;
    let on: Vec<(&str, &str)> = open.iter().map(|(id, t)| (id.as_str(), t.cluster.as_str())).collect();
    assert_eq!(on, [("B", "study"), ("C", "study"), ("D", "core"), ("E", "core")], "both builders are free");
    for agent in ["builder-01", "builder-02"] {
        l.kit.add_agent(agent).await;
    }
    // One of them had it, and has something else by now.
    let had = async |agent: &str, task: &str| {
        store.start_agent_session(agent, "task", Some(task), "packet").await.unwrap();
    };
    let written = &open[2].1;
    assert!(written.data.not_by.is_empty(), "nobody built anything for it");
    had("builder-01", &written.id).await;
    for (id, task) in &open {
        l.new_test(id, 30).await;
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    let pieces = l.look().await;
    assert_eq!(asked_for(&pieces), ["B", "C", "D", "E"]);
    let not_by = |id: &str| pieces.iter().find(|p| p.outcome() == id).unwrap().task.data.not_by.clone();
    assert_eq!((not_by("D"), not_by("E")), (vec!["builder-01".to_owned()], Vec::new()));

    // Whoever built for it does not mend its test, unless nobody else is there.
    let built = &pieces.iter().find(|p| p.outcome() == "D").unwrap().task.id;
    had("builder-02", built).await;
    let strangers = async |tests: bool| write::strangers(&l.kit.ctx, "D", "core", tests).await.unwrap();
    assert_eq!((strangers(true).await, strangers(false).await), (vec!["builder-01".into()], vec!["builder-02".into()]));
    had("builder-02", &written.id).await;
    assert!(strangers(true).await.is_empty(), "better one who knows the test than nobody");
}

/// All writers have hours of work, and a test turns out to be wrong. Whoever builds for it meanwhile
/// builds for nothing.
#[tokio::test]
async fn a_wrong_test_does_not_wait_for_a_writers_place() {
    let mut l = Loop::new(&["A", "B"]).await;
    l.bench.of.lock().unwrap().push(("A", 3));
    l.look().await;
    for (rank, id) in (2..).zip(["C", "D", "E", "F", "G"]) {
        l.untested(id, rank, &["A"]).await;
    }
    l.look().await;
    l.look().await;
    let ids = |w: Vec<(String, TaskRow)>| w.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids(l.writers().await), ["C", "D", "E", "F"]);
    let run = NewProofRun {
        project: "demo".into(),
        outcome: "B".into(),
        proof: 1,
        recipe: 1,
        commit: l.git.rev("main").unwrap(),
        worker: "w-1".into(),
        task: None,
        result: ProofResult::Broken,
        green: 0,
        detail: "it types a name where an address belongs".into(),
        log: String::new(),
        began: 1,
        ms: 5,
    };
    l.kit.ctx.store.add_proof_run(run).await.unwrap();
    l.look().await;
    assert_eq!(ids(l.writers().await), ["B", "C", "D", "E", "F"]);
}

#[tokio::test]
async fn three_writers_without_a_test_end_it_for_a_while() {
    let mut l = Loop::new(&["A"]).await;
    l.untested("B", 2, &["A"]).await;
    for n in 1..=WRITE_TRIES {
        l.look().await;
        let (id, caller) = l.writer("B").await;
        let task = l.kit.ctx.store.task(&id).await.unwrap().unwrap();
        let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
        assert_eq!(told.matches("there is no way to pay, says").count(), n - 1, "{told}");
        let why = json!({"outcome": "blocked", "reason": format!("there is no way to pay, says {n}")});
        let r = l.finish(&caller, "c1", why).await;
        assert!(r.end && !r.is_error, "{}", r.content);
        assert!(!l.kit.ctx.store.task(&id).await.unwrap().unwrap().state.is_open());
    }
    assert!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().is_empty());
    l.look().await;
    let cards = l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].title, "Nobody could write a test for \"B works\" yet");
    assert_eq!(l.row("B").await.state, OutcomeState::Stuck);
    l.look().await;
    assert!(l.writers().await.is_empty());
    assert_eq!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().len(), 1, "it rests");

    // The owner sets it going on its own page, not on the card: that one goes.
    assert!(l.kit.ctx.store.set_outcome_state("demo", "B", OutcomeState::Active, "").await.unwrap());
    l.look().await;
    assert!(l.kit.ctx.store.open_cards(l.kit.ctx.run_id).await.unwrap().is_empty());
    assert_eq!(l.writers().await.len(), 1, "and it is tried again");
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

#[tokio::test]
async fn a_test_counts_once_it_noticed_every_fault_and_the_auditor_agrees() {
    let mut l = Loop::new(&["A"]).await;
    l.bench.of.lock().unwrap().push(("A", 3));
    l.untested("B", 2, &["A"]).await;
    l.look().await;
    let store = l.kit.ctx.store.clone();
    let (id, caller) = l.writer("B").await;
    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    let branch = format!("task/{id}");
    let commit = |files: &[(&str, &str)]| {
        *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &branch, files);
    };
    let tool = TryTestTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let try_it = async |exec: &str| tool.call(&l.kit.ctx, &caller, exec, &json!({})).await;

    commit(&files[1..]);
    let r = try_it("c1").await;
    assert!(r.is_error && r.content.contains("there is no `test.json` yet"), "{}", r.content);

    // It believes a payment that counts twice: neither the tool nor `finish` takes that.
    commit(&files);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1)];
    let r = try_it("c2").await;
    assert!(!r.is_error && r.content.contains("[NOT RIGHT] the fault `twice`"), "{}", r.content);
    assert!(!r.content.contains("on main"), "{}", r.content);
    let r = l.finish(&caller, "c3", json!({})).await;
    assert!(r.is_error && !r.end && r.content.contains("[NOT RIGHT] the fault `twice`"), "{}", r.content);

    l.bench.notices.lock().unwrap().push(("twice", 2));
    let r = try_it("c4").await;
    for part in [
        "[ok] the good pretend product: every step works",
        "[ok] the fault `twice` (it is twice): step 3 says wrong",
        "[ok] the good pretend product with `pay` switched off: step 1 says wrong",
        "[ok] A (\"A works\"), which works today",
        "[ok] the product as it is on main today: step 1 says wrong",
        "All of it is right",
    ] {
        assert!(r.content.contains(part), "{part}\n---\n{}", r.content);
    }

    // The auditor reads what was tried, sends it back once, and then agrees.
    l.auditor_says(json!({"decision": "send_back", "reasons": ["step 2 never looks at the balance"]}));
    l.bench.calls();
    let r = l.finish(&caller, "c5", json!({})).await;
    assert!(r.is_error && r.content.contains("- step 2 never looks at the balance"), "{}", r.content);
    assert!(!l.bench.calls().iter().any(|c| c.contains(".exam")), "what was tried is not tried again");
    let read = l.kit.script.next_request().await;
    assert!(read.contains("[ok] the fault `twice`") && read.contains("B works"), "{read}");
    assert_eq!(l.kit.ctx.store.proof("demo", Some("B")).await.unwrap().map(|_| ()), None);

    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "c6", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert_eq!(store.task(&id).await.unwrap().unwrap().state, TaskState::Merged);
    assert!(store.gate_rows(l.kit.ctx.run_id, 10).await.unwrap().is_empty() && l.git.rev(&branch).is_none());
    let row = l.row("B").await;
    assert_eq!(
        (&row.data.steps[1].names[..], &row.data.not_here[..]),
        (&["Button Pay".to_owned()][..], &["real cards".to_owned()][..])
    );
    let (version, recipe) = recipe(&l.kit.ctx).await.unwrap().unwrap();
    assert_eq!((version, recipe.stand_ins.len(), recipe.start.len()), (2, 1, 1));
    assert_eq!(proof(&l.kit.ctx, "B").await.unwrap().unwrap().1.pretend.unwrap().faults.len(), 3);
    let told = store.recent_events(10).await.unwrap();
    assert!(told.iter().any(|e| e.title == "B has a test now: it noticed 3 of 3 wrong products"), "{told:?}");

    // Now the machine can work on it. The task that wrote the test is no try at the product.
    assert_eq!(asked_for(&l.look().await), ["B"]);
    let shown = shown::shown(&store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((shown.list[1].faults, shown.list[1].tries, shown.list[1].writing.is_none()), (3, 0, true));
}

/// Seen live: a test took an agent an hour and a half, noticed every wrong product, and was given up
/// over three details. The next agent began with an empty folder.
#[tokio::test]
async fn the_next_writer_goes_on_from_a_test_that_was_nearly_good() {
    let mut l = Loop::new(&["A"]).await;
    l.untested("B", 2, &["A"]).await;
    l.look().await;
    let (id, caller) = l.writer("B").await;
    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    let commit = |l: &Loop, id: &str| {
        *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    };
    commit(&l, &id);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    for n in 1..=5 {
        l.auditor_says(json!({"decision": "send_back", "reasons": [format!("detail {n} of step 2")]}));
        let r = l.finish(&caller, &format!("c{n}"), json!({})).await;
        assert_eq!(r.end, n == 5, "{}", r.content);
        let read = l.kit.script.next_request().await;
        assert_eq!(read.contains(&format!("- detail {} of step 2", n - 1)), n > 1, "it sees what was asked before");
    }

    l.look().await;
    let (next, caller) = l.writer("B").await;
    assert_ne!(next, id);
    let task = l.kit.ctx.store.task(&next).await.unwrap().unwrap();
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(told.contains(&format!("What {id} made lies in your folder")) && told.contains("detail 5"), "{told}");
    assert!(!told.contains("Others tried before you"), "it is said once: {told}");
    let laid = write::lay(&l.kit.ctx, &task).await.unwrap().concat();
    assert!(laid.contains("test/b.py") && laid.contains("given/robot.py"), "{laid}");

    commit(&l, &next);
    l.auditor_says(json!({"decision": "approve"}));
    let r = l.finish(&caller, "d1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert!(l.kit.script.next_request().await.contains("- detail 5 of step 2"));
    assert!(proof(&l.kit.ctx, "B").await.unwrap().is_some());
}

/// The owner said what an outcome is in other words. Its test goes, and who writes the next has it.
#[tokio::test]
async fn a_test_whose_outcome_says_something_else_is_written_again_from_the_old_one() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let old = Proof {
        run: "prove".into(),
        secs: 30,
        files: [("b.py".to_owned(), "asks_for_a_form()".to_owned())].into(),
        ..Proof::default()
    };
    store.put_proof("demo", Some("B"), serde_json::to_value(old).unwrap(), "owner").await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 3)]);
    assert!(l.look().await.is_empty(), "both work");
    store.put_outcome("demo", "B", 2, data("B works without asking", &["A"])).await.unwrap();
    store.drop_proof("demo", "B", "owner").await.unwrap();
    let shown = shown::shown(&store, "demo", l.kit.ctx.run_id).await.unwrap().unwrap();
    assert!(shown.list.iter().any(|o| o.id == "B" && o.state == Standing::Untested), "{:?}", shown.list);

    l.look().await;
    let (id, _) = l.writer("B").await;
    let task = store.task(&id).await.unwrap().unwrap();
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(
        told.contains("B works without asking") && told.contains("The outcome says something else since then"),
        "{told}"
    );
    let laid = write::lay(&l.kit.ctx, &task).await.unwrap().concat();
    assert!(laid.contains("test/b.py"), "{laid}");
}

/// Main does not build, and that is nobody's test's fault.
#[tokio::test]
async fn a_broken_main_does_not_hold_up_a_test() {
    let mut l = Loop::new(&["A"]).await;
    l.bench.of.lock().unwrap().push(("A", 3));
    l.untested("B", 2, &["A"]).await;
    l.look().await;
    let (id, caller) = l.writer("B").await;
    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    *l.bench.unbuilt.lock().unwrap() = true;
    let tool = TryTestTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let r = tool.call(&l.kit.ctx, &caller, "c1", &json!({})).await;
    assert!(r.content.contains("main does not build with the old recipe either"), "{}", r.content);
    assert!(r.content.contains("All of it is right"), "{}", r.content);
}

#[tokio::test]
async fn what_works_without_a_program_it_goes_through_only_pretends() {
    let mut l = Loop::new(&["A"]).await;
    let store = l.kit.ctx.store.clone();
    let proof = Proof { run: "prove".into(), secs: 30, through: vec!["app".into()], ..Proof::default() };
    store.put_proof("demo", Some("A"), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    *l.bench.green.lock().unwrap() = 3;
    let asked = l.look().await;
    assert_eq!(asked_for(&asked), ["A"]);
    assert!(asked[0].text.contains("although `app` is switched off"), "{}", asked[0].text);
    assert_eq!(store.last_proof_runs("demo").await.unwrap()["A"].run.green, 2);
}

#[tokio::test]
async fn a_draft_is_read_from_its_own_folder_and_only_up_to_a_size() {
    let l = Loop::new(&[]).await;
    let main = l.git.rev("main").unwrap();
    let files = [
        ("outcome-test/B/test/b.py", "1\n"),
        ("outcome-test/B/é.md", "2\n"),
        ("outcome-test/B2/x", "3\n"),
        ("b.py", "4\n"),
    ];
    let commit = l.git.commit_all_on(&main, "task/T-1", &files);
    let read = async |max: usize| l.kit.ctx.repos.files("demo", &commit, "outcome-test/B", max).await;
    let found = read(100).await.unwrap();
    assert_eq!(found.keys().map(String::as_str).collect::<Vec<_>>(), ["test/b.py", "é.md"]);
    assert_eq!(found["test/b.py"], b"1\n");
    assert!(read(3).await.unwrap_err().to_string().contains("more than 3 bytes"));
    assert!(l.kit.ctx.repos.files("demo", "main", "outcome-test/B", 100).await.is_err(), "a commit, not a name");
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
        self.auditor_says(json!({"decision": "send_back", "reasons": [why]}));
    }
}

/// Seen live: a test signed up with a name where the form wants an e-mail address. Two builders and
/// three planners looked for a fault that the product did not have.
#[tokio::test]
async fn a_test_that_is_wrong_is_mended_and_not_built_for() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let proof = Proof {
        run: "prove".into(),
        secs: 30,
        files: [("a.py".to_owned(), "type('customer-1')\n".to_owned())].into(),
        ..Proof::default()
    };
    store.put_proof("demo", Some("B"), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 1)]);
    let first = l.look().await.remove(0).task.id;
    assert_eq!(l.kit.script.requests(), 0, "the first piece of work is handed out without a doubt");

    // It landed, and the test says the same. The auditor compares it with the product.
    l.doubts("`test/a.py` types a name into the field for the e-mail address, and the form refuses that");
    l.bench.calls();
    l.merge(&first).await;
    assert!(l.look().await.is_empty(), "nobody builds for it");
    let read = l.kit.script.next_request().await;
    for part in [
        "# Who is wrong: the test or the product?",
        "the test still stops at step 2",
        "    | it says 404",
        "type('customer-1')",
        "`outcome-test/B/`",
        &format!("- {first} (merged)"),
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    let calls = l.bench.calls();
    assert!(calls.iter().any(|c| c.ends_with(".lay.0")), "its files lie where it reads them: {calls:?}");
    let told = store.recent_events(20).await.unwrap();
    assert!(told.iter().any(|e| e.title.starts_with("B: its test is wrong at step 2")), "{told:?}");

    assert!(!told.iter().any(|e| e.title.starts_with("Nothing is worked on")), "{told:?}");

    // A writer mends it, and is told why.
    assert!(l.look().await.is_empty());
    let (id, caller) = l.writer("B").await;
    let task = store.task(&id).await.unwrap().unwrap();
    assert_eq!(task.title, "Mend the test of B: B works");
    let told = write::tell_writer(&l.kit.ctx, &task).await.unwrap().unwrap();
    assert!(
        told.contains("seems to be wrong, not the product") && told.contains("- `test/a.py` types a name"),
        "{told}"
    );
    assert!(told.contains("    | it says 404"), "{told}");
    assert!(write::lay(&l.kit.ctx, &task).await.unwrap().concat().contains("test/a.py"));
    l.restart();
    assert!(l.look().await.is_empty(), "a restart changes nothing about it");
    assert_eq!((l.kit.script.requests(), l.writers().await.len()), (1, 1));

    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files.iter().map(|(name, text)| (*name, text.as_str())).collect();
    let main = l.git.rev("main").unwrap();
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&main, &format!("task/{id}"), &files);
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    let r = l.finish(&caller, "c1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let read = l.kit.script.next_request().await;
    assert!(read.contains("- `test/a.py` types a name"), "whoever approves it knows why it was mended: {read}");

    // The mended test counts, and what was tried with the old one does not.
    assert_eq!(proof_version(&l, "B").await, 3);
    assert_eq!(asked_for(&l.look().await), ["B"]);
    assert_eq!(l.kit.script.requests(), 2, "no second look before work was measured with it");
}

/// Seen live: tests that were written before the product had what they use stopped where they signed up,
/// paid or made a server, and builders worked for hours on what other tests did on the same product.
#[tokio::test]
async fn a_test_that_never_worked_is_compared_with_those_that_do_before_anybody_builds() {
    let mut l = Loop::new(&["A", "B"]).await;
    let store = l.kit.ctx.store.clone();
    let file = |name: &str, text: &str| Proof {
        run: "prove".into(),
        secs: 30,
        files: [(name.to_owned(), text.to_owned())].into(),
        ..Proof::default()
    };
    for (id, proof) in [("A", file("a.py", "sign_up_as_it_is()")), ("B", file("b.py", "sign_up_otherwise()"))] {
        store.put_proof("demo", Some(id), serde_json::to_value(proof).unwrap(), "owner").await.unwrap();
    }
    let writer = NewTask {
        key: "w".into(),
        cluster: "core".into(),
        title: "Write the test of B".into(),
        kind: "research".into(),
        priority: "path".into(),
        deps: Vec::new(),
        data: TaskData { outcome: Some("B".into()), ..TaskData::default() },
    };
    let writer = store.add_tasks(l.kit.ctx.run_id, vec![writer]).await.unwrap().unwrap().remove(0);
    store.set_task_state(&writer, TaskState::Merged, None).await.unwrap();
    l.bench.of.lock().unwrap().extend([("A", 3), ("B", 0)]);

    assert_eq!(asked_for(&l.look().await), ["B"], "the auditor finds the test right");
    let read = l.kit.script.next_request().await;
    for part in [
        "The test stops at step 1, and nobody has worked on it yet.",
        "In `given/<outcome>/` lie the tests of A. They work on this very product today.",
        "sign_up_otherwise()",
    ] {
        assert!(read.contains(part), "{part}\n---\n{read}");
    }
    let works = write::tests_that_work(&l.kit.ctx, "B").await.unwrap();
    assert_eq!(works.iter().map(|(row, _)| row.id.as_str()).collect::<Vec<_>>(), ["A"]);
    l.restart();
    assert!(l.look().await.is_empty());
    assert_eq!(l.kit.script.requests(), 1, "once for each test");
}

async fn proof_version(l: &Loop, id: &str) -> u32 {
    proof(&l.kit.ctx, id).await.unwrap().unwrap().0
}

/// The writer who was to mend the test says that it is right. Then the product is worked on again,
/// and it is not asked for ever. Seen live: two tests were wrong a third time at the same step, and
/// 27 pieces of work went into a product that did what it should. So nothing is given up without a
/// look at the test, and neither is it begun again when the owner says so.
#[tokio::test]
async fn a_test_is_doubted_twice_at_one_step_and_before_an_approach_is_given_up() {
    let mut l = Loop::new(&["A"]).await;
    let mut asked = l.look().await;
    for n in 1..=2 {
        l.doubts("it types a name");
        l.merge(&asked.remove(0).task.id).await;
        assert!(l.look().await.is_empty() && l.look().await.is_empty());
        let (_, caller) = l.writer("A").await;
        let why = json!({"outcome": "blocked", "reason": "the test is right: the field takes names"});
        assert!(l.finish(&caller, &format!("c{n}"), why).await.end);
        asked = l.look().await;
        assert_eq!((asked_for(&asked), l.writers().await.len()), (vec!["A"], 0));
        assert_eq!(l.kit.script.requests(), n, "it is not doubted again before work ended");
    }
    l.doubts("it types a name");
    l.merge(&asked.remove(0).task.id).await;
    assert!(l.look().await.is_empty() && l.look().await.is_empty());
    assert_eq!((l.kit.script.requests(), l.row("A").await.approach), (3, 1), "asked before another approach");
    let (_, caller) = l.writer("A").await;
    let why = json!({"outcome": "blocked", "reason": "the test is right: the field takes names"});
    assert!(l.finish(&caller, "c3", why).await.end);
    asked = l.look().await;
    assert_eq!((asked_for(&asked), l.kit.script.requests()), (vec!["A"], 3));
    assert_eq!(l.row("A").await.approach, 2);

    let store = l.kit.ctx.store.clone();
    let last = asked.remove(0).task.id;
    store.set_task_state(&last, TaskState::Replaced, None).await.unwrap();
    store.set_outcome_state("demo", "A", OutcomeState::Stuck, "").await.unwrap();
    store.set_outcome_state("demo", "A", OutcomeState::Active, "").await.unwrap();
    l.doubts("it types a name");
    assert!(l.look().await.is_empty() && l.look().await.is_empty(), "nobody builds before the test is looked at");
    assert_eq!(l.kit.script.requests(), 4);
}

/// Nobody waits for a planner or the overseer: what a builder hands back is followed by the next
/// piece of work, which goes on from it.
#[tokio::test]
async fn a_piece_that_is_handed_back_is_followed_by_the_next() {
    let mut l = Loop::new(&["A"]).await;
    let id = l.look().await.remove(0).task.id;
    let caller = l.build(&id, &[("src/door.rs", "open()\n")]).await;
    let mut events = l.kit.ctx.events.subscribe();
    let r = l.finish(&caller, "c1", json!({"outcome": "blocked", "reason": "the page needs a server first"})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, crate::run::RunEvent::Escalation { .. }), "the overseer is not asked: {event:?}");
    }
    assert!(l.look().await.is_empty(), "it is given up first");
    assert!(!l.kit.ctx.store.task(&id).await.unwrap().unwrap().state.is_open());

    let next = l.look().await.remove(0);
    assert_eq!(next.task.title, "A step 1: the page opens (try 2)");
    for part in [
        "because: \"the page needs a server first\"".to_owned(),
        format!("What {id} wrote is pushed and not on main, 1 file(s) of it."),
        format!("`git diff origin/main...origin/task/{id}`"),
    ] {
        assert!(next.text.contains(&part), "{part}\n---\n{}", next.text);
    }
}

/// Seen live after each update: a trial that the restart had cut short asked for a newer command under the id
/// of the older one, was refused, and an agent's try or a round on main was lost.
#[tokio::test]
async fn a_trial_goes_on_after_an_update_that_asks_for_something_else() {
    #[derive(Default)]
    struct Journal(Mutex<Vec<(String, Value)>>, Mutex<Vec<String>>);

    #[async_trait]
    impl GateExec for Journal {
        fn workers(&self) -> Vec<String> {
            vec!["w-1".into()]
        }

        async fn abandon_prefix(&self, _worker: &str, prefix: &str, _reason: &str) -> Result<usize, GateError> {
            self.1.lock().unwrap().push(prefix.to_owned());
            Ok(1)
        }

        async fn asked_before(&self, call: &ExecCall) -> Option<Value> {
            self.0.lock().unwrap().iter().find(|(id, _)| *id == call.id).map(|(_, input)| input.clone())
        }

        async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
            assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
            let mut had = self.0.lock().unwrap();
            match had.iter().find(|(id, _)| *id == call.id) {
                Some((_, input)) if *input != call.input => {
                    let refused = LinkError::Refused(StoreError::Refused(andaime_store::OTHER_CALL).into());
                    return Err(GateError::Worker(format!("the worker call failed: {refused}")));
                }
                Some(_) => return Ok(ToolOutput::ok("from the journal")),
                None => had.push((call.id, call.input)),
            }
            Ok(ToolOutput::ok("ran"))
        }
    }

    let (journal, cancel) = (Journal::default(), CancellationToken::new());
    let site = Site { exec: &journal, cancel: &cancel, worker: "w-1", dir: "here", ids: "e.1.prove" };
    let ask = async |command: &str| {
        site.ask("lay.0", "shell", json!({"command": command}), Duration::from_secs(5)).await.unwrap().content
    };
    assert_eq!(ask("as it was").await, "ran");
    assert_eq!(ask("as it was").await, "from the journal");
    assert!(journal.1.lock().unwrap().is_empty());
    assert_eq!(ask("as the new version says it").await, "ran");
    assert_eq!(*journal.1.lock().unwrap(), ["e.1.prove.lay.0"], "the older one does not run on beside it");
    assert_eq!(ask("as the new version says it").await, "from the journal", "and once more it is the same one");
    assert_eq!(ask("as it was").await, "from the journal");

    // Where only the robot is a newer one, what began with the older goes on: with it an exam of ninety minutes
    // began anew at each update.
    let (site, stopped) = (Site { ids: "e.2.prove", ..site }, journal.1.lock().unwrap().len());
    let try_with = async |robot: &str, rest: &str| {
        let command = format!("mkdir -p t\nlaid 'robot.py' {robot} H4sI\nlaid 'test/a.py' aa H4sJ\n{rest}\n");
        let input = json!({"command": command});
        site.ask("A.1", "shell", input, Duration::from_secs(5)).await.unwrap().content
    };
    assert_eq!(try_with("01", "sh run").await, "ran");
    assert_eq!(try_with("02", "sh run").await, "from the journal");
    assert_eq!(journal.1.lock().unwrap().len(), stopped, "it is not stopped");
    assert_eq!(try_with("02", "sh other").await, "ran", "anything else is another command");
}
