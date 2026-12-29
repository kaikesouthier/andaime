//! What a page shows, and to whom.

use super::snapshot::MAX_CLUSTER_TASKS;
use super::*;
use crate::auth::Permission;
use crate::run::flow::FlowLimits;
use andaime_store::{AgentState, Level, TaskState};

pub(super) fn spend(balance: Option<f64>, floor: Option<f64>) -> Spend {
    Spend {
        provider: "deepseek".into(),
        day: "2026-12-18".into(),
        dollars: 0.05,
        target: 2.0,
        cap: 5.0,
        balance,
        balance_shared: true,
        balance_floor: floor,
        state: crate::run::SpendState::Normal,
    }
}

#[test]
fn agents_are_tallied_by_state() {
    let mut a = Agents::default();
    a.add("thinking", 2);
    a.add("on_tool", 3);
    a.add("ready", 1);
    a.add("parked", 1);
    a.add("idle", 4);
    a.add("stopped", 2);
    a.add("finished", 9);
    assert_eq!(a, Agents { total: 13, thinking: 2, tools: 3, queued: 1, paused: 1 });
    assert_eq!(a.plus(&a).total, 26);
}

/// The serial gate without batching.
pub(super) fn serial() -> GateSetup {
    GateSetup { parallelism: 1, batch: 1, per_worker: 1, limits: FlowLimits::default() }
}

pub(super) fn healthy_inputs() -> HealthInputs {
    HealthInputs {
        now: 10_000_000,
        gate: GateStats { cap: 2, ..GateStats::default() },
        workers: WorkerCapacity { eligible: 1, slots_free: 4, ..WorkerCapacity::default() },
        ..HealthInputs::default()
    }
}

pub(super) fn issue_ids(health: &RunHealth) -> Vec<(&str, IssueSeverity)> {
    health.issues.iter().map(|i| (i.id.as_str(), i.severity)).collect()
}

/// A run with a bit of everything, next to another project's: tasks in every state, agents at
/// work, held and lost, and gate attempts that ended each way.
pub(super) async fn mixed() -> crate::run::testkit::Kit {
    let kit = crate::run::testkit::Kit::new().await;
    let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
    let mut ids = Vec::new();
    for n in 0..12 {
        ids.push(kit.add_task(&format!("Task {n}")).await);
    }
    for id in ["builder-01", "builder-02", "builder-03"] {
        kit.add_agent(id).await;
    }
    store.set_agent_work("builder-01", Some("w-01"), Some(&ids[1])).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    store.set_agent_hold("builder-02", AgentState::Paused, "looping").await.unwrap();
    for (n, state, owner) in [
        (1, TaskState::Running, Some("builder-01")),
        (2, TaskState::Running, Some("builder-03")),
        (3, TaskState::Merged, None),
        (4, TaskState::Replaced, None),
        (5, TaskState::Paused, None),
        (6, TaskState::Waiting, None),
    ] {
        store.set_task_state(&ids[n], state, Some(owner)).await.unwrap();
    }
    // One attempt sent back, one held, two superseded, one still running; one entry waits.
    for (n, ends) in [(7, "sent_back"), (8, "held"), (9, "superseded"), (10, "running"), (11, "")] {
        let task = &ids[n];
        store.set_task_state(task, TaskState::Gate, None).await.unwrap();
        let entry = store.gate_enter(run, task).await.unwrap();
        let rounds = match ends {
            "" => 0,
            "superseded" => 2,
            _ => 1,
        };
        for no in 0..rounds {
            let (dir, branch) = (format!("d-{task}-{no}"), format!("b-{task}-{no}"));
            let carry = andaime_store::AttemptCarry::default();
            let attempt =
                store.claim_gate_attempt(entry, no, 0, "w-01", &dir, &branch, "fp", "", carry).await.unwrap().unwrap();
            let end = match ends {
                "sent_back" => andaime_store::AttemptEnd::SentBack,
                "held" => andaime_store::AttemptEnd::Held,
                "superseded" => {
                    store.attempt_supersede(attempt.id, "moved", "main moved", 1, 0, 0).await.unwrap().unwrap();
                    continue;
                }
                _ => continue,
            };
            let data = andaime_store::TaskData::default();
            assert!(store.gate_attempt_unmerged(attempt.id, entry, task, end, None, "", "no", &data).await.unwrap());
        }
    }
    let other = store.current_run("blog").await.unwrap().id;
    let task = andaime_store::NewTask {
        key: "k".into(),
        cluster: "core".into(),
        title: "The blog's own".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: andaime_store::TaskData::default(),
    };
    store.add_tasks(other, vec![task]).await.unwrap().unwrap();
    kit
}

