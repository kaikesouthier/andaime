//! The Rust ↔ TypeScript contract fixtures (`contracts/*.json`): each small golden file is the
//! exact JSON the controller's serializable DTOs produce, and the panel's `schema.ts` parses the
//! same file in `panel/src/test/contract.test.ts`. A rename, added required field or changed enum
//! on either side fails one of the two tests.
//!
//! Run `UPDATE_CONTRACTS=1 cargo test -p andaime-controller --test contract` to rewrite the
//! fixtures after an intentional contract change, then review the diff and commit it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{BreakerSnapshot, Priority, SchedulerSnapshot, Waiting};
use andaime_controller::config::{ModelRef, WebProxySummary};
use andaime_controller::hub::{LiveWorker, Rollout, RolloutState, RolloutWorker, WorkerUpdate};
use andaime_controller::overview::{
    Agents, At, Attention, Band, Card as OverviewCard, CardOption as OverviewCardOption, Chart, Cluster,
    ControllerInfo, Desk, Gate, Limit, Link, Mesh, MeshAgent, Overview, Phase, PhaseState, Project, Review, Slots,
    Tests, Throughput, Workers,
};
use andaime_controller::pages::all::{
    AllChanges, AllPage, Ask as AllAsk, Change, Desk as AllDesk, Goals, Head, Machine, News, Numbers, Overseer, Seat,
    Whole,
};
use andaime_controller::pages::fleet::{FleetData, Release, Updates, Workers as FleetWorkers};
use andaime_controller::pages::history::RatePoint;
use andaime_controller::pages::improve::{ImprovePage, PlaybookInfo, PlaybookText, PlaybookVersion};
use andaime_controller::pages::network::{BlockedRequest, NetworkCluster, NetworkPage, NetworkProfile, ProfileKind};
use andaime_controller::pages::providers::{
    Account, BreakerView, LadderView, Oversight, PoolView, ProviderView, ProvidersPage, RoleState, RoleView, Rules,
    SpendView, WaitingCounts, WatchToday,
};
use andaime_controller::pages::settings::{RoleModels, RunView, SearchView, SettingsPage};
use andaime_controller::pages::skills::{
    Comes, Part, SkillDetail, SkillInfo, SkillVersion, SkillWork, SkillsPage, Went,
};
use andaime_controller::panel::{page_error_frame, watch_error_frame};
use andaime_controller::project::ProjectStatus;
use andaime_controller::run::api::{
    AgentCounts, AgentDetail, AgentRow, AgentsPage, BadKindCount, BadTurns, CheckState, GateRow, GateView, HistoryLine,
    LastCall, Layer, Rate, StatusBlock, Streams, TaskCounts, TaskDetail, TaskKind, TaskRow, TasksPage,
};
use andaime_controller::run::live::LiveTurn;
use andaime_controller::run::meter::Speed;
use andaime_controller::run::prove::Standing;
use andaime_controller::run::prove::look::Shown as BriefLook;
use andaime_controller::run::prove::shown::{Line, Running, Shown, Slice, Step};
use andaime_controller::run::prove::wave::Shown as Planning;
use andaime_controller::run::results::{Ask, Form, Landing, PROGRESS, Point, Present, Progress, Stamp, Unread, sample};
use andaime_controller::run::seats::Seats;
use andaime_controller::run::shots::{Shot, ShotPicture};
use andaime_controller::run::window::{
    CallEntry, Entry, EntryRole, PictureEntry, Transcript, WorkerAgent, WorkerWindow,
};
use andaime_controller::run::{Check, ModelRole, Spend, SpendState};
use andaime_controller::services::ServiceUse;
use andaime_core::StreamEvent;
use andaime_proto::{BuildInfo, Capabilities, EgressTotals, Isolation, Load, SandboxCaps};
use andaime_provider::{Bound, Lane, LimiterSnapshot, RateCut};
use andaime_store::{
    AgentState, CardKind, EventRow, GateState, LeaseMode, Level, Matter, ProofResult, TaskState, TestCounts, TokenRow,
    WorkerRow, WorkerState,
};
use serde_json::{Value, json};
use std::path::PathBuf;

