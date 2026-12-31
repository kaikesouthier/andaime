//! What a page shows, and to whom.

use super::snapshot;
use super::snapshot::MAX_CLUSTER_TASKS;
use super::*;
use crate::auth::{Permission, global_role_grants, project_role_grants};
use crate::run::desk::rules::Triage;
use crate::run::flow::FlowLimits;
use andaime_store::{AgentState, GlobalRole, Level, ProjectRole, TaskState};
use std::collections::HashMap;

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

    let viewer = full
        .clone()
        .seen_by(|p| global_role_grants(GlobalRole::Member, p) || project_role_grants(ProjectRole::Viewer, p));
    assert_eq!(
        (viewer.shots.len(), viewer.spend.len()),
        (1, 0),
        "a project Viewer reads its agents' pictures, not the accounts' spend"
    );
    assert_eq!(viewer.recent.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["Our task is held"]);
    let viewer = serde_json::to_string(&viewer).unwrap();
    for machine in ["The blog's task", "10.0.0.7", "10.0.0.8", "deepseek", "A flag of some run"] {
        assert!(!viewer.contains(machine), "{machine}: {viewer}");
    }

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

/// A finished run no longer offers its cards, except the owner's look at an outcome, which still
/// works after the run.
#[tokio::test]
async fn a_finished_runs_cards_leave_the_desk_but_a_look_stays() {
    use andaime_store::{CardKind, CardState, Matter, NewCard};
    let kit = crate::run::testkit::Kit::new().await;
    let store = &kit.ctx.store;
    let run = kit.ctx.run_id;
    let card = |title: &str, options: serde_json::Value| NewCard {
        run_id: run,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "desk".into(),
        title: title.into(),
        line: String::new(),
        options,
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
    };
    let answer = serde_json::json!([
        {"key": "a", "label": "Yes", "consequence": "ok", "recommended": true, "action": {"kind": "answer"}}
    ]);
    let look = serde_json::json!([
        {"key": "a", "label": "Looks good", "consequence": "done", "recommended": true,
         "action": {"kind": "look", "id": "L1", "good": true}},
        {"key": "b", "label": "Change it", "consequence": "work", "recommended": false,
         "action": {"kind": "look", "id": "L1", "good": false}}
    ]);
    let ordinary = store.add_card(card("Go past M0?", answer)).await.unwrap();
    let looked = store.add_card(card("Have a look", look)).await.unwrap();
    let shown = page(&kit, Vec::new()).await;
    let ids: Vec<i64> = shown.desk.as_ref().unwrap().decisions.iter().map(|c| c.id).collect();
    assert_eq!(ids, [ordinary, looked], "an active run shows its cards");

    store.finish_run(run, None, "done").await.unwrap();
    let done = page(&kit, Vec::new()).await;
    let ids: Vec<i64> = done.desk.as_ref().unwrap().decisions.iter().map(|c| c.id).collect();
    assert_eq!(ids, [looked], "a done run keeps only the owner's look");

    assert_eq!(crate::run::desk::close_stale_cards(store).await.unwrap(), 1);
    let row = store.card(ordinary).await.unwrap().unwrap();
    assert_eq!((row.state, row.closed_why.as_str()), (CardState::Closed, "the run is done"));
    assert!(store.recent_cards(run, 10).await.unwrap().iter().any(|c| c.id == ordinary), "history kept");
    let done = page(&kit, Vec::new()).await;
    let ids: Vec<i64> = done.desk.as_ref().unwrap().decisions.iter().map(|c| c.id).collect();
    assert_eq!(ids, [looked]);
}

