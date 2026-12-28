//! The Network page: the network profiles, the clusters that use them, and the requests the
//! profiles refused.
//!
//! Profiles come from `[network.profiles.<name>]` in `andaime.toml`, besides the built-in
//! `direct` and `offline`. They are enforced only with `[sandbox] enabled`: then every agent
//! call runs in a sandbox whose network is its cluster's profile, and the egress proxy's refusals
//! are stored per call. Without sandboxes the page shows the profiles, `enforced: false`, and no
//! refusals.

use crate::config::{ClusterConfig, Config, ProfileKind as ConfigKind};
use crate::panel::PanelState;
use crate::sandbox::OWN_SITES;
use andaime_store::{AgentState, BlockedRow, BlockedWindow, MAX_BLOCKED_ROWS, StoreError, now_ms};
use serde::Serialize;
use std::collections::HashMap;

/// The profile agents get by default: the worker's own connection.
pub const DIRECT: &str = "direct";
/// No network at all.
pub const OFFLINE: &str = "offline";
/// The page lists the last hour's refusals.
const HOUR_MS: i64 = 60 * 60 * 1000;
/// At most this many refused requests on the page.
const MAX_BLOCKED: usize = 500;
/// What the egress proxy refuses under every profile.
const ALWAYS_BLOCKED: [&str; 4] = [
    "loopback and the worker's own addresses",
    "private networks (10/8, 172.16/12, 192.168/16, fc00::/7, NAT64 and other non-global ranges)",
    "link-local addresses and cloud metadata (169.254.0.0/16, fe80::/10)",
    "any name that resolves to one of these",
];

/// direct: anything. allowlist: only `hosts`, through the egress proxy. offline: no network.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileKind {
    Direct,
    Allowlist,
    Offline,
}

