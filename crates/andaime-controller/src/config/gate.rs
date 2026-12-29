//! `[project.gate]` and its checks: what runs before a change lands.

use super::providers::default_enabled;
use super::{ConfigError, invalid};
use crate::run::{CacheMode, Check, GateSettings};
use crate::sandbox::NetProfile;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One check of the merge gate (`[[project.checks]]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSection {
    pub name: String,
    pub command: String,
    #[serde(default = "default_check_timeout")]
    pub timeout_secs: u32,
    /// Run this check at `finish` on a clean checkout of the pushed head (`project.gate.pre_gate`
    /// must be on).
    #[serde(default)]
    pub pre_gate: bool,
    /// Off: only `finish` runs it, for a quick look at what another check covers in the gate.
    #[serde(default = "default_enabled")]
    pub gate: bool,
    /// `finish` leaves the check out when the change touches nothing but these files.
    #[serde(default)]
    pub ignore: Vec<String>,
    /// `"off"` opts the check out of the gate cache; omitted inherits `project.gate.cache`.
    #[serde(default)]
    pub cache: Option<CacheMode>,
}

impl CheckSection {
    pub(crate) fn check(&self) -> Check {
        Check {
            name: self.name.clone(),
            command: self.command.clone(),
            timeout_secs: self.timeout_secs,
            pre_gate: self.pre_gate,
            ignore: self.ignore.clone(),
            cache: self.cache,
        }
    }
}

/// The `[project.gate]` section: finish-time preflight and the verified check cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateSection {
    /// Master switch for finish-time preflight on a clean checkout. On: an agent that hears of a
    /// slip while it still has the task repairs it in minutes; one sent back by the gate starts over.
    pub pre_gate: bool,
    /// Include the task's done-test in finish-time preflight: yes, unless told not to.
    pub pre_gate_done_test: bool,
    /// Seconds the whole preflight may take (checkout, probe, checks), 1 to 3600.
    pub pre_gate_timeout_secs: u32,
    /// `"off"` or `"run"`; `"run"` requires `toolchain_probe`.
    pub cache: CacheMode,
    /// Shell command whose successful output identifies the toolchain for the check cache.
    pub toolchain_probe: Option<String>,
    /// The network profile of this project's checks. Unset: `sandbox.gate.network_profile`.
    pub network_profile: Option<String>,
    /// The files and folders that the owner keeps to themself, such as the check itself: all agents are told,
    /// `finish` refuses a change of them, and so does the gate.
    pub owned: Vec<String>,
}

impl Default for GateSection {
    fn default() -> Self {
        let g = GateSettings::default();
        Self {
            pre_gate: g.pre_gate,
            pre_gate_done_test: true,
            pre_gate_timeout_secs: g.pre_gate_timeout_secs,
            cache: g.cache,
            toolchain_probe: g.toolchain_probe,
            network_profile: None,
            owned: g.owned,
        }
    }
}

impl GateSection {
    /// Whether the checks' network profile, if one is named, is one of `profiles`.
    pub(super) fn known_network(&self, profiles: &BTreeMap<String, NetProfile>) -> Result<(), ConfigError> {
        match &self.network_profile {
            Some(name) if !profiles.contains_key(name) => {
                let why = format!("`{name}` is not a network profile: define [network.profiles.{name}]");
                Err(invalid("project.gate.network_profile", why))
            }
            _ => Ok(()),
        }
    }
}

fn default_check_timeout() -> u32 {
    600
}

/// The TOML spelling of a cache mode.
pub(super) fn cache_mode_str(mode: CacheMode) -> &'static str {
    match mode {
        CacheMode::Off => "off",
        CacheMode::Run => "run",
    }
}

#[must_use]
pub fn default_phases() -> Vec<String> {
    ["discover", "build", "harden", "run"].map(String::from).to_vec()
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