/// The Overview's page of `kit`'s run, with one cluster to show.
async fn page(kit: &crate::run::testkit::Kit, spend: Vec<Spend>) -> Overview {
    let config = Config::parse("[project]\nname = \"demo\"\n[[clusters]]\nid = \"core\"\nmaster = \"build\"").unwrap();
    let source = OverviewSource::new(Arc::new(config), kit.ctx.store.clone(), Arc::clone(&kit.ctx.hub), vec![]);
    source.snapshot("owner", spend.clone()).await.unwrap().with_spend(spend)
}

#[tokio::test]
async fn a_cluster_lists_its_first_open_tasks_in_plan_order() {
    let kit = mixed().await;
    let page = page(&kit, Vec::new()).await;
    let open: Vec<String> = kit
        .ctx
        .store
        .tasks(kit.ctx.run_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|t| t.state.is_open())
        .map(|t| t.title)
        .take(MAX_CLUSTER_TASKS)
        .collect();
    assert_eq!(page.clusters[0].tasks, open);
    assert_eq!(open, ["Task 0", "Task 1", "Task 2"]);
}

/// Another project's events are on nobody's page of this one. The machine's own (a worker and
/// its address, an account and its balance, an item of unknown project) are only for who may
/// read them.
#[tokio::test]
async fn a_page_shows_its_project_and_the_machine_only_to_who_may_read_it() {
    let kit = mixed().await;
    let store = &kit.ctx.store;
    let theirs = store.tasks(store.current_run("blog").await.unwrap().id).await.unwrap().remove(0).id;
    let ours = store.open_tasks(kit.ctx.run_id).await.unwrap().remove(0).id;
    for (level, kind, subject, title, detail) in [
        (Level::Warn, "task", theirs.as_str(), "The blog's task is held", ""),
        (Level::Warn, "task", ours.as_str(), "Our task is held", ""),
        (Level::Warn, "worker", "w-01", "Worker w-01 went offline", "vm-1 from 10.0.0.7"),
        (Level::Info, "worker", "w-02", "Worker w-02 connected", "vm-2 from 10.0.0.8"),
        (Level::Warn, "budget", "deepseek", "deepseek is past its target", ""),
        (Level::Warn, "owner", "infrastructure", "A flag of some run", ""),
    ] {
        let (subject, title, detail) = (subject.to_owned(), title.to_owned(), detail.to_owned());
        store.add_event(andaime_store::NewEvent { level, kind, subject, title, detail, link: "" }).await.unwrap();
    }
    let mut full = page(&kit, vec![spend(Some(1.0), Some(5.0))]).await;
    let (page, agent) = ("/pricing".to_owned(), "builder-01".to_owned());
    full.shots = vec![Shot { page, at: 1, agent, task: None, pictures: Vec::new() }];
    let pictures = full.clone().seen_by(|p| p == Permission::AgentRead);
    assert_eq!((pictures.shots.len(), pictures.spend.len()), (1, 0));

    let admin = serde_json::to_string(&full.clone().seen_by(|_| true)).unwrap();
    assert!(!admin.contains("The blog's task"), "another project's: {admin}");
    for machine in ["Our task is held", "10.0.0.7", "10.0.0.8", "is past its target", "A flag of some run"] {
        assert!(admin.contains(machine), "{machine}: {admin}");
    }
    assert_eq!(serde_json::to_string(&full).unwrap(), admin, "nothing of the trimming is sent");

    let member = full.clone().seen_by(|_| false);
    assert!(member.spend.is_empty() && member.shots.is_empty());
    assert_eq!(member.recent.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["Our task is held"]);
    let desk = member.desk.as_ref().unwrap();
    assert_eq!((desk.machine, desk.machine_items.len()), (1, 1), "its own task's event");
    assert_eq!(member.gate.waiting, full.gate.waiting, "the project's own facts stay");
    let member = serde_json::to_string(&member).unwrap();
    for machine in ["The blog's task", "10.0.0.7", "10.0.0.8", "deepseek", "A flag of some run"] {
        assert!(!member.contains(machine), "{machine}: {member}");
    }

    let events_only = full.clone().seen_by(|p| p == Permission::SystemEventsRead);
    assert!(events_only.spend.is_empty() && !serde_json::to_string(&events_only).unwrap().contains("deepseek"));
    let budget_only = full.seen_by(|p| p == Permission::SystemBudgetRead);
    assert_eq!(budget_only.spend.len(), 1);
    assert!(!serde_json::to_string(&budget_only).unwrap().contains("10.0.0.7"));
    assert!(!demo().seen_by(|_| false).attention.is_empty(), "the sample run has nothing to keep back");
}

#[test]
fn phases_are_labelled_and_placed() {
    let p = phases(&["discover".into(), "ship-it".into(), "run".into()], 1);
    let got: Vec<_> = p.iter().map(|p| (p.label.as_str(), p.state)).collect();
    assert_eq!(
        got,
        [("Discover", PhaseState::Done), ("Ship-it", PhaseState::Current), ("Run and improve", PhaseState::Next)]
    );
}
