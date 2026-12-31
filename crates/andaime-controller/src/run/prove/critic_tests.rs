use super::memory::{FAILS, Judged};
use super::of::Of;
use super::page::Page;
use super::*;
use crate::git::MAIN;
use crate::hub::testing::enroll_as;
use crate::run::gate::{ExecCall, GateWorker, a_round};
use crate::run::plan::testkit::{Kit, call_answer};
use crate::run::tools::testgit::TestGit;
use crate::run::{RunSettings, shown};
use andaime_core::ToolOutput;
use andaime_store::{NewExec, NewTask, now_ms};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// A worker that shows pages, and keeps what it was asked.
#[derive(Default)]
pub(super) struct Shows {
    looks: Mutex<Vec<Value>>,
    /// No page comes up.
    dark: Mutex<bool>,
    /// The checkouts that were made.
    made: Mutex<Vec<Value>>,
}

#[async_trait]
impl GateExec for Shows {
    fn workers(&self) -> Vec<String> {
        vec!["blind".into(), "w-1".into()]
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        Some(GateWorker { look: worker == "w-1", ..GateWorker::default() })
    }

    async fn exec(&self, call: ExecCall, _: &CancellationToken) -> Result<ToolOutput, GateError> {
        match call.tool.as_str() {
            "repo" => {
                let head = json!({"head": call.input["commit"], "clean": true}).to_string();
                self.made.lock().unwrap().push(call.input);
                Ok(ToolOutput::ok(head))
            }
            // Where the checkout lies on the worker.
            "shell" => Ok(ToolOutput::ok(call.cwd.map_or("/w\n".into(), |dir| format!("/w/{dir}\n")))),
            "look" => {
                assert_eq!(call.worker, "w-1", "the other one cannot show a page");
                self.looks.lock().unwrap().push(call.input);
                if *self.dark.lock().unwrap() {
                    return Ok(ToolOutput::error("The build failed"));
                }
                Ok(ToolOutput::ok("seen").with_metadata(json!({"looked": true})))
            }
            other => panic!("{other} was not expected"),
        }
    }
}

struct World {
    kit: Kit,
    git: TestGit,
    shows: Arc<Shows>,
    critic: Critic,
}

impl World {
    /// A project whose agents opened `pages`.
    async fn new(pages: &[&str]) -> Self {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        kit.add_agent("builder-01").await;
        let new = NewExec {
            id: Some("builder-01.1.1.0".into()),
            worker_id: enroll_as(&kit.ctx.store, "w-1").await,
            tool: "look".into(),
            input: json!({"build": "make", "root": "dist", "pages": pages, "widths": [800]}),
            cwd: Some("agents/builder-01/T-1".into()),
            timeout_secs: 1,
            requested_by: "builder-01".into(),
        };
        kit.ctx.store.create_exec(new).await.unwrap();
        let seen = ToolOutput::ok("seen").with_metadata(json!({"looked": true}));
        kit.ctx.store.finish_exec("builder-01.1.1.0", &seen, 1).await.unwrap();
        let shows = Arc::new(Shows::default());
        let critic = Critic::new(kit.ctx.clone(), Arc::clone(&shows) as Arc<dyn GateExec>);
        Self { kit, git, shows, critic }
    }

    /// The critic looks at the next page, and says this.
    fn says(&self, reasons: &[&str]) {
        let decision = if reasons.is_empty() { "approve" } else { "send_back" };
        self.kit.script.push(call_answer(&[("l", "look", json!({"root": "dist", "pages": ["/"]}))]));
        self.kit.script.push(call_answer(&[("v", "verdict", json!({"decision": decision, "reasons": reasons}))]));
    }

    /// Lets it judge what it wants to now, and take the verdicts.
    async fn go(&mut self) {
        self.critic.go().await.unwrap();
        // One after the other, for the answers are a list.
        while !self.critic.going.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            while let Some(ended) = self.critic.going.try_join_next_with_id() {
                let (id, said) = ended.unwrap();
                let look = self.critic.looks.remove(&id).unwrap();
                self.critic.take(&look, said).await.unwrap();
            }
        }
    }

    async fn tasks(&self) -> Vec<TaskRow> {
        let mut tasks = self.kit.ctx.store.tasks(self.kit.ctx.run_id).await.unwrap();
        tasks.retain(|t| t.data.created_by == FOR_LOOKS);
        tasks
    }

    async fn end(&self, task: &TaskRow) {
        self.kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }

    async fn judged(&self, name: &str) -> Judged {
        self.critic.memory().await.unwrap().parts.remove(name).unwrap_or_default()
    }
}