impl From<ConfigKind> for ProfileKind {
    fn from(k: ConfigKind) -> Self {
        match k {
            ConfigKind::Direct => Self::Direct,
            ConfigKind::Allowlist => Self::Allowlist,
            ConfigKind::Offline => Self::Offline,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetworkProfile {
    pub name: String,
    pub kind: ProfileKind,
    /// One line, or empty.
    pub description: String,
    /// An allowlist's hosts; empty for the other kinds.
    pub hosts: Vec<String>,
    /// The ids of the clusters that use it.
    pub clusters: Vec<String>,
    /// The agents of those clusters.
    pub agents: u32,
    /// Requests refused in the last hour; `None` while profiles are not enforced.
    pub blocked_hour: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetworkCluster {
    pub id: String,
    pub name: String,
    pub agents: u32,
    /// A [`NetworkProfile`] name.
    pub profile: String,
}

/// A request a profile refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BlockedRequest {
    /// Unique and stable.
    pub id: String,
    pub at: i64,
    pub agent: String,
    pub profile: String,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct NetworkPage {
    /// Whether the egress proxy enforces the profiles.
    pub enforced: bool,
    /// Every profile: the defined ones and the built-in ones.
    pub profiles: Vec<NetworkProfile>,
    /// In `andaime.toml`'s order.
    pub clusters: Vec<NetworkCluster>,
    /// The last hour's, newest first, at most 500.
    pub blocked: Vec<BlockedRequest>,
    /// What no profile lets through; empty while profiles are not enforced.
    pub always_blocked: Vec<String>,
}

/// The page now; empty without a run.
///
/// # Errors
/// The store failed.
pub async fn page(st: &PanelState, project: &str) -> Result<NetworkPage, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(NetworkPage::default()) };
    let mut agents: HashMap<String, u32> = HashMap::new();
    let stopped = AgentState::Stopped.as_str();
    for count in ctx.store.agent_counts(ctx.run_id).await? {
        if count.state != stopped {
            let n = agents.entry(count.cluster).or_default();
            *n = n.saturating_add(count.n);
        }
    }
    let config = st.overview.config();
    let project_config = st.projects.project_config(project);
    let clusters = project_config.as_ref().map_or(config.clusters.as_slice(), |c| c.clusters.as_slice());
    let window = if config.sandbox.enabled {
        let since = now_ms().saturating_sub(HOUR_MS);
        Some(ctx.store.blocked_window(ctx.run_id, since, MAX_BLOCKED_ROWS).await?)
    } else {
        None
    };
    let sites = project_config.as_ref().map_or(config.project.sites.as_slice(), |c| c.project.sites.as_slice());
    Ok(view_with(config, (clusters, sites), &agents, window.as_ref()))
}

/// `window`: the last hour's refusals, newest first, with every profile's total over the hour.
#[cfg(test)]
fn view(config: &Config, agents: &HashMap<String, u32>, window: Option<&BlockedWindow>) -> NetworkPage {
    view_with(config, (&config.clusters, &config.project.sites), agents, window)
}

fn view_with(
    config: &Config,
    (clusters, sites): (&[ClusterConfig], &[String]),
    agents: &HashMap<String, u32>,
    window: Option<&BlockedWindow>,
) -> NetworkPage {
    let enforced = config.sandbox.enabled;
    let count = |id: &str| agents.get(id).copied().unwrap_or(0);
    let mut defined: Vec<(String, ProfileKind, Vec<String>, &str)> = config
        .network
        .profiles
        .iter()
        .map(|(name, p)| (name.clone(), ProfileKind::from(p.kind), p.hosts.clone(), ""))
        .collect();
    if !sites.is_empty() {
        defined.push((OWN_SITES.to_owned(), ProfileKind::Allowlist, sites.to_vec(), "the sites this project names"));
    }
    defined.push((DIRECT.to_owned(), ProfileKind::Direct, Vec::new(), "the worker's own connection, unfiltered"));
    defined.push((OFFLINE.to_owned(), ProfileKind::Offline, Vec::new(), "no network at all"));
    let profiles = defined
        .into_iter()
        .map(|(name, kind, hosts, description)| {
            let users: Vec<&ClusterConfig> = clusters.iter().filter(|c| c.network_profile == name).collect();
            let blocked_hour = enforced.then(|| {
                let n = window.and_then(|w| w.totals.get(&name)).copied().unwrap_or(0);
                u32::try_from(n).unwrap_or(u32::MAX)
            });
            NetworkProfile {
                clusters: users.iter().map(|c| c.id.clone()).collect(),
                agents: users.iter().map(|c| count(&c.id)).sum(),
                description: description.to_owned(),
                name,
                kind,
                hosts,
                blocked_hour,
            }
        })
        .collect();
    NetworkPage {
        enforced,
        profiles,
        clusters: clusters
            .iter()
            .map(|c| NetworkCluster {
                id: c.id.clone(),
                name: c.name.clone(),
                agents: count(&c.id),
                profile: c.network_profile.clone(),
            })
            .collect(),
        blocked: window
            .map(|w| w.rows.iter().flat_map(blocked_requests).take(MAX_BLOCKED).collect())
            .unwrap_or_default(),
        always_blocked: if enforced { ALWAYS_BLOCKED.iter().map(|s| (*s).to_owned()).collect() } else { Vec::new() },
    }
}

/// One entry per refused `host:port` of a call.
fn blocked_requests(row: &BlockedRow) -> impl Iterator<Item = BlockedRequest> + '_ {
    row.hosts.iter().enumerate().map(move |(i, target)| {
        // The proxy writes `{host}:{port}`, an IPv6 host with or without brackets.
        let (host, port) = match target.rsplit_once(':').map(|(h, p)| (h, p.parse::<u16>())) {
            Some((h, Ok(p))) => (h, p),
            _ => (target.as_str(), 0),
        };
        BlockedRequest {
            id: format!("{}-{i}", row.id),
            at: row.at,
            agent: row.agent_id.clone(),
            profile: row.profile.clone(),
            host: host.trim_start_matches('[').trim_end_matches(']').to_owned(),
            port,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProfileSection;
    use std::collections::BTreeMap;

    fn cluster(id: &str, profile: &str) -> ClusterConfig {
        ClusterConfig {
            id: id.into(),
            name: id.to_uppercase(),
            network_profile: profile.into(),
            ..ClusterConfig::default()
        }
    }

    fn config(enabled: bool) -> Config {
        let mut c = Config {
            clusters: vec![cluster("store", "builders"), cluster("audit", "offline"), cluster("bill", "builders")],
            ..Config::default()
        };
        c.network.profiles.insert(
            "builders".into(),
            ProfileSection {
                kind: ConfigKind::Allowlist,
                hosts: vec!["pypi.org".into(), "*.crates.io:443".into()],
                web_search: false,
            },
        );
        c.network
            .profiles
            .insert("wide".into(), ProfileSection { kind: ConfigKind::Direct, hosts: Vec::new(), web_search: false });
        c.sandbox.enabled = enabled;
        c
    }

    fn row(id: i64, profile: &str, blocked: u64, hosts: &[&str]) -> BlockedRow {
        BlockedRow {
            id,
            run_id: 1,
            at: 1_000 + id,
            agent_id: "builder-01".into(),
            exec_id: format!("e{id}"),
            profile: profile.into(),
            allowed: 3,
            blocked,
            hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
        }
    }

    fn agents() -> HashMap<String, u32> {
        HashMap::from([("store".to_owned(), 3), ("bill".to_owned(), 2), ("audit".to_owned(), 1)])
    }

    /// A window whose totals sum `rows`' refused counts, as the store returns it.
    fn window(rows: &[BlockedRow]) -> BlockedWindow {
        let mut totals: BTreeMap<String, u64> = BTreeMap::new();
        for r in rows {
            *totals.entry(r.profile.clone()).or_default() += r.blocked;
        }
        BlockedWindow { rows: rows.to_vec(), totals }
    }

    #[test]
    fn the_defined_profiles_come_first_then_the_builtins() {
        let page = view(&config(false), &agents(), None);
        assert!(!page.enforced);
        let names: Vec<&str> = page.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["builders", "wide", "direct", "offline"]);
        let builders = &page.profiles[0];
        assert_eq!(
            (builders.kind, &builders.hosts, &builders.clusters, builders.agents),
            (
                ProfileKind::Allowlist,
                &vec!["pypi.org".to_owned(), "*.crates.io:443".to_owned()],
                &vec!["store".to_owned(), "bill".to_owned()],
                5
            )
        );
        assert_eq!(builders.blocked_hour, None, "nothing is counted while not enforced");
        assert!(page.profiles[1].clusters.is_empty() && page.profiles[2].clusters.is_empty());
        assert_eq!((page.profiles[3].kind, page.profiles[3].agents), (ProfileKind::Offline, 1));
        assert_eq!(
            page.clusters[1],
            NetworkCluster { id: "audit".into(), name: "AUDIT".into(), agents: 1, profile: "offline".into() }
        );
        assert!(page.blocked.is_empty() && page.always_blocked.is_empty());

        let mut own = config(true);
        own.project.sites = vec!["tomcat.apache.org".into()];
        own.clusters = vec![cluster("build", OWN_SITES)];
        let page = view(&own, &HashMap::from([("build".to_owned(), 4)]), None);
        let sites = page.profiles.iter().find(|p| p.name == OWN_SITES).unwrap();
        assert_eq!((&sites.hosts, sites.agents), (&own.project.sites, 4));
    }

    #[test]
    fn with_sandboxes_on_the_refusals_are_listed_and_counted_per_profile() {
        let rows = [
            row(7, "builders", 4, &["evil.example:443", "[2001:db8::1]:80"]),
            row(5, "builders", 1, &["10.0.0.9:22"]),
            row(4, "offline", 2, &["2001:db8::2:443", "no-port"]),
        ];
        let page = view(&config(true), &agents(), Some(&window(&rows)));
        assert!(page.enforced && !page.always_blocked.is_empty());
        let counts: Vec<Option<u32>> = page.profiles.iter().map(|p| p.blocked_hour).collect();
        assert_eq!(counts, [Some(5), Some(0), Some(0), Some(2)], "per call, not per host");
        let got: Vec<(&str, &str, u16)> =
            page.blocked.iter().map(|b| (b.id.as_str(), b.host.as_str(), b.port)).collect();
        assert_eq!(
            got,
            [
                ("7-0", "evil.example", 443),
                ("7-1", "2001:db8::1", 80),
                ("5-0", "10.0.0.9", 22),
                ("4-0", "2001:db8::2", 443),
                ("4-1", "no-port", 0),
            ]
        );
        assert_eq!((page.blocked[0].agent.as_str(), page.blocked[0].at), ("builder-01", 1_007));
    }

    #[test]
    fn the_page_lists_at_most_500_refusals() {
        let hosts: Vec<String> = (0..20).map(|i| format!("h{i}.example:443")).collect();
        let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
        let rows: Vec<BlockedRow> = (0..30).map(|i| row(i, "builders", 20, &hosts)).collect();
        assert_eq!(view(&config(true), &agents(), Some(&window(&rows))).blocked.len(), MAX_BLOCKED);
    }

    #[test]
    fn the_hour_totals_include_the_rows_the_list_bound_left_out() {
        let rows = [row(7, "builders", 4, &["evil.example:443"])];
        let mut totals = window(&rows).totals;
        totals.insert("builders".into(), 1_500);
        let big = BlockedWindow { rows: rows.to_vec(), totals };
        let page = view(&config(true), &agents(), Some(&big));
        assert_eq!(page.profiles[0].blocked_hour, Some(1_500), "the count is over the whole hour");
        assert_eq!(page.blocked.len(), 1, "the list stays bounded to what the query returned");
    }
}
