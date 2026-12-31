//! The panel's Fleet, Providers and limits, Network, Playbooks, Skills and Settings pages:
//! their endpoints, demo data and live messages. The JSON shapes are the panel's contracts
//! (`panel/src/schema.ts` checks every answer):
//! snake_case fields, times in Unix milliseconds, token counts and dollars as numbers.
//!
//! The pages only read: what they show is set in the settings files.
//!
//! With no run configured (`PanelState::run` is `None`) the pages of the run answer empty: the
//! Providers page as its contract says (every list empty, the constants as they are), Network and
//! Playbooks with no profile, cluster or playbook, and Settings with the project's name, the four
//! roles unset and no budget or provider. The Fleet page and the Settings page's enrollment tokens
//! do not need a run: workers enroll before any run starts.
//!
//! The Skills page ([`skills`]) is not one of the live ones: the panel asks for it when it is shown.
//!
//! `?demo=1` answers from the panel's own demo files (`panel/demo/*.json`), built into the binary.

pub mod all;
mod demo;
pub mod fleet;
pub mod history;
pub mod improve;
pub mod live;
pub mod network;
pub mod providers;
pub mod settings;
pub mod skills;

use crate::auth::{Auth, ResolvedProject, SystemPlaybooksRead, SystemProvidersRead, SystemSettingsRead, TaskRead};
use crate::config::{Config, Env, WebProxy, WebProxySummary};
pub(crate) use crate::panel::day_start;
use crate::panel::{ApiError, ApiRoutes, DemoQuery, PanelState};
use andaime_store::{StoreError, now_ms};
use axum::extract::{Path, Query, State};
use axum::{Json, Router};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::watch;

pub use history::{History, RatePoint, sample_loop};

/// Why a page could not be built.
#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error(transparent)]
    Store(#[from] StoreError),
    /// An embedded demo file is not what the panel's contract says; its unit test catches this.
    #[error("the demo file {file}: {problem}")]
    Demo { file: &'static str, problem: String },
    #[error("could not encode the page: {0}")]
    Encode(#[from] serde_json::Error),
}

impl From<PageError> for ApiError {
    fn from(e: PageError) -> Self {
        match e {
            PageError::Store(e) => e.into(),
            other => {
                tracing::error!(error = %other, "could not build a panel page");
                Self::Internal
            }
        }
    }
}

/// One of the five pages, by the name the panel's `watch` message and live message give it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Fleet,
    Providers,
    Network,
    Improve,
    Settings,
}

impl Page {
    pub const ALL: [Self; 5] = [Self::Fleet, Self::Providers, Self::Network, Self::Improve, Self::Settings];

    /// The page's name: its `watch` value and its live message's `type`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Fleet => "fleet",
            Self::Providers => "providers",
            Self::Network => "network",
            Self::Improve => "improve",
            Self::Settings => "settings",
        }
    }

    /// The page called `name`, if it is one of these.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }
}

/// What the pages keep between requests: each provider account's limiter history, the providers'
/// endpoint hosts, when the configuration was read, and a signal for changes no other event
/// announces (an enrollment token made or revoked). Cheap to clone.
#[derive(Clone)]
pub struct Pages {
    inner: Arc<Inner>,
}

struct Inner {
    history: History,
    /// By provider id: the endpoint's host only, `""` when the endpoint is unset.
    hosts: BTreeMap<String, String>,
    /// By `(provider id, key id)`: an explicit key's endpoint host only.
    key_hosts: BTreeMap<(String, String), String>,
    /// The `web_search` backends' configuration, without key values.
    search: settings::SearchView,
    /// The web tools' proxy, without its credentials.
    web_proxy: WebProxySummary,
    /// When the controller read the configuration, and with it the playbooks.
    loaded_at: i64,
    changes: watch::Sender<u64>,
    /// What "All work" knows of each project, for every socket that shows it.
    all: all::Known,
    skills: skills::Memory,
}