const NOW: i64 = 1_797_600_000_000;

fn token(id: &str) -> TokenRow {
    TokenRow {
        id: id.into(),
        label: "builder".into(),
        created_at: NOW - 86_400_000,
        expires_at: NOW + 86_400_000,
        max_uses: 5,
        uses: 2,
        revoked: false,
    }
}

fn capabilities() -> Capabilities {
    Capabilities {
        os: "linux".into(),
        arch: "x86_64".into(),
        hostname: "worker-01".into(),
        cpus: 8,
        memory_mb: 16_384,
        disk_free_mb: 120_000,
        isolation: Isolation::Container,
        tools: vec!["shell".into(), "repo".into(), "web_fetch".into()],
        labels: vec!["heavy".into()],
        slots: 4,
        sandbox: SandboxCaps {
            ready: true,
            image: "andaime-sandbox:0.1.0".into(),
            docker: "27.1.1".into(),
            problem: None,
            egress: true,
            gate: true,
            preparing: false,
        },
        cert_renewal: true,
        boot_id: "b-01".into(),
        shell_env_digest: "0123456789abcdef".into(),
        checkout_commit: true,
        verify_checkout: true,
        gate_cleanup: true,
        task_cleanup: true,
        task_cleanup_draining: true,
        forgets_projects: true,
        build: BuildInfo {
            version: "0.1.0".into(),
            commit: "7ca4855".into(),
            build: 1_766_300_000,
            target: "x86_64-unknown-linux-gnu".into(),
            updates: true,
        },
        services: true,
    }
}

fn load() -> Load {
    Load {
        running: 2,
        load_avg_1m: 0.5,
        memory_used_mb: 2_048,
        egress: EgressTotals { allowed: 12, blocked: 1 },
        disk_free_mb: 120_000,
        disk_total_mb: 200_000,
    }
}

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

