//! `web_search`, a controller tool: the query goes to the search backends from the controller
//! (free services first, then a self-hosted SearXNG or a SearXNG gateway with an optional API
//! key, then the Brave Search API: see [`andaime_web::search`]); the pages found are then read
//! with `web_fetch` in the agent's sandbox, under its network profile.
//!
//! An agent whose cluster's network profile is `offline` gets no search: it is meant to reach
//! nothing.

use super::{Caller, ControllerTool, RunCtx, RunSettings};
use crate::config::{Config, ConfigError, Env, SearxngAuth};
use crate::sandbox::{NetProfile, OFFLINE};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_web::search::{self, Answer, Query, ReqwestHttp, Search, SearxNg, SearxNgAuth};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// The environment variable that holds the Brave Search API key, read by name.
pub const BRAVE_KEY: &str = "BRAVE_SEARCH_API_KEY";

/// `web_search`.
pub struct WebSearchTool {
    search: Arc<Search>,
}

impl WebSearchTool {
    #[must_use]
    pub fn new(search: Arc<Search>) -> Self {
        Self { search }
    }

    /// The owner's own service of `[search.first]` before all others, when there is one. Then the standard
    /// backends: SearXNG from `[search] searxng_url` (with the gateway key named by
    /// `searxng_api_key_env`, when set), Brave when [`BRAVE_KEY`] is set. No key is logged.
    ///
    /// # Errors
    /// `searxng_url` is not valid, or the HTTP client cannot be built.
    pub fn from_config(config: &Config, env: &Env) -> Result<Self, ConfigError> {
        config.search.validate()?;
        let searxng = config.search.searxng()?.map(|base| {
            let mut backend = SearxNg::new(base);
            if let Some(key) = config.search.searxng_api_key(env) {
                let auth = match config.search.searxng_auth {
                    SearxngAuth::ApiKey => SearxNgAuth::ApiKey,
                    SearxngAuth::Bearer => SearxNgAuth::Bearer,
                };
                backend = backend.with_key(&key, auth);
            }
            backend
        });
        let brave = env.get(BRAVE_KEY);
        let http = ReqwestHttp::new().map_err(|e| ConfigError::Invalid {
            key: "search".into(),
            problem: format!("the search client cannot be built: {e}"),
        })?;
        let own = &config.search.first;
        let first = own.address()?.map(|base| {
            let key = own.key_var().and_then(|name| env.get(name)).unwrap_or_default();
            SearxNg::new(base).with_key(&key, SearxNgAuth::Bearer)
        });
        let search = Search::standard(Arc::new(http), searxng, brave).led_by(first);
        let tiers: Vec<String> = search.backends().iter().map(|t| t.join("+")).collect();
        tracing::info!(backends = %tiers.join(" then "), "web search is ready");
        Ok(Self::new(Arc::new(search)))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    query: String,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    site: Option<String>,
    #[serde(default)]
    lang: Option<String>,
}

/// The call's query, or the message saying what is wrong with it.
fn query_of(args: &Value) -> Result<Query, String> {
    let a: Args = serde_json::from_value(args.clone()).map_err(|e| format!("Error: invalid input: {e}"))?;
    Query::new(&a.query, a.max_results, a.site.as_deref(), a.lang.as_deref()).map_err(|e| format!("Error: {e}."))
}

/// The tool's name.
pub const WEB_SEARCH: &str = "web_search";

/// Whether `cluster`'s network profile lets its agents search the web: the words of a search leave from
/// the controller, whatever its sandboxes can reach.
#[must_use]
pub fn may_search(settings: &RunSettings, cluster: &str) -> bool {
    let Some(c) = settings.clusters.iter().find(|c| c.id == cluster) else { return true };
    match &settings.sandbox {
        Some(plan) => plan.profiles.get(&c.network_profile).is_none_or(NetProfile::searches),
        None => c.network_profile != OFFLINE,
    }
}

#[async_trait]
impl ControllerTool for WebSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: WEB_SEARCH.into(),
            description: "Search the web, code and questions with several free services at once. You get titles, \
                          addresses and short extracts: read the best sources with web_fetch before you rely on \
                          them. Asking the same again right away brings nothing new."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": search::MAX_RESULTS, "description": "Default 10"},
                    "site": {"type": "string", "description": "Only from this host"},
                    "lang": {"type": "string", "description": "Such as en or pt-BR"}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let query = match query_of(args) {
            Ok(q) => q,
            Err(message) => return HostResult::error(message),
        };
        let cluster = match ctx.store.agent(&caller.agent).await {
            Ok(Some(agent)) => agent.cluster,
            Ok(None) => String::new(),
            Err(e) => return HostResult::error(format!("Error: the search could not start: {e}.")),
        };
        if !may_search(&ctx.settings, &cluster) {
            return HostResult::error("Error: this project's network limit leaves out web_search.");
        }
        let report = self.search.search(&query).await;
        let answered: Vec<&str> =
            report.backends.iter().filter_map(|(name, a)| matches!(a, Answer::Hits(_)).then_some(*name)).collect();
        tracing::debug!(agent = %caller.agent, results = report.results.len(), answered = %answered.join(","), "web search");
        let text = search::render(&query, &report);
        if report.results.is_empty() && answered.is_empty() {
            return HostResult::error(format!(
                "{text}\nNo search service answered just now. Try again in a few minutes, or read known sources \
                 with web_fetch."
            ));
        }
        HostResult::ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::Cluster;
    use crate::sandbox::SandboxPlan;
    use andaime_agent::{LadderConfig, Playbook, Role};
    use std::collections::HashMap;
    use std::time::Duration;

