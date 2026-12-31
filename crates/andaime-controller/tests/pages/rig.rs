//! A panel over loopback, with a run behind it, without one, or with the demo.

use andaime_controller::config::{Config, Env};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::OverviewSource;
use andaime_controller::pages::Pages;
use andaime_controller::panel::{self, PanelState};
use andaime_controller::run::budget::{Budget, Clock, SystemClock};
use andaime_controller::run::model_hub::ModelHub;
use andaime_controller::run::models::ProviderModels;
use andaime_controller::run::tie::Tie;
use andaime_controller::run::{Models, RunCtx, RunEvent};
use andaime_controller::serve::{self, ServeLimits};
use andaime_core::{Usage, UsageRole};
use andaime_provider::Limiter;
use andaime_store::{AgentState, Level, NewAgent, NewEvent, Store};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) const PATIENCE: Duration = Duration::from_secs(30);
/// The deepseek key: no answer may contain it.
const KEY: &str = "sk-t2-pages-secret";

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

pub(super) const PLAYBOOK: &str = "Build small, test first.\n";

/// A panel served over plain HTTP on loopback, with or without a run.
pub(super) struct Rig {
    pub(super) http: reqwest::Client,
    pub(super) base: String,
    pub(super) port: u16,
    pub(super) token: String,
    pub(super) store: Store,
    pub(super) run_id: i64,
    models: Option<Arc<ProviderModels>>,
    pub(super) limiters: Vec<Arc<Limiter>>,
    pub(super) pages: Pages,
    pub(super) events: broadcast::Sender<RunEvent>,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Rig {
    pub(super) async fn start(with_run: bool) -> Self {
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

    pub(super) async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(PATIENCE, self.server).await.unwrap().unwrap();
    }

    pub(super) async fn get(&self, path: &str) -> (u16, String) {
        let r = self.http.get(format!("{}{path}", self.base)).bearer_auth(&self.token).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    /// A page that must answer 200, as JSON; no answer may hold a key.
    pub(super) async fn ok(&self, path: &str) -> Value {
        let (status, text) = self.get(path).await;
        assert_eq!(status, 200, "GET {path}: {text}");
        assert!(!text.contains("sk-t2"), "GET {path} leaks a secret: {text}");
        serde_json::from_str(&text).unwrap()
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> Value {
        let r =
            self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        assert_eq!(r.status(), 200, "POST {path}");
        r.json().await.unwrap()
    }

    /// Two agents of the clusters and the overseer, two bad turns, two watchdog decisions.
    pub(super) async fn seed(&self) {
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
    pub(super) fn cap(&self) {
        let m = self.models.as_ref().unwrap();
        m.usage(
            UsageRole::Overseer,
            "deepseek",
            "deepseek-v4-pro",
            None,
            &Usage { output_tokens: 3_000_000, ..Usage::default() },
        );
    }
}

pub(super) fn ids(v: &Value, key: &str) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| x[key].as_str().unwrap().to_owned()).collect()
}
