//! Many at once: how many agents work in a project of twenty goals with a plan and without one, and how the
//! tests they write side by side come to agree.

use super::*;
use crate::run::flow::{FlowLimits, gate_bound};
use crate::run::host::WorkerLink;
use crate::run::prove::loop_tests::{Loop, draft_of_b};
use crate::run::prove::{proof, recipe, write};
use crate::run::testkit::call_answer;
use andaime_agent::Role;
use andaime_store::{NewProofRun, OutcomeState, ProofResult};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const BRIEF: &str = "# Shop\n\nA shop on the web.\n";
/// Twenty goals with what each needs: a third stands on the first, some on those, a few on nothing.
const GOALS: [(&str, &[&str]); 20] = [
    ("G1", &[]),
    ("G2", &["G1"]),
    ("G3", &["G1"]),
    ("G4", &["G1"]),
    ("G5", &["G1"]),
    ("G6", &["G1"]),
    ("G7", &["G1"]),
    ("G8", &["G2"]),
    ("G9", &["G2"]),
    ("G10", &["G3"]),
    ("G11", &["G4"]),
    ("G12", &["G5"]),
    ("G13", &["G8"]),
    ("G14", &["G10"]),
    ("G15", &["G13"]),
    ("G16", &[]),
    ("G17", &[]),
    ("G18", &["G16"]),
    ("G19", &["G17"]),
    ("G20", &["G18"]),
];
const STEPS: u32 = 3;
/// One turn is five minutes. A test takes an agent half an hour, a piece of work the same, a piece of the
/// first slice forty minutes, and the merge gate ten.
const TEST: usize = 6;
const PIECE: usize = 6;
const SLICE: usize = 8;
const GATE: usize = 2;
const HOUR: usize = 12;

fn plan(parts: usize) -> String {
    let parts: String =
        (1..=parts).map(|n| format!("### part {n}: `p{n}/`\n\nFirst slice: its first page\n\n")).collect();
    format!(
        "# The plan\n\n## Decisions\n\n- One shop.\n\n## How it starts\n\n```json\n{}\n```\n\n## Parts\n\n{parts}## \
         Order\n\n1. All.\n\n## For the owner\n\nNone.\n",
        json!({"build": "sh ./build.sh", "start": [{"name": "app", "start": "sh ./start.sh", "ready": "true"}]})
    )
}

