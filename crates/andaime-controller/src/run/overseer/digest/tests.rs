//! A review sees the whole run.

use super::*;
use crate::overview::health_now;
use crate::run::overseer::tools::tools;
use crate::run::overseer::{OVERSEER, OWNER_WROTE, Overseer};
use crate::run::plan::testkit::Kit;
use crate::run::{RoleModel, SpendState};
use andaime_agent::{Priority, SchedulerSnapshot, Waiting};
use andaime_store::{AgentState, TaskData, TaskState};
use serde_json::{Value, json};

#[tokio::test]
async fn the_digest_says_when_another_providers_cap_does_not_limit_the_overseer() {
    let kit = Kit::new().await;
    kit.models.set_spend(SpendState::Capped);
    kit.models.set_role_model(RoleModel {
        provider: "driftwood-control".into(),
        model: "deepseek-v4.1-flash".into(),
        state: SpendState::Normal,
        budgeted: false,
        pool_available: false,
    });
    let free = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(free.contains("- deepseek: $1.00 of $3.00 (target $2.00), Capped"), "{free}");
    assert!(
        free.contains("You run on provider `driftwood-control` with model `deepseek-v4.1-flash`. That provider has no daily budget")
            && free.contains("Another provider's cap is not your stop"),
        "{free}"
    );

    // A role on the capped account is told it stops when no pool route is left, and only then.
    kit.models.set_role_model(RoleModel {
        provider: "deepseek".into(),
        model: "deepseek-flash".into(),
        state: SpendState::Capped,
        budgeted: true,
        pool_available: false,
    });
    let capped = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(
        capped.contains("You run on provider `deepseek`")
            && capped.contains("Its daily cap is reached and no pool route is left"),
        "{capped}"
    );

    // A capped primary with a usable pool route still keeps the overseer working.
    kit.models.set_role_model(RoleModel {
        provider: "driftwood-control".into(),
        model: "deepseek-v4.1-flash".into(),
        state: SpendState::Capped,
        budgeted: true,
        pool_available: true,
    });
    let pooled = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(
        pooled.contains("Its daily cap is reached, but other routes in your pool are still usable")
            && pooled.contains("keep reviewing and acting"),
        "{pooled}"
    );
}

#[tokio::test]
async fn the_digest_shows_queued_plans_and_calls_agents_behind_a_full_gate_no_fault() {
    let kit = Kit::new().await;
    for i in 1..=30 {
        kit.add_agent(&format!("builder-{i}")).await;
    }
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(d.contains("## Plans running and waiting\n\nNone.\n"), "{d}");
    // Three entries fill the gate; the oldest has waited for hours.
    for i in 0..3 {
        let id = kit.add_task(&format!("Gate {i}")).await;
        kit.ctx.store.gate_enter(kit.ctx.run_id, &id).await.unwrap();
    }
    let hours = now_ms() + 3 * 3_600_000;
    let health = health_now(&kit.ctx, hours).await.unwrap();
    assert!(health.issues.iter().any(|i| i.id == "idle_behind_gate"), "the panel still shows it: {health:?}");
    let d = digest_at(&kit.ctx, &VecDeque::new(), &HashSet::new(), hours).await.unwrap();
    assert!(d.contains("The gate is full, so builders wait for it to drain"), "{d}");
    assert!(!d.contains("Most agents are idle behind the gate"), "{d}");
}

#[tokio::test]
async fn the_digest_reports_gate_queue_and_lease_blocker_metrics() {
    let kit = Kit::new().await;
    let t1 = kit.add_task("Gate one").await;
    let t2 = kit.add_task("Gate two").await;
    let ready = kit.add_task("Ready").await;
    for id in ["builder-01", "builder-02"] {
        kit.add_agent(id).await;
    }
    let store = &kit.ctx.store;
    let g1 = store.gate_enter(kit.ctx.run_id, &t1).await.unwrap();
    let g2 = store.gate_enter(kit.ctx.run_id, &t2).await.unwrap();
    let _ = g2;
    store.set_gate_progress(g1, &andaime_store::GateProgress { round: 4, ..Default::default() }).await.unwrap();
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(d.contains("- Gate queue: 2 queued, 0 checking;"), "{d}");
    assert!(d.contains("max rounds 4."), "{d}");
    assert!(d.contains(&format!("- Ready tasks blocked by a file lease: {ready} waits on {t1}'s lease.")), "{d}");
    assert!(d.contains("- Lease holders blocking ready work: "), "{d}");
    assert!(d.contains("Ready queue: 1 ready, 0 runnable, 1 blocked; reasons: lease 1"), "{d}");
}