impl Default for Pages {
    fn default() -> Self {
        Self::with(BTreeMap::new(), BTreeMap::new(), settings::SearchView::default(), WebProxySummary::default())
    }
}

impl std::fmt::Debug for Pages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pages").field("hosts", &self.inner.hosts).finish_non_exhaustive()
    }
}

impl Pages {
    /// For `config`, whose providers' endpoints and search keys may come from `env`: only each
    /// endpoint's host and each key's variable name are kept, never a key or token.
    #[must_use]
    pub fn new(config: &Config, env: &Env) -> Self {
        let mut hosts = BTreeMap::new();
        let mut key_hosts = BTreeMap::new();
        for (id, p) in &config.providers {
            hosts.insert(id.clone(), p.base_url(env).map(|url| host_of(&url)).unwrap_or_default());
            if !p.keys.is_empty() {
                for key in p.resolved_keys(id) {
                    let host = key.base_url(env).map(|url| host_of(&url)).unwrap_or_default();
                    key_hosts.insert((id.clone(), key.id), host);
                }
            }
        }
        let search = settings::SearchView::of(config, env);
        let web_proxy = WebProxy::new(&config.web, env).summary();
        Self::with(hosts, key_hosts, search, web_proxy)
    }

    fn with(
        hosts: BTreeMap<String, String>,
        key_hosts: BTreeMap<(String, String), String>,
        search: settings::SearchView,
        web_proxy: WebProxySummary,
    ) -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                history: History::default(),
                hosts,
                key_hosts,
                search,
                web_proxy,
                loaded_at: now_ms(),
                changes,
                all: all::Known::default(),
                skills: skills::Memory::default(),
            }),
        }
    }

    /// The web tools' proxy, for the dashboard: host and variable only, never the credentials.
    #[must_use]
    pub fn web_proxy(&self) -> WebProxySummary {
        self.inner.web_proxy.clone()
    }

    /// The provider accounts' limiter history.
    #[must_use]
    pub fn history(&self) -> &History {
        &self.inner.history
    }

    /// The host of `provider`'s endpoint; `""` when it is unset or unknown.
    #[must_use]
    pub fn host(&self, provider: &str) -> &str {
        self.inner.hosts.get(provider).map_or("", String::as_str)
    }

    /// The host of an explicit key's endpoint (its override or the provider's); `""` when unknown.
    #[must_use]
    pub fn key_host(&self, provider: &str, key: &str) -> &str {
        self.inner.key_hosts.get(&(provider.to_owned(), key.to_owned())).map_or("", String::as_str)
    }

    /// The `web_search` backends' configuration, without key values.
    #[must_use]
    pub fn search(&self) -> &settings::SearchView {
        &self.inner.search
    }

    /// When the configuration was read: the first time the controller saw its playbooks.
    #[must_use]
    pub fn loaded_at(&self) -> i64 {
        self.inner.loaded_at
    }

    /// What "All work" knows of each project.
    pub(crate) fn all(&self) -> &all::Known {
        &self.inner.all
    }

    /// How work with the skills went, as counted last.
    fn skills(&self) -> &skills::Memory {
        &self.inner.skills
    }

    /// Tells the live pages that something they show changed which no hub or run event
    /// announces, such as an enrollment token made or revoked.
    pub fn changed(&self) {
        self.inner.changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Changes with each [`changed`](Self::changed).
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }
}

/// The host of a URL, lowercased: no scheme, user part, port, path, query or fragment.
#[must_use]
pub fn host_of(url: &str) -> String {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    // An IPv6 address keeps its brackets: `[::1]:8080` is `[::1]`.
    let host = match host_port.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        Some((ip, _)) => format!("[{ip}]"),
        None => host_port.split(':').next().unwrap_or_default().to_owned(),
    };
    host.to_ascii_lowercase()
}

