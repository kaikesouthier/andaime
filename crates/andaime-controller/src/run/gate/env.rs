//! The gate's notion of the environment a check ran in, for exec-id tags and the check cache.

use super::exec::{GateError, GateWorker};
use crate::run::{CacheMode, GateSettings, repo};
use andaime_core::ToolOutput;
use andaime_proto::Capabilities;
use andaime_store::{CheckCacheEntry, CheckKey, EnvIdentity, GATE_CACHE_SCHEMA, GATE_CACHE_TTL_MS, TestCounts};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The toolchain probe's own shell timeout, in seconds.
pub(crate) const PROBE_TIMEOUT_SECS: u32 = 60;
/// The most of a probe's output the toolchain digest covers.
const PROBE_OUTPUT_MAX: usize = 64 * 1024;

/// The environment checks run in, as far as it is known.
pub(in crate::run) struct Env {
    pub(in crate::run) identity: EnvIdentity,
    /// Its tag in exec ids.
    pub(in crate::run) tag: String,
    /// Whether what passes in it is remembered: only where it is known in full, and nobody asks for its tools
    /// where nothing is to be remembered ([`probe_of`]).
    pub(in crate::run) cache_on: bool,
}

impl Env {
    pub(in crate::run) fn of(identity: EnvIdentity) -> Self {
        Self { tag: identity.tag(), cache_on: identity.complete(), identity }
    }

    /// The environment `identity`, with the tools that the worker names in its `answer` to `probe`. One that cannot
    /// say what it has only costs the memory of what passes there, and `unknown` hears why.
    ///
    /// # Errors
    /// The run stops or is paused, or the worker is gone.
    pub(in crate::run) fn probed(
        mut identity: EnvIdentity,
        probe: &str,
        answer: Result<ToolOutput, GateError>,
        unknown: impl FnOnce(&GateError),
    ) -> Result<Self, GateError> {
        match answer {
            Ok(out) => identity.toolchain_digest = toolchain_digest(probe, &out).unwrap_or_default(),
            Err(e @ (GateError::Stopped | GateError::Paused | GateError::WorkerGone(_))) => return Err(e),
            Err(e) => unknown(&e),
        }
        Ok(Self::of(identity))
    }

    /// The environment as main's verdict records it; empty while nothing is remembered.
    pub(in crate::run) fn in_verdict(&self) -> String {
        if self.cache_on { self.identity.digest() } else { String::new() }
    }
}

/// The command that tells the tools of a worker apart, where what passes with them is remembered.
pub(in crate::run) fn probe_of(gate: &GateSettings) -> Option<&str> {
    let probe = gate.toolchain_probe.as_deref().map(str::trim).filter(|p| !p.is_empty());
    probe.filter(|_| gate.cache == CacheMode::Run)
}

/// The environment identity from a worker's reported capabilities. `toolchain_digest` stays
/// empty until the optional toolchain probe runs.
#[must_use]
pub(crate) fn env_from_caps(project: &str, worker_id: &str, caps: &Capabilities) -> EnvIdentity {
    EnvIdentity {
        project: project.to_owned(),
        worker_id: worker_id.to_owned(),
        boot_id: caps.boot_id.clone(),
        os: caps.os.clone(),
        arch: caps.arch.clone(),
        shell_env_digest: caps.shell_env_digest.clone(),
        toolchain_digest: String::new(),
    }
}

/// The environment identity from a gate worker's info (capabilities, id and load).
#[must_use]
pub(crate) fn env_from_worker(project: &str, worker: &GateWorker) -> EnvIdentity {
    EnvIdentity {
        project: project.to_owned(),
        worker_id: worker.id.clone(),
        boot_id: worker.boot_id.clone(),
        os: worker.os.clone(),
        arch: worker.arch.clone(),
        shell_env_digest: worker.shell_env_digest.clone(),
        toolchain_digest: String::new(),
    }
}

/// The environment of `worker`, as far as it is known without asking for its tools. Nothing is known of one that
/// is not there.
pub(in crate::run) fn identity_of(project: &str, worker: Option<&GateWorker>) -> EnvIdentity {
    worker.map_or_else(EnvIdentity::default, |worker| env_from_worker(project, worker))
}

/// What a pass of `command` stands for, as a tag: the command and the kind of machine it ran on, which
/// is its system, the settings of its shell, the image of its sandboxes and, where they are probed, its
/// tools. Another machine of that kind gives the same tag. `None` when the machine does not say what
/// it is.
#[must_use]
pub(crate) fn pass_tag(command: &str, env: &EnvIdentity, image: &str) -> Option<String> {
    if env.boot_id.is_empty() {
        return None;
    }
    let kind = [&env.os, &env.arch, &env.shell_env_digest, &env.toolchain_digest].map(String::as_str).join("\0");
    let digest = hex::encode(Sha256::digest(format!("pass1\0{}\0{kind}\0{image}", command.trim()).as_bytes()));
    digest.get(..16).map(str::to_owned)
}

