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
pub use sandbox_image::{DEFAULT_IMAGE, IMAGE_FILES, IMAGE_NAME, sandbox_image_version};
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
}

impl Load {
    /// Whether the workspace's disk is nearly full: little is left, as such and for its size. A
    /// checkout with its packages takes about half a gigabyte.
    #[must_use]
    pub fn short_of_disk(&self) -> bool {
        const LITTLE_MB: u64 = 10 * 1024;
        self.disk_free_mb < LITTLE_MB && self.disk_free_mb.saturating_mul(10) < self.disk_total_mb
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
mod tests {
    use super::*;
    use proptest::prelude::*;

    const FP: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_token_round_trips_and_its_fingerprint_is_lowercased() {
        let t = EnrollToken { id: "tok_01".into(), secret: "s3cr3t-x".into(), ca_fingerprint: FP.into() };
        assert_eq!(EnrollToken::parse(&t.encode()).unwrap(), t);
        let upper = format!("  andaime1.tok_01.s3cr3t-x.{}\n", FP.to_uppercase());
        assert_eq!(EnrollToken::parse(&upper).unwrap(), t);
    }

    #[test]
    fn bad_tokens_say_what_is_wrong() {
        let cases = [
            ("", TokenError::Prefix),
            ("andaime2.a.b.c", TokenError::Prefix),
            ("andaime1", TokenError::Parts),
            (&format!("andaime1.a.b.{FP}.x"), TokenError::Parts),
            (&format!("andaime1.a b.c.{FP}"), TokenError::Characters),
            (&format!("andaime1..c.{FP}"), TokenError::Characters),
            (&format!("andaime1.a.b.{}", FP.trim_start_matches('0')), TokenError::Fingerprint),
            (&format!("andaime1.a.b.{}g", FP.trim_start_matches('0')), TokenError::Fingerprint),
        ];
        for (s, want) in cases {
            assert_eq!(EnrollToken::parse(s).unwrap_err(), want, "{s}");
        }
    }

    #[test]
    fn the_secret_stays_out_of_debug_and_error_output() {
        let t = EnrollToken { id: "i".into(), secret: "very-secret".into(), ca_fingerprint: FP.into() };
        assert!(!format!("{t:?}").contains("very-secret"));
        let err = EnrollToken::parse("andaime1.i.very-secret.nothex").unwrap_err();
        assert!(!err.to_string().contains("very-secret"));
    }

    #[test]
    fn messages_are_tagged_by_type_and_round_trip() {
        let m = ControllerMsg::Exec {
            exec_id: "x_1".into(),
            tool: "shell".into(),
            input: serde_json::json!({"command": "true"}),
            cwd: None,
            timeout_secs: 30,
            sandbox: None,
            web_proxy: None,
            services: None,
        };
        let text = m.to_json().unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "exec");
        assert!(v.get("sandbox").is_none(), "no sandbox, no field: older workers read it as before");
        assert_eq!(ControllerMsg::from_json(&text).unwrap(), m);

        let w = WorkerMsg::ExecDone { exec_id: "x_1".into(), output: ToolOutput::ok("hi"), duration_ms: 3 };
        let text = w.to_json().unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "exec_done");
        assert_eq!(v["output"]["content"], "hi");
        assert_eq!(WorkerMsg::from_json(&text).unwrap(), w);
    }

    fn sandbox() -> Sandbox {
        Sandbox {
            name: "builder-03".into(),
            dir: "agents/builder-03".into(),
            image: "andaime-sandbox:0.1.0".into(),
            cpus: 1.5,
            memory_mb: 2048,
            pids: 512,
            network: Network::Disabled,
            egress: None,
        }
    }

    #[test]
    fn an_exec_with_a_sandbox_round_trips() {
        let m = ControllerMsg::Exec {
            exec_id: "builder-03.4.1".into(),
            tool: "shell".into(),
            input: serde_json::json!({"command": "make"}),
            cwd: Some("agents/builder-03/T-001".into()),
            timeout_secs: 600,
            sandbox: Some(sandbox()),
            web_proxy: None,
            services: None,
        };
        let text = m.to_json().unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["sandbox"]["network"], "none");
        assert_eq!(v["sandbox"]["dir"], "agents/builder-03");
        assert_eq!(ControllerMsg::from_json(&text).unwrap(), m);

        let remove = ControllerMsg::RemoveSandbox { name: "builder-03".into() };
        let text = remove.to_json().unwrap();
        assert_eq!(text, r#"{"type":"remove_sandbox","name":"builder-03"}"#);
        assert_eq!(ControllerMsg::from_json(&text).unwrap(), remove);
    }

