//! The wire protocol between the controller and its workers. Plain types, no I/O.
//!
//! A worker dials the controller's worker port over TLS and opens one WebSocket, the control
//! channel, at [`CONTROL_PATH`]. Every frame is one JSON text message: a [`WorkerMsg`] or a
//! [`ControllerMsg`], tagged by `type`.
//!
//! - **Enrollment.** A worker without an identity connects without a client certificate. It
//!   trusts the controller through the CA fingerprint in its [`EnrollToken`], and sends
//!   [`WorkerMsg::Enroll`] with a certificate signing request. The controller answers
//!   [`ControllerMsg::Enrolled`] (or [`ControllerMsg::Refused`]) and closes. The worker saves the
//!   certificate and reconnects with it.
//! - **Session.** A worker with a certificate sends [`WorkerMsg::Hello`] first, then heartbeats.
//!   The controller sends work as [`ControllerMsg::Exec`]. The worker streams output and reports
//!   the result.
//! - **Idempotent execs.** The controller chooses every exec's id. A worker runs a given id at
//!   most once: a repeated `Exec` for a running id is ignored, and one for a finished id gets the
//!   stored result again. After a reconnect the worker lists what it is still running in
//!   `Hello`, and the controller re-sends the execs it has no result for.
//! - **Certificate renewal.** A worker whose certificate ends within 30 days (it checks at
//!   connect and once a day), or that receives [`ControllerMsg::Rekey`], makes a new key, which
//!   never leaves it, and sends [`WorkerMsg::Renew`] with a signing request on its session. The
//!   controller signs it for the session's worker id, whatever the request names, and answers
//!   [`ControllerMsg::Renewed`] or [`ControllerMsg::RenewRefused`]. The worker reconnects with
//!   the new certificate; once it has, the controller refuses the old one. Workers report that
//!   they renew in [`Capabilities::cert_renewal`]; send `Rekey` only to those.
//! - **Sandboxes.** An exec may name the [`Sandbox`] it runs in: the agent's own container on
//!   the worker. Workers report whether they can run sandboxes in [`Capabilities::sandbox`];
//!   [`ControllerMsg::RemoveSandbox`] removes one. Both are optional, so older peers keep
//!   working, but send `RemoveSandbox` only to workers whose capabilities report sandboxes:
//!   an older worker cannot read it. Both sides know the sandbox image by the same name
//!   ([`DEFAULT_IMAGE`]) and carry what it is built from: a worker without it builds it, and
//!   says so in [`SandboxCaps::preparing`]. It sends [`WorkerMsg::Capabilities`] when that
//!   changes, and [`WorkerMsg::ExecWaits`] when a call waits for the tools its repository
//!   declares. Older controllers log and ignore both.
//! - **Egress.** A sandbox on the [`Network::Proxy`] network carries its
//!   [`EgressProfile`]; send it only to workers whose [`SandboxCaps::egress`] is true (an older
//!   worker refuses the exec). The worker reports what the proxy allowed and blocked per call,
//!   in a `shell` result's `metadata.egress` ([`EgressUse`]), and in total with every heartbeat
//!   ([`Load::egress`]). Both are new optional fields, which older controllers ignore.
//! - **Updates.** Workers say which build they run in [`Capabilities::build`]. A worker whose
//!   [`BuildInfo::updates`] is true takes a signed release over its session
//!   ([`ControllerMsg::Update`]), fetches the binary beside it from [`RELEASE_PATH`], and answers
//!   with [`WorkerMsg::Update`]. Send neither to other workers: an older one cannot read them.
//! - **Services.** An exec may carry a [`ServiceAccess`]: the token with which its commands use
//!   services whose key only the controller knows. The worker sets their addresses, on a relay of
//!   its own, in the command's environment and hands what arrives there on to [`SERVICE_PATH`].
//!   Workers say that they can in [`Capabilities::services`]; an older one ignores the field, so
//!   its commands run without the addresses.
//! - **Tool catalog.** [`ToolManifest`] and [`RuntimeInfo`] describe the tools and toolchains a
//!   worker or controller offers, with JSON Schemas and requirements, so planners and the
//!   controller can tell what a worker can run before sending work. They are plain wire types
//!   (capability fields on workers older than this build omit them; the controller falls back to
//!   its compiled registry and `env` probes).

