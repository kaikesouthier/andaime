//! Samples of the Overview, of the progress to the outcomes, and of the page of all work.

use crate::golden::NOW;
use andaime_controller::overview::{
    Agents, At, Attention, Band, Card as OverviewCard, CardOption as OverviewCardOption, Chart, Cluster,
    ControllerInfo, Desk, Gate, Limit, Link, Mesh, MeshAgent, Overview, Phase, PhaseState, Project, Review, Slots,
    Tests, Throughput, Workers,
};
use andaime_controller::pages::all::{
    AllChanges, AllPage, Ask as AllAsk, Change, Desk as AllDesk, Goals, Head, Machine, News, Numbers, Overseer, Seat,
    Whole,
};
use andaime_controller::project::ProjectStatus;
use andaime_controller::run::meter::Speed;
use andaime_controller::run::prove::Standing;
use andaime_controller::run::prove::look::Shown as BriefLook;
use andaime_controller::run::prove::shown::{Line, Running, Shown, Slice, Step};
use andaime_controller::run::prove::wave::Shown as Planning;
use andaime_controller::run::results::{Form, Landing, PROGRESS, Point, Present, Progress, Stamp, Unread};
use andaime_controller::run::seats::Seats;
use andaime_controller::run::shots::{Shot, ShotPicture};
use andaime_controller::services::ServiceUse;
use andaime_store::{AgentState, CardKind, EventRow, Level, Matter, ProofResult, TaskState};
use serde_json::{Value, json};

/// One that works and one that a piece of work is on its way for, while it is tried again.
fn outcomes() -> Shown {
    let step = |says: &str, ok: Option<bool>| Step { says: says.into(), ok };
    let account = Line {
        id: "A1".into(),
        says: "A visitor makes an account".into(),
        state: Standing::Works,
        why: String::new(),
        asks: false,
        look: false,
        steps: vec![step("Signing up lands on the dashboard", Some(true))],
        result: Some(ProofResult::Green),
        detail: String::new(),
        log: String::new(),
        at: Some(NOW - 600_000),
        commit: "0123456".into(),
        current: true,
        stand_ins: Vec::new(),
        slice: None,
        tries: 0,
        writing: None,
        faults: 6,
    };
    let order = Line {
        id: "A2".into(),
        says: "A customer pays for a cart".into(),
        state: Standing::Stuck,
        why: "2 approaches did not make step 2 work".into(),
        asks: false,
        steps: vec![
            step("The cart opens", Some(true)),
            step("Paying confirms the order", Some(false)),
            step("The order is listed", None),
        ],
        result: Some(ProofResult::CouldNotAct),
        detail: "There is no button to pay.".into(),
        log: "--- web ---\nGET /cart 200".into(),
        at: Some(NOW - 540_000),
        stand_ins: vec!["Stripe".into()],
        slice: Some(Slice {
            id: "T-003".into(),
            title: "Connect the cart to the bills".into(),
            state: TaskState::Running,
            agent: Some("builder-01".into()),
        }),
        tries: 6,
        faults: 0,
        writing: Some(Slice {
            id: "T-004".into(),
            title: "Mend the test of A2: A customer pays for a cart".into(),
            state: TaskState::Ready,
            agent: None,
        }),
        ..account.clone()
    };
    let running = Some(Running { id: "A2".into(), since: NOW - 30_000 });
    Shown { works: 1, total: 2, looks: 0, resting: false, running, list: vec![account, order] }
}

fn shot() -> Shot {
    Shot {
        page: "/pricing".into(),
        at: NOW - 60_000,
        agent: "builder-01".into(),
        task: Some("T-7".into()),
        pictures: vec![ShotPicture { file: "ab12.jpg".into(), label: "/en/pricing at 1440 px, light".into() }],
    }
}