    #[test]
    fn an_exec_from_an_older_controller_has_no_sandbox() {
        let old = r#"{"type":"exec","exec_id":"x_1","tool":"list","input":{},"cwd":null,"timeout_secs":5}"#;
        let ControllerMsg::Exec { sandbox, web_proxy, services, .. } = ControllerMsg::from_json(old).unwrap() else {
            panic!("an exec")
        };
        assert_eq!(sandbox, None);
        assert_eq!(web_proxy, None);
        assert_eq!(services, None);
    }

    #[test]
    fn an_exec_carries_its_services_only_when_it_has_some() {
        /// What a worker from before this field reads.
        #[derive(Deserialize)]
        struct Before {
            exec_id: String,
        }
        let exec = |services| ControllerMsg::Exec {
            exec_id: "x_1".into(),
            tool: "shell".into(),
            input: serde_json::json!({"command": "make test"}),
            cwd: None,
            timeout_secs: 30,
            sandbox: None,
            web_proxy: None,
            services,
        };
        assert!(!exec(None).to_json().unwrap().contains("services"), "nothing new without services");
        let access = ServiceAccess {
            token: "x_1.code".into(),
            vars: vec![ServiceVar { env: "TEST_API_URL".into(), service: "api".into() }],
        };
        let with = exec(Some(Box::new(access)));
        let text = with.to_json().unwrap();
        assert_eq!(ControllerMsg::from_json(&text).unwrap(), with);
        assert_eq!(serde_json::from_str::<Before>(&text).unwrap().exec_id, "x_1");
        assert!(!format!("{with:?}").contains("x_1.code"), "the token is not printed");
    }

    #[test]
    fn an_unknown_network_profile_still_decodes_so_the_worker_can_refuse_the_exec() {
        let mut v = serde_json::to_value(ControllerMsg::Exec {
            exec_id: "x".into(),
            tool: "shell".into(),
            input: serde_json::json!({}),
            cwd: None,
            timeout_secs: 5,
            sandbox: Some(sandbox()),
            web_proxy: None,
            services: None,
        })
        .unwrap();
        v["sandbox"]["network"] = "tor".into();
        let ControllerMsg::Exec { sandbox: Some(s), .. } = ControllerMsg::from_json(&v.to_string()).unwrap() else {
            panic!("an exec with a sandbox")
        };
        assert_eq!(s.network, Network::Unknown("tor".into()));
        assert_eq!(s.validate().unwrap_err().field, "network");
    }