mod egress;
mod sandbox;
mod sandbox_image;
mod service;
mod update;

pub use egress::{
    Allowlist, DEFAULT_PORTS, EGRESS_METADATA, EgressProfile, EgressTotals, EgressUse, Host, HostPattern, HostRule,
    MAX_BLOCKED_HOSTS, MAX_RULES, canonical_ip,
};
pub use sandbox::{GATE_ROOTS, Network, Sandbox, SandboxCaps, SandboxError, gate_sandbox_name};
pub use sandbox_image::{DEFAULT_IMAGE, IMAGE_FILES, IMAGE_NAME, sandbox_image_recipe, sandbox_image_version};
pub use service::{
    HELPER_PATH, PLACE_PATH, SERVICE_PATH, SERVICE_TOKEN_MAX, ServiceAccess, ServiceVar, is_service_env,
    is_service_name, is_service_token,
};
pub use update::{BuildInfo, RELEASE_PATH, UpdateOutcome, UpdateStatus};

use andaime_core::ToolOutput;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bumped on any incompatible change to the messages below.
pub const PROTOCOL_VERSION: u32 = 1;

/// The control channel's path on the worker port.
pub const CONTROL_PATH: &str = "/v1/control";
/// Where the worker port serves the project repositories over git's smart HTTP:
/// `{GIT_PATH}/<project>.git`. Only enrolled workers may use it.
pub const GIT_PATH: &str = "/v1/git";

/// The prefix of every enrollment token.
pub const TOKEN_PREFIX: &str = "andaime1";

/// The largest control-channel message either side accepts.
pub const MAX_MESSAGE_BYTES: usize = 16 << 20;

/// An enrollment token: `andaime1.<id>.<secret>.<ca sha256 hex>`.
///
/// The id finds the token's row (its use count and expiry). The secret proves the worker was
/// given the token; only its hash is stored. The fingerprint lets a worker that has nothing else
/// trust the controller's certificate authority.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrollToken {
    pub id: String,
    pub secret: String,
    /// Lowercase hex SHA-256 of the CA certificate (DER).
    pub ca_fingerprint: String,
}

impl std::fmt::Debug for EnrollToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrollToken")
            .field("id", &self.id)
            .field("ca_fingerprint", &self.ca_fingerprint)
            .finish_non_exhaustive()
    }
}

/// Why a string is not an enrollment token.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TokenError {
    #[error("not an Andaime enrollment token: it must start with `{TOKEN_PREFIX}.`")]
    Prefix,
    #[error("not an Andaime enrollment token: it must have four dot-separated parts")]
    Parts,
    #[error("not an Andaime enrollment token: the id and secret may hold only letters, digits, `-` and `_`")]
    Characters,
    #[error("not an Andaime enrollment token: the CA fingerprint must be 64 hex digits")]
    Fingerprint,
    #[error("not an Andaime enrollment token: the id or secret is too long")]
    Length,
}

/// The longest token id and secret accepted. Tokens are made with a 26-character id and a
/// 48-character secret; the bound keeps strangers' input small wherever it is logged.
pub const TOKEN_WORD_MAX: usize = 64;

impl EnrollToken {
    /// Parses a token, ignoring surrounding whitespace. The fingerprint is lowercased.
    ///
    /// # Errors
    /// [`TokenError`] says which part is wrong. The message never repeats the input, which may
    /// hold a secret.
    pub fn parse(s: &str) -> Result<Self, TokenError> {
        let mut parts = s.trim().split('.');
        if parts.next() != Some(TOKEN_PREFIX) {
            return Err(TokenError::Prefix);
        }
        let (Some(id), Some(secret), Some(fp), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return Err(TokenError::Parts);
        };
        if id.len() > TOKEN_WORD_MAX || secret.len() > TOKEN_WORD_MAX {
            return Err(TokenError::Length);
        }
        if !is_token_word(id) || !is_token_word(secret) {
            return Err(TokenError::Characters);
        }
        if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(TokenError::Fingerprint);
        }
        Ok(Self { id: id.to_owned(), secret: secret.to_owned(), ca_fingerprint: fp.to_ascii_lowercase() })
    }

    /// The token as the owner hands it to a worker.
    #[must_use]
    pub fn encode(&self) -> String {
        format!("{TOKEN_PREFIX}.{}.{}.{}", self.id, self.secret, self.ca_fingerprint)
    }
}