/// A fresh, never-journal-replayed probe step: `probe-<fingerprint>-<ulid>`. The probe must run
/// again on every round invocation, preflight and settle check, so it cannot be answered from a
/// worker journal with a stale toolchain.
#[must_use]
pub(crate) fn probe_step(probe: &str) -> String {
    format!("probe-{}-{}", repo::fingerprint(probe), repo::new_ulid())
}

/// The toolchain digest of a successful probe run: SHA-256 over
/// `"probe1\0" + probe + "\0" + exit_code + "\0" + content (bounded to 64 KiB)`, or `None` when
/// the probe failed, timed out, was killed or reported no exit code.
#[must_use]
pub(crate) fn toolchain_digest(probe: &str, out: &ToolOutput) -> Option<String> {
    let meta = &out.metadata;
    if meta.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if out.is_error || meta.get("exit_code").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    let content = bounded(&out.content, PROBE_OUTPUT_MAX);
    let exit_code = 0;
    let mut canonical = format!("probe1\0{probe}\0{exit_code}\0{content}");
    // In a sandbox the worker also says which image and which declared tools the command had.
    if let Some(sandbox) = meta.get("environment_digest").and_then(Value::as_str) {
        canonical = format!("{canonical}\0sandbox\0{sandbox}");
    }
    Some(hex::encode(Sha256::digest(canonical.as_bytes())))
}

/// Why a command had no environment to run in: the tools its repository declares were not there,
/// so the command did not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoTools {
    /// The declaration is wrong (a tool or version that does not exist): the change's own fault.
    Invalid(String),
    /// The worker could not get the tools now: not the change's fault.
    Unavailable(String),
}

/// What `out` says about the tools its command was to have; `None` when it ran.
#[must_use]
pub(crate) fn no_tools(out: &ToolOutput) -> Option<NoTools> {
    let why = || out.content.trim().to_owned();
    match out.metadata.get("environment").and_then(Value::as_str) {
        Some("invalid") => Some(NoTools::Invalid(why())),
        Some("unavailable") => Some(NoTools::Unavailable(why())),
        _ => None,
    }
}

/// The first at most `max` bytes of `text` on a character boundary.
fn bounded(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut at = max;
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    text.get(..at).unwrap_or_default()
}

/// The exact cache key for a check of `slot` on `tree_oid`/`base_oid` in `command` with a
/// configured `timeout_secs`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub(crate) fn check_key(
    run_id: i64,
    project: &str,
    slot: String,
    tree_oid: &str,
    base_oid: &str,
    command: &str,
    timeout_secs: u32,
    env: &EnvIdentity,
) -> CheckKey {
    CheckKey {
        schema: GATE_CACHE_SCHEMA,
        run_id,
        project: project.to_owned(),
        slot,
        tree_oid: tree_oid.to_owned(),
        base_oid: base_oid.to_owned(),
        command: command.to_owned(),
        timeout_secs,
        env: env.clone(),
    }
}

