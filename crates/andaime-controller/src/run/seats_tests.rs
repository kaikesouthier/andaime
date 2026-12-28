use super::*;
use crate::overview::{IDLE_NO_WORK, health_now};
use crate::run::gate::HubExec;
use crate::run::plan::testkit::Kit;
use crate::run::tools::testgit::TestGit;
use andaime_store::{NewTask, OutcomeData, OutcomeState, OwnerLook, TaskData};

const MIN: i64 = 60_000;

fn work() -> Work {
    Work { built: 2, judged: 8, open: 2, ..Work::default() }
}

#[test]
fn the_reason_is_what_is_being_done_and_what_is_left() {
    assert_eq!(work().why(), "2 goals are being built, the critic is judging 8 parts, nothing else is left to do");
    let more = Work { built: 1, gate: 6, unjudged: 40, owner: 1, ..work() };
    assert_eq!(
        more.why(),
        "1 goal is being built, 6 changes are being checked, the critic is judging 8 parts, 40 parts wait for the \
         critic, 1 goal waits for you"
    );
    assert_eq!(
        Work { providers_full: true, ready: 3, ..Work::default() }.why(),
        "the providers are full, 3 tasks are ready to be taken"
    );
    assert_eq!(Work::default().why(), "nothing else is left to do");
}

#[test]
fn something_is_to_do_while_goals_are_open_that_nobody_works_on_or_the_critic_is_not_through() {
    assert!(!work().is_something_to_do(), "all that is left is being done");
    assert!(Work { unjudged: 1, ..work() }.is_something_to_do());
    assert!(Work { untouched: 1, ..work() }.is_something_to_do());
    assert!(!Work { unjudged: 1, open: 0, ..work() }.is_something_to_do(), "no goal is open");
}

#[test]
fn a_fault_begins_after_half_an_hour_and_a_burst_of_work_does_not_end_it() {
    let mut kept = Kept::default();
    let mut at = 1_000 * MIN;
    let mut faults = |looks: i64, idle: bool| {
        let mut faults = Vec::new();
        for _ in 0..looks {
            kept = std::mem::take(&mut kept).then(idle, "x".into(), at);
            faults.push(kept.fault(at).is_some());
            at += MIN;
        }
        faults
    };
    assert_eq!(faults(30, true), [false; 30]);
    assert_eq!(faults(1, false), [false], "they work again before it is one");
    assert_eq!(faults(30, true), [false; 30], "so it counts from the start");
    assert_eq!(faults(2, true), [true; 2]);
    for _ in 0..5 {
        assert_eq!(faults(9, false), [true; 9], "a burst of work");
        assert_eq!(faults(1, true), [true]);
    }
    let end = faults(12, false);
    assert_eq!((end[..10].contains(&false), &end[10..]), (false, &[false, false][..]), "it is over for good");
    assert_eq!(faults(5, true), [false; 5]);
}

#[test]
fn time_without_a_look_counts_for_nothing() {
    let kept = Kept::default().then(true, "x".into(), 1_000 * MIN);
    let later = kept.then(true, "x".into(), 1_060 * MIN);
    assert_eq!(later.fault(1_060 * MIN), None, "the run was paused meanwhile");
}

/// A run with four builders, of which `busy` work, and an outcome.
async fn world(busy: usize) -> (Kit, TestGit) {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    for n in 1..=4 {
        let id = format!("builder-0{n}");
        kit.add_agent(&id).await;
        let state = if n <= busy { AgentState::Thinking } else { AgentState::Idle };
        kit.ctx.store.set_agent_activity(&id, state, "").await.unwrap();
    }
    let words = OutcomeData { says: "It works".into(), kind: "journey".into(), ..OutcomeData::default() };
    kit.ctx.store.put_outcome("demo", "A", 1, words).await.unwrap();
    (kit, git)
}

async fn seen(kit: &Kit, now: i64) -> Seats {
    seen_with(kit, false, now).await
}

async fn seen_with(kit: &Kit, no_worker: bool, now: i64) -> Seats {
    let exec: Arc<dyn GateExec> = Arc::new(HubExec::of_run(&kit.ctx));
    look(&kit.ctx, &exec, no_worker, now).await.unwrap();
    let agents = kit.ctx.store.agents(kit.ctx.run_id).await.unwrap();
    shown(&kit.ctx.store, kit.ctx.run_id, &agents, now).await.unwrap()
}

