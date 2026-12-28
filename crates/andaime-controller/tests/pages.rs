//! The Fleet, Providers and limits, Network, Playbooks and improve, Skills and Settings pages over
//! loopback: every answer (real, without a run, and the demo's) checked against the panel's
//! schemas (`panel/src/schema.ts`, mirrored below), sign-in required, and the live socket's
//! pushes of the watched page. The Overview's mesh is checked here too.
//!
//! Nothing here sleeps to wait: waits follow messages, under a generous timeout that only fires
//! when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::config::{Config, Env};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::OverviewSource;
use andaime_controller::pages::Pages;
use andaime_controller::panel::{self, PanelState};
use andaime_controller::run::budget::{Budget, Clock, SystemClock, utc_day};
use andaime_controller::run::model_hub::ModelHub;
use andaime_controller::run::models::ProviderModels;
use andaime_controller::run::tie::Tie;
use andaime_controller::run::{Models, RunCtx, RunEvent};
use andaime_controller::serve::{self, ServeLimits};
use andaime_core::{Usage, UsageRole};
use andaime_provider::Limiter;
use andaime_store::{AgentState, Level, NewAgent, NewEvent, NewTask, Store, TaskData, TaskState};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(30);
/// The deepseek key: no answer may contain it.
const KEY: &str = "sk-t2-pages-secret";

// ---- the panel's schemas (panel/src/schema.ts) -------------------------------------------------