fn is_token_word(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// How a worker is separated from the machine it runs on, as the worker detected it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// Directly on a machine that may run other things.
    #[default]
    Host,
    /// Inside a virtual machine.
    Vm,
    /// Inside a container.
    Container,
}

impl Isolation {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Vm => "vm",
            Self::Container => "container",
        }
    }
}

impl std::fmt::Display for Isolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a worker's environment offers, reported at enrollment and in `Hello`. The scheduler
/// places work by it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub cpus: u32,
    pub memory_mb: u64,
    /// Free space where the worker keeps its workspace.
    pub disk_free_mb: u64,
    pub isolation: Isolation,
    /// The tools this worker can run.
    pub tools: Vec<String>,
    /// Owner-given labels (`--label`), such as `gpu` or `heavy`.
    pub labels: Vec<String>,
    /// How many execs it runs at once.
    pub slots: u32,
    /// Whether it can run agent sandboxes. Older workers send none: not ready.
    #[serde(default)]
    pub sandbox: SandboxCaps,
    /// Whether it renews its certificate over its session and answers [`ControllerMsg::Rekey`].
    /// Older workers send none: `false`.
    #[serde(default)]
    pub cert_renewal: bool,
    /// Random per worker process, generated at start-up. Empty from older workers: no
    /// environment-tagged exec ids, no check cache, no verified checkouts.
    #[serde(default)]
    pub boot_id: String,
    /// 16 hex chars of SHA-256 over PATH, SHELL, LANG, LC_ALL, TMPDIR in that fixed order,
    /// each as `name=value\n` (missing names as `name=\n`). Computed once at start-up.
    #[serde(default)]
    pub shell_env_digest: String,
    /// The worker understands repo `checkout_commit`.
    #[serde(default)]
    pub checkout_commit: bool,
    /// The worker understands repo `verify_checkout` and answers `tree` + `clean` on
    /// checkout/checkout_commit/commit/sync/merge.
    #[serde(default)]
    pub verify_checkout: bool,
    /// The worker understands the guarded `clean_gate` repo action. Older workers send none:
    /// `false`, and the controller never sends them cleanup calls.
    #[serde(default)]
    pub gate_cleanup: bool,
    /// The worker understands the repo action `gate_checkouts`, which names its old gate checkouts. Older workers
    /// send none: `false`.
    #[serde(default)]
    pub gate_listing: bool,
    /// The worker understands the repo actions `task_checkouts` and `tidy_checkouts`, with which the
    /// room of finished tasks is given back. Older workers send none: `false`.
    #[serde(default)]
    pub task_cleanup: bool,
    /// It answers those two also while it drains. Older workers send none: `false`.
    #[serde(default)]
    pub task_cleanup_draining: bool,
    /// The worker understands the repo action `forget`, which clears away a deleted project. Older
    /// workers send none: `false`.
    #[serde(default)]
    pub forgets_projects: bool,
    /// The build it runs, and whether it takes updates. Older workers send none: build 0, which
    /// does not.
    #[serde(default)]
    pub build: BuildInfo,
    /// It passes the services of [`ControllerMsg::Exec`] on to the commands it runs. Older workers
    /// send none: `false`.
    #[serde(default)]
    pub services: bool,
}

/// A tool that a worker or controller can offer, as a planner or the controller sees it: its
/// model-facing declaration plus what it needs and whether it changes anything.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolManifest {
    /// The name the model calls it by.
    pub name: String,
    pub description: String,
    /// The JSON Schema object describing its arguments, as offered to a model.
    #[serde(default)]
    pub parameters: Value,
    /// The tool never changes files or runs commands that change them.
    #[serde(default)]
    pub read_only: bool,
    /// The tool can create, change, move or delete files.
    #[serde(default)]
    pub mutates_files: bool,
    /// What a caller or worker must provide to run it: for example `fs`, `shell`, `sandbox`,
    /// `network`, `unix` or `custom`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// Registered from an operator-supplied manifest rather than built in.
    #[serde(default)]
    pub custom: bool,
}