#[tokio::test]
async fn free_agents_are_named_with_the_reason_and_become_a_fault_of_the_run() {
    let (kit, _git) = world(1).await;
    let mut now = now_ms();
    let seats = seen(&kit, now).await;
    assert_eq!((seats.total, seats.working, seats.free, seats.fault), (4, 1, 3, false));
    assert_eq!(seats.why, "1 goal has nobody on it yet");
    let idle = async |now| {
        let health = health_now(&kit.ctx, now).await.unwrap();
        health.issues.into_iter().find(|i| i.id == IDLE_NO_WORK)
    };
    assert_eq!(idle(now).await, None);
    for _ in 0..31 {
        now += MIN;
        seen(&kit, now).await;
    }
    assert!(seen(&kit, now).await.fault);
    let issue = idle(now).await.unwrap();
    assert!(issue.detail.starts_with("3 of 4 agents") && issue.detail.contains("nobody on it yet"), "{issue:?}");
    kit.ctx.store.finish_run(kit.ctx.run_id, None, "done").await.unwrap();
    assert_eq!(idle(now).await, None, "the project is done");
}

#[tokio::test]
async fn no_fault_comes_of_agents_that_are_free_because_all_is_being_done() {
    let (kit, _git) = world(1).await;
    let piece = NewTask {
        key: "k".into(),
        cluster: "core".into(),
        title: "Connect the page".into(),
        kind: "build".into(),
        priority: "path".into(),
        deps: Vec::new(),
        data: TaskData { outcome: Some("A".into()), created_by: "outcomes".into(), ..TaskData::default() },
    };
    kit.ctx.store.add_tasks(kit.ctx.run_id, vec![piece]).await.unwrap().unwrap();
    kit.ctx.store.put_outcome("demo", "B", 2, needs_a()).await.unwrap();
    let mut now = now_ms();
    for _ in 0..40 {
        now += MIN;
        assert!(!seen(&kit, now).await.fault);
    }
    let task = kit.ctx.store.open_tasks(kit.ctx.run_id).await.unwrap().remove(0).id;
    kit.ctx.store.set_task_state(&task, TaskState::Running, None).await.unwrap();
    assert_eq!(seen(&kit, now).await.why, "1 goal is being built, 1 goal waits for the tests of goals it needs");
}

#[tokio::test]
async fn without_a_worker_that_is_the_reason_and_not_that_nothing_is_left() {
    let (kit, _git) = world(0).await;
    kit.ctx.store.set_outcome_state("demo", "A", OutcomeState::Waits, "It needs a key").await.unwrap();
    let mut now = now_ms();
    assert_eq!(seen_with(&kit, true, now).await.why, "no worker is connected that takes work, 1 goal waits for you");
    for _ in 0..40 {
        now += MIN;
        seen_with(&kit, true, now).await;
    }
    assert!(seen_with(&kit, true, now).await.fault, "it is said where faults are said");
}

fn needs_a() -> OutcomeData {
    OutcomeData { says: "B".into(), kind: "journey".into(), needs: vec!["A".into()], ..OutcomeData::default() }
}

#[tokio::test]
async fn what_waits_for_the_owner_is_named_once_they_can_do_something() {
    let (kit, _git) = world(4).await;
    let store = &kit.ctx.store;
    store.set_outcome_state("demo", "A", OutcomeState::Waits, "It needs a key").await.unwrap();
    let look = OutcomeData { says: "It looks good".into(), kind: "approval".into(), ..OutcomeData::default() };
    store.put_outcome("demo", "L", 2, look).await.unwrap();
    let work = async || Work::of(&prove::list(&kit.ctx).await.unwrap(), &[]);
    assert_eq!(work().await.why(), "1 goal waits for you, nothing else is left to do");
    assert_eq!((work().await.open, work().await.untouched), (1, 0), "the look is still to come");
    let asked = OwnerLook { asked: 1, ..OwnerLook::default() };
    store.set_owner_look("demo", "L", asked).await.unwrap();
    assert_eq!(work().await.why(), "2 goals wait for you, nothing else is left to do");
    assert_eq!(work().await.open, 0);
    assert_eq!(seen(&kit, now_ms()).await.why, "", "nobody is free");
}