/// A schema as `panel/src/schema.ts` writes them.
#[derive(Clone)]
enum S {
    Str,
    Num,
    Bool,
    Nullable(Box<S>),
    Optional(Box<S>),
    Array(Box<S>),
    OneOf(&'static [&'static str]),
    Object(Vec<(&'static str, S)>),
}

fn null(s: S) -> S {
    S::Nullable(Box::new(s))
}
fn opt(s: S) -> S {
    S::Optional(Box::new(s))
}
fn arr(s: S) -> S {
    S::Array(Box::new(s))
}
fn obj(fields: &[(&'static str, S)]) -> S {
    S::Object(fields.to_vec())
}

/// Panics naming the first value that does not match, as the panel's `check` throws.
fn check(v: Option<&Value>, s: &S, path: &str) {
    match s {
        S::Optional(inner) => {
            if v.is_some() {
                check(v, inner, path);
            }
        }
        S::Nullable(inner) => {
            if v != Some(&Value::Null) {
                check(v, inner, path);
            }
        }
        S::Str => assert!(v.is_some_and(Value::is_string), "{path}: expected a string, got {v:?}"),
        S::Num => {
            assert!(v.and_then(Value::as_f64).is_some_and(f64::is_finite), "{path}: expected a number, got {v:?}");
        }
        S::Bool => assert!(v.is_some_and(Value::is_boolean), "{path}: expected a boolean, got {v:?}"),
        S::OneOf(values) => {
            let s = v.and_then(Value::as_str);
            assert!(s.is_some_and(|s| values.contains(&s)), "{path}: expected one of {values:?}, got {v:?}");
        }
        S::Array(item) => {
            let items = v.and_then(Value::as_array).unwrap_or_else(|| panic!("{path}: expected an array, got {v:?}"));
            for (i, x) in items.iter().enumerate() {
                check(Some(x), item, &format!("{path}[{i}]"));
            }
        }
        S::Object(fields) => {
            assert!(v.is_some_and(Value::is_object), "{path}: expected an object, got {v:?}");
            let v = v.unwrap();
            for (key, sub) in fields {
                check(v.get(*key), sub, &format!("{path}.{key}"));
            }
        }
    }
}

fn valid(v: &Value, s: &S) {
    check(Some(v), s, "$");
}

fn model_ref() -> S {
    null(obj(&[("provider", S::Str), ("model", S::Str)]))
}

fn token_row() -> S {
    obj(&[
        ("id", S::Str),
        ("label", S::Str),
        ("created_at", S::Num),
        ("expires_at", S::Num),
        ("max_uses", S::Num),
        ("uses", S::Num),
        ("revoked", S::Bool),
    ])
}

fn capabilities() -> S {
    obj(&[
        ("os", S::Str),
        ("arch", S::Str),
        ("hostname", S::Str),
        ("cpus", S::Num),
        ("memory_mb", S::Num),
        ("disk_free_mb", S::Num),
        ("isolation", S::OneOf(&["host", "vm", "container"])),
        ("tools", arr(S::Str)),
        ("labels", arr(S::Str)),
        ("slots", S::Num),
        ("sandbox", opt(obj(&[("ready", S::Bool), ("image", S::Str), ("docker", S::Str), ("problem", opt(S::Str))]))),
        (
            "build",
            opt(obj(&[
                ("version", S::Str),
                ("commit", S::Str),
                ("build", S::Num),
                ("target", S::Str),
                ("updates", S::Bool),
            ])),
        ),
    ])
}

fn load() -> S {
    obj(&[("running", opt(S::Num)), ("load_avg_1m", opt(S::Num)), ("memory_used_mb", opt(S::Num))])
}

fn workers_schema() -> S {
    obj(&[
        (
            "enrolled",
            arr(obj(&[
                ("id", S::Str),
                ("name", S::Str),
                ("cert_fingerprint", S::Str),
                ("token_id", S::Str),
                ("enrolled_at", S::Num),
                ("last_seen_at", null(S::Num)),
                ("state", S::OneOf(&["online", "offline", "draining", "drained"])),
                ("address", null(S::Str)),
                ("capabilities", capabilities()),
                ("load", load()),
                ("revoked", S::Bool),
                ("draining", S::Bool),
            ])),
        ),
        (
            "live",
            arr(obj(&[
                ("id", S::Str),
                ("name", S::Str),
                ("address", S::Str),
                ("connected_secs", S::Num),
                ("last_heartbeat_secs", S::Num),
                ("draining", S::Bool),
                ("capabilities", capabilities()),
                ("load", load()),
            ])),
        ),
    ])
}

fn fleet_schema() -> S {
    obj(&[("workers", workers_schema()), ("tokens", arr(token_row())), ("updates", updates_schema())])
}

fn updates_schema() -> S {
    let release = obj(&[
        ("version", S::Str),
        ("commit", S::Str),
        ("build", S::Num),
        ("target", S::Str),
        ("sha256", S::Str),
        ("size", S::Num),
    ]);
    let worker = obj(&[
        ("id", S::Str),
        ("state", S::OneOf(&["waiting", "updating", "done", "failed", "skipped"])),
        ("text", S::Str),
    ]);
    let rollout = obj(&[
        ("id", S::Str),
        ("state", S::OneOf(&["running", "stopping", "done", "stopped", "failed"])),
        ("version", S::Str),
        ("commit", S::Str),
        ("build", S::Num),
        ("sha256", S::Str),
        ("started_at", S::Num),
        ("ended_at", null(S::Num)),
        ("workers", arr(worker)),
    ]);
    obj(&[("key", S::Bool), ("releases", arr(release)), ("rollout", null(rollout))])
}

fn providers_schema() -> S {
    let limiter = obj(&[
        ("provider", S::Str),
        ("in_use", S::Num),
        ("in_use_control", S::Num),
        ("max_concurrency", S::Num),
        ("reserve_for_control", S::Num),
        ("queued_control", S::Num),
        ("queued_bulk", S::Num),
        ("rps", S::Num),
        ("max_rps", S::Num),
        ("tpm_available", S::Num),
        ("max_tpm", S::Num),
        ("paused_ms", S::Num),
        ("requests", S::Num),
        ("rate_limited", S::Num),
        ("tokens_used", S::Num),
        ("bound", null(S::OneOf(&["concurrency", "request_rate", "tokens", "paused"]))),
        ("last_cut", null(obj(&[("from_rps", S::Num), ("to_rps", S::Num), ("secs_ago", S::Num)]))),
    ]);
    let pool = obj(&[
        ("in_use", S::Num),
        ("total", S::Num),
        ("waiting", obj(&[("control", S::Num), ("path", S::Num), ("normal", S::Num), ("improve", S::Num)])),
        ("longest_wait_ms", S::Num),
    ]);
    obj(&[
        (
            "accounts",
            arr(obj(&[
                ("id", S::Str),
                ("providers", arr(S::Str)),
                ("burst", S::Num),
                ("limiter", null(limiter)),
                ("pool", null(pool)),
                (
                    "history",
                    arr(obj(&[("at", S::Num), ("rps", S::Num), ("used_rps", S::Num), ("rate_limited", S::Num)])),
                ),
                (
                    "shares",
                    opt(arr(obj(&[("project", S::Str), ("weight", S::Num), ("in_use", S::Num), ("waiting", S::Num)]))),
                ),
            ])),
        ),
        (
            "providers",
            arr(obj(&[
                ("id", S::Str),
                ("account", S::Str),
                ("host", S::Str),
                ("api_key_env", null(S::Str)),
                ("ready", S::Bool),
                ("lane", S::OneOf(&["control", "bulk"])),
                ("model", S::Str),
                ("fast_model", null(S::Str)),
                ("context_window", S::Num),
                ("max_tokens", S::Num),
                ("breaker", null(obj(&[("provider", S::Str), ("open", S::Bool), ("turns", S::Num), ("bad", S::Num)]))),
            ])),
        ),
        (
            "roles",
            arr(obj(&[
                ("role", S::OneOf(&["overseer", "desk", "master", "watchdog", "worker"])),
                ("main", model_ref()),
                ("fallback", model_ref()),
                ("rescue", model_ref()),
                ("state", S::OneOf(&["ok", "moved", "over_budget", "not_configured"])),
            ])),
        ),
        (
            "spend",
            arr(obj(&[
                ("provider", S::Str),
                ("day", S::Str),
                ("dollars", S::Num),
                ("target", S::Num),
                ("cap", S::Num),
                ("balance", null(S::Num)),
                ("balance_shared", opt(S::Bool)),
                ("balance_floor", opt(S::Num)),
                ("balance_checked_at", null(S::Num)),
                ("state", S::OneOf(&["normal", "warn", "capped"])),
            ])),
        ),
        (
            "bad_turns",
            obj(&[
                ("today", S::Num),
                ("kinds", arr(obj(&[("label", S::Str), ("n", S::Num)]))),
                ("fixed", S::Num),
                ("parked", S::Num),
            ]),
        ),
        ("ladder", obj(&[("max_retries", S::Num), ("filter_streak", S::Num)])),
        (
            "breaker",
            obj(&[("window_secs", S::Num), ("threshold", S::Num), ("min_turns", S::Num), ("probe_every_secs", S::Num)]),
        ),
        (
            "oversight",
            obj(&[
                ("rules", obj(&[("stall_mins", S::Num), ("repeats", S::Num)])),
                ("lenses", arr(S::Str)),
                ("votes_to_pause", S::Num),
                ("review_every_mins", S::Num),
                ("today", obj(&[("flags", S::Num), ("pauses", S::Num)])),
            ]),
        ),
        ("usage_by_role", opt(arr(usage_schema("role")))),
        ("usage_by_project", opt(arr(usage_schema("project")))),
    ])
}

/// `run::usage::RoleUsage` and `ProjectUsage`: optional in the answers that carry them, which the
/// panel does not show yet.
fn usage_schema(whose: &'static str) -> S {
    obj(&[
        (whose, S::Str),
        ("requests", S::Num),
        ("input", S::Num),
        ("cached", S::Num),
        ("output", S::Num),
        ("dollars", null(S::Num)),
    ])
}

fn network_schema() -> S {
    obj(&[
        ("enforced", S::Bool),
        (
            "profiles",
            arr(obj(&[
                ("name", S::Str),
                ("kind", S::OneOf(&["direct", "allowlist", "offline"])),
                ("description", S::Str),
                ("hosts", arr(S::Str)),
                ("clusters", arr(S::Str)),
                ("agents", S::Num),
                ("blocked_hour", null(S::Num)),
            ])),
        ),
        ("clusters", arr(obj(&[("id", S::Str), ("name", S::Str), ("agents", S::Num), ("profile", S::Str)]))),
        (
            "blocked",
            arr(obj(&[
                ("id", S::Str),
                ("at", S::Num),
                ("agent", S::Str),
                ("profile", S::Str),
                ("host", S::Str),
                ("port", S::Num),
            ])),
        ),
        ("always_blocked", arr(S::Str)),
    ])
}

fn improve_schema() -> S {
    obj(&[(
        "playbooks",
        arr(obj(&[
            ("name", S::Str),
            ("live", S::Str),
            ("clusters", arr(S::Str)),
            ("versions", arr(obj(&[("hash", S::Str), ("at", S::Num), ("tokens", S::Num), ("note", S::Str)]))),
        ])),
    )])
}

fn playbook_text_schema() -> S {
    obj(&[("name", S::Str), ("hash", S::Str), ("text", S::Str)])
}

fn went() -> S {
    obj(&[("tasks", S::Num), ("opened", S::Num), ("landed", S::Num), ("sent_back", S::Num), ("last_at", null(S::Num))])
}

fn skill_schema() -> S {
    obj(&[
        ("name", S::Str),
        ("about", S::Str),
        ("own", S::Bool),
        ("comes", S::OneOf(&["pages", "programs", "research", "files", "asked"])),
        ("patterns", arr(S::Str)),
        ("version", S::Str),
        ("parts", arr(S::Str)),
        ("went", went()),
    ])
}

fn skills_schema() -> S {
    obj(&[("at", S::Num), ("projects", S::Num), ("skills", arr(skill_schema()))])
}

fn skill_detail_schema() -> S {
    obj(&[
        ("skill", skill_schema()),
        ("text", S::Str),
        ("parts", arr(obj(&[("name", S::Str), ("text", S::Str)]))),
        ("versions", arr(obj(&[("version", S::Str), ("went", went())]))),
        (
            "recent",
            arr(obj(&[
                ("project", S::Str),
                ("id", S::Str),
                ("title", S::Str),
                ("state", S::Str),
                ("at", S::Num),
                ("opened", S::Bool),
                ("sent_back", S::Bool),
            ])),
        ),
    ])
}

fn settings_schema() -> S {
    obj(&[
        (
            "run",
            obj(&[
                ("project", S::Str),
                ("goal", S::Str),
                ("done_test", null(S::Str)),
                ("checks", arr(obj(&[("name", S::Str), ("command", S::Str), ("timeout_secs", S::Num)]))),
            ]),
        ),
        (
            "budget",
            arr(obj(&[
                ("provider", S::Str),
                ("day", S::Str),
                ("dollars", S::Num),
                ("target", S::Num),
                ("cap", S::Num),
                ("balance", null(S::Num)),
                ("balance_shared", opt(S::Bool)),
                ("balance_floor", opt(S::Num)),
                ("state", S::OneOf(&["normal", "warn", "capped"])),
            ])),
        ),
        (
            "roles",
            arr(obj(&[
                ("role", S::OneOf(&["overseer", "desk", "master", "watchdog", "worker"])),
                ("main", model_ref()),
                ("fallback", model_ref()),
                ("rescue", model_ref()),
            ])),
        ),
        (
            "search",
            obj(&[
                ("first_host", S::Str),
                ("first_api_key_env", null(S::Str)),
                ("first_api_key_set", S::Bool),
                ("searxng_host", S::Str),
                ("searxng_api_key_env", null(S::Str)),
                ("searxng_api_key_set", S::Bool),
                ("brave_configured", S::Bool),
            ]),
        ),
        ("tokens", arr(token_row())),
    ])
}

/// `Overview.mesh` (the Cortex mesh's `MESH_SCHEMA`).
fn mesh_schema() -> S {
    let handoff = obj(&[
        ("seq", S::Num),
        ("kind", S::OneOf(&["dispatch", "tool", "result", "finish", "escalate", "review"])),
        ("agent", null(S::Str)),
        ("master", null(S::Num)),
        ("worker", null(S::Str)),
        ("at", S::Num),
    ]);
    obj(&[
        (
            "agents",
            arr(obj(&[
                ("id", S::Str),
                ("cluster_id", S::Str),
                ("state", S::OneOf(&["thinking", "tool", "queued", "paused", "idle", "stopped"])),
                ("worker", null(S::Str)),
                ("task", null(S::Str)),
                ("reason", opt(S::Str)),
            ])),
        ),
        ("workers", arr(S::Str)),
        ("handoffs", opt(arr(handoff))),
    ])
}

// ---- the rig -----------------------------------------------------------------------------------

const CONFIG: &str = r#"
    [project]
    name = "shop"
    goal = "a shop with a checkout"
    done_test = "make e2e"
    review_every_mins = 15
    [[project.checks]]
    name = "Unit"
    command = "cargo test"
    timeout_secs = 600

    [[clusters]]
    id = "store"
    name = "Storefront"
    network_profile = "builders"
    playbook = "build-web.md"
    agents = 2
    [[clusters]]
    id = "bill"
    name = "Billing"
    network_profile = "builders"
    playbook = "build-web.md"
    [[clusters]]
    id = "audit"
    name = "Audit"
    master = "audit"
    network_profile = "offline"

    [network.profiles.builders]
    kind = "allowlist"
    hosts = ["pypi.org"]

    [providers.deepseek]
    base_url_env = "T2_PAGES_DS_URL"
    api_key_env = "T2_PAGES_DS_KEY"
    model = "deepseek-v4-pro"
    fast_model = "deepseek-flash"
    lane = "control"
    streams = 4
    context_window = 128000
    max_tokens = 16000
    [providers.deepseek.prices]
    input_cache_hit = 0.1
    input_cache_miss = 1.0
    output = 2.0

    [providers.driftwood]
    base_url = "http://127.0.0.1:9/v1"
    model = "qwen-3.8-max"
    streams = 24
    context_window = 50000
    max_tokens = 8000
    [providers.driftwood.limits]
    max_rps = 2.5
    burst = 0

    [providers.driftwood2]
    base_url = "http://127.0.0.1:9/v1"
    model = "qwen-4-max"
    account = "driftwood"
    streams = 24
    context_window = 50000
    max_tokens = 8000
    [providers.driftwood2.limits]
    max_rps = 2.5
    burst = 0

    [providers.spare]
    base_url_env = "T2_PAGES_SPARE_URL"
    model = "spare-1"

    [budget.deepseek]
    target_dollars_per_day = 2.0
    cap_dollars_per_day = 5.0

    [roles]
    overseer = { provider = "deepseek", model = "deepseek-v4-pro" }
    watchdog = { provider = "deepseek", model = "deepseek-flash" }
    [roles.master]
    provider = "deepseek"
    model = "deepseek-v4-pro"
    fallback = { provider = "driftwood", model = "qwen-4-max" }
    [roles.worker]
    provider = "driftwood"
    model = "qwen-3.8-max"
    rescue = { provider = "driftwood2", model = "qwen-4-max" }
"#;

const PLAYBOOK: &str = "Build small, test first.\n";

/// A panel served over plain HTTP on loopback, with or without a run.
struct Rig {
    http: reqwest::Client,
    base: String,
    port: u16,
    token: String,
    store: Store,
    run_id: i64,
    models: Option<Arc<ProviderModels>>,
    limiters: Vec<Arc<Limiter>>,
    pages: Pages,
    events: broadcast::Sender<RunEvent>,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn start(with_run: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("build-web.md"), PLAYBOOK).unwrap();
        let shutdown = CancellationToken::new();
        let mut cfg = Config::parse(CONFIG).unwrap();
        cfg.controller.data_dir = dir.path().join("data");
        let cfg = Arc::new(cfg.validated().unwrap());
        let env = Env::new(HashMap::from([
            ("T2_PAGES_DS_URL".to_owned(), "https://API.deepseek.test:8443/v1".to_owned()),
            ("T2_PAGES_DS_KEY".to_owned(), KEY.to_owned()),
            ("BRAVE_SEARCH_API_KEY".to_owned(), String::new()),
        ]));
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let pki = dir.path().join("pki");
        andaime_pki::create_private_dir(&pki).unwrap();
        let ca = Arc::new(andaime_pki::Ca::load_or_create(&pki).unwrap());
        let hub = Hub::new(store.clone(), ca, Duration::from_secs(5), shutdown.clone());
        let repos = Arc::new(Repos::new(dir.path()).unwrap());
        let run_id = store.current_run(&cfg.project.name).await.unwrap().id;
        let (events, _) = broadcast::channel(256);
        let limiters: Vec<Arc<Limiter>> =
            cfg.accounts().into_iter().map(|(account, limits)| Limiter::new(account, limits).unwrap()).collect();
        let budget = Arc::new(Budget::new(&cfg, &env, Arc::new(SystemClock) as Arc<dyn Clock>));
        let accounts = ModelHub::new(&cfg, &env, &limiters, budget).unwrap();
        let models =
            with_run.then(|| Arc::new(accounts.join(&cfg.roles, cfg.project.share(), &Tie::default()).unwrap()));
        let run = models.as_ref().map(|m| RunCtx {
            store: store.clone(),
            hub: Arc::clone(&hub),
            repos: Arc::clone(&repos),
            models: Arc::clone(m) as Arc<dyn Models>,
            settings: Arc::new(cfg.run_settings(dir.path()).unwrap()),
            run_id,
            names: andaime_controller::run::names::Names::default(),
            events: events.clone(),
            shutdown: shutdown.clone(),
            live: Arc::default(),
            known: Arc::default(),
        });
        let pages = Pages::new(&cfg, &env);
        let token = "andaime-owner-test-token-0123456789abcdef".to_owned();
        let projects = Arc::new(
            andaime_controller::project::ProjectRegistry::new(
                Arc::clone(&cfg),
                Arc::new(andaime_controller::config::Env::default()),
                store.clone(),
                Arc::clone(&hub),
                Arc::clone(&repos),
                accounts,
                shutdown.clone(),
            )
            .unwrap(),
        );
        if let Some(ctx) = &run {
            projects.install_runtime(
                &cfg.project.name,
                andaime_controller::project::ProjectRuntime::new(
                    ctx.clone(),
                    Arc::new(andaime_controller::run::gate::GateControl::new()),
                    models.clone(),
                    None,
                    shutdown.clone(),
                    None,
                ),
            );
        }
        let state = PanelState {
            store: store.clone(),
            hub: Arc::clone(&hub),
            overview: Arc::new(OverviewSource::new(Arc::clone(&cfg), store.clone(), hub, limiters.clone())),
            repos,
            owner_token: Arc::from(token.as_str()),
            ca_fingerprint: Arc::from("test"),
            secure_cookie: false,
            login_gate: Arc::default(),
            live_every: Duration::from_secs(3600),
            shutdown: shutdown.clone(),
            projects,
            pages: pages.clone(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server =
            tokio::spawn(serve::serve(listener, None, panel::router(state), ServeLimits::default(), shutdown.clone()));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            http,
            base: format!("http://127.0.0.1:{port}"),
            port,
            token,
            store,
            run_id,
            models,
            limiters,
            pages,
            events,
            shutdown,
            server,
            _dir: dir,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(PATIENCE, self.server).await.unwrap().unwrap();
    }

    async fn get(&self, path: &str) -> (u16, String) {
        let r = self.http.get(format!("{}{path}", self.base)).bearer_auth(&self.token).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    /// A page that must answer 200, as JSON; no answer may hold a key.
    async fn ok(&self, path: &str) -> Value {
        let (status, text) = self.get(path).await;
        assert_eq!(status, 200, "GET {path}: {text}");
        assert!(!text.contains("sk-t2"), "GET {path} leaks a secret: {text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let r =
            self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        assert_eq!(r.status(), 200, "POST {path}");
        r.json().await.unwrap()
    }

    /// Two agents of the clusters and the overseer, two bad turns, two watchdog decisions.
    async fn seed(&self) {
        let s = &self.store;
        for (id, cluster, role) in
            [("builder-01", "store", "builder"), ("builder-02", "bill", "builder"), ("overseer", "center", "overseer")]
        {
            let agent = NewAgent { id: id.into(), run_id: self.run_id, cluster: cluster.into(), role: role.into() };
            s.upsert_agent(agent).await.unwrap();
        }
        s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
        s.set_agent_activity("builder-01", AgentState::Tool, "cargo test").await.unwrap();
        s.add_bad_turns("builder-01", vec![("lazy".into(), String::new()), ("lazy".into(), String::new())], "retry")
            .await
            .unwrap();
        s.add_bad_turns("builder-02", vec![("lazy".into(), String::new())], "parked").await.unwrap();
        for (level, title) in [(Level::Warn, "builder-01 paused by the watchdogs"), (Level::Info, "let continue")] {
            let event = NewEvent {
                level,
                kind: "watch",
                subject: "builder-01".into(),
                title: title.into(),
                detail: String::new(),
                link: "agents",
            };
            s.add_event(event).await.unwrap();
        }
    }

    /// Spends the deepseek day up to its cap.
    fn cap(&self) {
        let m = self.models.as_ref().unwrap();
        m.usage(
            UsageRole::Overseer,
            "deepseek",
            "deepseek-v4-pro",
            &Usage { output_tokens: 3_000_000, ..Usage::default() },
        );
    }
}

fn ids(v: &Value, key: &str) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| x[key].as_str().unwrap().to_owned()).collect()
}

// ---- reads -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_providers_page_shows_accounts_providers_roles_and_the_budget() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let snapshots: Vec<_> = rig.limiters.iter().map(|l| l.snapshot()).collect();
    rig.pages.history().record(0, &snapshots);
    rig.pages.history().record(60_000, &snapshots);

    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(ids(&p["accounts"], "id"), ["deepseek", "driftwood", "spare"]);
    let driftwood = &p["accounts"][1];
    assert_eq!((&driftwood["providers"], &driftwood["burst"]), (&json!(["driftwood", "driftwood2"]), &json!(3)));
    assert_eq!(driftwood["limiter"]["provider"], "driftwood");
    assert_eq!((&driftwood["pool"]["total"], &driftwood["pool"]["waiting"]["normal"]), (&json!(24), &json!(0)));
    assert_eq!(driftwood["history"].as_array().unwrap().len(), 1, "a point a minute");
    let spare = &p["accounts"][2];
    assert_eq!((&spare["limiter"], &spare["pool"]), (&Value::Null, &Value::Null), "no provider of it has a client");

    assert_eq!(ids(&p["providers"], "id"), ["deepseek", "driftwood", "driftwood2", "spare"]);
    let deepseek = &p["providers"][0];
    assert_eq!(
        (&deepseek["host"], &deepseek["api_key_env"], &deepseek["ready"], &deepseek["lane"]),
        (&json!("api.deepseek.test"), &json!("T2_PAGES_DS_KEY"), &json!(true), &json!("control"))
    );
    assert_eq!((&deepseek["fast_model"], &deepseek["breaker"]["open"]), (&json!("deepseek-flash"), &json!(false)));
    assert_eq!(p["providers"][1]["host"], "127.0.0.1", "the host only: no scheme, port or path");
    let spare = &p["providers"][3];
    assert_eq!((&spare["host"], &spare["ready"], &spare["breaker"]), (&json!(""), &json!(false), &Value::Null));

    assert_eq!(ids(&p["roles"], "role"), ["overseer", "desk", "master", "watchdog", "worker"]);
    assert_eq!(ids(&p["roles"], "state"), ["ok", "ok", "ok", "ok", "ok"]);
    assert_eq!(p["roles"][1]["main"], p["roles"][0]["main"], "the desk takes the overseer's models");
    assert_eq!(p["roles"][2]["fallback"], json!({"provider": "driftwood", "model": "qwen-4-max"}));
    assert_eq!(
        (&p["roles"][4]["rescue"]["provider"], &p["roles"][0]["fallback"]),
        (&json!("driftwood2"), &Value::Null)
    );

    assert_eq!(p["spend"].as_array().unwrap().len(), 1);
    assert_eq!((&p["spend"][0]["provider"], &p["spend"][0]["state"]), (&json!("deepseek"), &json!("normal")));
    assert_eq!(p["spend"][0]["balance_checked_at"], Value::Null);
    assert_eq!((&p["spend"][0]["balance_shared"], &p["spend"][0]["balance_floor"]), (&json!(true), &json!(15.0)));
    assert_eq!(
        (&p["bad_turns"]["today"], &p["bad_turns"]["fixed"], &p["bad_turns"]["parked"]),
        (&json!(3), &json!(2), &json!(1))
    );
    assert_eq!(p["ladder"], json!({"max_retries": 5, "filter_streak": 3}));
    assert_eq!(p["breaker"]["window_secs"], 120);
    let o = &p["oversight"];
    assert_eq!(
        (&o["rules"]["stall_mins"], &o["rules"]["repeats"], &o["votes_to_pause"]),
        (&json!(20), &json!(3), &json!(2))
    );
    assert_eq!((&o["lenses"], &o["review_every_mins"]), (&json!(["progress", "scope", "safety"]), &json!(15)));
    assert_eq!(o["today"], json!({"flags": 2, "pauses": 1}));
    assert!(p.get("usage_by_role").is_none(), "nothing used today: left out");
    assert!(p.get("usage_by_project").is_none(), "nor by a project");

    // Today's usage per role and per project, priced where its provider has prices. Booked on today and the next
    // day, so a test that runs across midnight (UTC) still finds it.
    let now = andaime_store::now_ms();
    for day in [utc_day(now), utc_day(now + 86_400_000)] {
        let overseer = Usage { input_tokens: 1_000_000, cache_read_tokens: 500_000, ..Usage::default() };
        rig.store.add_usage(&day, "deepseek", "deepseek-flash", "overseer", Some("shop"), &overseer).await.unwrap();
        let worker = Usage { input_tokens: 9_000, output_tokens: 300, ..Usage::default() };
        rig.store.add_usage(&day, "driftwood", "qwen-3.8-max", "worker", Some("blog"), &worker).await.unwrap();
        rig.store.add_usage(&day, "driftwood", "qwen-3.8-max", "worker", None, &worker).await.unwrap();
    }
    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(
        p["usage_by_role"],
        json!([
            // 0.5M cached at $0.1 and 0.5M missed at $1 per million.
            {"role": "overseer", "requests": 1, "input": 1_000_000, "cached": 500_000, "output": 0, "dollars": 0.55},
            {"role": "worker", "requests": 2, "input": 18_000, "cached": 0, "output": 600, "dollars": null},
        ])
    );

    assert_eq!(
        p["usage_by_project"],
        json!([
            {"project": "blog", "requests": 1, "input": 9_000, "cached": 0, "output": 300, "dollars": null},
            {"project": "shop", "requests": 1, "input": 1_000_000, "cached": 500_000, "output": 0, "dollars": 0.55},
        ]),
        "what no project asked for is in neither"
    );

    // Past the cap: masters move to the worker model, the watchdogs, the overseer and the desk
    // stop.
    rig.cap();
    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(ids(&p["roles"], "state"), ["over_budget", "over_budget", "moved", "over_budget", "ok"]);
    assert_eq!(p["spend"][0]["state"], "capped");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_overview_clusters_name_their_own_workers_and_open_tasks() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let task = |key: &str, cluster: &str, title: &str| NewTask {
        key: key.into(),
        cluster: cluster.into(),
        title: title.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let ids = rig
        .store
        .add_tasks(
            rig.run_id,
            vec![
                task("a", "store", "Checkout page"),
                task("b", "store", "Receipts"),
                task("c", "store", "Merged one"),
                task("d", "store", "Fourth open"),
                task("e", "store", "Fifth open"),
                task("f", "bill", "Invoices"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    rig.store.set_task_state(&ids[2], TaskState::Merged, None).await.unwrap();

    let overview = rig.ok("/api/overview").await;
    let clusters = overview["clusters"].as_array().unwrap();
    let of = |id: &str| clusters.iter().find(|c| c["id"] == id).unwrap();
    assert_eq!(of("store")["workers"], "w-02", "only the workers its own agents run on");
    assert_eq!(
        of("store")["tasks"],
        json!(["Checkout page", "Receipts", "Fourth open"]),
        "open tasks in plan order, bounded to three"
    );
    assert_eq!(of("bill")["workers"], "none online", "no agent has a worker yet");
    assert_eq!(of("bill")["tasks"], json!(["Invoices"]));
    assert_eq!(of("audit")["tasks"], json!([]));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_network_playbooks_and_settings_pages_show_the_configuration() {
    let rig = Rig::start(true).await;
    rig.seed().await;

    let n = rig.ok("/api/network").await;
    valid(&n, &network_schema());
    assert_eq!(n["enforced"], false);
    assert_eq!(ids(&n["clusters"], "id"), ["store", "bill", "audit"]);
    assert_eq!(n["clusters"][0], json!({"id": "store", "name": "Storefront", "agents": 1, "profile": "builders"}));
    assert_eq!(ids(&n["profiles"], "name"), ["builders", "direct", "offline"]);
    assert_eq!((&n["profiles"][0]["clusters"], &n["profiles"][0]["agents"]), (&json!(["store", "bill"]), &json!(2)));
    assert_eq!((&n["profiles"][0]["kind"], &n["profiles"][0]["hosts"]), (&json!("allowlist"), &json!(["pypi.org"])));
    assert_eq!((&n["profiles"][2]["kind"], &n["profiles"][0]["blocked_hour"]), (&json!("offline"), &Value::Null));
    assert_eq!((&n["blocked"], &n["always_blocked"]), (&json!([]), &json!([])));

    let i = rig.ok("/api/improve").await;
    valid(&i, &improve_schema());
    assert_eq!(ids(&i["playbooks"], "name"), ["build-web", "default"]);
    let web = &i["playbooks"][0];
    assert_eq!(web["clusters"], json!(["Storefront", "Billing"]));
    let hash = web["live"].as_str().unwrap().to_owned();
    assert_eq!((hash.len(), &web["versions"][0]["hash"]), (8, &json!(hash)));
    assert_eq!(web["versions"][0]["note"], "from andaime.toml");
    assert_eq!(
        (&i["playbooks"][1]["clusters"], &i["playbooks"][1]["versions"][0]["note"]),
        (&json!(["Audit"]), &json!("built in"))
    );
    let text = rig.ok(&format!("/api/playbooks/build-web/{hash}")).await;
    valid(&text, &playbook_text_schema());
    assert_eq!(text, json!({"name": "build-web", "hash": hash, "text": PLAYBOOK}));
    assert_eq!(rig.get("/api/playbooks/build-web/00000000").await.0, 404);
    assert_eq!(rig.get(&format!("/api/playbooks/nothing/{hash}")).await.0, 404);

    rig.post("/api/tokens", json!({"label": "rack 2", "uses": 3, "ttl_hours": 2})).await;
    let s = rig.ok("/api/settings").await;
    valid(&s, &settings_schema());
    assert_eq!(
        s["run"],
        json!({"project": "shop", "goal": "a shop with a checkout", "done_test": "make e2e",
               "checks": [{"name": "Unit", "command": "cargo test", "timeout_secs": 600}]})
    );
    assert_eq!((&s["budget"][0]["provider"], &s["budget"][0]["target"]), (&json!("deepseek"), &json!(2.0)));
    assert_eq!(ids(&s["roles"], "role"), ["overseer", "desk", "master", "watchdog", "worker"]);
    assert_eq!(s["roles"][3]["main"], json!({"provider": "deepseek", "model": "deepseek-flash"}));
    assert_eq!((&s["tokens"][0]["label"], &s["tokens"][0]["max_uses"]), (&json!("rack 2"), &json!(3)));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_skills_say_what_they_are_and_how_work_with_them_went() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let task = |key: &str, skills: &[&str], opened: &[&str], send_backs: u32| NewTask {
        key: key.into(),
        cluster: "store".into(),
        title: format!("Task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            skills: skills.iter().map(|s| (*s).to_owned()).collect(),
            skills_opened: opened.iter().map(|s| (*s).to_owned()).collect(),
            send_backs,
            ..TaskData::default()
        },
    };
    let ids_of = rig
        .store
        .add_tasks(
            rig.run_id,
            vec![
                task("a", &["backend@0000aaaa"], &[], 1),
                task("b", &["frontend@0000aaaa"], &["backend@0000bbbb"], 0),
                task("c", &["cooking@0000aaaa"], &[], 0),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    rig.store.set_task_state(&ids_of[0], TaskState::Merged, None).await.unwrap();

    let page = rig.ok("/api/skills").await;
    valid(&page, &skills_schema());
    let names = ids(&page["skills"], "name");
    assert!(
        names.is_sorted() && !names.contains(&"cooking".into()),
        "those there are, not those there were: {names:?}"
    );
    let backend = page["skills"].as_array().unwrap().iter().find(|s| s["name"] == "backend").unwrap();
    assert_eq!((&backend["own"], &backend["comes"]), (&json!(false), &json!("programs")));
    let went = &backend["went"];
    assert_eq!(
        (&went["tasks"], &went["opened"], &went["landed"], &went["sent_back"]),
        (&json!(2), &json!(1), &json!(1), &json!(1))
    );

    let opened = rig.ok("/api/skills/backend").await;
    valid(&opened, &skill_detail_schema());
    assert_eq!(opened["skill"], *backend);
    assert!(opened["text"].as_str().unwrap().starts_with("# Backend"));
    let versions = ids(&opened["versions"], "version");
    assert_eq!(versions[0], backend["version"].as_str().unwrap(), "the one agents get now comes first");
    assert_eq!((versions.len(), &opened["versions"][0]["went"]["tasks"]), (3, &json!(0)));
    let mut recent = ids(&opened["recent"], "id");
    recent.sort();
    assert_eq!(recent, ids_of[..2]);
    assert_eq!(rig.get("/api/skills/cooking").await.0, 404);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fleet_reads_and_the_overview_mesh_have_the_panels_shapes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    rig.post("/api/tokens", json!({"label": "", "uses": 1, "ttl_hours": 1})).await;
    let workers = rig.ok("/api/workers").await;
    valid(&workers, &workers_schema());
    let tokens = rig.ok("/api/tokens").await;
    valid(&tokens, &arr(token_row()));
    assert_eq!(tokens.as_array().unwrap().len(), 1);

    rig.store.set_agent_hold("builder-02", AgentState::Paused, "watchdogs: stuck").await.unwrap();
    let overview = rig.ok("/api/overview").await;
    valid(&overview["mesh"], &mesh_schema());
    let event = obj(&[
        ("id", S::Num),
        ("at", S::Num),
        ("level", S::OneOf(&["info", "note", "warn", "bad"])),
        ("kind", S::Str),
        ("subject", S::Str),
        ("title", S::Str),
        ("detail", S::Str),
        ("link", S::Str),
    ]);
    valid(&overview["recent"], &arr(event));
    let titles: Vec<&str> =
        overview["recent"].as_array().unwrap().iter().map(|e| e["title"].as_str().unwrap()).collect();
    assert!(
        titles.ends_with(&["let continue", "builder-01 paused by the watchdogs"]),
        "the latest events, newest first and of any level, for the panel's pops: {titles:?}"
    );
    let spend = obj(&[
        ("provider", S::Str),
        ("dollars", S::Num),
        ("balance", null(S::Num)),
        ("balance_shared", opt(S::Bool)),
        ("balance_floor", opt(S::Num)),
        ("state", S::OneOf(&["normal", "warn", "capped"])),
    ]);
    valid(&overview["spend"], &arr(spend));
    assert_eq!(ids(&overview["spend"], "provider"), ["deepseek"], "the paid accounts' day, as on Providers");
    let mut agents = overview["mesh"]["agents"].as_array().unwrap().clone();
    agents.sort_by_key(|a| a["id"].as_str().unwrap().to_owned());
    assert_eq!(
        agents,
        [
            json!({"id": "builder-01", "cluster_id": "store", "state": "tool", "worker": "w-02", "task": "T-001"}),
            json!({"id": "builder-02", "cluster_id": "bill", "state": "paused", "worker": null, "task": null,
                   "reason": "watchdogs: stuck"}),
        ],
        "the overseer and the masters of the center are not the mesh's agents"
    );
    assert_eq!(overview["mesh"]["workers"], json!([]));
    assert!(overview["mesh"].get("handoffs").is_none(), "hand-offs are not recorded yet");
    let demo = rig.ok("/api/overview?demo=1").await;
    assert!(demo.get("mesh").is_none(), "the panel simulates the demo's mesh");
    assert!(demo.get("recent").is_none(), "and the demo's pops");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_run_the_pages_are_empty_but_the_accounts_are_there() {
    let rig = Rig::start(false).await;
    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(ids(&p["accounts"], "id"), ["deepseek", "driftwood", "spare"]);
    assert_eq!(p["accounts"][1]["pool"]["total"], 24);
    assert_eq!(ids(&p["providers"], "id"), ["deepseek", "driftwood", "driftwood2", "spare"]);
    assert_eq!((&p["providers"][0]["ready"], &p["providers"][3]["ready"]), (&json!(true), &json!(false)));
    assert_eq!(ids(&p["roles"], "state"), ["ok", "ok", "ok", "ok", "ok"], "what a run would find");
    assert_eq!((&p["spend"][0]["provider"], &p["spend"][0]["cap"]), (&json!("deepseek"), &json!(5.0)));
    let overview = rig.ok("/api/overview").await;
    assert_eq!(overview["spend"][0]["provider"], "deepseek", "the account's day is shown without a run too");
    assert_eq!(p["bad_turns"], json!({"today": 0, "kinds": [], "fixed": 0, "parked": 0}));
    assert_eq!((&p["ladder"]["max_retries"], &p["oversight"]["review_every_mins"]), (&json!(5), &json!(15)));

    let n = rig.ok("/api/network").await;
    valid(&n, &network_schema());
    assert_eq!((&n["profiles"], &n["clusters"], &n["enforced"]), (&json!([]), &json!([]), &json!(false)));
    let i = rig.ok("/api/improve").await;
    valid(&i, &improve_schema());
    assert_eq!(i["playbooks"], json!([]));
    assert_eq!(rig.get("/api/playbooks/default/12345678").await.0, 404);
    let skills = rig.ok("/api/skills").await;
    valid(&skills, &skills_schema());
    assert!(ids(&skills["skills"], "name").contains(&"backend".into()), "Andaime's are there before any run");

    rig.post("/api/tokens", json!({"label": "first", "uses": 1, "ttl_hours": 1})).await;
    let s = rig.ok("/api/settings").await;
    valid(&s, &settings_schema());
    assert_eq!(
        s["run"],
        json!({"project": "shop", "goal": "a shop with a checkout", "done_test": "make e2e",
               "checks": [{"name": "Unit", "command": "cargo test", "timeout_secs": 600}]}),
        "what its run will begin with"
    );
    assert_eq!(ids(&s["budget"], "provider"), ["deepseek"]);
    assert_eq!(
        s["search"],
        json!({
            "first_host": "", "first_api_key_env": null, "first_api_key_set": false,
            "searxng_host": "", "searxng_api_key_env": null, "searxng_api_key_set": false, "brave_configured": false
        })
    );
    assert_eq!(ids(&s["roles"], "role"), ["overseer", "desk", "master", "watchdog", "worker"]);
    assert_eq!(s["roles"][3]["main"], json!({"provider": "deepseek", "model": "deepseek-flash"}));
    assert_eq!(s["tokens"][0]["label"], "first", "workers enroll before any run");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn demo_answers_are_the_panels_sample_run() {
    let rig = Rig::start(false).await;
    let fleet = json!({
        "workers": rig.ok("/api/workers?demo=1").await,
        "tokens": rig.ok("/api/tokens?demo=1").await,
        "updates": rig.ok("/api/updates?demo=1").await,
    });
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["workers"]["enrolled"].as_array().unwrap().len(), 8);
    let p = rig.ok("/api/providers?demo=1").await;
    valid(&p, &providers_schema());
    assert_eq!(p["accounts"].as_array().unwrap().len(), 2);
    let n = rig.ok("/api/network?demo=1").await;
    valid(&n, &network_schema());
    assert_eq!(n["clusters"].as_array().unwrap().len(), 9);
    let i = rig.ok("/api/improve?demo=1").await;
    valid(&i, &improve_schema());
    let s = rig.ok("/api/settings?demo=1").await;
    valid(&s, &settings_schema());
    assert_eq!(s["run"]["project"], "hostforge");
    let skills = rig.ok("/api/skills?demo=1").await;
    valid(&skills, &skills_schema());
    for name in ids(&skills["skills"], "name") {
        valid(&rig.ok(&format!("/api/skills/{name}?demo=1")).await, &skill_detail_schema());
    }
    assert_eq!(rig.get("/api/skills/cooking?demo=1").await.0, 404);

    let pb = &i["playbooks"][0];
    let path = format!("/api/playbooks/{}/{}?demo=1", pb["name"].as_str().unwrap(), pb["live"].as_str().unwrap());
    valid(&rig.ok(&path).await, &playbook_text_schema());
    assert_eq!(rig.get("/api/playbooks/build-web/00000000?demo=1").await.0, 404);
    assert_eq!(rig.ok("/api/agents?demo=1").await["agents"].as_array().unwrap().len(), 14);
    assert_eq!(rig.ok("/api/tasks?demo=1").await["tasks"].as_array().unwrap().len(), 9);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pages_need_a_sign_in() {
    let rig = Rig::start(true).await;
    for path in [
        "/api/providers",
        "/api/network",
        "/api/improve",
        "/api/settings",
        "/api/skills",
        "/api/skills/backend",
        "/api/playbooks/default/12345678",
        "/api/providers?demo=1",
        "/api/workers?demo=1",
        "/api/tokens?demo=1",
    ] {
        let r = rig.http.get(format!("{}{path}", rig.base)).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path} needs a sign-in");
    }
    // One wrong token only: the login gate slows a client down after a few.
    let wrong = rig.http.get(format!("{}/api/providers", rig.base)).bearer_auth("nope").send().await.unwrap();
    assert_eq!(wrong.status(), 401, "a wrong token");
    rig.stop().await;
}

// ---- the live socket ---------------------------------------------------------------------------

/// A WebSocket client just big enough for the panel's live socket: text frames, and packed ones.
struct Live {
    s: TcpStream,
    /// The kinds of the messages that came packed, in order.
    packed: Vec<String>,
}

impl Live {
    async fn connect(rig: &Rig, query: &str) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", rig.port)).await.unwrap();
        let req = format!(
            "GET /api/live{query} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Authorization: Bearer {}\r\n\r\n",
            rig.port, rig.token
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        Self { s, packed: Vec::new() }
    }

    async fn send(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [7u8, 1, 9, 3];
        let mut frame = vec![0x81, 0x80 | u8::try_from(payload.len()).unwrap()];
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        self.s.write_all(&frame).await.unwrap();
    }

    async fn watch(&mut self, page: &str) {
        self.send(&format!(r#"{{"type":"watch","page":"{page}","detail":null}}"#)).await;
    }

    async fn recv(&mut self) -> Value {
        loop {
            let op = self.s.read_u8().await.unwrap() & 0x0f;
            let len = match self.s.read_u8().await.unwrap() & 0x7f {
                126 => u64::from(self.s.read_u16().await.unwrap()),
                127 => self.s.read_u64().await.unwrap(),
                n => u64::from(n),
            };
            let mut payload = vec![0u8; usize::try_from(len).unwrap()];
            self.s.read_exact(&mut payload).await.unwrap();
            if op == 1 || op == 2 {
                let mut text = String::new();
                let packs = op == 2;
                if packs {
                    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&payload[..]), &mut text).unwrap();
                } else {
                    text = String::from_utf8(payload).unwrap();
                }
                assert!(!text.contains("sk-t2"), "a live message leaks a secret: {text}");
                let message: Value = serde_json::from_str(&text).unwrap();
                if packs {
                    self.packed.push(message["type"].as_str().unwrap_or_default().to_owned());
                }
                return message;
            }
        }
    }

    /// The next message of `kind` that passes `ok`, and every message before it.
    async fn until(&mut self, kind: &str, ok: impl Fn(&Value) -> bool) -> (Value, Vec<Value>) {
        let wait = async {
            let mut before = Vec::new();
            loop {
                let m = self.recv().await;
                if m["type"] == kind && ok(&m["data"]) {
                    return (m["data"].clone(), before);
                }
                before.push(m);
            }
        };
        tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
    }
}

/// The Overview goes out every couple of seconds, and most of it is the same each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panel_that_can_unpack_gets_the_overview_once_and_then_its_changes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let turn = async |state| {
        rig.store.set_agent_activity("builder-02", state, "").await.unwrap();
        rig.events.send(RunEvent::Agent { id: "builder-02".into() }).unwrap();
    };
    let mut live = Live::connect(&rig, "?small=1").await;
    let (mut whole, _) = live.until("overview", |_| true).await;
    assert_eq!(live.packed.last().map(String::as_str), Some("overview"), "it is a long message");
    let parts = whole.as_object().unwrap().len();
    for state in [AgentState::Thinking, AgentState::Idle] {
        turn(state).await;
        let (changes, before) = live.until("overview_changes", |_| true).await;
        assert!(before.iter().all(|m| m["type"] != "overview"), "it goes out whole once");
        let changes = changes.as_object().unwrap().clone();
        assert!(changes.len() < parts / 2, "{:?}", changes.keys().collect::<Vec<_>>());
        whole.as_object_mut().unwrap().extend(changes);
    }
    let now = rig.ok("/api/overview").await;
    for part in ["project", "clusters", "mesh", "phases", "desk", "outcomes"] {
        assert_eq!(whole[part], now[part], "{part}");
    }

    let mut older = Live::connect(&rig, "").await;
    older.until("overview", |_| true).await;
    turn(AgentState::Thinking).await;
    older.until("overview", |_| true).await;
    assert_eq!(older.packed, Vec::<String>::new(), "one that did not say so gets text, and all of it each time");
    rig.stop().await;
}

/// A row from another version must not take the workers off the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fleet_page_outlives_a_roll_out_it_cannot_read() {
    let rig = Rig::start(true).await;
    rig.store.set_meta("update.rollout.000001", r#"{"state": "from the future"}"#).await.unwrap();
    let mut live = Live::connect(&rig, "").await;
    live.watch("fleet").await;
    let (fleet, _) = live.until("fleet", |_| true).await;
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["updates"]["rollout"], Value::Null);
    assert_eq!(rig.ok("/api/updates").await["rollout"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_socket_pushes_the_watched_page_when_it_changes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut live = Live::connect(&rig, "").await;
    let mut other = Live::connect(&rig, "").await;
    other.watch("agents").await;
    other.until("agents", |_| true).await;

    live.watch("fleet").await;
    let (fleet, _) = live.until("fleet", |_| true).await;
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["tokens"], json!([]));
    rig.post("/api/tokens", json!({"label": "rack 3", "uses": 1, "ttl_hours": 1})).await;
    let (fleet, _) = live.until("fleet", |d| d["tokens"].as_array().is_some_and(|t| t.len() == 1)).await;
    assert_eq!(fleet["tokens"][0]["label"], "rack 3", "a token made is pushed without a new read");

    live.watch("providers").await;
    let (providers, _) = live.until("providers", |_| true).await;
    valid(&providers, &providers_schema());
    assert_eq!(providers["spend"][0]["state"], "normal");
    rig.cap();
    let (providers, _) = live.until("providers", |d| d["spend"][0]["state"] == "capped").await;
    assert_eq!(providers["roles"][2]["state"], "moved", "the master, after the overseer and the desk");

    let mut settings = Value::Null;
    for (page, schema) in
        [("network", network_schema()), ("improve", improve_schema()), ("settings", settings_schema())]
    {
        live.watch(page).await;
        let (data, _) = live.until(page, |_| true).await;
        valid(&data, &schema);
        settings = data;
    }
    assert_eq!(
        (&settings["budget"][0]["state"], &settings["tokens"][0]["label"]),
        (&json!("capped"), &json!("rack 3"))
    );

    live.watch("network").await;
    live.until("network", |_| true).await;
    let agent =
        NewAgent { id: "builder-03".into(), run_id: rig.run_id, cluster: "audit".into(), role: "auditor".into() };
    rig.store.upsert_agent(agent).await.unwrap();
    rig.events.send(RunEvent::Agent { id: "builder-03".into() }).unwrap();
    let (network, _) = live.until("network", |d| d["clusters"][2]["agents"] == 1).await;
    assert_eq!((&network["profiles"][2]["name"], &network["profiles"][2]["agents"]), (&json!("offline"), &json!(1)));

    // A socket that watches another page gets none of these.
    other.watch("tasks").await;
    let (_, before) = other.until("tasks", |_| true).await;
    let kinds: Vec<&str> = before.iter().filter_map(|m| m["type"].as_str()).collect();
    assert!(kinds.iter().all(|k| ["overview", "agents"].contains(k)), "{kinds:?}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_overview_is_pushed_after_an_agent_changes() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut live = Live::connect(&rig, "").await;
    live.until("overview", |_| true).await;
    rig.store.set_agent_activity("builder-02", AgentState::Thinking, "").await.unwrap();
    rig.events.send(RunEvent::Agent { id: "builder-02".into() }).unwrap();
    let thinking = |d: &Value| {
        d["mesh"]["agents"]
            .as_array()
            .is_some_and(|a| a.iter().any(|a| a["id"] == "builder-02" && a["state"] == "thinking"))
    };
    let (overview, _) = live.until("overview", thinking).await;
    valid(&overview["mesh"], &mesh_schema());
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_demo_socket_pushes_the_sample_run() {
    let rig = Rig::start(false).await;
    let mut live = Live::connect(&rig, "?demo=1").await;
    live.watch("providers").await;
    let (providers, _) = live.until("providers", |_| true).await;
    valid(&providers, &providers_schema());
    assert_eq!(providers["accounts"].as_array().unwrap().len(), 2);
    live.watch("fleet").await;
    let (fleet, _) = live.until("fleet", |_| true).await;
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["workers"]["live"].as_array().unwrap().len(), 8);
    rig.stop().await;
}