/// A project's own lists keep its health issues and leave out the machine's workers and accounts.
#[tokio::test]
async fn machine_wide_health_issues_are_left_out_of_a_project_members_own_lists() {
    let kit = mixed().await;
    let mut full = page(&kit, Vec::new()).await;
    let inputs = HealthInputs {
        gate: GateStats {
            queued: 2,
            active_attempts: 0,
            cap: 2,
            oldest_wait_ms: 6 * MINUTE_MS,
            ..GateStats::default()
        },
        workers: WorkerCapacity {
            eligible: 2,
            slots_free: 8,
            short_of_disk: vec!["big-worker: 2 GB free".into()],
            ..WorkerCapacity::default()
        },
        agents: AgentStats { stale_working: 1, ..AgentStats::default() },
        provider: ProviderPressure {
            quota_limited_window: 1,
            limited_accounts: vec!["acct-main".into()],
            ..ProviderPressure::default()
        },
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    let ids: Vec<&str> = health.issues.iter().map(|i| i.id.as_str()).collect();
    for id in ["worker_disk_low", "provider_rate_limited", "gate_starved", "agent_stale"] {
        assert!(ids.contains(&id), "{id} not in {ids:?}");
    }

    let all: Vec<&HealthIssue> = health.issues.iter().collect();
    let own: Vec<&HealthIssue> = snapshot::own_health_issues(&health).collect();
    let (attention, _) = snapshot::lists(Triage::default(), &[], &health, &all, &HashMap::new(), 0);
    let (own_attention, own_desk) = snapshot::lists(Triage::default(), &[], &health, &own, &HashMap::new(), 0);
    full.attention = attention;
    full.limit = snapshot::limit(&[], &health);
    full.controller.healthy = health.healthy();
    let own_view = full.own.as_mut().unwrap();
    own_view.attention = own_attention;
    own_view.desk = own_desk;
    own_view.limit = snapshot::own_limit(&health);
    own_view.healthy = snapshot::own_healthy(&health);

    let admin = full.clone().seen_by(|_| true);
    assert!(!admin.controller.healthy);
    let admin_json = serde_json::to_string(&admin).unwrap();
    for machine in
        ["big-worker", "acct-main", "A worker is running out of disk space", "Provider accounts are being rate limited"]
    {
        assert!(admin_json.contains(machine), "{machine}: {admin_json}");
    }
    assert!(admin.limit.as_ref().unwrap().detail.contains("acct-main"), "{:?}", admin.limit);
    assert!(admin.attention.iter().any(|a| a.title == "The merge gate is stalled"), "{:?}", admin.attention);
    assert!(admin.attention.iter().any(|a| a.title.contains("no activity")), "{:?}", admin.attention);

    let member =
        full.seen_by(|p| global_role_grants(GlobalRole::Member, p) || project_role_grants(ProjectRole::Viewer, p));
    let member_json = serde_json::to_string(&member).unwrap();
    for machine in
        ["big-worker", "acct-main", "A worker is running out of disk space", "Provider accounts are being rate limited"]
    {
        assert!(!member_json.contains(machine), "{machine}: {member_json}");
    }
    assert!(!member.controller.healthy, "the project's own issues still make it unhealthy");
    assert!(member.attention.iter().any(|a| a.title == "The merge gate is stalled"), "{:?}", member.attention);
    assert!(member.attention.iter().any(|a| a.title.contains("no activity")), "{:?}", member.attention);
    let limit = member.limit.as_ref().unwrap();
    assert!(!limit.detail.contains("acct-main") && !limit.detail.contains("big-worker"), "{limit:?}");
}

/// The machine's workers and accounts make the controller unhealthy as a whole, but a project's
/// member is told only of the project's own health, whose causes they can see.
#[tokio::test]
async fn a_project_members_health_ignores_the_machines_workers_and_accounts() {
    let kit = mixed().await;
    let mut full = page(&kit, Vec::new()).await;
    let inputs = HealthInputs {
        workers: WorkerCapacity { eligible: 2, slots_free: 8, short_of_disk: vec!["big-worker: 2 GB free".into()] },
        provider: ProviderPressure {
            quota_limited_window: 1,
            limited_accounts: vec!["acct-main".into()],
            ..ProviderPressure::default()
        },
        ..healthy_inputs()
    };
    let health = assess(&inputs);
    assert!(!health.healthy(), "the machine's issues make it unhealthy as a whole");
    assert!(health.issues.iter().all(HealthIssue::machine_wide), "{:?}", health.issues);
    let all: Vec<&HealthIssue> = health.issues.iter().collect();
    let (attention, _) = snapshot::lists(Triage::default(), &[], &health, &all, &HashMap::new(), 0);
    let own: Vec<&HealthIssue> = snapshot::own_health_issues(&health).collect();
    let (own_attention, own_desk) = snapshot::lists(Triage::default(), &[], &health, &own, &HashMap::new(), 0);
    full.attention = attention;
    full.limit = snapshot::limit(&[], &health);
    full.controller.healthy = health.healthy();
    let own_view = full.own.as_mut().unwrap();
    own_view.attention = own_attention;
    own_view.desk = own_desk;
    own_view.limit = snapshot::own_limit(&health);
    own_view.healthy = snapshot::own_healthy(&health);
    assert!(own_view.healthy, "nothing the project's own run does is wrong");

    let admin = full.clone().seen_by(|_| true);
    assert!(!admin.controller.healthy);
    let admin_json = serde_json::to_string(&admin).unwrap();
    for machine in
        ["big-worker", "acct-main", "A worker is running out of disk space", "Provider accounts are being rate limited"]
    {
        assert!(admin_json.contains(machine), "{machine}: {admin_json}");
    }

    let member =
        full.seen_by(|p| global_role_grants(GlobalRole::Member, p) || project_role_grants(ProjectRole::Viewer, p));
    assert!(member.controller.healthy, "the machine's workers and accounts are not the project's to answer for");
    let member_json = serde_json::to_string(&member).unwrap();
    for machine in
        ["big-worker", "acct-main", "A worker is running out of disk space", "Provider accounts are being rate limited"]
    {
        assert!(!member_json.contains(machine), "{machine}: {member_json}");
    }
}

/// The fleet, the provider capacity and the throughput are the machine's own: only a caller who
/// may read them on the Fleet and Providers pages gets them, never a project's member.
#[tokio::test]
async fn a_project_members_overview_hides_the_machines_fleet_capacity_and_throughput() {
    let kit = mixed().await;
    let mut full = page(&kit, Vec::new()).await;
    full.workers = Workers { online: 7, enrolled: 8, draining: 1, slots_free: 11 };
    full.slots =
        Slots { in_use: 3, total: 8, bulk_in_use: 2, bulk_total: 6, control_in_use: 1, control_total: 2, providers: 2 };
    full.throughput = Throughput { turns_per_min: 120, tokens_per_min: 9000, cache_hit_pct: Some(60) };
    let mesh = full.mesh.as_mut().unwrap();
    mesh.workers = vec!["w-01".into(), "w-fleet-only".into()];
    let agents = mesh.agents.len();
    assert!(agents > 0, "the project's own agents are in the mesh");

    let admin = full.clone().seen_by(|_| true);
    assert_eq!(
        (admin.workers.online, admin.workers.enrolled, admin.workers.draining, admin.workers.slots_free),
        (7, 8, 1, 11)
    );
    assert_eq!((admin.slots.in_use, admin.slots.total, admin.slots.providers), (3, 8, 2));
    assert_eq!(
        (admin.throughput.turns_per_min, admin.throughput.tokens_per_min, admin.throughput.cache_hit_pct),
        (120, 9000, Some(60))
    );
    assert_eq!(admin.mesh.as_ref().unwrap().workers, vec!["w-01".to_owned(), "w-fleet-only".to_owned()]);
    let admin_json = serde_json::to_string(&admin).unwrap();
    assert!(admin_json.contains("w-fleet-only"), "{admin_json}");

    let auditor = full.clone().seen_by(|p| global_role_grants(GlobalRole::Auditor, p));
    assert_eq!((auditor.workers.online, auditor.slots.total, auditor.throughput.turns_per_min), (7, 8, 120));
    assert_eq!(auditor.mesh.as_ref().unwrap().workers, vec!["w-01".to_owned(), "w-fleet-only".to_owned()]);

    for role in [ProjectRole::Viewer, ProjectRole::Operator, ProjectRole::Owner] {
        let member =
            full.clone().seen_by(|p| global_role_grants(GlobalRole::Member, p) || project_role_grants(role, p));
        assert_eq!(
            (member.workers.online, member.workers.enrolled, member.workers.draining, member.workers.slots_free),
            (0, 0, 0, 0),
            "{role}: the machine's workers are hidden"
        );
        assert_eq!(
            (member.slots.in_use, member.slots.total, member.slots.bulk_total, member.slots.providers),
            (0, 0, 0, 0),
            "{role}: the provider capacity is hidden"
        );
        assert_eq!(
            (member.throughput.turns_per_min, member.throughput.tokens_per_min, member.throughput.cache_hit_pct),
            (0, 0, None),
            "{role}: the limiter throughput is hidden"
        );
        let mesh = member.mesh.as_ref().unwrap();
        assert!(mesh.workers.is_empty(), "{role}: the online worker list is hidden");
        assert_eq!(mesh.agents.len(), agents, "{role}: the project's own agents stay");
        let member_json = serde_json::to_string(&member).unwrap();
        assert!(!member_json.contains("w-fleet-only"), "{role}: {member_json}");
    }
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