/// The page's data now, as JSON: the demo's when `demo` is set.
///
/// # Errors
/// The store failed, or (only in demo mode) the embedded demo file is broken.
pub async fn build(st: &PanelState, page: Page, demo: bool, project: &str) -> Result<Value, PageError> {
    if demo {
        return demo::page(page);
    }
    Ok(match page {
        Page::Fleet => serde_json::to_value(fleet::data(st).await?)?,
        Page::Providers => serde_json::to_value(providers::page(st, project).await?)?,
        Page::Network => serde_json::to_value(network::page(st, project).await?)?,
        Page::Improve => serde_json::to_value(improve::page(st, project))?,
        Page::Settings => serde_json::to_value(settings::page(st, project).await?)?,
    })
}

/// `GET /api/workers?demo=1`: the demo fleet's workers.
///
/// # Errors
/// The embedded demo file is broken.
pub fn demo_workers() -> Result<Value, PageError> {
    demo::workers()
}

/// `GET /api/tokens?demo=1`: the demo fleet's enrollment tokens.
///
/// # Errors
/// The embedded demo file is broken.
pub fn demo_tokens() -> Result<Value, PageError> {
    demo::tokens()
}

/// The demo's releases and roll-out, as `GET /api/updates?demo=1` answers.
///
/// # Errors
/// The embedded demo file is broken.
pub fn demo_updates() -> Result<Value, PageError> {
    demo::updates()
}

/// The pages' routes, merged into the panel's.
pub fn routes() -> Router<PanelState> {
    api_routes().into_router()
}

/// The pages' routes, with the `(method, path)` pairs they register.
pub(crate) fn api_routes() -> ApiRoutes<PanelState> {
    ApiRoutes::new()
        .get("/api/providers", providers_page)
        .get("/api/network", network_page)
        .get("/api/improve", improve_page)
        .get("/api/playbooks/{name}/{hash}", playbook_text_handler)
        .get("/api/settings", settings_page)
        .get("/api/skills", skills_page)
        .get("/api/skills/{name}", skill_detail)
}

async fn answer(st: &PanelState, page: Page, q: &DemoQuery, project: &str) -> Result<Json<Value>, ApiError> {
    Ok(Json(build(st, page, q.demo.is_some(), project).await?))
}

async fn providers_page(
    State(st): State<PanelState>,
    _: Auth<SystemProvidersRead>,
    ResolvedProject(project): ResolvedProject,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    answer(&st, Page::Providers, &q, &project).await
}

async fn network_page(
    State(st): State<PanelState>,
    _: Auth<SystemSettingsRead>,
    ResolvedProject(project): ResolvedProject,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    answer(&st, Page::Network, &q, &project).await
}

async fn improve_page(
    State(st): State<PanelState>,
    _: Auth<SystemPlaybooksRead>,
    ResolvedProject(project): ResolvedProject,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    answer(&st, Page::Improve, &q, &project).await
}

async fn settings_page(
    State(st): State<PanelState>,
    _: Auth<SystemSettingsRead>,
    ResolvedProject(project): ResolvedProject,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    answer(&st, Page::Settings, &q, &project).await
}

/// `GET /api/playbooks/{name}/{hash}`: a playbook version's text, demo or real.
pub(crate) fn playbook_text(
    st: &PanelState,
    project: &str,
    demo: bool,
    name: &str,
    hash: &str,
) -> Result<Value, ApiError> {
    let text = if demo {
        demo::playbook_text(name, hash)?
    } else {
        improve::text(st, project, name, hash).map(serde_json::to_value).transpose().map_err(PageError::from)?
    };
    text.ok_or(ApiError::NotFound("no such playbook version"))
}

/// One version of a playbook. A version never changes, so the panel caches it.
async fn playbook_text_handler(
    State(st): State<PanelState>,
    _: Auth<SystemPlaybooksRead>,
    ResolvedProject(project): ResolvedProject,
    Path((name, hash)): Path<(String, String)>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(playbook_text(&st, &project, q.demo.is_some(), &name, &hash)?))
}

