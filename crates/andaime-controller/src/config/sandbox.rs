//! `[sandbox]` and the network profiles: where an agent's commands run and what they reach.

use super::project::ProjectSection;
use super::team::ClusterConfig;
use super::{Config, ConfigError, invalid};
use crate::reading;
use crate::sandbox::{DEFAULT_IMAGE, GateSandbox, NetProfile, OFFLINE, OWN_SITES, SandboxPlan};
use andaime_proto::{EgressProfile, Network, Sandbox};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The allowlist `name` of `hosts`, which stand at `key`, read as the worker's proxy reads them.
fn allowlist(name: &str, hosts: &[String], web_search: bool, key: &str) -> Result<NetProfile, ConfigError> {
    let egress = EgressProfile { name: name.to_owned(), allow: hosts.to_vec() };
    egress.validate().map_err(|e| invalid(key, e.problem))?;
    Ok(NetProfile::Allowlist { hosts: hosts.iter().map(|h| h.trim().to_owned()).collect(), web_search })
}

/// The network profile that all of `clusters` have, if they have one in common.
#[must_use]
pub fn network_of(clusters: &[ClusterConfig]) -> Option<&str> {
    let first = clusters.first()?.network_profile.as_str();
    clusters.iter().all(|c| c.network_profile == first).then_some(first)
}

/// `[sandbox]`: agents' calls run in a Docker container per agent on its worker. Off by
/// default: without it, agents' calls run as the worker's user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxSection {
    pub enabled: bool,
    /// The image sandboxes run: by default the one the workers of this version build by
    /// themselves. Only workers that have it take sandboxed agents.
    pub image: String,
    /// CPUs per sandbox, such as `2` or `0.5`.
    pub cpus: f64,
    /// Memory per sandbox, in MiB (no swap on top). A worker gives a sandbox at most half of its
    /// machine's.
    pub memory_mb: u32,
    /// Processes and threads per sandbox.
    pub pids: u32,
    /// The sandboxes the merge gate's checks run in, one per checkout.
    pub gate: GateSandboxSection,
}

impl Default for SandboxSection {
    fn default() -> Self {
        Self {
            enabled: false,
            image: DEFAULT_IMAGE.to_owned(),
            cpus: 2.0,
            // An agent runs the project's own whole check before it hands its work in: a build that
            // starts a process per CPU, a browser or two and the tests beside them are close to a
            // thousand threads.
            memory_mb: 8192,
            pids: 4096,
            gate: GateSandboxSection::default(),
        }
    }
}

/// `[sandbox.gate]`: the limits of the sandboxes the merge gate's checks run in, on workers that
/// can run them there. By default a check may use every CPU of its worker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateSandboxSection {
    pub cpus: f64,
    pub memory_mb: u32,
    pub pids: u32,
    /// The network profile of the checks: `direct`, `offline`, or one of `[network.profiles]`.
    pub network_profile: String,
}

impl Default for GateSandboxSection {
    fn default() -> Self {
        let g = GateSandbox::default();
        Self { cpus: g.cpus, memory_mb: g.memory_mb, pids: g.pids, network_profile: g.profile }
    }
}

/// `[network]`: the network profiles clusters name (`[[clusters]] network_profile`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkSection {
    /// `[network.profiles.<name>]`. `direct` and `offline` are built in.
    pub profiles: BTreeMap<String, ProfileSection>,
}

/// One network profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSection {
    pub kind: ProfileKind,
    /// For an allowlist: the hosts it allows, such as `pypi.org`, `*.example.com:443` or
    /// `192.0.2.7:8080`. Nothing else takes hosts.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// For an allowlist: whether its agents may use `web_search`. The words of a search leave from the
    /// controller, past the list, so they may not unless this says so.
    #[serde(default)]
    pub web_search: bool,
}

/// What a network profile lets a sandboxed agent reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileKind {
    /// Everything, unfiltered.
    Direct,
    /// Only `hosts`, through the worker's egress proxy.
    Allowlist,
    /// No network at all.
    Offline,
}

/// The longest profile name: it is sent as the egress profile's name.
const MAX_PROFILE_NAME: usize = 64;