    #[test]
    fn the_arguments_are_checked() {
        let q = query_of(&json!({"query": "proxmox backups", "max_results": 5, "site": "pbs.proxmox.com"})).unwrap();
        assert_eq!(
            (q.text.as_str(), q.max_results, q.site.as_deref()),
            ("proxmox backups", 5, Some("pbs.proxmox.com"))
        );
        assert!(query_of(&json!({"query": " "})).unwrap_err().contains("empty"));
        assert!(query_of(&json!({"q": "x"})).unwrap_err().contains("unknown field"));
        assert!(query_of(&json!({"query": "x", "lang": "klingon!"})).unwrap_err().contains("language tag"));
    }

    fn settings(profile: &str, plan: Option<SandboxPlan>) -> RunSettings {
        let cluster = Cluster {
            id: "study".into(),
            role: Role::Researcher,
            agents: 1,
            playbook: Playbook { name: "study".into(), text: String::new() },
            network_profile: profile.to_owned(),
        };
        RunSettings {
            project: "demo".into(),
            goal: "g".into(),
            standards: None,
            pages: crate::run::pages::Pages::default(),
            done_test: None,
            checks: Vec::new(),
            clusters: vec![cluster],
            exclude_workers: Vec::new(),
            max_send_backs: 3,
            lease_policy: andaime_store::LeasePolicy::Legacy,
            max_conflict_send_backs: 0,
            gate_parallelism: 1,
            gate_batch_size: 1,
            gate_per_worker: 1,
            gate: crate::run::GateSettings::default(),
            pool: crate::run::scale::PoolSettings::default(),
            helpers: andaime_store::HelperLimits::default(),
            critic: crate::config::CriticSection::default(),
            review_every: Duration::from_secs(900),
            max_turns: 20,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: plan,
            flow: crate::run::FlowSettings::default(),
        }
    }