pub(super) fn overview() -> Overview {
    let attention = Attention {
        level: Level::Warn,
        title: "deepseek spend is past its daily target".into(),
        detail: "$4.20 of $3.00 target, cap $5.00.".into(),
        at: Some(At::Ms(NOW - 60_000)),
        links: vec![Link { label: "Open", href: "/providers".into() }],
        count: None,
    };
    let decision = OverviewCard {
        id: 7,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        title: "Go on into M1?".into(),
        line: String::new(),
        options: vec![
            OverviewCardOption {
                key: "a".into(),
                label: "Go on".into(),
                consequence: "Planning starts on M1.".into(),
                recommended: true,
                does: "Tells the overseer: Go on into M1.".into(),
                words: false,
            },
            OverviewCardOption {
                key: "b".into(),
                label: "Stop".into(),
                consequence: "The run winds down.".into(),
                recommended: false,
                does: "Tells the overseer: Stop.".into(),
                words: true,
            },
        ],
        details: "M0's checks passed on main.".into(),
        waiting: "Planning M1 waits.".into(),
        from: "desk",
        at: At::Ms(NOW - 120_000),
        covered: Vec::new(),
        shots: vec![shot()],
    };
    let status = OverviewCard {
        id: 6,
        kind: CardKind::Status,
        matter: Matter::Spend,
        title: "Spend is past today's target".into(),
        line: "$4.20 of the $5.00 cap.".into(),
        options: Vec::new(),
        details: String::new(),
        waiting: String::new(),
        from: "desk",
        at: At::Ms(NOW - 180_000),
        covered: vec![attention.clone()],
        shots: Vec::new(),
    };
    Overview {
        demo: false,
        project: Project {
            name: "demo".into(),
            subtitle: "demo · a small shop · run 2".into(),
            chip: "demo · run 2".into(),
            run: 2,
            paused: false,
            started_at: NOW - 3_600_000,
            done_at: None,
            done_commit: None,
            done_summary: None,
        },
        phases: vec![
            Phase { id: "discover".into(), label: "Discover".into(), state: PhaseState::Done },
            Phase { id: "build".into(), label: "Build".into(), state: PhaseState::Current },
            Phase { id: "harden".into(), label: "Harden".into(), state: PhaseState::Next },
        ],
        elapsed_ms: 3_600_000,
        slots: Slots {
            in_use: 3,
            total: 8,
            bulk_in_use: 2,
            bulk_total: 4,
            control_in_use: 1,
            control_total: 4,
            providers: 1,
        },
        agents: Agents { total: 4, thinking: 2, tools: 1, queued: 1, paused: 0 },
        seats: Some(Seats {
            total: 4,
            working: 1,
            free: 3,
            why: "1 goal is being built, 2 parts wait for the critic".into(),
            fault: true,
        }),
        tests: Tests { passing: 42, defined: 50, last_hour: 7 },
        gate: Gate { waiting: 1, merged: 5, sent_back: 1 },
        throughput: Throughput { turns_per_min: 30, tokens_per_min: 120_000, cache_hit_pct: Some(72) },
        workers: Workers { online: 1, enrolled: 1, draining: 0, slots_free: 2 },
        limit: Some(Limit {
            title: "Limit right now: concurrency.".into(),
            detail: "Every bulk stream is in use; 1 agent waits.".into(),
            link: "/providers".into(),
        }),
        clusters: vec![Cluster {
            id: "store".into(),
            name: "Storefront".into(),
            master: 2,
            master_label: "Build",
            n: 2,
            t: 1,
            w: 1,
            q: 0,
            p: 0,
            profile: "direct".into(),
            workers: "w-01".into(),
            playbook: "build-web".into(),
            tasks: vec!["Checkout page".into()],
        }],
        selected: Some("store".into()),
        attention: vec![attention],
        desk: Some(Desk { decisions: vec![decision], statuses: vec![status], machine: 2, machine_items: Vec::new() }),
        chart: Chart {
            defined: 50,
            hours: 1.0,
            points: vec![(0.0, 0), (0.5, 21), (1.0, 42)],
            bands: vec![Band { label: "Build", from: 0.0, to: 1.0 }],
        },
        reviews: vec![Review { at: At::Ms(NOW - 300_000), text: "No change; storefront ahead of plan.".into() }],
        controller: ControllerInfo {
            healthy: true,
            cores: 4,
            mem_gb: Some(8),
            db: "SQLite",
            version: "0.1.0",
            signed_in: "owner · token",
        },
        mesh: Some(Mesh {
            agents: vec![MeshAgent {
                id: "builder-01".into(),
                cluster_id: "store".into(),
                state: AgentState::Tool,
                worker: Some("w-01".into()),
                task: Some("T-001".into()),
                reason: String::new(),
            }],
            workers: vec!["w-01".into()],
        }),
        spend: Vec::new(),
        outcomes: Some(outcomes()),
        brief: Some(BriefLook { state: "again", since: NOW - 120_000, task: Some("T-009".into()) }),
        planning: Some(Planning {
            state: "documents",
            line: "planning: 14 of 20 documents".into(),
            done: 14,
            total: 20,
            since: NOW - 120_000,
            task: Some("T-030".into()),
            holds: true,
            by_hand: false,
        }),
        shots: vec![shot()],
        results: Some(Stamp { progress: Some("5f3a".into()), findings: Some("c04e".into()) }),
        recent: vec![EventRow {
            run_id: None,
            id: 12,
            at: NOW - 30_000,
            level: Level::Info,
            kind: "gate".into(),
            subject: "T-002".into(),
            title: "The merge gate merged T-002".into(),
            detail: "All checks passed.".into(),
            link: "tasks".into(),
        }],
        services: vec![ServiceUse {
            name: "proxmox".into(),
            env: "TEST_PROXMOX_URL".into(),
            allowed: 412,
            refused: 3,
            failed: 1,
            last_at: Some(NOW - 45_000),
            last_by: Some("builder-01".into()),
            today: 57,
            per_day: Some(2_000),
            places: 2,
            places_taken: 1,
        }],
        own: None,
    }
}

