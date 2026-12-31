//! How the worker runs, as its settings say, and where its controller is.

use crate::WorkerError;
use std::fmt;
use std::path::PathBuf;

/// The controller's worker port when the address names none.
pub const DEFAULT_PORT: u16 = 7301;

/// How the worker runs.
#[derive(Clone)]
pub struct WorkerConfig {
    /// The controller's worker port, `host[:port]`; a `wss://` prefix is accepted.
    pub controller: String,
    /// Needed only until the worker has enrolled.
    pub token: Option<String>,
    /// The identity and the exec journal. Owner-only; tools may not touch it.
    pub data_dir: PathBuf,
    /// Where tool calls run; a relative `cwd` is inside it.
    pub workspace: PathBuf,
    pub name: String,
    pub labels: Vec<String>,
    /// Calls run at the same time; more wait.
    pub slots: u32,
    /// Where the relay for services with a hidden key listens, on this machine only; 0 takes any
    /// free port. See [`services`](crate::services).
    pub services_port: u16,
}

impl fmt::Debug for WorkerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerConfig")
            .field("controller", &self.controller)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("data_dir", &self.data_dir)
            .field("workspace", &self.workspace)
            .field("name", &self.name)
            .field("labels", &self.labels)
            .field("slots", &self.slots)
            .field("services_port", &self.services_port)
            .finish()
    }
}

impl WorkerConfig {
    /// Checks the settings, with errors that name the setting.
    ///
    /// # Errors
    /// A setting is out of range.
    pub fn validate(&self) -> Result<(), WorkerError> {
        Address::parse(&self.controller)?;
        if !(1..=256).contains(&self.slots) {
            return Err(WorkerError::Config(format!("--slots must be between 1 and 256, not {}", self.slots)));
        }
        let name_ok = |s: &str| {
            !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        if !name_ok(&self.name) {
            return Err(WorkerError::Config("--name must be 1 to 64 letters, digits, '-', '_' or '.'".to_owned()));
        }
        if let Some(bad) = self.labels.iter().find(|l| !name_ok(l)) {
            return Err(WorkerError::Config(format!(
                "the label `{bad}` must be 1 to 64 letters, digits, '-', '_' or '.'"
            )));
        }
        if !self.data_dir.has_root() || !self.workspace.has_root() {
            return Err(WorkerError::Config("--data-dir and --workspace must be absolute paths".to_owned()));
        }
        Ok(())
    }
}

/// A controller address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Address {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Address {
    pub(crate) fn parse(controller: &str) -> Result<Self, WorkerError> {
        let s = controller.trim().trim_start_matches("wss://").trim_start_matches("https://").trim_end_matches('/');
        let bad = || WorkerError::Config(format!("--controller must be host or host:port, not `{controller}`"));
        let (host, port) = if let Some(rest) = s.strip_prefix('[') {
            let (host, after) = rest.split_once(']').ok_or_else(bad)?;
            match after.strip_prefix(':') {
                Some(p) => (host, p.parse().map_err(|_| bad())?),
                None if after.is_empty() => (host, DEFAULT_PORT),
                None => return Err(bad()),
            }
        } else {
            match s.split_once(':') {
                Some((h, p)) if !p.contains(':') => (h, p.parse().map_err(|_| bad())?),
                Some(_) => return Err(bad()),
                None => (s, DEFAULT_PORT),
            }
        };
        if host.is_empty() || host.contains(['/', '@', ' ']) {
            return Err(bad());
        }
        Ok(Self { host: host.to_owned(), port })
    }

    pub(crate) fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}