/// A project with so many agents that build and so many that look things up, and a plan of `parts` parts or
/// none.
async fn project(parts: Option<usize>, (build, research): (u32, u32)) -> Loop {
    let mut l = Loop::of_brief(Brief { text: brief::check(BRIEF).unwrap(), ..Brief::default() }).await;
    l.kit.script.otherwise(|| call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
    let mut settings = (*l.kit.ctx.settings).clone();
    settings.clusters.iter_mut().for_each(|c| c.agents = if c.role == Role::Builder { build } else { research });
    settings.gate_parallelism = 4;
    if let Some(parts) = parts {
        settings.flow.wave_tasks = WAVE_TASKS;
        let wave = Wave { there: true, version: 1, ..Wave::default() };
        save(&l.kit.ctx.store, "demo", &wave).await.unwrap();
        l.git.land(PLAN, &plan(parts)).await;
    }
    l.kit.ctx.settings = Arc::new(settings);
    l.restart();
    l
}

/// Lets the project work for `turns` turns. Returns how many agents were at work in each, and when all goals
/// worked. The models have turns for `most` agents at full speed: more of them share these, and each is slower.
async fn work(l: &mut Loop, turns: usize, most: usize) -> (Vec<usize>, Option<usize>) {
    let (store, run) = (l.kit.ctx.store.clone(), l.kit.ctx.run_id);
    for (rank, (id, needs)) in (1..).zip(GOALS) {
        l.untested(id, rank, needs).await;
    }
    *l.bench.unbuilt.lock().unwrap() = true;
    // How far each task is, in turns at full speed, and since when it is in the gate.
    let (mut far, mut in_gate) = (HashMap::<String, f64>::new(), HashMap::<String, usize>::new());
    let mut built: HashMap<&str, u32> = HashMap::new();
    let mut proven: HashMap<String, u32> = HashMap::new();
    let works = |built: &HashMap<&str, u32>, id: &str| {
        // Nothing of a goal is seen before what it needs works.
        let mut way = vec![id.to_owned()];
        while let Some(id) = way.pop() {
            if built.get(id.as_str()).is_none_or(|steps| *steps < STEPS) {
                return false;
            }
            let goal = GOALS.iter().find(|(goal, _)| *goal == id).unwrap();
            way.extend(goal.1.iter().map(|need| (*need).to_owned()));
        }
        true
    };
    let (mut at_work, mut all_work) = (Vec::new(), None);
    for turn in 0..turns {
        let open = store.open_tasks(run).await.unwrap();
        let working = open.iter().filter(|t| t.state == TaskState::Running).count();
        let speed = (most as f64 / working.max(1) as f64).min(1.0);
        for task in open {
            let Some(far) = far.get_mut(&task.id) else { continue };
            if task.state == TaskState::Running {
                *far += speed;
            }
            let takes = match (task.writes_test(), task.builds_slice()) {
                (Some(_), _) => TEST,
                (None, true) => SLICE,
                (None, false) => PIECE,
            };
            let ready = task.state == TaskState::Running && *far > takes as f64 - 0.001;
            if let Some(goal) = task.writes_test().filter(|_| ready) {
                if recipe(&l.kit.ctx).await.unwrap().is_none() {
                    let first = paper::read_start(&plan(1)).unwrap().unwrap();
                    store.put_proof("demo", None, serde_json::to_value(first).unwrap(), "a test").await.unwrap();
                }
                l.new_test(goal, 30).await;
                store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
            } else if ready {
                // Its builder saw that it gets one step further, or it would not be in the gate.
                if let Some(goal) = task.data.outcome.as_deref().filter(|_| !task.data.in_advance) {
                    let steps = proven.entry(goal.to_owned()).or_default();
                    *steps = built.get(goal).copied().unwrap_or(0).max(*steps) + 1;
                    let result = if *steps >= STEPS { ProofResult::Green } else { ProofResult::Wrong };
                    let last = store.last_proof_runs("demo").await.unwrap().remove(goal).unwrap().run;
                    let run = NewProofRun { task: Some(task.id.clone()), green: *steps, result, ..last };
                    store.add_proof_run(run).await.unwrap();
                }
                store.set_task_state(&task.id, TaskState::Gate, None).await.unwrap();
                in_gate.insert(task.id.clone(), turn);
            } else if in_gate.get(&task.id).is_some_and(|since| turn == since + GATE) {
                l.merge(&task.id).await;
                *l.bench.unbuilt.lock().unwrap() = false;
                if let Some(goal) = &task.data.outcome {
                    let goal = GOALS.iter().find(|(id, _)| id == goal).unwrap().0;
                    *built.entry(goal).or_default() += 1;
                }
            }
        }
        let green = GOALS.map(|(id, needs)| {
            let seen = needs.iter().all(|need| works(&built, need));
            (id, if seen { built.get(id).copied().unwrap_or(0).min(STEPS) } else { 0 })
        });
        *l.bench.of.lock().unwrap() = green.to_vec();
        if all_work.is_none() && GOALS.iter().all(|(id, _)| works(&built, id)) {
            all_work = Some(turn);
        }
        l.look().await;
        let mut open = store.open_tasks(run).await.unwrap();
        open.retain(|t| t.data.outcome.is_some() || t.builds_slice());
        open.sort_by_key(|t| (t.priority != "path", t.seq));
        let is = |t: &&TaskRow, states: &[TaskState]| states.contains(&t.state);
        let limit = FlowLimits::for_settings(&l.kit.ctx.settings).wip_limit() as usize;
        let mut wip = open.iter().filter(|t| gate_bound(t) && is(t, &[TaskState::Running, TaskState::Gate])).count();
        let mut working = open.iter().filter(|t| is(t, &[TaskState::Running])).count();
        for cluster in &l.kit.ctx.settings.clusters {
            let mine = |t: &&TaskRow| t.cluster == cluster.id;
            let busy = open.iter().filter(mine).filter(|t| is(t, &[TaskState::Running])).count();
            let mut free = cluster.agents as usize - busy;
            for task in open.iter().filter(mine).filter(|t| is(t, &[TaskState::Ready])) {
                if free == 0 || gate_bound(task) && wip >= limit {
                    continue;
                }
                store.set_task_state(&task.id, TaskState::Running, None).await.unwrap();
                far.insert(task.id.clone(), 0.0);
                (free, working, wip) = (free - 1, working + 1, wip + usize::from(gate_bound(task)));
            }
        }
        at_work.push(working);
        if all_work.is_some() {
            break;
        }
    }
    (at_work, all_work)
}

/// The same project without a plan and with one of eight parts, for so many hours at most.
async fn both(staff: (u32, u32), hours: usize) -> [(Vec<usize>, Option<usize>); 2] {
    let mut without = project(None, staff).await;
    let mut with = project(Some(8), staff).await;
    [work(&mut without, hours * HOUR, usize::MAX).await, work(&mut with, hours * HOUR, usize::MAX).await]
}

/// How many were at work on average in the first `hours`.
fn mean(at_work: &[usize], hours: usize) -> f64 {
    let turns = &at_work[..at_work.len().min(hours * HOUR)];
    turns.iter().sum::<usize>() as f64 / turns.len() as f64
}

/// Seen live: four projects had up to 56 agents at work while they were planned, and one when the plan was
/// there. Measured here, of 24 agents: 4.0 in the first hour without a plan and 13.3 with one, 5.8 and 12.4 in
/// the first three hours. Only six of them write tests at a time, so 14 are the most that have work.
#[tokio::test]
async fn a_plan_keeps_the_team_at_work_where_one_agent_worked_before() {
    let [(old, _), (new, _)] = both((12, 12), 3).await;
    assert_eq!((old[0], new[0]), (1, 14), "the first turn: eight pieces and six tests");
    assert!(mean(&new, 1) > 2.0 * mean(&old, 1), "{old:?}\n{new:?}");
    assert!(mean(&new, 3) > 1.4 * mean(&old, 3), "{old:?}\n{new:?}");
}

/// Prints how it goes on until all goals work. It takes minutes and checks nothing.
#[tokio::test]
#[ignore = "a measurement"]
async fn how_long_it_takes_until_all_goals_work() {
    for staff in [(12, 12), (18, 6)] {
        for (what, (at_work, done)) in ["without a plan", "with one"].into_iter().zip(both(staff, 12).await) {
            let done = done.unwrap_or(at_work.len());
            println!(
                "{staff:?} {what}: {:.1} at work in the first hour, {:.1} in three, {:.1} until all works after {:.1} \
                 hours: {:?}",
                mean(&at_work, 1),
                mean(&at_work, 3),
                at_work[..done].iter().sum::<usize>() as f64 / done as f64,
                done as f64 / HOUR as f64,
                &at_work[..done]
            );
        }
    }
}

/// Prints what a project gets done whose agents share the turns of fourteen, as four did live. Of 20 that build
/// and 108 that look things up: all works after 7.6 hours with 8 tests at once, 7.8 with 16, 7.9 with all.
#[tokio::test]
#[ignore = "a measurement"]
async fn how_long_it_takes_where_the_models_have_turns_for_few() {
    for (staff, most) in [((20, 108), 14), ((20, 108), 30), ((12, 12), 14), ((40, 24), 14)] {
        let mut l = project(Some(8), staff).await;
        let (at_work, done) = work(&mut l, 16 * HOUR, most).await;
        let done = done.unwrap_or(at_work.len());
        println!(
            "{staff:?} on turns for {most}: all works after {:.1} hours: {:?}",
            done as f64 / HOUR as f64,
            &at_work[..done]
        );
    }
}

impl Loop {
    /// The task that writes the test of `outcome`, given to an agent with what lies in its folder.
    async fn begins(&self, outcome: &str) -> Caller {
        let (id, caller) = self.writer(outcome).await;
        let task = self.kit.ctx.store.task(&id).await.unwrap().unwrap();
        write::lay(&self.kit.ctx, &task).await.unwrap();
        caller
    }

    /// The writer has a test for `outcome` whose stand-in is `stand_in` at `address`; empty: it has none.
    fn drafts(&self, caller: &Caller, outcome: &str, stand_in: (&str, &str)) {
        self.drafts_and(caller, outcome, stand_in, &[]);
    }

    /// The same, and `more` files.
    fn drafts_and(&self, caller: &Caller, outcome: &str, (stand_in, address): (&str, &str), more: &[(&str, &str)]) {
        let files: Vec<(String, String)> = draft_of_b()
            .into_iter()
            .filter(|(name, _)| !stand_in.is_empty() || !(name.contains("recipe") || name.contains("stand-ins")))
            .map(|(name, text)| {
                let name = name.replace("/B/", &format!("/{outcome}/")).replace("b.py", &format!("{outcome}.py"));
                let mut text = text.replace("b.py", &format!("{outcome}.py"));
                if !stand_in.is_empty() {
                    let setting = format!("{}_URL", stand_in.to_uppercase());
                    text = text.replace("PAY_URL", &setting).replace("\"pay\"", &format!("\"{stand_in}\""));
                    text = text.replace("pay.py", &format!("{stand_in}.py")).replace("8910", address);
                }
                (name.replace("pay.py", &format!("{stand_in}.py")), text)
            })
            .collect();
        let files = files.iter().map(|(name, text)| (name.as_str(), text.as_str()));
        let files: Vec<(&str, &str)> = files.chain(more.iter().copied()).collect();
        let main = self.git.rev("main").unwrap();
        let branch = format!("task/{}", caller.task.as_deref().unwrap());
        *self.bench.head.lock().unwrap() = self.git.commit_all_on(&main, &branch, &files);
    }
}

/// Seen live: three writers in a row mended a stand-in in `given/`, where it lies to be read. None of it counted,
/// nobody told them, and the outcome was given up.
#[tokio::test]
async fn a_stand_in_that_is_mended_where_it_lies_to_be_read_is_mended() {
    let mut l = project(Some(2), (12, 12)).await;
    for (rank, id, needs) in [(1, "A", &[][..]), (2, "B", &["A"]), (3, "C", &["A"])] {
        l.untested(id, rank, needs).await;
    }
    *l.bench.unbuilt.lock().unwrap() = true;
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    l.look().await;
    let b = l.begins("B").await;
    l.drafts(&b, "B", ("pay", "8910"));
    let r = l.finish(&b, "b1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);

    let c = l.begins("C").await;
    let mended = [
        ("outcome-test/C/given/stand-ins/pay.py", "print('it answers now')\n"),
        ("outcome-test/C/given/laid.json", "{\"pay.py\": \"as it was\"}"),
    ];
    l.drafts_and(&c, "C", ("", ""), &mended);
    let tool = write::TryTestTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let r = crate::run::ControllerTool::call(&tool, &l.kit.ctx, &c, "c1", &json!({"only": "good"})).await;
    assert!(r.content.contains("Your copy is `stand-ins/pay.py` now"), "{}", r.content);
    assert!(l.bench.calls().iter().any(|c| c.contains("c1.own.lay")), "and it lies there");
    let r = l.finish(&c, "c2", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let (_, now) = recipe(&l.kit.ctx).await.unwrap().unwrap();
    assert_eq!(now.files["pay.py"], mended[0].1);
}

#[tokio::test]
async fn tests_that_are_written_at_the_same_time_come_to_agree() {
    let mut l = project(Some(2), (12, 12)).await;
    for (rank, id, needs) in [(1, "A", &[][..]), (2, "B", &["A"]), (3, "C", &["A"]), (4, "D", &["A"])] {
        l.untested(id, rank, needs).await;
    }
    *l.bench.unbuilt.lock().unwrap() = true;
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    l.look().await;
    let (a, b) = (l.begins("A").await, l.begins("B").await);
    let (c, d) = (l.begins("C").await, l.begins("D").await);
    let tool = write::TryTestTool::new(Arc::clone(&l.bench) as Arc<dyn WorkerLink>);
    let exams = |l: &Loop| l.bench.calls().iter().filter(|c| c.contains(".exam.")).count();

    // D is through with its exam when B is kept, with a stand-in of its own.
    l.drafts(&d, "D", ("mail", "8911"));
    let r = crate::run::ControllerTool::call(&tool, &l.kit.ctx, &d, "d1", &json!({})).await;
    assert!(!r.is_error && r.content.contains("All of it is right"), "{}", r.content);
    let whole = exams(&l);
    l.drafts(&b, "B", ("pay", "8910"));
    let r = l.finish(&b, "b1", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);

    // C has another stand-in of that name, and other names: it hears of both, by name, before it is read.
    l.drafts(&c, "C", ("pay", "9999"));
    l.kit.script.requests();
    let r = l.finish(&c, "c1", json!({})).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    for part in ["`given/B/` is the test of B", "take over its names", "something else about the setting `PAY_URL`"] {
        assert!(r.content.contains(part), "{part}\n---\n{}", r.content);
    }
    l.drafts(&c, "C", ("", ""));
    let r = l.finish(&c, "c2", json!({})).await;
    assert!(r.end && !r.is_error, "what it uses is in the recipe now: {}", r.content);

    // Who writes the test of A itself hears of one that does A's part already.
    l.drafts(&a, "A", ("", ""));
    let r = crate::run::ControllerTool::call(&tool, &l.kit.ctx, &a, "a1", &json!({"only": "good"})).await;
    assert!(r.content.contains("### New since you began") && r.content.contains("`given/B/`"), "{}", r.content);

    // D is told once too. Then only the honest product is tried again, with both stand-ins.
    l.drafts(&d, "D", ("mail", "8911"));
    let r = l.finish(&d, "d2", json!({})).await;
    assert!(r.is_error && r.content.contains("`given/B/` is the test of B"), "{}", r.content);
    exams(&l);
    let r = l.finish(&d, "d3", json!({})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    let again = exams(&l);
    assert!(again > 0 && again < whole, "{again} of {whole}");
    let (_, now) = recipe(&l.kit.ctx).await.unwrap().unwrap();
    let names: Vec<&str> = now.stand_ins.iter().map(|s| s.name.as_str()).collect();
    assert_eq!((names.as_slice(), now.start.len(), now.build.as_str()), (&["pay", "mail"][..], 1, "sh ./build.sh"));
    assert_eq!(now.env["PAY_URL"], "http://127.0.0.1:8910");
}

#[tokio::test]
async fn a_test_that_starts_the_product_in_another_way_is_not_kept() {
    let mut l = project(Some(2), (12, 12)).await;
    l.untested("B", 1, &[]).await;
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    l.look().await;
    let b = l.begins("B").await;
    let other = json!({"start": [{"name": "app", "start": "node .", "ready": "true"}], "build": "npm ci"}).to_string();
    let files = draft_of_b();
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (*name, if name.ends_with("recipe.json") { other.as_str() } else { text.as_str() }))
        .collect();
    let branch = format!("task/{}", b.task.as_deref().unwrap());
    *l.bench.head.lock().unwrap() = l.git.commit_all_on(&l.git.rev("main").unwrap(), &branch, &files);
    let r = l.finish(&b, "b1", json!({})).await;
    assert!(r.is_error && r.content.contains("changes the program `app`"), "{}", r.content);
    assert!(r.content.contains("changes the build"), "{}", r.content);
    assert!(proof(&l.kit.ctx, "B").await.unwrap().is_none());
    assert_eq!(recipe(&l.kit.ctx).await.unwrap().unwrap().0, 1);
}

/// Seen live: an exam of ninety minutes began anew with each restart, for main had moved, and never came to its end.
/// Then it did so because another test had added to the recipe.
#[tokio::test]
async fn an_exam_goes_on_after_a_restart_where_it_was() {
    let mut l = project(Some(2), (12, 12)).await;
    l.untested("B", 1, &[]).await;
    *l.bench.notices.lock().unwrap() = vec![("no-page", 0), ("lost", 1), ("twice", 2)];
    l.look().await;
    let b = l.begins("B").await;
    l.drafts(&b, "B", ("pay", "8910"));
    l.bench.checked_out.lock().unwrap().clear();
    let main = l.git.rev("main").unwrap();

    *l.bench.stuck.lock().unwrap() = ".B.3";
    let bench = Arc::clone(&l.bench);
    let begun = async {
        while !bench.calls().iter().any(|id| id.contains(".B.3")) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::select! {
        r = l.finish(&b, "b1", json!({})) => panic!("it was over: {}", r.content),
        () = begun => {}
    }
    l.git.land("else.txt", "Main moved.").await;
    assert_ne!(l.git.rev("main").unwrap(), main);
    let store = &l.kit.ctx.store;
    let (began, mut changed) = store.proof("demo", None).await.unwrap().unwrap();
    changed["env"]["ELSE"] = json!("1");
    store.put_proof("demo", None, changed, "another writer").await.unwrap();
    l.bench.calls();
    *l.bench.stuck.lock().unwrap() = "";
    let r = l.finish(&b, "b1", json!({})).await;
    assert!(!r.is_error, "{}", r.content);
    let at = l.bench.checked_out.lock().unwrap().clone();
    assert_eq!(at.iter().take(2).collect::<Vec<_>>(), [&main, &main], "the same calls: {at:?}");
    // All of it with the recipe it began with, and then the honest product with the one that holds.
    let ran = l.bench.calls();
    let exams = |of: &str| ran.iter().filter(|id| id.starts_with(of) && id.contains(".B.")).count();
    assert!(exams("b1.exam.") > exams("b1.2.exam.") && exams("b1.2.exam.") > 0, "{ran:?}");
    let (version, now) = recipe(&l.kit.ctx).await.unwrap().unwrap();
    assert_eq!((version, now.env["ELSE"].as_str(), now.stand_ins.len()), (began + 2, "1", 1), "both are in it");
}

#[tokio::test]
async fn work_for_a_goal_that_is_taken_off_the_list_ends_at_once() {
    let mut l = Loop::new(&["A"]).await;
    let (store, run) = (l.kit.ctx.store.clone(), l.kit.ctx.run_id);
    l.untested("B", 2, &[]).await;
    let piece = l.look().await.remove(0).task;
    let (test, _) = l.writer("B").await;
    for id in ["A", "B"] {
        store.set_outcome_state("demo", id, OutcomeState::Retired, "the brief does not ask for it").await.unwrap();
    }
    l.look().await;
    for id in [&piece.id, &test] {
        assert_eq!(store.task(id).await.unwrap().unwrap().state, TaskState::Replaced);
    }
    let told = store.recent_events(20).await.unwrap();
    assert!(!told.iter().any(|e| e.title.contains("brought no test")), "it is nobody's failure: {told:?}");
    assert!(store.open_tasks(run).await.unwrap().is_empty());

    // It is wanted again: nothing speaks against it.
    store.set_outcome_state("demo", "B", OutcomeState::Active, "").await.unwrap();
    l.look().await;
    assert_eq!(l.writers().await.len(), 1);
}