    #[test]
    fn the_network_profile_says_who_may_search() {
        let cluster = "study";
        assert!(!may_search(&settings(OFFLINE, None), cluster));
        assert!(may_search(&settings("direct", None), cluster));
        let list = |web_search| NetProfile::Allowlist { hosts: vec!["tomcat.apache.org".into()], web_search };
        let plan = SandboxPlan {
            image: "i".into(),
            cpus: 1.0,
            memory_mb: 512,
            pids: 64,
            profiles: [
                ("quiet".to_owned(), NetProfile::Offline),
                ("pool".to_owned(), NetProfile::Direct),
                ("vendors".to_owned(), list(false)),
                ("wider".to_owned(), list(true)),
            ]
            .into(),
            gate: crate::sandbox::GateSandbox::default(),
        };
        for (profile, may) in [("quiet", false), ("pool", true), ("vendors", false), ("wider", true)] {
            assert_eq!(may_search(&settings(profile, Some(plan.clone())), cluster), may, "{profile}");
        }
        assert!(may_search(&settings(OFFLINE, None), "no-such-cluster"));
    }

    #[test]
    fn the_tiers_follow_the_config_and_the_brave_key() {
        // A blank value in the env file counts as unset, whatever the process environment holds.
        let unset = Env::new(HashMap::from([(BRAVE_KEY.to_owned(), String::new())]));
        let tool = WebSearchTool::from_config(&Config::default(), &unset).unwrap();
        assert_eq!(tool.search.backends().len(), 1, "only the free tier without SearXNG or a key");
        let mut config = Config::default();
        config.search.searxng_url = "http://127.0.0.1:8888".into();
        let set = Env::new(HashMap::from([(BRAVE_KEY.to_owned(), "a-test-key".to_owned())]));
        let tool = WebSearchTool::from_config(&config, &set).unwrap();
        let tiers = tool.search.backends();
        assert_eq!(tiers.get(1..), Some(&[vec!["searxng"], vec!["brave"]][..]), "{tiers:?}");
        config.search.first.url = "https://search.example".into();
        let tool = WebSearchTool::from_config(&config, &set).unwrap();
        assert_eq!(tool.search.backends().first(), Some(&vec!["first"]));
        config.search.searxng_url = "ftp://127.0.0.1/".into();
        assert!(WebSearchTool::from_config(&config, &unset).is_err());
    }

    #[test]
    fn a_searxng_gateway_key_is_read_by_its_environment_name() {
        let mut config = Config::default();
        config.search.searxng_url = "http://127.0.0.1:8080/v1/search".into();
        config.search.searxng_api_key_env = "SEARXNG_API_KEY".into();
        config.search.searxng_auth = SearxngAuth::Bearer;
        assert_eq!(config.search.searxng_key_var(), Some("SEARXNG_API_KEY"));
        let keyed = Env::new(HashMap::from([
            ("SEARXNG_API_KEY".to_owned(), "sx_test".to_owned()),
            (BRAVE_KEY.to_owned(), String::new()),
        ]));
        assert_eq!(config.search.searxng_api_key(&keyed).as_deref(), Some("sx_test"));
        let tool = WebSearchTool::from_config(&config, &keyed).unwrap();
        assert_eq!(
            tool.search.backends(),
            vec![
                vec!["duckduckgo", "marginalia", "wikipedia", "github", "stackexchange", "hackernews"],
                vec!["searxng"]
            ]
        );
        // A blank or absent variable leaves the gateway keyless, not an error.
        let unset = Env::new(HashMap::from([("SEARXNG_API_KEY".to_owned(), String::new())]));
        assert_eq!(config.search.searxng_api_key(&unset), None);
        assert!(WebSearchTool::from_config(&config, &unset).is_ok());
        // A bad variable name is refused, naming the key.
        config.search.searxng_api_key_env = "not a name".into();
        let err = WebSearchTool::from_config(&config, &keyed).err().unwrap().to_string();
        assert!(err.contains("search.searxng_api_key_env"), "{err}");
        config.search.searxng_api_key_env = "SEARXNG_API_KEY".into();
        config.search.searxng_url = String::new();
        let err = WebSearchTool::from_config(&config, &keyed).err().unwrap().to_string();
        assert!(err.contains("search.searxng_api_key_env") && err.contains("search.searxng_url"), "{err}");
    }
}