/// A command or module detected where a worker's shell commands run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    /// The command or module name, such as `python3`, `cargo` or `pytest`.
    pub name: String,
    /// Where it was found, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// The version or interpreter it belongs to, when the probe could read one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
}

/// How busy a worker is, sent with every heartbeat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Load {
    pub running: u32,
    pub load_avg_1m: f32,
    pub memory_used_mb: u64,
    /// The egress proxy's requests since the worker started. Older workers send none: zeros.
    #[serde(default)]
    pub egress: EgressTotals,
    /// The disk its workspace is on: what is free, and all of it. Older workers send none: zeros.
    #[serde(default)]
    pub disk_free_mb: u64,
    #[serde(default)]
    pub disk_total_mb: u64,
    /// How many more files that disk takes, and how many it does in all. Zeros where a file
    /// system has no such limit, and from older workers.
    #[serde(default)]
    pub disk_free_files: u64,
    #[serde(default)]
    pub disk_total_files: u64,
}

impl Load {
    /// Whether the workspace's disk is nearly full: of bytes or of files. A worker starts no checkout, sandbox or
    /// command then, and the controller sends it none: both go by this.
    #[must_use]
    pub fn short_of_disk(&self) -> bool {
        self.short_of_space() || self.short_of_files()
    }

    /// Little space is left, as such and for the disk's size. A checkout with its packages takes about half a
    /// gigabyte, and a large disk has more calls at once that make one.
    fn short_of_space(&self) -> bool {
        const LITTLE_MB: u64 = 10 * 1024;
        let below = |mb: u64, share: u64| {
            self.disk_free_mb < mb && self.disk_free_mb.saturating_mul(share) < self.disk_total_mb
        };
        below(LITTLE_MB, 5) || below(2 * LITTLE_MB, 10)
    }

    /// Few more files fit, as such and for the disk's size. Seen live: 60,000 small ones in each
    /// checkout, and nothing could be written any more with a fifth of the space free.
    #[must_use]
    pub fn short_of_files(&self) -> bool {
        const FEW: u64 = 1_500_000;
        self.disk_free_files < FEW && self.disk_free_files.saturating_mul(8) < self.disk_total_files
    }
}

/// Worker → controller.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerMsg {
    /// The first and only message of an enrollment connection.
    Enroll {
        protocol: u32,
        version: String,
        token: String,
        name: String,
        csr_pem: String,
        capabilities: Capabilities,
    },
    /// The first message of a session. `running` lists the exec ids still in progress.
    Hello {
        protocol: u32,
        version: String,
        name: String,
        capabilities: Capabilities,
        running: Vec<String>,
    },
    Heartbeat {
        load: Load,
    },
    /// Live output of a running exec, such as shell output as it arrives.
    ExecOutput {
        exec_id: String,
        chunk: String,
    },
    /// An exec finished, or was found finished. `duration_ms` is the run's own time.
    ExecDone {
        exec_id: String,
        output: ToolOutput,
        duration_ms: u64,
    },
    /// What the worker can do changed since its `Hello`, such as sandboxes that work now that
    /// their image is built. It replaces what `Hello` said.
    Capabilities {
        capabilities: Capabilities,
    },
    /// The exec has not started: the worker first installs the tools its repository declares.
    /// The exec's own timeout starts after that; with both, it ends within `up_to_secs`.
    ExecWaits {
        exec_id: String,
        up_to_secs: u32,
    },
    /// The worker did not take an exec (it is draining, or too busy). It was not run; the
    /// controller sends it again later.
    ExecRefused {
        exec_id: String,
        reason: String,
    },
    /// The worker finished draining: nothing runs and it takes no new work.
    Drained,
    /// Asks for a new certificate for the key in `csr_pem`, a new key the worker made and keeps.
    /// On a session only: the controller signs it for the session's own worker id, whatever the
    /// request names.
    Renew {
        csr_pem: String,
    },
    /// How far the worker is with the update the controller offered as `request`. Only ever an
    /// answer to [`ControllerMsg::Update`] or [`ControllerMsg::CancelUpdate`].
    Update {
        request: String,
        status: UpdateStatus,
    },
}