/// A profile name: 1 to 64 letters, digits, `-`, `_` or `.`, starting with a letter or digit.
fn is_profile_name(name: &str) -> bool {
    (1..=MAX_PROFILE_NAME).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl Config {
    /// `[sandbox]`, checked as the worker checks a sandbox, so a worker never refuses one.
    pub(super) fn validate_sandbox(&self) -> Result<(), ConfigError> {
        let s = &self.sandbox;
        let probe = Sandbox {
            name: "probe".into(),
            dir: crate::sandbox::agent_dir("probe"),
            image: s.image.clone(),
            cpus: s.cpus,
            memory_mb: s.memory_mb,
            pids: s.pids,
            network: Network::Disabled,
            egress: None,
        };
        probe.validate().map_err(|e| invalid(format!("sandbox.{}", e.field), e.problem))?;
        let g = &s.gate;
        let probe = Sandbox { cpus: g.cpus, memory_mb: g.memory_mb, pids: g.pids, ..probe };
        probe.validate().map_err(|e| invalid(format!("sandbox.gate.{}", e.field), e.problem))?;
        if !self.profiles()?.contains_key(&g.network_profile) {
            return Err(invalid(
                "sandbox.gate.network_profile",
                format!("`{}` is not a network profile of this file", g.network_profile),
            ));
        }
        Ok(())
    }

    /// A project whose agents only read what is not to be trusted ([`ProjectSection::fills_in`]) is shut in.
    pub(super) fn only_reads_offline(
        &self,
        project: &ProjectSection,
        clusters: &[ClusterConfig],
    ) -> Result<(), ConfigError> {
        let offline = |network: &str| network == OFFLINE;
        let shut_in = self.sandbox.enabled
            && project.gate.network_profile.as_deref().is_some_and(offline)
            && clusters.iter().all(|c| offline(&c.network_profile));
        if project.fills_in.is_empty() || shut_in {
            return Ok(());
        }
        Err(invalid("project.fills_in", "needs sandboxes, and the network `offline` for all its agents and its checks"))
    }

    /// Whether a project that is to read under a limit has no way around it: its agents and its checks run in
    /// sandboxes, and reach the sites it names, through the controller, or nothing.
    pub(super) fn reads_under_its_limit(
        &self,
        p: &ProjectSection,
        clusters: &[ClusterConfig],
    ) -> Result<(), ConfigError> {
        let Some(limit) = reading::of(&self.reading, &p.name) else { return Ok(()) };
        if !self.sandbox.enabled {
            return Err(invalid(
                "sandbox.enabled",
                format!("[reading.{limit}] needs it: without sandboxes nothing is held to it"),
            ));
        }
        let gate = p.gate.network_profile.as_ref().unwrap_or(&self.sandbox.gate.network_profile);
        let all = clusters.iter().map(|c| &c.network_profile).chain([gate]);
        match all.into_iter().find(|profile| *profile != OWN_SITES && *profile != OFFLINE) {
            None => Ok(()),
            Some(open) => Err(invalid(
                "project.sites",
                format!(
                    "`{}` reads the web under [reading.{limit}]: name the sites it may open, for its agents and its \
                     checks alike. The network `{open}` would lead around the limit",
                    p.name
                ),
            )),
        }
    }

    /// Every network profile, the built-in ones included, checked: a name the worker takes,
    /// hosts only for an allowlist, and an allowlist's hosts as the worker's proxy reads them.
    ///
    /// # Errors
    /// The first profile that is wrong, naming its key.
    pub fn profiles(&self) -> Result<BTreeMap<String, NetProfile>, ConfigError> {
        self.profiles_for(&self.project)
    }

    /// [`Config::profiles`] as `project` has them: with its own sites, if it names any.
    pub(super) fn profiles_for(&self, project: &ProjectSection) -> Result<BTreeMap<String, NetProfile>, ConfigError> {
        let mut all = NetProfile::built_in();
        if !project.sites.is_empty() {
            let mut own = allowlist(OWN_SITES, &project.sites, false, "project.sites")?;
            if reading::of(&self.reading, &project.name).is_some()
                && let NetProfile::Allowlist { hosts, .. } = own
            {
                own = NetProfile::Read { hosts };
            }
            all.insert(OWN_SITES.to_owned(), own);
        }
        for (name, p) in &self.network.profiles {
            let key = format!("network.profiles.{name}");
            if all.contains_key(name) || name == OWN_SITES {
                return Err(invalid(key, format!("`{name}` is built in and cannot be redefined")));
            }
            if !is_profile_name(name) {
                return Err(invalid(
                    key,
                    format!(
                        "use 1 to {MAX_PROFILE_NAME} letters, digits, '-', '_' or '.', starting with a letter or digit"
                    ),
                ));
            }
            let profile = match p.kind {
                ProfileKind::Direct | ProfileKind::Offline if !p.hosts.is_empty() => {
                    return Err(invalid(format!("{key}.hosts"), "only an allowlist takes hosts"));
                }
                ProfileKind::Direct | ProfileKind::Offline if p.web_search => {
                    let why = "only an allowlist takes it: `direct` has the search, `offline` has not";
                    return Err(invalid(format!("{key}.web_search"), why));
                }
                ProfileKind::Direct => NetProfile::Direct,
                ProfileKind::Offline => NetProfile::Offline,
                ProfileKind::Allowlist => allowlist(name, &p.hosts, p.web_search, &format!("{key}.hosts"))?,
            };
            all.insert(name.clone(), profile);
        }
        Ok(all)
    }

    /// The run's sandbox settings, or `None` when `[sandbox]` is off.
    ///
    /// # Errors
    /// A network profile is wrong (never after [`Config::validated`]).
    pub fn sandbox_plan(&self) -> Result<Option<SandboxPlan>, ConfigError> {
        if !self.sandbox.enabled {
            return Ok(None);
        }
        let s = &self.sandbox;
        Ok(Some(SandboxPlan {
            image: s.image.clone(),
            cpus: s.cpus,
            memory_mb: s.memory_mb,
            pids: s.pids,
            profiles: self.profiles()?,
            gate: GateSandbox {
                cpus: s.gate.cpus,
                memory_mb: s.gate.memory_mb,
                pids: s.gate.pids,
                profile: s.gate.network_profile.clone(),
            },
        }))
    }
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;