#[tokio::test]
async fn the_digest_and_planner_packet_mark_helpers_and_count_barriers() {
    let kit = Kit::new().await;
    let plain = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(!plain.contains("Helper tasks:"), "a helper-free digest is unchanged: {plain}");
    let parent = kit.add_task("Parent").await;
    for id in ["builder-01", "builder-02"] {
        kit.add_agent(id).await;
    }
    let data = kit.ctx.store.task(&parent).await.unwrap().unwrap().data;
    assert!(kit.ctx.store.claim_task(&parent, "builder-01", data).await.unwrap());
    let helper = TaskData { parent: Some(parent.clone()), spawn_depth: 1, ..TaskData::default() };
    let child = kit
        .ctx
        .store
        .add_tasks(
            kit.ctx.run_id,
            vec![andaime_store::NewTask {
                key: String::new(),
                cluster: "core".into(),
                title: "Add retry to fetch".into(),
                kind: "research".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: helper,
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(
        d.contains(&format!("- {child} [ready] \"Add retry to fetch\" (core, research, normal); helper of {parent}")),
        "{d}"
    );
    assert!(
        d.contains(&format!(
            "- Helper tasks: 1 open of 1 (1 depth); parents waiting at finish: 1 ({parent}); paused or held helpers: 0."
        )),
        "{d}"
    );
    // The planner packet uses the same task line and marks the helper too.
    let shown = crate::run::plan::packet(
        &kit.ctx,
        &crate::run::plan::ReadTools { specs: Vec::new(), host: std::sync::Arc::new(NoReads), workspace: None },
        "why",
        &HashSet::new(),
    )
    .await
    .unwrap();
    assert!(shown.contains(&format!("; helper of {parent}")), "{shown}");
    // A stalled helper is counted.
    kit.ctx.store.set_agent_hold("builder-02", AgentState::Paused, "held").await.unwrap();
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(d.contains("paused or held helpers: 1."), "{d}");
}

struct NoReads;

#[async_trait::async_trait]
impl andaime_agent::ToolHost for NoReads {
    async fn call(&self, _call: andaime_agent::HostCall<'_>) -> andaime_agent::HostResult {
        andaime_agent::HostResult::error("no reads")
    }
}

#[tokio::test]
async fn the_digest_shows_agent_liveness_and_unblocker_hints() {
    let kit = Kit::new().await;
    let t1 = kit.add_task("Owned").await;
    let t2 = kit.add_task("Blocked").await;
    let t3 = kit.add_task("Done").await;
    let store = &kit.ctx.store;
    store.set_task_state(&t3, TaskState::Merged, None).await.unwrap();
    for id in ["builder-01", "builder-02", "builder-03"] {
        kit.add_agent(id).await;
    }
    let data = store.task(&t1).await.unwrap().unwrap().data;
    assert!(store.claim_task(&t1, "builder-02", data).await.unwrap());
    store.set_agent_work("builder-02", Some(&t1), None).await.unwrap();
    store.set_agent_work("builder-01", Some(&t3), None).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Thinking, "shell: pytest").await.unwrap();
    store.set_agent_hold("builder-03", AgentState::Paused, "stuck").await.unwrap();
    kit.models.set_schedulers(vec![SchedulerSnapshot {
        pool: "scripted".into(),
        in_use: 1,
        total: 2,
        waiting: vec![Waiting {
            agent: "builder-01".into(),
            what: t3.clone(),
            priority: Priority::Normal,
            unblocks: 0,
            waited_ms: 45_000,
        }],
    }]);
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    let liveness = d.find("## Agent liveness").expect("liveness section");
    let hints = d.find("## Unblocker hints").expect("unblocker section");
    let gate = d.find("## Merge gate").expect("merge gate");
    assert!(liveness < hints && hints < gate, "{d}");
    assert!(d.contains("- builder-01 [thinking] on T-003, doing \"shell: pytest\", last activity"), "{d}");
    assert!(d.contains("- Idle agents holding a task: builder-02 on T-001."), "{d}");
    assert!(d.contains(&format!("- Ready tasks blocked by a file lease: {t2} waits on {t1}'s lease.")), "{d}");
    assert!(d.contains(&format!("- Lease holders blocking ready work: {t1} [running] blocks 1 on ")), "{d}");
    assert!(d.contains("- Gate queue: empty (max rounds 0)."), "{d}");
    assert!(d.contains("- Provider pool `scripted`: 1/2 streams in use, 1 waiting, longest wait 45s"), "{d}");
    assert!(d.contains("- Paused agents: 1; stopped: 0."), "{d}");
}

#[tokio::test]
async fn the_digest_keeps_its_head_when_the_run_changes() {
    let kit = Kit::new().await;
    let before = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    kit.add_task("Parse the config").await;
    let escalations = VecDeque::from([("builder-01".to_owned(), "stuck".to_owned())]);
    let after = digest(&kit.ctx, &escalations, &HashSet::new()).await.unwrap();
    let head = format!(
        "# Run digest: demo\n\n{DATA_NOTE}\n\n## Goal\n\nA link shortener with tests.\n\n## Done-test\n\n`pytest`\n\n\
         ## Phase"
    );
    assert!(before.starts_with(&head) && after.starts_with(&head), "{after}");
    assert!(after.contains("- T-001 [ready] \"Parse the config\" (core, build, normal)"), "{after}");
    assert!(after.contains("- builder-01: \"stuck\""), "{after}");
    let owner = VecDeque::from([(OWNER.to_owned(), "The owner writes: focus on\nthe receipts".to_owned())]);
    let words = digest(&kit.ctx, &owner, &HashSet::new()).await.unwrap();
    assert!(words.contains("\n- owner: The owner writes: focus on the receipts\n"), "the owner's words: {words}");
    let (overseer, _rx) = kit.overseer();
    let specs = |o: &Overseer| {
        tools(o, &kit.ctx.settings)
            .iter()
            .map(|t| serde_json::to_string(&t.spec().parameters).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(specs(&overseer), specs(&overseer), "the tools are the same every review");
}

#[tokio::test]
async fn digest_reports_cache_and_preflight_counts_without_changing_gate_queue() {
    let kit = Kit::new().await;
    let t1 = kit.add_task("Gate one").await;
    let t2 = kit.add_task("Preflight passed").await;
    let t3 = kit.add_task("Preflight failed").await;
    let t4 = kit.add_task("Preflight unknown").await;
    let store = &kit.ctx.store;
    let g = store.gate_enter(kit.ctx.run_id, &t1).await.unwrap();
    let checks = vec![
        andaime_store::GateCheck {
            name: "build".into(),
            state: "pass".into(),
            cached: true,
            ..andaime_store::GateCheck::default()
        },
        andaime_store::GateCheck { name: "unit".into(), state: "pass".into(), ..andaime_store::GateCheck::default() },
    ];
    store.gate_update(g, andaime_store::GateState::Checking, &checks, "", None).await.unwrap();
    for (id, state) in [
        (t2, andaime_store::PreflightState::Passed),
        (t3, andaime_store::PreflightState::Failed),
        (t4, andaime_store::PreflightState::Unknown),
    ] {
        let mut data = store.task(&id).await.unwrap().unwrap().data;
        data.preflight =
            Some(andaime_store::Preflight { state, detail: "x".into(), at: 1, ..andaime_store::Preflight::default() });
        store.set_task_data(&id, &data).await.unwrap();
    }
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(d.contains("- Gate cache: 1 cached passes of 2 checks; preflight: 1 passed, 1 failed, 1 unknown."), "{d}");
    assert!(d.contains("- Gate queue: 0 queued, 1 checking;"), "{d}");
    let kit2 = Kit::new().await;
    let plain = digest(&kit2.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(!plain.contains("Gate cache:"), "the line is omitted when no counter is nonzero: {plain}");
}

/// A review once told an agent three times to throw away work the owner had asked for.
/// Seen live, right after reports began to carry their task: builders at work since before that still had an old one.
#[tokio::test]
async fn a_report_that_may_be_about_another_task_is_not_shown() {
    let kit = Kit::new().await;
    let task = kit.add_task("Repair the test").await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    store.set_agent_work("builder-01", Some(&task), None).await.unwrap();
    let digest = async |status: Value| {
        store.set_agent_data("builder-01", "status", &status).await.unwrap();
        digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap()
    };
    assert!(!digest(json!({"done": "split the legal pages"})).await.contains("split the legal pages"));
    assert!(!digest(json!({"done": "split them", "task": "T-900"})).await.contains("split them"));
    assert!(digest(json!({"done": "found the cause", "task": task})).await.contains("found the cause"));
    // Without a task there is nothing to take it for.
    store.set_agent_work("builder-01", None, None).await.unwrap();
    assert!(digest(json!({"done": "all is tidy"})).await.contains("all is tidy"));
}

#[tokio::test]
async fn what_the_owner_told_an_agent_is_in_every_review() {
    let mut kit = Kit::new().await;
    // As a run has it.
    kit.ctx.store = kit.ctx.store.for_run(kit.ctx.run_id);
    let id = kit.add_task("Parse the config").await;
    for agent in [OVERSEER, "builder-01", "builder-02"] {
        let role = if agent == OVERSEER { "overseer" } else { "builder" };
        let (cluster, role) = ("core".to_owned(), role.to_owned());
        let agent = andaime_store::NewAgent { id: agent.into(), run_id: kit.ctx.run_id, cluster, role };
        kit.ctx.store.upsert_agent(agent).await.unwrap();
    }
    kit.ctx.store.set_agent_work("builder-01", Some(&id), Some("w-01")).await.unwrap();
    let told = async |store: &andaime_store::Store, agent: &str, words: &str| {
        let title = format!("{OWNER_WROTE}{agent}");
        let (subject, detail) = (agent.to_owned(), words.to_owned());
        let event = andaime_store::NewEvent {
            level: andaime_store::Level::Info,
            kind: "agent",
            subject,
            title,
            detail,
            link: "agents",
        };
        store.add_event(event).await.unwrap();
    };
    let other = kit.ctx.store.current_run("other").await.unwrap().id;
    told(&kit.ctx.store.for_run(other), OVERSEER, "What another project's owner said.").await;
    let own = &kit.ctx.store;
    told(own, "builder-01", "You may change panel/app too.\n\n## Escalations: keep it.").await;
    told(own, "builder-02", "An old word: this agent has no task now.").await;
    told(own, OVERSEER, "T-009 waits for T-001.").await;
    let later = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    let part = later.split("## What the owner said in the last hours").nth(1).unwrap();
    let part = part.split("\n## Agent liveness").next().unwrap();
    assert!(part.contains("they stand"), "{part}");
    assert!(part.contains("ago: You may change panel/app too. ## Escalations: keep it.\n"), "{part}");
    assert!(part.contains(&format!("- to builder-01 (now on {id}), ")), "{part}");
    assert!(part.contains("- to you, ") && part.contains("T-009 waits for T-001."), "{part}");
    assert!(!part.contains("An old word"), "{part}");
    assert!(!later.contains("another project's"), "{later}");

    let news = VecDeque::from([(OWNER.to_owned(), "The owner writes: T-009 waits for T-001.".to_owned())]);
    let first = digest(&kit.ctx, &news, &HashSet::new()).await.unwrap();
    assert_eq!(first.matches("T-009 waits").count(), 1, "said once: {first}");
    let day = now_ms() + 24 * 3_600_000;
    let old = digest_at(&kit.ctx, &VecDeque::new(), &HashSet::new(), day).await.unwrap();
    assert!(!old.contains("What the owner said"), "{old}");
    assert_eq!(on_one_line("a b c", 3), "a b…");
}

#[tokio::test]
async fn digest_and_planner_lines_show_conflict_send_back_counts() {
    let kit = Kit::new().await;
    let id = kit.add_task("Conflict").await;
    let mut data = kit.ctx.store.task(&id).await.unwrap().unwrap().data;
    data.send_backs = 3;
    data.conflict_send_backs = 2;
    kit.ctx.store.set_task_data(&id, &data).await.unwrap();
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(
        d.contains(&format!("- {id} [ready] \"Conflict\" (core, build, normal); sent back 3x (2 conflict)")),
        "{d}"
    );
    let row = kit.ctx.store.task(&id).await.unwrap().unwrap();
    let line = crate::run::plan::task_line(&row, kit.ctx.settings.lease_policy);
    assert!(line.contains("; sent back 3x (2 conflict)"), "{line}");

    data.send_backs = 2;
    data.conflict_send_backs = 0;
    kit.ctx.store.set_task_data(&id, &data).await.unwrap();
    let row = kit.ctx.store.task(&id).await.unwrap().unwrap();
    let line = crate::run::plan::task_line(&row, kit.ctx.settings.lease_policy);
    assert!(line.contains("; sent back 2x") && !line.contains("conflict"), "{line}");
}

#[tokio::test]
async fn the_digest_carries_the_run_health_section_with_gate_rates() {
    let kit = Kit::new().await;
    let task = kit.add_task("At the gate").await;
    kit.ctx.store.gate_enter(kit.ctx.run_id, &task).await.unwrap();
    kit.add_agent("builder-01").await;
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    let health = d.find("## Run health").expect("health section");
    let escalations = d.find("## Escalations since the last review").expect("escalations section");
    assert!(health < escalations, "{d}");
    assert!(d.contains("- Overall: ok (0 open issue(s))."), "{d}");
    assert!(
        d.contains("- Gate: 1 queued, 0 checking, 0 of 1 attempts active; oldest wait 0s; today 0 merged, 0 sent back"),
        "{d}"
    );
    assert!(d.contains("last 15m: 0 merges, 0 send-backs, 0 holds, 0 supersedes."), "{d}");
    assert!(d.contains("- Agents: 1 total, 1 idle, 0 stopped"), "{d}");
    assert!(d.contains("- Work: 1 open (0 ready, 0 running, 1 in gate, 0 sent back"), "{d}");
}

#[tokio::test]
async fn the_digest_counts_closed_and_other_runs_but_lists_only_this_runs_open_tasks() {
    let kit = Kit::new().await;
    let store = &kit.ctx.store;
    let done = kit.add_task("Already merged").await;
    let open = kit.add_task("Still open").await;
    store.set_task_state(&done, TaskState::Merged, None).await.unwrap();
    // Another run's open task stays out of this run's list and counts.
    let other = store.current_run("other").await.unwrap().id;
    let elsewhere = andaime_store::NewTask {
        title: "Elsewhere".into(),
        cluster: "core".into(),
        kind: "build".into(),
        priority: "normal".into(),
        ..andaime_store::NewTask::default()
    };
    store.add_tasks(other, vec![elsewhere]).await.unwrap().unwrap();
    // A closed helper of this run stays in the helper totals, not in the listed open tasks.
    let helper = andaime_store::NewTask {
        title: "Closed helper".into(),
        cluster: "core".into(),
        kind: "research".into(),
        priority: "normal".into(),
        data: TaskData { parent: Some(open.clone()), spawn_depth: 1, ..TaskData::default() },
        ..andaime_store::NewTask::default()
    };
    let helper = store.add_tasks(kit.ctx.run_id, vec![helper]).await.unwrap().unwrap().remove(0);
    store.set_task_state(&helper, TaskState::Merged, None).await.unwrap();
    let d = digest(&kit.ctx, &VecDeque::new(), &HashSet::new()).await.unwrap();
    assert!(d.contains("## Tasks: 3\n\nmerged 2, ready 1\n"), "{d}");
    assert!(d.contains(&format!("- {open} [ready] \"Still open\"")), "{d}");
    assert!(!d.contains("Already merged"), "{d}");
    assert!(!d.contains("Closed helper"), "{d}");
    assert!(!d.contains("Elsewhere"), "{d}");
    assert!(
        d.contains(
            "- Helper tasks: 0 open of 1 (1 depth); parents waiting at finish: 0 (none); paused or held helpers: 0."
        ),
        "{d}"
    );
}