/// A fresh cache entry for `key` from a verified passing check at `now` (24 h TTL).
#[must_use]
pub(crate) fn cache_entry(
    key: &CheckKey,
    tests: Option<TestCounts>,
    detail: String,
    created_at: i64,
) -> CheckCacheEntry {
    CheckCacheEntry {
        key: key.key(),
        project: key.project.clone(),
        run_id: key.run_id,
        slot: key.slot.clone(),
        tree_oid: key.tree_oid.clone(),
        base_oid: key.base_oid.clone(),
        command: key.command.clone(),
        timeout_secs: key.timeout_secs,
        worker_id: key.env.worker_id.clone(),
        boot_id: key.env.boot_id.clone(),
        os: key.env.os.clone(),
        arch: key.env.arch.clone(),
        shell_env_digest: key.env.shell_env_digest.clone(),
        toolchain_digest: key.env.toolchain_digest.clone(),
        tests,
        detail,
        created_at,
        expires_at: created_at.saturating_add(GATE_CACHE_TTL_MS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pass counts for the same command on a machine of the same kind, whichever one it is.
    #[test]
    fn a_pass_stands_for_one_command_on_one_kind_of_machine() {
        let env = EnvIdentity {
            worker_id: "w-1".into(),
            boot_id: "b1".into(),
            os: "linux".into(),
            shell_env_digest: "one".into(),
            ..EnvIdentity::default()
        };
        let pass = pass_tag("sh ci.sh", &env, "image:1");
        let twin = EnvIdentity { worker_id: "w-2".into(), boot_id: "b2".into(), ..env.clone() };
        assert!(pass.is_some() && pass == pass_tag(" sh ci.sh\n", &twin, "image:1"));
        let shell = EnvIdentity { shell_env_digest: "two".into(), ..env.clone() };
        let tools = EnvIdentity { toolchain_digest: "t".into(), ..env.clone() };
        for other in [
            pass_tag("sh ci.sh --all", &env, "image:1"),
            pass_tag("sh ci.sh", &env, "image:2"),
            pass_tag("sh ci.sh", &shell, "image:1"),
            pass_tag("sh ci.sh", &tools, "image:1"),
        ] {
            assert_ne!(pass, other);
        }
        assert_eq!(pass_tag("sh ci.sh", &EnvIdentity { boot_id: String::new(), ..env }, "image:1"), None);
    }
    use serde_json::json;

    fn probe_out(content: &str) -> ToolOutput {
        ToolOutput::ok(content).with_metadata(json!({"exit_code": 0}))
    }

    #[test]
    fn toolchain_digest_requires_exit_zero_and_follows_output_or_command() {
        let a = toolchain_digest("cargo --version", &probe_out("cargo 1.0\n")).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(a, toolchain_digest("cargo --version", &probe_out("cargo 1.0\n")).unwrap(), "stable");
        assert_ne!(a, toolchain_digest("cargo --version", &probe_out("cargo 2.0\n")).unwrap());
        assert_ne!(a, toolchain_digest("rustc --version", &probe_out("cargo 1.0\n")).unwrap());

        let bad = |out: ToolOutput| toolchain_digest("cargo --version", &out);
        assert_eq!(bad(probe_out("x").with_metadata(json!({"exit_code": 1}))), None);
        assert_eq!(bad(probe_out("x").with_metadata(json!({"timed_out": true, "exit_code": 0}))), None);
        assert_eq!(bad(probe_out("x").with_metadata(json!({}))), None);
        assert_eq!(bad(ToolOutput::error("x").with_metadata(json!({"exit_code": 0}))), None);

        // The output is bounded to 64 KiB: what comes after does not change the digest.
        let mut long = "a".repeat(PROBE_OUTPUT_MAX);
        long.push_str("tail one");
        let mut other = "a".repeat(PROBE_OUTPUT_MAX);
        other.push_str("tail two");
        assert_eq!(
            toolchain_digest("p", &probe_out(&long)),
            toolchain_digest("p", &probe_out(&other)),
            "only the first 64 KiB of the probe output is digested"
        );
    }

    #[test]
    fn the_sandboxs_tools_are_part_of_the_toolchain() {
        let bare = probe_out("cargo 1.89");
        let with = |digest: &str| {
            let mut out = probe_out("cargo 1.89");
            out.metadata["environment_digest"] = digest.into();
            toolchain_digest("p", &out)
        };
        assert_eq!(with("aa"), with("aa"));
        assert_ne!(with("aa"), with("bb"), "another image or tool is another environment");
        assert_ne!(with("aa"), toolchain_digest("p", &bare));
    }

    #[test]
    fn a_command_without_its_tools_says_whose_fault_it_is() {
        let out = |kind: &str| {
            ToolOutput::error("mise: node@99 not found").with_metadata(serde_json::json!({"environment": kind}))
        };
        assert_eq!(no_tools(&out("invalid")), Some(NoTools::Invalid("mise: node@99 not found".into())));
        assert_eq!(no_tools(&out("unavailable")), Some(NoTools::Unavailable("mise: node@99 not found".into())));
        assert_eq!(no_tools(&probe_out("fine")), None);
    }

    #[test]
    fn probe_exec_id_is_fresh_each_time() {
        let a = probe_step("cargo --version");
        let b = probe_step("cargo --version");
        assert_ne!(a, b, "each probe run has its own id, so the journal never replays it");
        assert!(a.starts_with(&format!("probe-{}-", repo::fingerprint("cargo --version"))), "{a}");
        assert!(andaime_store::valid_exec_id(&a));
    }

    #[test]
    fn env_is_complete_only_with_a_probe_and_boot_id() {
        let caps = Capabilities {
            os: "linux".into(),
            arch: "x86_64".into(),
            boot_id: "boot-a".into(),
            shell_env_digest: "0123456789abcdef".into(),
            ..Capabilities::default()
        };
        let mut env = env_from_caps("demo", "w-01", &caps);
        assert!(!env.complete(), "no probe yet");
        assert_eq!(env.tag().len(), 12, "the base env still tags exec ids");
        env.toolchain_digest = "fedcba9876543210".into();
        assert!(env.complete());
        let mut no_boot = env.clone();
        no_boot.boot_id.clear();
        assert!(!no_boot.complete());
        assert_eq!(no_boot.tag(), "", "old worker keeps legacy exec ids");
    }
}
