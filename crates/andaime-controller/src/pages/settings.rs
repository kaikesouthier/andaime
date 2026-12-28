//! The Settings page: the run (its goal, done-test and checks), the paid accounts' budgets, the
//! roles' models, the web search backends and the enrollment tokens.

use super::host_of;
use crate::config::{CheckSection, Config, Env, MODEL_ROLES, ModelRef, RoleSection, WebProxySummary};
use crate::panel::PanelState;
use crate::run::{Check, ModelRole, Spend};
use andaime_store::{StoreError, TokenRow};
use serde::Serialize;

/// The run's settings, or before the first one what `[project]` gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunView {
    pub project: String,
    pub goal: String,
    /// `None`: no done-test.
    pub done_test: Option<String>,
    /// The merge gate's checks, then those that only `finish` runs.
    pub checks: Vec<Check>,
}

/// One role's models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RoleModels {
    pub role: ModelRole,
    /// `None`: not configured.
    pub main: Option<ModelRef>,
    pub fallback: Option<ModelRef>,
    pub rescue: Option<ModelRef>,
}

/// The `web_search` backends as Settings shows them: the SearXNG host and the environment
/// variables' names, never a key value or a URL with credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SearchView {
    /// The host of the owner's service that is asked first; empty when there is none.
    pub first_host: String,
    /// The variable that holds its key, when one is named.
    pub first_api_key_env: Option<String>,
    /// Whether that variable is set.
    pub first_api_key_set: bool,
    /// The SearXNG server or gateway's host; empty when none is configured.
    pub searxng_host: String,
    /// The variable that holds the SearXNG gateway's API key, when one is named.
    pub searxng_api_key_env: Option<String>,
    /// Whether that variable is set. The key itself never leaves the controller.
    pub searxng_api_key_set: bool,
    /// Whether the Brave Search API key (`BRAVE_SEARCH_API_KEY`) is set.
    pub brave_configured: bool,
}

impl SearchView {
    /// The view of `config` with the keys resolved through `env`.
    #[must_use]
    pub fn of(config: &Config, env: &Env) -> Self {
        let is_set = |name: Option<&str>| name.is_some_and(|name| env.get(name).is_some());
        let first = &config.search.first;
        let first_host = first.address().ok().flatten().map(|url| host_of(url.as_str())).unwrap_or_default();
        let searxng_host = config.search.searxng().ok().flatten().map(|url| host_of(url.as_str())).unwrap_or_default();
        Self {
            first_host,
            first_api_key_env: first.key_var().map(str::to_owned),
            first_api_key_set: is_set(first.key_var()),
            searxng_host,
            searxng_api_key_env: config.search.searxng_key_var().map(str::to_owned),
            searxng_api_key_set: is_set(config.search.searxng_key_var()),
            brave_configured: is_set(Some(crate::run::search::BRAVE_KEY)),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SettingsPage {
    pub run: RunView,
    /// Every budgeted account's day; empty when none is set.
    pub budget: Vec<Spend>,
    /// The four roles, in order.
    pub roles: Vec<RoleModels>,
    pub search: SearchView,
    /// The web tools' proxy (host and variable only, never credentials).
    pub web_proxy: WebProxySummary,
    /// Newest first, all of them.
    pub tokens: Vec<TokenRow>,
}

/// The page now. Without a run, with what its run will begin with.
///
/// # Errors
/// The store failed.
pub async fn page(st: &PanelState, project: &str) -> Result<SettingsPage, StoreError> {
    let config = st.overview.config();
    let project_config = st.projects.project_config(project);
    let roles = project_config.as_ref().map_or_else(|| config.merged_roles(None), |c| config.roles_of(c));
    let run = if let Some(ctx) = st.projects.run_ctx(project) {
        let s = &ctx.settings;
        RunView {
            project: s.project.clone(),
            goal: s.goal.clone(),
            done_test: s.done_test.clone(),
            checks: s.checks.iter().chain(&s.gate.at_finish).cloned().collect(),
        }
    } else {
        let p = project_config.as_ref().map_or(&config.project, |c| &c.project);
        let checks = |gate: bool| p.checks.iter().filter(move |c| c.gate == gate).map(CheckSection::check);
        RunView {
            project: p.name.clone(),
            goal: p.goal.clone(),
            done_test: p.done_test.clone(),
            checks: checks(true).chain(checks(false)).collect(),
        }
    };
    Ok(SettingsPage {
        run,
        budget: st.projects.model_hub().budget().spend(),
        roles: MODEL_ROLES
            .into_iter()
            .map(|role| {
                let r = roles.get(role);
                RoleModels {
                    role,
                    main: r.map(RoleSection::main),
                    fallback: r.and_then(|r| r.fallback.clone()),
                    rescue: r.and_then(|r| r.rescue.clone()),
                }
            })
            .collect(),
        search: st.pages.search().clone(),
        web_proxy: st.pages.web_proxy(),
        tokens: st.store.list_tokens().await?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn the_search_view_names_the_host_and_the_key_variable_never_the_key() {
        let empty = SearchView::of(&Config::default(), &Env::new(HashMap::new()));
        assert_eq!(empty, SearchView::default());
        let config = Config::parse(
            r#"
            [search]
            searxng_url = "http://user:pass@searx.internal:8080/v1/search?token=leak"
            searxng_api_key_env = "SEARXNG_API_KEY"
            "#,
        );
        // A URL with credentials is refused by validation, so it never reaches the panel.
        assert!(config.is_err());
        let config = Config::parse(
            r#"
            [search]
            searxng_url = "http://searx.internal:8080/v1/search"
            searxng_api_key_env = "SEARXNG_API_KEY"
            [search.first]
            url = "https://search.example"
            api_key_env = "OWN_SEARCH_KEY"
            "#,
        )
        .unwrap();
        let env = Env::new(HashMap::from([
            ("SEARXNG_API_KEY".to_owned(), "sx_secret_value".to_owned()),
            (crate::run::search::BRAVE_KEY.to_owned(), "brave_secret_value".to_owned()),
        ]));
        let view = SearchView::of(&config, &env);
        assert_eq!(view.searxng_host, "searx.internal");
        assert_eq!(view.searxng_api_key_env.as_deref(), Some("SEARXNG_API_KEY"));
        assert!(view.searxng_api_key_set && view.brave_configured);
        assert_eq!((view.first_host.as_str(), view.first_api_key_set), ("search.example", false));
        let shown = serde_json::to_string(&view).unwrap();
        assert!(!shown.contains("sx_secret_value") && !shown.contains("brave_secret_value"), "{shown}");
        let unset = Env::new(HashMap::from([("SEARXNG_API_KEY".to_owned(), String::new())]));
        let view = SearchView::of(&config, &unset);
        assert!(!view.searxng_api_key_set);
    }
}
