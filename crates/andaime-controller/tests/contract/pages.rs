//! Samples of the pages of providers, network, playbooks, findings, skills and settings.

use crate::fleet::token;
use crate::golden::NOW;
use andaime_agent::BreakerSnapshot;
use andaime_controller::config::{ModelRef, RateScope, WebProxySummary};
use andaime_controller::pages::history::RatePoint;
use andaime_controller::pages::improve::{ImprovePage, PlaybookInfo, PlaybookText, PlaybookVersion};
use andaime_controller::pages::network::{BlockedRequest, NetworkCluster, NetworkPage, NetworkProfile, ProfileKind};
use andaime_controller::pages::providers::{
    Account, BreakerView, KeyView, LadderView, Oversight, PoolView, ProviderView, ProvidersPage, RoleState, RoleView,
    Rules, SpendView, WaitingCounts, WatchToday,
};
use andaime_controller::pages::settings::{RoleModels, RunView, SearchView, SettingsPage};
use andaime_controller::pages::skills::{
    Comes, Part, SkillDetail, SkillInfo, SkillVersion, SkillWork, SkillsPage, Went,
};
use andaime_controller::run::api::{BadKindCount, BadTurns};
use andaime_controller::run::{Check, ModelRole, Spend, SpendState};
use andaime_provider::{Bound, Lane, LimiterSnapshot, RateCut};
use andaime_store::TaskState;

/// Three findings that differ in what they have, and a line that cannot be read.
pub(super) const FINDINGS: &str = r#"{"id": "a", "title": "The cart forgets", "state": "found", "at": "2026-12-10"}
{"id": "b", "title": "Prices round up", "group": "Checkout", "result": "wrong", "state": "confirmed", "how": ["tried twice"], "proof": "0.995 becomes 1.00", "links": ["https://example.org/b"], "at": "2026-12-11", "seen": {"count": 1200, "of": "version", "noun": "shops", "query": "shop 1.2", "at": "2026-12-11", "link": "https://search.example.org/?q=1"}}
{"id": "c", "title": "Stock below zero", "state": "confirmed", "at": "2026-12-12T10:00Z", "seen": {"count": 7, "of": "model", "query": "stock", "at": "2026-12-11"}}
{"id": "d"}"#;

pub(super) fn providers() -> ProvidersPage {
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
    let limiter = LimiterSnapshot {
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
    };
    ProvidersPage {
        accounts: vec![Account {
            id: "deepseek".into(),
            providers: vec!["deepseek".into()],
            burst: 2,
            limiter: Some(limiter.clone()),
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
            send_reasoning: false,
            sends_reasoning: true,
            keys: vec![
                KeyView {
                    id: "k1".into(),
                    api_key_env: Some("DEEPSEEK_API_KEY".into()),
                    host: "api.deepseek.com".into(),
                    rate_scope: RateScope::Key,
                    billing_account: "deepseek".into(),
                    streams: 2,
                    weight: 1,
                    enabled: true,
                    ready: true,
                    quarantined: false,
                    in_use: 2,
                    limiter: Some(LimiterSnapshot { provider: "deepseek/k1".into(), ..limiter }),
                    sends_reasoning: true,
                },
                KeyView {
                    id: "k2".into(),
                    api_key_env: Some("DEEPSEEK_API_KEY_2".into()),
                    host: "api.deepseek.com".into(),
                    rate_scope: RateScope::Key,
                    billing_account: "deepseek".into(),
                    streams: 2,
                    weight: 2,
                    enabled: false,
                    ready: false,
                    quarantined: false,
                    in_use: 0,
                    limiter: None,
                    sends_reasoning: true,
                },
            ],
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

pub(super) fn network() -> NetworkPage {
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

pub(super) fn improve() -> ImprovePage {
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

pub(super) fn playbook_text() -> PlaybookText {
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

pub(super) fn skills_page() -> SkillsPage {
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

pub(super) fn skill_detail() -> SkillDetail {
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

pub(super) fn settings() -> SettingsPage {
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