    #[test]
    fn heartbeats_carry_egress_totals_that_older_peers_do_without() {
        let load = Load { running: 1, egress: EgressTotals { allowed: 7, blocked: 2 }, ..Load::default() };
        let text = WorkerMsg::Heartbeat { load }.to_json().unwrap();
        assert!(text.contains(r#""egress":{"allowed":7,"blocked":2}"#), "{text}");
        assert_eq!(WorkerMsg::from_json(&text).unwrap(), WorkerMsg::Heartbeat { load });
        // From an older worker: no totals.
        let old = r#"{"type":"heartbeat","load":{"running":1,"load_avg_1m":0.5,"memory_used_mb":9}}"#;
        let WorkerMsg::Heartbeat { load } = WorkerMsg::from_json(old).unwrap() else { panic!("a heartbeat") };
        assert_eq!(load.egress, EgressTotals::default());
        assert!(!load.short_of_disk(), "nothing is known of its disk");
    }

    #[test]
    fn a_disk_is_nearly_full_when_little_is_left_as_such_and_for_its_size() {
        let short = |free_gb: u64, total_gb: u64| {
            let load = Load { disk_free_mb: free_gb * 1024, disk_total_mb: total_gb * 1024, ..Load::default() };
            load.short_of_disk()
        };
        assert!(short(5, 148) && short(9, 148) && short(0, 20));
        assert!(!short(10, 148) && !short(100, 2_000), "enough, however large the disk");
        assert!(!short(8, 40), "a small disk with a fifth free");
    }

    /// What an old controller knows of a heartbeat: the fields it had then.
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OldWorkerMsg {
        Heartbeat { load: OldLoad },
    }

    #[derive(Deserialize)]
    #[allow(dead_code)] // only decoded
    struct OldLoad {
        running: u32,
        load_avg_1m: f32,
        memory_used_mb: u64,
    }

    #[test]
    fn an_older_controller_still_reads_a_heartbeat_with_egress_totals() {
        let load = Load { running: 3, egress: EgressTotals { allowed: 1, blocked: 1 }, ..Load::default() };
        let text = WorkerMsg::Heartbeat { load }.to_json().unwrap();
        let OldWorkerMsg::Heartbeat { load: old } = serde_json::from_str(&text).unwrap();
        assert_eq!(old.running, 3);
    }

    #[test]
    fn capabilities_from_an_older_worker_have_sandboxes_not_ready() {
        let mut v = serde_json::to_value(Capabilities::default()).unwrap();
        v.as_object_mut().unwrap().remove("sandbox");
        let caps: Capabilities = serde_json::from_value(v).unwrap();
        assert!(!caps.sandbox.ready);
        let caps = Capabilities {
            sandbox: SandboxCaps { ready: true, image: "andaime-sandbox:0.1.0".into(), ..SandboxCaps::default() },
            ..Capabilities::default()
        };
        let text = serde_json::to_string(&caps).unwrap();
        assert_eq!(serde_json::from_str::<Capabilities>(&text).unwrap(), caps);
    }

    #[test]
    fn renewal_messages_round_trip() {
        let renew = WorkerMsg::Renew { csr_pem: "-----BEGIN CERTIFICATE REQUEST-----".into() };
        let text = renew.to_json().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["type"], "renew");
        assert_eq!(WorkerMsg::from_json(&text).unwrap(), renew);
        for m in [
            ControllerMsg::Renewed { cert_pem: "-----BEGIN CERTIFICATE-----".into() },
            ControllerMsg::RenewRefused { reason: "one renewal an hour".into() },
            ControllerMsg::Rekey,
        ] {
            assert_eq!(ControllerMsg::from_json(&m.to_json().unwrap()).unwrap(), m);
        }
        assert_eq!(ControllerMsg::Rekey.to_json().unwrap(), r#"{"type":"rekey"}"#);
        assert_eq!(
            ControllerMsg::RenewRefused { reason: "r".into() }.to_json().unwrap(),
            r#"{"type":"renew_refused","reason":"r"}"#
        );
    }

    #[test]
    fn capabilities_from_an_older_worker_do_not_renew() {
        let mut v = serde_json::to_value(Capabilities { cert_renewal: true, ..Capabilities::default() }).unwrap();
        assert_eq!(v["cert_renewal"], true);
        v.as_object_mut().unwrap().remove("cert_renewal");
        assert!(!serde_json::from_value::<Capabilities>(v).unwrap().cert_renewal);
    }

    #[test]
    fn older_capabilities_without_boot_id_deserialize() {
        let mut v = serde_json::to_value(Capabilities::default()).unwrap();
        for field in ["boot_id", "shell_env_digest", "checkout_commit", "verify_checkout", "gate_cleanup", "services"] {
            v.as_object_mut().unwrap().remove(field);
        }
        let caps: Capabilities = serde_json::from_value(v).unwrap();
        assert_eq!(
            (caps.boot_id.as_str(), caps.shell_env_digest.as_str()),
            ("", ""),
            "older workers know no boot or shell environment"
        );
        assert!(!caps.checkout_commit && !caps.verify_checkout && !caps.gate_cleanup);
    }

    #[test]
    fn capabilities_with_boot_identity_round_trip() {
        let caps = Capabilities {
            boot_id: "0123456789abcdef0123456789abcdef".into(),
            shell_env_digest: "0123456789abcdef".into(),
            checkout_commit: true,
            verify_checkout: true,
            gate_cleanup: true,
            ..Capabilities::default()
        };
        let text = serde_json::to_string(&caps).unwrap();
        assert_eq!(serde_json::from_str::<Capabilities>(&text).unwrap(), caps);
    }

    #[test]
    fn workers_and_controllers_from_before_updates_are_still_understood() {
        // An older worker says nothing of its build, so it is never sent an update.
        let build = BuildInfo { version: "0.1.0".into(), build: 1_766_390_000, updates: true, ..BuildInfo::default() };
        let mut v = serde_json::to_value(Capabilities { build, ..Capabilities::default() }).unwrap();
        assert_eq!((&v["build"]["build"], &v["build"]["updates"]), (&1_766_390_000.into(), &true.into()));
        v.as_object_mut().unwrap().remove("build");
        assert_eq!(serde_json::from_value::<Capabilities>(v).unwrap().build, BuildInfo::default());
        // Later versions may say more about their build, or less.
        let caps = r#"{"build": 7, "channel": "new"}"#;
        assert_eq!(serde_json::from_str::<BuildInfo>(caps).unwrap(), BuildInfo { build: 7, ..BuildInfo::default() });
    }

    #[test]
    fn update_messages_round_trip() {
        // The manifest travels as the text that was signed: every byte of it counts.
        let manifest = "{ \"format\": 1,\r\n \"product\":\"andaime\" }\n".to_owned();
        let offer = ControllerMsg::Update { request: "wop_1".into(), manifest, signature: "ab".into() };
        assert_eq!(ControllerMsg::from_json(&offer.to_json().unwrap()).unwrap(), offer);
        let cancel = ControllerMsg::CancelUpdate { request: "wop_1".into() };
        assert_eq!(cancel.to_json().unwrap(), r#"{"type":"cancel_update","request":"wop_1"}"#);
        assert_eq!(ControllerMsg::from_json(&cancel.to_json().unwrap()).unwrap(), cancel);

        let ended = |outcome| UpdateStatus::Ended { outcome, reason: "it crashed".into() };
        for status in [
            UpdateStatus::Downloading { received: 1, total: 2 },
            UpdateStatus::Staged,
            UpdateStatus::Refused { reason: "no space".into() },
            UpdateStatus::Cancelled,
            ended(UpdateOutcome::Installed),
            ended(UpdateOutcome::RolledBack),
        ] {
            let msg = WorkerMsg::Update { request: "wop_1".into(), status };
            assert_eq!(WorkerMsg::from_json(&msg.to_json().unwrap()).unwrap(), msg);
        }
        let msg = WorkerMsg::Update { request: "r".into(), status: ended(UpdateOutcome::RolledBack) };
        assert_eq!(
            msg.to_json().unwrap(),
            r#"{"type":"update","request":"r","status":{"state":"ended","outcome":"rolled_back","reason":"it crashed"}}"#
        );
    }

    #[test]
    fn capabilities_name_isolation_in_snake_case() {
        let caps = Capabilities { isolation: Isolation::Vm, ..Capabilities::default() };
        let v = serde_json::to_value(&caps).unwrap();
        assert_eq!(v["isolation"], "vm");
        assert_eq!(Isolation::Container.to_string(), "container");
    }

    #[test]
    fn tool_manifests_and_runtimes_round_trip_and_default_missing_fields() {
        let manifest = ToolManifest {
            name: "apply_patch".into(),
            description: "Apply a patch.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"changes": {"type": "array"}},
                "additionalProperties": false
            }),
            read_only: false,
            mutates_files: true,
            requires: vec!["fs".into()],
            custom: true,
        };
        let text = serde_json::to_string(&manifest).unwrap();
        assert_eq!(serde_json::from_str::<ToolManifest>(&text).unwrap(), manifest);
        let minimal: ToolManifest = serde_json::from_str(r#"{"name":"read","description":"Read."}"#).unwrap();
        assert_eq!(minimal.parameters, Value::Null);
        assert!(!minimal.read_only && !minimal.mutates_files && !minimal.custom);
        assert!(minimal.requires.is_empty());

        let runtime = RuntimeInfo { name: "python3".into(), path: "/usr/bin/python3".into(), version: "3.11".into() };
        let text = serde_json::to_string(&runtime).unwrap();
        assert_eq!(serde_json::from_str::<RuntimeInfo>(&text).unwrap(), runtime);
        let bare: RuntimeInfo = serde_json::from_str(r#"{"name":"make"}"#).unwrap();
        assert_eq!((bare.path.as_str(), bare.version.as_str()), ("", ""));
        // Empty optional fields are left out, so older peers see the same JSON as before.
        let bare = serde_json::to_string(&RuntimeInfo { name: "make".into(), ..RuntimeInfo::default() }).unwrap();
        assert_eq!(bare, r#"{"name":"make"}"#);
    }

    #[test]
    fn overlong_token_parts_are_refused() {
        let long = "a".repeat(TOKEN_WORD_MAX + 1);
        assert_eq!(EnrollToken::parse(&format!("andaime1.{long}.s.{FP}")), Err(TokenError::Length));
        assert_eq!(EnrollToken::parse(&format!("andaime1.i.{long}.{FP}")), Err(TokenError::Length));
        let edge = "a".repeat(TOKEN_WORD_MAX);
        assert!(EnrollToken::parse(&format!("andaime1.{edge}.{edge}.{FP}")).is_ok());
    }

    #[test]
    fn unknown_messages_are_refused() {
        assert!(WorkerMsg::from_json(r#"{"type":"format_disk"}"#).is_err());
        assert!(ControllerMsg::from_json("not json").is_err());
    }

    proptest! {
        #[test]
        fn any_well_formed_token_round_trips(
            id in "[A-Za-z0-9_-]{1,40}",
            secret in "[A-Za-z0-9_-]{1,64}",
            fp in "[0-9a-f]{64}",
        ) {
            let t = EnrollToken { id, secret, ca_fingerprint: fp };
            prop_assert_eq!(EnrollToken::parse(&t.encode()).unwrap(), t);
        }

        #[test]
        fn parsing_never_panics(s in "\\PC{0,200}") {
            let _ = EnrollToken::parse(&s);
        }
    }
}