pub(super) fn progress() -> Progress {
    let form = r#"{"version": 1, "title": "Cases of the shop", "measured": "2026-12-15",
        "numbers": [{"label": "Ready", "value": 41, "of": 50, "target": 50}, {"label": "Right", "value": 93.5, "unit": "%"}],
        "bars": [{"label": "Checkout", "good": 38, "bad": 2, "open": 1}], "note": "Two are new."}"#;
    let landing = |at: i64, task: Option<&str>| Landing {
        commit: "ab12".repeat(10),
        at,
        title: "Merge task/T-002: Receipts".into(),
        task: task.map(str::to_owned),
    };
    Progress {
        file: PROGRESS,
        present: Some(Present {
            form: Form::read(form.as_bytes(), NOW).unwrap(),
            landing: landing(NOW - 60_000, None),
        }),
        history: vec![
            Point { at: NOW - 3_600_000, values: vec![Some(20.0), None] },
            Point { at: NOW - 60_000, values: vec![Some(41.0), Some(93.5)] },
        ],
        unread: Some(Unread { why: "`title` is empty".into(), since: landing(NOW, Some("T-002")) }),
    }
}

/// The page of all projects, and a change of every kind.
pub(super) fn all_work() -> Value {
    let desk = AllDesk {
        cards: overview().desk.unwrap().decisions,
        asks: vec![AllAsk {
            id: "J4".into(),
            says: "A visitor pays".into(),
            why: "Which prices do you want to charge?".into(),
        }],
    };
    let seat = |id: &str, state, busy: bool| Seat {
        id: id.into(),
        state,
        worker: busy.then(|| "w-01".into()),
        task: busy.then(|| "T-001".into()),
        title: if busy { "Checkout page".into() } else { String::new() },
    };
    let agents = [seat("builder-01", AgentState::Tool, true), seat("builder-02", AgentState::Idle, false)];
    let overseer = Overseer { id: "overseer".into(), state: AgentState::Thinking };
    let news = News { title: "Receipts".into(), at: NOW - 240_000 };
    let running = Head {
        name: "Demo shop",
        status: ProjectStatus::Running,
        error: None,
        total: 2,
        working: 1,
        goals: Some(Goals { works: 1, looks: 1, total: 3 }),
        done_today: 5,
        news: Some(&news),
        why: "1 goal is being built, nothing else is left to do",
        overseer: Some(&overseer),
    };
    let broken = Head {
        name: "broken",
        status: ProjectStatus::Error,
        error: Some("no model for the workers"),
        total: 0,
        working: 0,
        goals: None,
        done_today: 0,
        news: None,
        why: "",
        overseer: None,
    };
    let workers = [
        Machine { id: "w-01".into(), state: "online", running: 2, slots: 4 },
        Machine { id: "w-02".into(), state: "offline", running: 0, slots: 0 },
    ];
    let nothing = AllDesk::default();
    let speed = Speed { written_per_sec: 540, per_min: 1_900_000 };
    let numbers = Numbers { speed, total: 5_200_000_000, today: 610_000_000 };
    let page = AllPage {
        projects: vec![
            Whole { id: "broken", head: broken, desk: &nothing, agents: &[] },
            Whole { id: "demo", head: running.clone(), desk: &desk, agents: &agents },
        ],
        workers: &workers,
        numbers: Some(numbers),
    };
    let changes = AllChanges {
        projects: vec![
            Change {
                id: "demo",
                head: Some(running),
                desk: Some(&nothing),
                agents: agents.iter().take(1).collect(),
                gone: vec!["builder-02"],
            },
            Change { id: "other", head: None, desk: None, agents: agents.iter().take(1).collect(), gone: Vec::new() },
        ],
        removed: vec!["broken"],
        workers: Some(&workers),
        numbers: Some(numbers),
    };
    json!({
        "all": {"type": "all", "data": page},
        "all_changes": {"type": "all_changes", "data": changes},
        "nothing": {"type": "all_changes", "data": AllChanges { projects: vec![], removed: vec![], workers: None, numbers: None }},
        "page_error": {"type": "page_error", "page": "all", "detail": null, "error": "internal error", "status": 500},
    })
}