/// Controller → worker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "the wire messages carry their fields directly; boxing Exec's sandbox would change every caller"
)]
pub enum ControllerMsg {
    Enrolled {
        worker_id: String,
        cert_pem: String,
        ca_pem: String,
    },
    Refused {
        reason: String,
    },
    Welcome {
        worker_id: String,
        heartbeat_secs: u32,
    },
    /// Run one tool call. `cwd` is relative to the worker's workspace unless absolute.
    ///
    /// With a `sandbox`, `shell` runs in the agent's container and the file tools may touch only
    /// the agent's folder; `cwd` must then be inside that folder (or `/work/…`), and defaults to
    /// it. The worker's own tools (`repo`) run in the worker, but with the agent's sandbox only
    /// in the agent's folder, and while none of the agent's processes runs: send it with the
    /// agent's `repo` calls (not the gate's).
    Exec {
        exec_id: String,
        tool: String,
        input: Value,
        cwd: Option<String>,
        timeout_secs: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox: Option<Sandbox>,
        /// For `web_fetch` and `browse` only: the proxy URL the controller configured for the
        /// web tools (credentials inside it), with a sticky session already chosen for this
        /// call. Never stored with the exec; sent only on the wire, and absent when unset.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        web_proxy: Option<Box<str>>,
        /// For a call that runs a command of a project with services: how it reaches them. Made
        /// when the exec is sent and never stored with it; absent when there is nothing to use.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        services: Option<Box<ServiceAccess>>,
    },
    Cancel {
        exec_id: String,
    },
    /// Finish running execs, take no new ones, then report `Drained`.
    Drain,
    /// Take work again after a drain.
    Undrain,
    /// Remove an agent's sandbox container, once its running call (if any) has finished. The
    /// agent's folder stays. Unknown names are fine.
    RemoveSandbox {
        name: String,
    },
    /// The certificate a `Renew` asked for, signed by the same CA. The worker connects with it
    /// next; from then on the controller refuses the old one.
    Renewed {
        cert_pem: String,
    },
    /// A `Renew` was refused: too soon after the last one, the current key again, a bad request,
    /// or a revoked worker. The worker keeps its certificate and tries again at its next check.
    RenewRefused {
        reason: String,
    },
    /// Make a new key and renew now, whatever the certificate's end: the owner rotates a key
    /// that may have been exposed. Only for workers whose [`Capabilities::cert_renewal`] is true:
    /// an older worker cannot read it.
    Rekey,
    /// Update to a signed release, or, for a `request` the worker already has, say how far it is.
    /// Only for workers whose [`BuildInfo::updates`] is true.
    Update {
        /// The update's id: 1 to 64 letters, digits, `-` and `_`.
        request: String,
        /// The manifest exactly as the owner signed it.
        manifest: String,
        /// The signature of `manifest`, as hex.
        signature: String,
    },
    /// Give up the update `request`, unless root has it already.
    CancelUpdate {
        request: String,
    },
}

/// A control-channel message that could not be encoded or decoded.
#[derive(Debug, thiserror::Error)]
#[error("control message: {0}")]
pub struct CodecError(#[from] serde_json::Error);

impl WorkerMsg {
    /// # Errors
    /// Only if a value inside cannot be represented as JSON.
    pub fn to_json(&self) -> Result<String, CodecError> {
        Ok(serde_json::to_string(self)?)
    }

    /// # Errors
    /// The text is not a worker message.
    pub fn from_json(text: &str) -> Result<Self, CodecError> {
        Ok(serde_json::from_str(text)?)
    }
}

impl ControllerMsg {
    /// # Errors
    /// Only if a value inside cannot be represented as JSON.
    pub fn to_json(&self) -> Result<String, CodecError> {
        Ok(serde_json::to_string(self)?)
    }

    /// # Errors
    /// The text is not a controller message.
    pub fn from_json(text: &str) -> Result<Self, CodecError> {
        Ok(serde_json::from_str(text)?)
    }
}

#[cfg(test)]
mod tests;