#[tokio::test]
async fn who_came_on_top_of_the_team_is_no_seat_to_fill() {
    let (kit, _git) = world(4).await;
    let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
    let mut added = Vec::new();
    for _ in 0..12 {
        added.push(store.create_extra_agent(run, "study", "researcher", "researcher", 99).await.unwrap().unwrap());
        store.create_owner_agent(run, "study", "researcher", "researcher").await.unwrap();
    }
    let task = |cluster: &str| NewTask {
        key: cluster.into(),
        cluster: cluster.into(),
        title: format!("Work for {cluster}"),
        kind: "build".into(),
        ..NewTask::default()
    };
    store.add_tasks(run, vec![task("core")]).await.unwrap().unwrap();
    // Nobody of the team is free, and those beside it cannot take what waits for a builder.
    let issues = async |now| {
        let health = health_now(&kit.ctx, now).await.unwrap();
        health.issues.into_iter().map(|i| i.id).filter(|i| i.starts_with("idle")).collect::<Vec<_>>()
    };
    let mut now = now_ms();
    for _ in 0..40 {
        now += MIN;
        let seats = seen(&kit, now).await;
        assert_eq!((seats.total, seats.free, seats.fault), (4, 0, false));
    }
    assert_eq!(issues(now).await, Vec::<String>::new());

    // At work they count, and work of their own that they pass over is a fault.
    store.set_agent_activity(&added[0], AgentState::Thinking, "").await.unwrap();
    assert_eq!(seen(&kit, now).await.working, 5);
    store.add_tasks(run, vec![task("study")]).await.unwrap().unwrap();
    assert_eq!(issues(now).await, ["idle_runnable"]);
}

#[tokio::test]
async fn nobody_is_missed_while_the_building_waits_for_the_plan() {
    let waits =
        Work { planning: Some("planning: 14 of 20 documents".into()), untouched: 3, open: 3, ..Work::default() };
    assert!(!waits.is_something_to_do());
    assert_eq!(waits.why(), "planning: 14 of 20 documents");
    let later = Work { wave: 2, built: 1, ..Work::default() };
    assert_eq!(later.why(), "2 documents are being written, 1 goal is being built, nothing else is left to do");
}

#[test]
fn goals_nobody_works_on_say_what_they_wait_for() {
    let row = |id: &str, needs: &[&str]| OutcomeRow {
        project: "p".into(),
        id: id.into(),
        rank: 1,
        state: OutcomeState::Active,
        why: String::new(),
        data: OutcomeData {
            kind: "journey".into(),
            needs: needs.iter().map(|n| (*n).to_owned()).collect(),
            steps: vec![andaime_store::OutcomeStep::default()],
            ..OutcomeData::default()
        },
        best: 0,
        approach: 1,
        mark_at: 0,
        updated_at: 0,
    };
    let all = [(row("A", &[]), None), (row("B", &[]), None), (row("C", &["A"]), None)];
    let task = |kind: &str| TaskRow {
        id: "T-1".into(),
        run_id: 1,
        seq: 1,
        cluster: "x".into(),
        title: String::new(),
        kind: kind.into(),
        priority: "path".into(),
        state: TaskState::Running,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData {
            outcome: Some("A".into()),
            created_by: andaime_store::FOR_OUTCOMES.into(),
            ..TaskData::default()
        },
    };
    let why = |kind: &str, tested: &[&str], starts: bool, slices: Slices| {
        let tasks = [task(kind)];
        let mut work = Work::of(&all, &tasks);
        work.waits = Waits::of((&all, &tasks), &tested.iter().copied().collect(), starts, &slices);
        work.slices = slices;
        (work.why(), work.is_something_to_do())
    };
    let every = ["A", "B", "C"];
    let (said, fault) = why("research", &[], false, Slices::default());
    assert_eq!(said, "1 test is being written, 2 tests wait for the first one, which says how the product starts");
    assert!(fault, "without a plan that is still a loss");
    assert_eq!(
        why("build", &every, true, Slices::default()).0,
        "1 goal is being built, 1 goal waits until the first one works, 1 goal waits for another one it needs"
    );
    let slices = Slices { planned: true, ground: Ground::Slice, pieces: 5, open: 3 };
    let (said, fault) = why("research", &every, true, slices);
    assert_eq!(
        said,
        "3 of 5 pieces of the first slice are being built, 1 test is being written, 2 goals wait for the first slice"
    );
    assert!(!fault);
    let there = Slices { planned: true, ground: Ground::There, pieces: 5, open: 0 };
    assert_eq!(
        why("build", &every, true, there).0,
        "1 goal is being built, 1 goal waits for another one it needs, 1 goal has nobody on it yet"
    );
}
