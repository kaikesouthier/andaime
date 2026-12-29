//! `[controller]`: where the panel and the workers' door listen, and how the store is written.

use super::{Config, ConfigError, between, invalid};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;

/// How durably the store answers a committed write (`[controller] store_sync`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreSync {
    /// SQLite `synchronous = FULL`: an answered write survives power loss.
    #[default]
    Full,
    /// SQLite `synchronous = NORMAL`: safe against a process crash, but a power loss can drop
    /// the newest committed writes. Faster for busy runs.
    Normal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControllerSection {
    /// State, certificates and the owner token. Owner-only.
    pub data_dir: PathBuf,
    /// The web panel: HTTPS, unless `panel_tls = false` behind a reverse proxy.
    pub panel_listen: SocketAddr,
    pub panel_tls: bool,
    /// Where workers dial in: always mutual TLS.
    pub worker_listen: SocketAddr,
    /// Extra DNS names and IP addresses for the controller's certificate. The host name,
    /// `localhost`, `127.0.0.1` and `::1` are always included.
    pub names: Vec<String>,
    pub heartbeat_secs: u32,
    /// A worker silent this long counts as offline. At least twice `heartbeat_secs`.
    pub offline_after_secs: u32,
    /// Events and finished execs older than this are deleted.
    pub keep_history_days: u32,
    /// The output of execs that finished longer ago than this is dropped, except what open work still
    /// needs. `None`, the default, keeps it.
    pub keep_output_days: Option<u32>,
    /// The messages of sessions that ended longer ago than this are dropped, all that an agent said and
    /// was told, except what open work or a researcher's files still need. `None`, the default, keeps them.
    pub keep_messages_days: Option<u32>,
    /// How durably the store answers a committed write; `full` by default.
    pub store_sync: StoreSync,
    /// The public half of the key the owner signs worker releases with. Without the file no release
    /// is stored or offered.
    pub release_key: PathBuf,
    /// The project legacy paths and live frames use when they name none. Defaults to the inline
    /// `[project]` (the legacy project); only an id present in the registry is accepted.
    #[serde(default)]
    pub default_project: Option<String>,
    /// How many projects may run at once. They share the workers, the provider accounts and the
    /// budget, so past some number each only gets slower.
    pub max_running_projects: u32,
}

impl Default for ControllerSection {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("/var/lib/andaime"),
            panel_listen: SocketAddr::from(([0, 0, 0, 0], 7300)),
            panel_tls: true,
            worker_listen: SocketAddr::from(([0, 0, 0, 0], 7301)),
            names: Vec::new(),
            heartbeat_secs: 10,
            offline_after_secs: 35,
            keep_history_days: 30,
            keep_output_days: None,
            keep_messages_days: None,
            store_sync: StoreSync::Full,
            release_key: andaime_release::apply::Paths::default().public_key,
            default_project: None,
            max_running_projects: 16,
        }
    }
}

impl ControllerSection {
    pub(super) fn validate(&self) -> Result<(), ConfigError> {
        // `has_root`, not `is_absolute`: `/var/lib/andaime` is meant, and on Windows it lacks a drive.
        if !self.data_dir.has_root() {
            return Err(invalid("controller.data_dir", "must be an absolute path"));
        }
        // Port 0 asks the system for any free port, so two of them do not clash.
        if self.panel_listen == self.worker_listen && self.panel_listen.port() != 0 {
            return Err(invalid("controller.worker_listen", "must differ from controller.panel_listen"));
        }
        between("controller.heartbeat_secs", self.heartbeat_secs, 1..=300)?;
        if self.offline_after_secs < self.heartbeat_secs.saturating_mul(2) {
            return Err(invalid("controller.offline_after_secs", "must be at least twice controller.heartbeat_secs"));
        }
        between("controller.max_running_projects", self.max_running_projects, 1..=1000)?;
        if self.keep_history_days == 0 {
            return Err(invalid("controller.keep_history_days", "must be at least 1"));
        }
        if self.keep_output_days == Some(0) {
            return Err(invalid("controller.keep_output_days", "must be at least 1, or left out to keep everything"));
        }
        if self.keep_messages_days == Some(0) {
            return Err(invalid("controller.keep_messages_days", "must be at least 1, or left out to keep everything"));
        }
        Ok(())
    }
}

impl Config {
    /// Every name the controller's certificate should carry.
    #[must_use]
    pub fn cert_names(&self) -> Vec<String> {
        let mut names = vec!["localhost".to_owned(), "127.0.0.1".to_owned(), "::1".to_owned()];
        if let Ok(host) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            names.push(host.trim().to_owned());
        }
        // A port bound to one address is reached by it (the admin CLI dials the panel's).
        let bound = [self.controller.panel_listen, self.controller.worker_listen]
            .into_iter()
            .filter(|a| !a.ip().is_unspecified())
            .map(|a| a.ip().to_string());
        for n in self.controller.names.iter().cloned().chain(bound) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
        names.retain(|n| !n.is_empty());
        names
    }
}