/// `GET /api/skills`: the skills of the project and how work with them went, over the projects whose
/// tasks the caller may read.
async fn skills_page(
    State(st): State<PanelState>,
    auth: Auth<TaskRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    if q.demo.is_some() {
        return Ok(Json(demo::skills()?));
    }
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let page = skills::page(&st, &auth.principal, project).await?;
    Ok(Json(serde_json::to_value(page).map_err(PageError::from)?))
}

/// `GET /api/skills/{name}`: one skill with its text, its versions and the last tasks that had it.
async fn skill_detail(
    State(st): State<PanelState>,
    auth: Auth<TaskRead>,
    Path(name): Path<String>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    let found = if q.demo.is_some() {
        demo::skill(&name)?
    } else {
        let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
        let detail = skills::detail(&st, &auth.principal, project, &name).await?;
        detail.map(serde_json::to_value).transpose().map_err(PageError::from)?
    };
    found.map(Json).ok_or(ApiError::NotFound("no such skill"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_of_an_endpoint_is_kept() {
        for (url, host) in [
            ("https://api.deepseek.com/v1", "api.deepseek.com"),
            ("https://API.Example.com:8443/v1?key=sk-secret#x", "api.example.com"),
            ("http://user:password@llm.internal/v1", "llm.internal"),
            ("http://[::1]:9/v1", "[::1]"),
            ("http://127.0.0.1:9", "127.0.0.1"),
            ("  https://host.example  ", "host.example"),
            ("", ""),
        ] {
            assert_eq!(host_of(url), host, "{url}");
        }
    }

    #[test]
    fn pages_are_named_as_the_panel_watches_them() {
        for page in Page::ALL {
            assert_eq!(Page::from_name(page.name()), Some(page));
        }
        assert_eq!(Page::from_name("agents"), None);
    }

    #[test]
    fn hosts_come_from_the_endpoint_or_its_variable_never_a_key() {
        let config = Config::parse(
            r#"
            [providers.a]
            base_url = "https://a.example/v1"
            model = "m"
            [providers.b]
            base_url_env = "T1_PAGES_B_URL"
            api_key_env = "T1_PAGES_B_KEY"
            model = "m"
            [providers.c]
            base_url_env = "T1_PAGES_C_URL"
            model = "m"
            [providers.pool]
            base_url = "https://pool.example/v1"
            model = "m"
            [[providers.pool.keys]]
            id = "k1"
            api_key_env = "T1_PAGES_KEY_1"
            [[providers.pool.keys]]
            id = "k2"
            api_key_env = "T1_PAGES_KEY_2"
            base_url = "https://second.example/v1"
            "#,
        )
        .unwrap();
        let env = Env::new(std::collections::HashMap::from([
            ("T1_PAGES_B_URL".to_owned(), "https://tok:sk-t1-pages@b.example/v1".to_owned()),
            ("T1_PAGES_B_KEY".to_owned(), "sk-t1-pages".to_owned()),
        ]));
        let pages = Pages::new(&config, &env);
        assert_eq!(
            (pages.host("a"), pages.host("b"), pages.host("c"), pages.host("z")),
            ("a.example", "b.example", "", "")
        );
        assert_eq!(
            (pages.key_host("pool", "k1"), pages.key_host("pool", "k2"), pages.key_host("pool", "gone")),
            ("pool.example", "second.example", "")
        );
        assert!(!format!("{pages:?}").contains("sk-t1"));
    }

    #[test]
    fn a_change_is_signalled_to_every_live_page() {
        let pages = Pages::default();
        let rx = pages.changes();
        assert!(!rx.has_changed().unwrap());
        pages.changed();
        assert!(rx.has_changed().unwrap());
    }

    #[test]
    fn the_day_starts_at_midnight_utc() {
        assert_eq!(day_start(1_797_552_000_000 + 5_000), 1_797_552_000_000);
        assert_eq!(day_start(1_797_552_000_000), 1_797_552_000_000);
    }
}