fn overview() -> Overview {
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

fn progress() -> Progress {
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

/// Three findings that differ in what they have, and a line that cannot be read.
const FINDINGS: &str = r#"{"id": "a", "title": "The cart forgets", "state": "found", "at": "2026-12-10"}
{"id": "b", "title": "Prices round up", "group": "Checkout", "result": "wrong", "state": "confirmed", "how": ["tried twice"], "proof": "0.995 becomes 1.00", "links": ["https://example.org/b"], "at": "2026-12-11", "seen": {"count": 1200, "of": "version", "noun": "shops", "query": "shop 1.2", "at": "2026-12-11", "link": "https://search.example.org/?q=1"}}
{"id": "c", "title": "Stock below zero", "state": "confirmed", "at": "2026-12-12T10:00Z", "seen": {"count": 7, "of": "model", "query": "stock", "at": "2026-12-11"}}
{"id": "d"}"#;

fn agent_row() -> AgentRow {
    AgentRow {
        id: "builder-01".into(),
        role: "Builder".into(),
        cluster: "Storefront".into(),
        cluster_id: "store".into(),
        state: AgentState::Tool,
        doing: "cargo test -p demo (0m 12s)".into(),
        worker: Some("w-01".into()),
        network: "direct".into(),
        turns: 14,
        task: Some("T-001".into()),
    }
}

fn agents_page() -> AgentsPage {
    AgentsPage {
        counts: AgentCounts { all: 1, thinking: 0, tool: 1, queued: 0, paused: 0, idle: 0 },
        streams: Streams { in_use: 1, total: 4 },
        workers: 1,
        agents: vec![agent_row()],
    }
}

fn agent_detail() -> AgentDetail {
    AgentDetail {
        row: agent_row(),
        model: "qwen-3.8-max".into(),
        paused_reason: String::new(),
        status: Some(StatusBlock {
            summary: "the checkout page".into(),
            done: "cart and pricing".into(),
            next: "receipts".into(),
            blockers: String::new(),
            confidence: Some("medium".into()),
            tests: "12 passed, 1 failed".into(),
        }),
        layers: vec![
            Layer { name: "charter".into(), note: "always".into(), tokens: 900 },
            Layer { name: "role".into(), note: "always".into(), tokens: 700 },
            Layer { name: "playbook".into(), note: "project".into(), tokens: 300 },
            Layer { name: "packet".into(), note: "task".into(), tokens: 400 },
            Layer { name: "live".into(), note: "session".into(), tokens: 2_100 },
        ],
        context_window: 128_000,
        last_call: Some(LastCall {
            tool: "shell".into(),
            command: "cargo test -p demo".into(),
            output: "test result: FAILED. 12 passed; 1 failed".into(),
            exit_code: Some(101),
            is_error: true,
            running: false,
            worker: "w-01".into(),
            at: NOW - 5_000,
        }),
        network_detail: "direct: the worker's own connection".into(),
        bad_turns: BadTurns {
            today: 2,
            kinds: vec![BadKindCount { label: "empty reply".into(), n: 2 }],
            fixed: 1,
            parked: 0,
        },
    }
}

fn task_row() -> TaskRow {
    TaskRow {
        id: "T-002".into(),
        title: "Receipts".into(),
        cluster: "Storefront".into(),
        cluster_short: "store".into(),
        kind: TaskKind::Build,
        state: TaskState::Gate,
        priority: Priority::Normal,
        owner: Some("builder-01".into()),
        deps: vec!["T-001".into()],
        unblocks: 2,
    }
}

fn tasks_page() -> TasksPage {
    TasksPage {
        counts: TaskCounts { total: 3, merged: 1, running: 0, ready: 1, gate: 1, waiting: 0, held: 0 },
        tasks: vec![task_row()],
        queue: vec![SchedulerSnapshot {
            pool: "deepseek".into(),
            in_use: 2,
            total: 4,
            waiting: vec![Waiting {
                agent: "builder-02".into(),
                what: "T-003".into(),
                priority: Priority::Path,
                unblocks: 2,
                waited_ms: 1_500,
            }],
        }],
        rate: Some(Rate { provider: "deepseek".into(), rps: 4.0, max_rps: 8.0 }),
        gate: GateView {
            columns: vec!["Unit".into(), "Audit lens".into()],
            rows: vec![GateRow {
                task: "T-002".into(),
                title: "Receipts".into(),
                checks: vec![CheckState::Pass, CheckState::Fail],
                result: GateState::SentBack,
                at: Some(NOW - 120_000),
                position: None,
                reason: "contract test billing/invoice.spec failed".into(),
            }],
            merged_today: 5,
            sent_back_today: 1,
        },
    }
}

fn task_detail() -> TaskDetail {
    TaskDetail {
        row: task_row(),
        description: "Receipts, well".into(),
        contract: "A receipt lists items and tax.".into(),
        done_test: "cargo test -p demo receipts".into(),
        files: vec!["src/receipts/**".into()],
        lease_mode: LeaseMode::Serial,
        reads: vec!["docs/billing.md".into()],
        exclusive: vec!["resource:db".into()],
        actual_files: vec!["src/receipts/a.py".into()],
        lease_rev: 1,
        base_sha: "1a2b3c4d5e6f".into(),
        worktree: "task/T-002 on w-01".into(),
        history: vec![HistoryLine { at: NOW - 360_000, text: "Claimed by builder-01.".into() }],
        result: Some(StatusBlock {
            summary: "receipts".into(),
            done: "the page".into(),
            next: "none".into(),
            blockers: "one failing test".into(),
            confidence: Some("high".into()),
            tests: "12 passed, 1 failed".into(),
        }),
        tests: Some(TestCounts { passed: 12, failed: 1 }),
        preflight: None,
        parent: String::new(),
        helpers: Vec::new(),
    }
}

fn fleet() -> FleetData {
    let (caps, load) = (capabilities(), load());
    let enrolled = WorkerRow {
        id: "w-01".into(),
        name: "worker-01".into(),
        cert_fingerprint: "sha256:0123456789abcdef".into(),
        token_id: "tok-01".into(),
        enrolled_at: NOW - 86_400_000,
        last_seen_at: Some(NOW - 1_000),
        state: WorkerState::Online,
        address: Some("10.0.0.2:9443".into()),
        capabilities: serde_json::to_value(&caps).unwrap(),
        load: serde_json::to_value(load).unwrap(),
        revoked: false,
        draining: false,
        renewed_at: None,
    };
    let live = LiveWorker {
        id: "w-01".into(),
        name: "worker-01".into(),
        address: "10.0.0.2:9443".into(),
        connected_secs: 600,
        last_heartbeat_secs: 2,
        draining: false,
        capabilities: caps,
        load,
    };
    let (sha256, build) = ("ab".repeat(32), 1_766_390_000);
    let release = Release {
        version: "0.1.0".into(),
        commit: "68313bb".into(),
        build,
        target: "x86_64-unknown-linux-gnu".into(),
        sha256: sha256.clone(),
        size: 98_000_000,
    };
    let rollout = Rollout {
        id: "000001".into(),
        state: RolloutState::Running,
        version: "0.1.0".into(),
        commit: "68313bb".into(),
        build,
        sha256,
        started_at: NOW - 60_000,
        ended_at: None,
        workers: vec![RolloutWorker {
            id: "w-01".into(),
            state: WorkerUpdate::Updating,
            text: "Downloading: 12 of 98 MB".into(),
        }],
    };
    FleetData {
        workers: FleetWorkers { enrolled: vec![enrolled], live: vec![live] },
        tokens: vec![token("tok-01")],
        updates: Updates { key: true, releases: vec![release], rollout: Some(rollout) },
    }
}

fn providers() -> ProvidersPage {
    let spend = Spend {
        provider: "deepseek".into(),
        day: "2026-12-20".into(),
        dollars: 4.2,
        target: 3.0,
        cap: 5.0,
        balance: Some(20.0),
        balance_shared: true,
        balance_floor: Some(15.0),
        state: SpendState::Warn,
    };
    ProvidersPage {
        accounts: vec![Account {
            id: "deepseek".into(),
            providers: vec!["deepseek".into()],
            burst: 2,
            limiter: Some(LimiterSnapshot {
                provider: "deepseek".into(),
                in_use: 2,
                in_use_control: 1,
                max_concurrency: 4,
                reserve_for_control: 1,
                queued_control: 0,
                queued_bulk: 1,
                rps: 4.0,
                max_rps: 8.0,
                tpm_available: 50_000.0,
                max_tpm: 500_000,
                paused_ms: 0,
                requests: 120,
                rate_limited: 2,
                tokens_used: 90_000,
                bound: Some(Bound::Concurrency),
                last_cut: Some(RateCut { from_rps: 8.0, to_rps: 4.0, secs_ago: 30.0 }),
            }),
            pool: Some(PoolView {
                in_use: 1,
                total: 4,
                waiting: WaitingCounts { control: 0, path: 1, normal: 0, improve: 1 },
                longest_wait_ms: 1_500,
            }),
            history: vec![RatePoint { at: NOW, rps: 4.0, used_rps: 3.2, rate_limited: 0 }],
            shares: Vec::new(),
        }],
        providers: vec![ProviderView {
            id: "deepseek".into(),
            account: "deepseek".into(),
            host: "api.deepseek.com".into(),
            api_key_env: Some("DEEPSEEK_API_KEY".into()),
            ready: true,
            lane: Lane::Bulk,
            model: "deepseek-chat".into(),
            fast_model: None,
            context_window: 128_000,
            max_tokens: 4_096,
            breaker: Some(BreakerSnapshot { provider: "deepseek".into(), open: false, turns: 100, bad: 3 }),
            keys: Vec::new(),
        }],
        roles: vec![
            RoleView {
                role: ModelRole::Overseer,
                main: Some(ModelRef { provider: "deepseek".into(), model: "deepseek-chat".into() }),
                fallback: None,
                rescue: None,
                state: RoleState::Ok,
            },
            RoleView {
                role: ModelRole::Worker,
                main: Some(ModelRef { provider: "deepseek".into(), model: "deepseek-chat".into() }),
                fallback: None,
                rescue: Some(ModelRef { provider: "deepseek".into(), model: "deepseek-reasoner".into() }),
                state: RoleState::Moved,
            },
        ],
        spend: vec![SpendView { spend, balance_checked_at: Some(NOW - 10_000) }],
        bad_turns: BadTurns {
            today: 2,
            kinds: vec![BadKindCount { label: "empty reply".into(), n: 2 }],
            fixed: 1,
            parked: 0,
        },
        ladder: LadderView { max_retries: 5, filter_streak: 3 },
        breaker: BreakerView { window_secs: 300, threshold: 0.5, min_turns: 10, probe_every_secs: 60 },
        oversight: Oversight {
            rules: Rules { stall_mins: 25, repeats: 3 },
            lenses: vec!["progress", "quality"],
            votes_to_pause: 2,
            review_every_mins: 60,
            today: WatchToday { flags: 4, pauses: 1 },
        },
        usage_by_role: Vec::new(),
        usage_by_project: Vec::new(),
    }
}

fn network() -> NetworkPage {
    NetworkPage {
        enforced: true,
        profiles: vec![
            NetworkProfile {
                name: "builders".into(),
                kind: ProfileKind::Allowlist,
                description: String::new(),
                hosts: vec!["pypi.org".into(), "registry.npmjs.org".into()],
                clusters: vec!["store".into()],
                agents: 2,
                blocked_hour: Some(3),
            },
            NetworkProfile {
                name: "direct".into(),
                kind: ProfileKind::Direct,
                description: "the worker's own connection, unfiltered".into(),
                hosts: Vec::new(),
                clusters: Vec::new(),
                agents: 0,
                blocked_hour: Some(0),
            },
            NetworkProfile {
                name: "offline".into(),
                kind: ProfileKind::Offline,
                description: "no network at all".into(),
                hosts: Vec::new(),
                clusters: Vec::new(),
                agents: 0,
                blocked_hour: Some(0),
            },
        ],
        clusters: vec![NetworkCluster {
            id: "store".into(),
            name: "Storefront".into(),
            agents: 2,
            profile: "builders".into(),
        }],
        blocked: vec![BlockedRequest {
            id: "exec-1:1".into(),
            at: NOW - 60_000,
            agent: "builder-01".into(),
            profile: "builders".into(),
            host: "example.com".into(),
            port: 443,
        }],
        always_blocked: vec!["loopback and the worker's own addresses".into()],
    }
}

fn improve() -> ImprovePage {
    ImprovePage {
        playbooks: vec![PlaybookInfo {
            name: "build-web".into(),
            live: "1a2b3c4d".into(),
            clusters: vec!["Storefront".into()],
            versions: vec![PlaybookVersion {
                hash: "1a2b3c4d".into(),
                at: NOW - 3_600_000,
                tokens: 350,
                note: "from andaime.toml".into(),
            }],
        }],
    }
}

fn playbook_text() -> PlaybookText {
    PlaybookText { name: "build-web".into(), hash: "1a2b3c4d".into(), text: "Build it well.\n".into() }
}

fn skill() -> SkillInfo {
    SkillInfo {
        name: "databases".into(),
        about: "Tables, migrations and queries. For any change to what is stored.".into(),
        own: false,
        comes: Comes::Files,
        patterns: vec!["*.sql".into(), "db/**".into()],
        version: "0a1b2c3d".into(),
        parts: vec!["locks".into()],
        went: Went { tasks: 44, opened: 6, landed: 31, sent_back: 12, last_at: Some(NOW - 600_000) },
    }
}

fn skills_page() -> SkillsPage {
    let unused = SkillInfo {
        name: "ledgers".into(),
        about: "How this project counts.".into(),
        own: true,
        comes: Comes::Asked,
        patterns: Vec::new(),
        version: "4e5f6a7b".into(),
        parts: Vec::new(),
        went: Went::default(),
    };
    SkillsPage { at: NOW - 30_000, projects: 2, skills: vec![skill(), unused] }
}

fn skill_detail() -> SkillDetail {
    SkillDetail {
        skill: skill(),
        text: "# Databases\n\nCount the rows first.\n\n## More\n\n- `references/locks.md`: who waits".into(),
        parts: vec![Part { name: "locks".into(), text: "# Locks\n\nAdd the column empty.".into() }],
        versions: vec![SkillVersion { version: "0a1b2c3d".into(), went: skill().went }],
        recent: vec![SkillWork {
            project: "demo".into(),
            id: "T-012".into(),
            title: "Count the orders".into(),
            state: TaskState::Merged,
            at: NOW - 600_000,
            opened: true,
            sent_back: false,
        }],
    }
}

fn settings() -> SettingsPage {
    SettingsPage {
        run: RunView {
            project: "demo".into(),
            goal: "a small shop".into(),
            done_test: Some("cargo test -p demo".into()),
            checks: vec![Check {
                name: "Unit".into(),
                command: "cargo test -p demo".into(),
                timeout_secs: 600,
                ..Check::default()
            }],
        },
        budget: vec![Spend {
            provider: "deepseek".into(),
            day: "2026-12-20".into(),
            dollars: 4.2,
            target: 3.0,
            cap: 5.0,
            balance: Some(20.0),
            balance_shared: true,
            balance_floor: Some(15.0),
            state: SpendState::Warn,
        }],
        roles: vec![
            RoleModels {
                role: ModelRole::Overseer,
                main: Some(ModelRef { provider: "deepseek".into(), model: "deepseek-chat".into() }),
                fallback: None,
                rescue: None,
            },
            RoleModels { role: ModelRole::Desk, main: None, fallback: None, rescue: None },
            RoleModels { role: ModelRole::Master, main: None, fallback: None, rescue: None },
            RoleModels { role: ModelRole::Watchdog, main: None, fallback: None, rescue: None },
            RoleModels {
                role: ModelRole::Worker,
                main: Some(ModelRef { provider: "deepseek".into(), model: "deepseek-chat".into() }),
                fallback: None,
                rescue: Some(ModelRef { provider: "deepseek".into(), model: "deepseek-reasoner".into() }),
            },
        ],
        search: SearchView {
            first_host: "own.search.example".into(),
            first_api_key_env: Some("OWN_SEARCH_KEY".into()),
            first_api_key_set: true,
            searxng_host: "search.example".into(),
            searxng_api_key_env: Some("SEARXNG_API_KEY".into()),
            searxng_api_key_set: true,
            brave_configured: false,
        },
        web_proxy: WebProxySummary {
            configured: true,
            host: Some("proxy.example".into()),
            port: Some(8080),
            env: Some("ANDAIME_WEB_PROXY_URL".into()),
            session_ttl_secs: 600,
        },
        tokens: vec![token("tok-01")],
    }
}

fn transcript() -> Transcript {
    let mut live = LiveTurn::new(2, NOW - 2_000);
    live.apply(&StreamEvent::ReasoningDelta { text: "Checking the failing test.".into() });
    live.apply(&StreamEvent::TextDelta { text: "Running the suite.".into() });
    live.apply(&StreamEvent::ToolCallStart { index: 0, id: "c2".into(), name: "shell".into() });
    live.apply(&StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"command":"cargo test"}"#.into() });
    let entry = |seq: i64, at: Option<i64>, role: EntryRole, title: &str, folded: bool, text: &str| Entry {
        seq,
        at,
        role,
        title: title.into(),
        folded,
        text: text.into(),
        reasoning: None,
        calls: Vec::new(),
        call_id: None,
        tool: None,
        pictures: Vec::new(),
    };
    Transcript {
        agent: "builder-01".into(),
        role: "Builder".into(),
        session: 2,
        kind: "task".into(),
        task: Some("T-001".into()),
        state: AgentState::Thinking,
        doing: "Running the suite (0m 05s)".into(),
        mid_turn: true,
        ended: String::new(),
        started_at: Some(NOW - 300_000),
        skipped: 0,
        entries: vec![
            entry(-1, None, EntryRole::System, "System prompt", true, "You are a builder."),
            entry(0, Some(NOW - 300_000), EntryRole::User, "Task packet", true, "Build the checkout page."),
            Entry {
                reasoning: Some("Read the test first.".into()),
                calls: vec![CallEntry {
                    id: "c1".into(),
                    name: "shell".into(),
                    arguments: r#"{"command":"pwd"}"#.into(),
                }],
                ..entry(1, Some(NOW - 295_000), EntryRole::Assistant, "", false, "Let me check.")
            },
            Entry {
                call_id: Some("c1".into()),
                tool: Some("shell".into()),
                pictures: vec![PictureEntry {
                    file: format!("{}.jpg", "0a".repeat(32)),
                    label: "/checkout at 375 px, light".into(),
                }],
                ..entry(2, Some(NOW - 294_000), EntryRole::Tool, "", false, "/workspace/task")
            },
        ],
        live: Some(live),
    }
}

fn worker_window() -> WorkerWindow {
    WorkerWindow {
        id: "w-01".into(),
        name: "worker-01".into(),
        state: "online",
        facts: vec![
            "linux x86_64".into(),
            "8 CPUs".into(),
            "16 GB".into(),
            "4 slots".into(),
            "container".into(),
            "sandboxes".into(),
            "heavy".into(),
        ],
        running: 2,
        slots: 4,
        agents: vec![WorkerAgent {
            id: "builder-01".into(),
            role: "Builder".into(),
            state: AgentState::Tool,
            doing: "cargo test -p demo (0m 12s)".into(),
            task: Some("T-001".into()),
            task_title: "Checkout page".into(),
            since: Some(NOW - 300_000),
        }],
    }
}

/// The page of all projects, and a change of every kind.
fn all_work() -> Value {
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

fn live_frames() -> Value {
    // As the socket sends them, so the panel's test reads the controller's own names.
    let sent = |frame: String| serde_json::from_str::<Value>(&frame).unwrap();
    let unreadable = "internal error; see the controller's log";
    json!({
        "watch_error": sent(watch_error_frame("demo", "no such project", 404)),
        "page_error": sent(page_error_frame("demo", "tasks", None, unreadable, 500)),
        "detail_error": sent(page_error_frame("demo", "tasks", Some("T-404"), "no such task", 404)),
        "subscription_error": {
            "type": "subscription_error", "id": "agent:nobody",
            "error": "no such agent", "status": 404
        },
        "response_ok": {"type": "response", "id": "r1", "ok": true, "data": {"status": {}}},
        "response_error": {"type": "response", "id": "r2", "ok": false, "error": "no such agent", "status": 404},
    })
}

fn golden(name: &str, value: &Value) {
    let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("contracts").join(name);
    let text = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
    if std::env::var_os("UPDATE_CONTRACTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &text).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(
        committed.trim_end(),
        text.trim_end(),
        "{} drifted from the Rust serialization; regenerate with UPDATE_CONTRACTS=1 cargo test -p andaime-controller --test contract",
        path.display()
    );
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

#[test]
fn the_contract_fixtures_match_the_rust_serialization() {
    golden("overview.json", &to_value(&overview()));
    golden("progress.json", &to_value(&progress()));
    golden("findings.json", &to_value(&sample("docs/findings/a.jsonl", FINDINGS, &Ask::default())));
    golden("agents_page.json", &to_value(&agents_page()));
    golden("agent_detail.json", &to_value(&agent_detail()));
    golden("tasks_page.json", &to_value(&tasks_page()));
    golden("task_detail.json", &to_value(&task_detail()));
    golden("fleet.json", &to_value(&fleet()));
    golden("providers.json", &to_value(&providers()));
    golden("network.json", &to_value(&network()));
    golden("improve.json", &to_value(&improve()));
    golden("playbook_text.json", &to_value(&playbook_text()));
    golden("settings.json", &to_value(&settings()));
    golden("skills_page.json", &to_value(&skills_page()));
    golden("skill_detail.json", &to_value(&skill_detail()));
    golden("transcript.json", &to_value(&transcript()));
    golden("worker_window.json", &to_value(&worker_window()));
    golden("live.json", &live_frames());
    golden("all.json", &all_work());
}