#[tokio::test]
async fn a_page_nobody_would_show_yet_becomes_a_task_until_it_is_finished() {
    let mut w = World::new(&["/"]).await;
    w.says(&["The map: at 1440 px the box is almost empty. Fill it or take it away."]);
    w.go().await;
    assert_eq!(
        w.kit.script.seen()[0].system,
        andaime_agent::system_prompt(andaime_agent::Role::Critic, None),
        "the critic speaks under its own card"
    );
    assert!(
        w.kit.script.seen()[0].system.contains("# Role: critic")
            && !w.kit.script.seen()[0].system.contains("You review one task's change before it merges")
    );
    let tasks = w.tasks().await;
    assert_eq!(tasks.len(), 1);
    assert_eq!((tasks[0].title.as_str(), tasks[0].cluster.as_str()), ("Make the page / look finished", "core"));
    let told = &tasks[0].data.description;
    assert!(told.contains("1. The map: at 1440 px the box is almost empty."), "{told}");
    assert!(told.contains(r#""pages":["/"]"#) && told.contains("belongs to this task"), "{told}");
    let asked = w.kit.script.next_request().await;
    assert!(asked.contains("judge the header, the menu") && !asked.contains("Named before"), "{asked}");

    // While it is worked on, and as long as main did not move, nobody asks again.
    w.go().await;
    w.git.land("src/b.rs", "b = 1\n").await;
    w.go().await;
    assert_eq!(w.kit.script.requests(), 2);
    w.end(&tasks[0]).await;

    // Then it is judged again, by somebody who knows what was named before.
    w.says(&[]);
    w.go().await;
    let asked = crate::run::plan::testkit::text(w.kit.script.seen()[2].messages.first().unwrap());
    assert!(asked.contains("## Named before") && asked.contains("- The map: at 1440 px"), "{asked}");
    assert!(w.judged("/").await.over);
    let events = w.kit.ctx.store.recent_events(10).await.unwrap();
    assert!(events.iter().any(|e| e.title == "The page / looks finished"), "{events:?}");

    // What was found finished is left alone.
    w.git.land("src/b.rs", "b = 2\n").await;
    w.go().await;
    assert_eq!((w.kit.script.requests(), w.tasks().await.len()), (4, 1));
    assert!(w.critic.memory().await.unwrap().places.is_empty(), "every checkout is given back");
}

fn tour() -> shown::Tour {
    shown::Tour { how: serde_json::Map::new(), pages: vec!["/".into()] }
}

#[tokio::test]
async fn no_page_is_judged_for_ever() {
    let mut w = World::new(&["/"]).await;
    let rounds = usize::try_from(Of::Page(Page::of(&tour(), 0).unwrap()).rounds()).unwrap();
    for n in 1..=rounds {
        w.says(&["The footer stands crooked."]);
        w.go().await;
        let tasks = w.tasks().await;
        assert_eq!(tasks.len(), n);
        for task in &tasks {
            w.end(task).await;
        }
        w.git.land("src/b.rs", &format!("b = {n}\n")).await;
    }
    w.go().await;
    assert_eq!(w.tasks().await.len(), rounds);
}

/// A verdict on a page that never came up is a guess.
#[tokio::test]
async fn what_nobody_saw_is_not_judged() {
    let mut w = World::new(&["/"]).await;
    *w.shows.dark.lock().unwrap() = true;
    for n in 1..=FAILS {
        // It judges at once, is told to look first, looks twice in vain, and judges.
        let verdict = json!({"decision": "send_back", "reasons": ["Too pale."]});
        let look = json!({"root": "dist", "pages": ["/"]});
        for (tool, input) in [("verdict", &verdict), ("look", &look), ("look", &look), ("verdict", &verdict)] {
            w.kit.script.push(call_answer(&[("c", tool, input.clone())]));
        }
        w.go().await;
        assert_eq!((w.judged("/").await.fails, w.tasks().await.len()), (n, 0));
    }
    let asked = w.kit.script.requests();
    w.go().await;
    assert_eq!(w.kit.script.requests(), asked, "it is left as it is");

    // One that needs the rest of the product to show anything is opened with others of its kind.
    let mut w = World::new(&["/orders/1", "/orders/2"]).await;
    let mut opened = Vec::new();
    for _ in 1..=FAILS {
        w.says(&["Cannot see it: the page asks for a sign-in."]);
        w.go().await;
        opened.push(w.kit.script.seen().iter().rev().nth(1).map(|r| crate::run::plan::testkit::text(&r.messages[0])));
    }
    let with = |n: usize, order: &str| opened[n].as_ref().is_some_and(|asked| asked.contains(order));
    assert!(with(0, r#""pages":["/orders/1"]"#) && with(1, r#""pages":["/orders/2"]"#), "{opened:?}");
    let judged = w.judged("/orders/1").await;
    assert!(!judged.over && judged.fails == FAILS && w.tasks().await.is_empty(), "{judged:?}");
}

/// What was good stays good until the files it stands on are others.
#[tokio::test]
async fn what_others_changed_since_is_judged_again() {
    let w = World::new(&[]).await;
    let works = [("A1".to_owned(), "People pay.".to_owned())];
    let main = async |w: &World| w.kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let before = main(&w).await;
    let of = |files: &[&str]| Judged {
        main: before.clone(),
        over: true,
        named: vec!["Anybody could cancel an order.".into()],
        files: files.iter().map(|f| (*f).to_owned()).collect(),
        ..Judged::default()
    };
    let parts = [("A1 safe".to_owned(), of(&["src/b.rs", "src/c.rs"])), ("A1 wrong".to_owned(), of(&["src/d.rs"]))];
    let mut memory = Memory { parts: parts.into(), ..Memory::default() };
    let outdated = async |memory: &Memory, main: &str| {
        w.critic.outdated(w.critic.all(memory, &works).await.concat(), memory, &[], main).await
    };
    assert!(outdated(&memory, &before).await.is_empty());
    w.git.land("src/b.rs", "b = 1\n").await;
    let now = main(&w).await;
    let again = outdated(&memory, &now).await;
    assert_eq!(
        again.iter().map(|l| (l.of.name(), l.since.clone())).collect::<Vec<_>>(),
        [("A1 safe".to_owned(), vec!["src/b.rs".to_owned()])]
    );
    let due = w.critic.due(&memory, &[], &works, &now).await;
    assert!(due.iter().all(|l| !["A1 safe", "A1 wrong"].contains(&l.of.name().as_str())), "it is not due by itself");

    // Whoever judges it hears what changed, what was named, and what came of that.
    let look = &again[0];
    let asked = look.of.asked(&w.kit.ctx, &look.before.named, Some("nothing was changed for it."), &look.since).await;
    assert!(asked.contains("begin with them: `src/b.rs`") && asked.contains("- Anybody could cancel"), "{asked}");
    assert!(asked.contains("reports: nothing was changed for it."), "{asked}");
    assert!(!asked.contains("## The owner's files"), "there are none");
    let mut ctx = w.kit.ctx.clone();
    let mut settings = (*ctx.settings).clone();
    settings.gate.owned = vec!["ci.sh".into()];
    ctx.settings = Arc::new(settings);
    let asked = look.of.asked(&ctx, &[], None, &[]).await;
    assert!(asked.contains("## The owner's files\n\n`ci.sh`: only the owner changes these."), "{asked}");

    // It is good again, and with that it is done until the next change.
    w.critic.keep(&memory).await.unwrap();
    w.critic.take(look, Said::Faults(Vec::new())).await.unwrap();
    memory = w.critic.memory().await.unwrap();
    assert!(outdated(&memory, &now).await.is_empty(), "{memory:?}");
}

/// The task that mends it was too much for one, so others took its place.
#[tokio::test]
async fn what_is_mended_in_pieces_is_not_judged_meanwhile() {
    let w = World::new(&[]).await;
    let (store, run) = (&w.kit.ctx.store, w.kit.ctx.run_id);
    let works = [("A1".to_owned(), "People pay.".to_owned())];
    let main = w.kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let whole = w.kit.add_task("Mend all of it").await;
    let row = store.task(&whole).await.unwrap().unwrap();
    let piece = |title: &str| NewTask {
        key: String::new(),
        cluster: row.cluster.clone(),
        title: title.into(),
        kind: row.kind.clone(),
        priority: row.priority.clone(),
        deps: Vec::new(),
        data: row.data.clone(),
    };
    let options = andaime_store::BatchOptions { replaces: Some(whole.clone()), marker: None };
    let pieces =
        store.add_tasks_with(run, vec![piece("One half"), piece("The other")], options).await.unwrap().unwrap();
    let judged = Judged { main: "before".into(), rounds: 1, task: whole, ..Judged::default() };
    let memory = Memory { parts: [("A1 safe".to_owned(), judged)].into(), ..Memory::default() };
    let is_due = async || {
        let due = w.critic.due(&memory, &store.open_tasks(run).await.unwrap(), &works, &main).await;
        due.iter().any(|look| look.of.name() == "A1 safe")
    };
    for id in &pieces {
        assert!(!is_due().await, "{id} is not through");
        store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    assert!(is_due().await);
}

#[tokio::test]
async fn it_asks_only_while_builders_have_nothing_to_do() {
    let mut w = World::new(&["/", "/a", "/b"]).await;
    // Two builders: two pages at once, each with a task of its own.
    let open = w.kit.ctx.store.open_tasks(w.kit.ctx.run_id).await.unwrap();
    assert_eq!(w.critic.room(&open).await, Some(2));
    let id = w.kit.add_task("Pay").await;
    let row = w.kit.ctx.store.task(&id).await.unwrap().unwrap();
    let piece = |state| TaskRow { cluster: "core".into(), state, ..row.clone() };
    let one_waits = [piece(TaskState::Running), piece(TaskState::Gate)];
    assert_eq!(w.critic.room(&one_waits).await, Some(1), "one waits for the gate");
    let gate = a_round(&w.kit.ctx, w.critic.exec.workers().len()).await;
    let full = |n: usize| vec![piece(TaskState::Gate); n];
    assert_eq!(w.critic.room(&full(2 * gate - 1)).await, Some(2));
    assert_eq!(w.critic.room(&full(2 * gate)).await, None, "the gate has enough to do");
    // It takes a group for each worker, or as many changes as it checks at once if that is more.
    let round = async |gate_parallelism: u32, gate_batch_size: u32| {
        let settings = RunSettings { gate_parallelism, gate_batch_size, ..(*w.kit.ctx.settings).clone() };
        a_round(&RunCtx { settings: Arc::new(settings), ..w.kit.ctx.clone() }, 3).await
    };
    assert_eq!((round(8, 6).await, round(20, 6).await), (18, 20));
    assert_eq!(round(4, 1).await, 4, "no groups");
    w.end(&row).await;
    w.critic.go().await.unwrap();
    assert_eq!(w.critic.looks.len(), 2);
    let page = |l: &Arc<Look>| match &l.of {
        Of::Page(p) => (p.path.clone(), p.beside.clone(), p.shared),
        Of::Part(p) => panic!("no outcome works: {p:?}"),
    };
    let mut looks: Vec<_> = w.critic.looks.values().map(page).collect();
    looks.sort();
    assert_eq!(looks.iter().filter(|(_, _, shared)| *shared).count(), 1, "one of them for what all share: {looks:?}");
    assert!(looks.iter().all(|(path, beside, _)| beside.as_ref().is_some_and(|b| b != path)), "{looks:?}");
    w.critic.go().await.unwrap();
    assert_eq!(w.critic.looks.len(), 2, "no more than there is room for");
    assert_eq!(w.critic.memory().await.unwrap().places.len(), 2);

    // The controller stopped in the middle: their checkouts are cleaned, and they are judged anew.
    let mut again = Critic::new(w.kit.ctx.clone(), Arc::clone(&w.shows) as Arc<dyn GateExec>);
    again.clean_up().await.unwrap();
    assert!(again.memory().await.unwrap().places.is_empty());
    let main = w.kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    assert_eq!(again.due(&again.memory().await.unwrap(), &open, &[], &main).await.len(), 3);
}

/// A1 was seen to work.
pub(super) fn worked(main: &str) -> andaime_store::NewProofRun {
    andaime_store::NewProofRun {
        project: "demo".into(),
        outcome: "A1".into(),
        proof: 1,
        recipe: 1,
        commit: main.into(),
        worker: "w-1".into(),
        task: None,
        result: andaime_store::ProofResult::Green,
        green: 1,
        detail: String::new(),
        log: String::new(),
        began: 1,
        ms: 1,
    }
}

/// Looks that only read share one checkout of the same main, one after the other too. It is cleaned once
/// main moved.
#[tokio::test]
async fn looks_that_only_read_share_a_checkout() {
    let mut w = World::new(&["/"]).await;
    let store = w.kit.ctx.store.clone();
    let steps = vec![andaime_store::OutcomeStep { says: "They pay.".into(), ..Default::default() }];
    let data =
        andaime_store::OutcomeData { says: "People pay.".into(), kind: "journey".into(), steps, ..Default::default() };
    store.put_outcome("demo", "A1", 1, data).await.unwrap();
    let main = w.kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    store.add_proof_run(worked(&main)).await.unwrap();
    let over = Judged { over: true, ..Judged::default() };
    let others = ["/", "A1 tests", "A1 quick", "The project facts", "The project words", "The project clear"];
    let parts = others.map(|name| (name.to_owned(), over.clone())).into();
    w.critic.keep(&Memory { parts, ..Memory::default() }).await.unwrap();
    for _ in 0..3 {
        w.kit.script.push(call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
    }
    for _ in 0..3 {
        w.go().await;
    }
    for part in ["A1 safe", "A1 wrong", "A1 easy"] {
        assert!(w.judged(part).await.over, "{part}");
    }
    assert_eq!(w.shows.made.lock().unwrap().len(), 1, "one checkout for three looks");

    w.git.land("src/b.rs", "b = 1\n").await;
    w.go().await;
    assert!(w.critic.places.is_empty() && w.critic.memory().await.unwrap().places.is_empty());
}

/// What works is read with the questions its test does not ask, and a claim that cannot be shown ends
/// without a change.
#[tokio::test]
async fn an_outcome_that_works_is_asked_what_its_test_does_not_ask() {
    let mut w = World::new(&["/"]).await;
    let store = w.kit.ctx.store.clone();
    let data = |says: &str| andaime_store::OutcomeData {
        says: says.into(),
        kind: "journey".into(),
        steps: vec![andaime_store::OutcomeStep { says: "They pay.".into(), ..Default::default() }],
        ..Default::default()
    };
    store.put_outcome("demo", "A1", 1, data("People pay.")).await.unwrap();
    store.put_outcome("demo", "A2", 2, data("People leave.")).await.unwrap();
    let exec = Arc::clone(&w.shows) as Arc<dyn GateExec>;
    let main = w.kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let names = |looks: Vec<Look>| looks.iter().map(|l| l.of.name()).collect::<Vec<_>>();
    assert!(w.critic.works().await.unwrap().is_empty());

    store.add_proof_run(worked(&main)).await.unwrap();
    let works = w.critic.works().await.unwrap();
    let due = names(w.critic.due(&Memory::default(), &[], &works, &main).await);
    assert_eq!(due[..4], ["/", "A1 safe", "A1 wrong", "A1 easy"], "the page stands between them");
    assert!(!is_through(&w.kit.ctx, &exec, &main).await.unwrap(), "the project is not done yet");

    // The page is good; the question who may do it finds something.
    let judged = Judged { over: true, ..Judged::default() };
    let good = due.iter().filter(|n| *n != "A1 safe").map(|n| (n.clone(), judged.clone())).collect();
    w.critic.keep(&Memory { parts: good, ..Memory::default() }).await.unwrap();
    let claim = "src/pay.rs:7 takes the number of the order from the address and never asks whose it is.";
    let verdict = json!({"decision": "send_back", "reasons": [claim]});
    w.kit.script.push(call_answer(&[("v", "verdict", verdict)]));
    w.go().await;
    assert!(w.shows.looks.lock().unwrap().is_empty(), "nothing is opened for it");
    let task = w.tasks().await.remove(0);
    assert_eq!(task.title, "A1: see to it that nobody gets at what is not theirs");
    assert!(task.data.description.contains(claim) && task.data.outcome.is_none(), "{:?}", task.data);
    assert!(task.suggested());

    // Its agent handed it back: nobody is asked about that, and it is looked at once more.
    store.set_task_state(&task.id, TaskState::Paused, None).await.unwrap();
    let paused = store.task(&task.id).await.unwrap().unwrap();
    assert!(!lost(&paused, now_ms()) && lost(&paused, now_ms() + PAUSED_MS));
    w.end(&task).await;
    w.git.land("src/b.rs", "b = 1\n").await;
    w.kit.script.push(call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
    w.go().await;
    assert!(w.judged("A1 safe").await.over);
    let main = w.kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    assert!(is_through(&w.kit.ctx, &exec, &main).await.unwrap());
}
