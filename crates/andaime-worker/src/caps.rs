//! What this worker's environment offers, reported at enrollment and in `Hello`, and how busy it
//! is, reported in heartbeats.

use andaime_proto::{BuildInfo, Capabilities, EgressTotals, Isolation, Load, SandboxCaps};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::Path;

/// The environment variables whose values are digested into
/// [`Capabilities::shell_env_digest`], in this fixed order.
const SHELL_ENV_NAMES: [&str; 5] = ["PATH", "SHELL", "LANG", "LC_ALL", "TMPDIR"];

/// What a worker process keeps for its whole life: random at start-up so a restart is visible to
/// the controller, and its shell environment's digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootIdentity {
    pub boot_id: String,
    pub shell_env_digest: String,
}

impl Default for BootIdentity {
    fn default() -> Self {
        Self::new()
    }
}

impl BootIdentity {
    /// A fresh identity for this worker process.
    #[must_use]
    pub fn new() -> Self {
        Self { boot_id: new_boot_id(), shell_env_digest: shell_env_digest() }
    }
}

/// 32 lowercase hex chars, random per call.
#[must_use]
pub fn new_boot_id() -> String {
    format!("{:016x}{:016x}", rand::random::<u64>(), rand::random::<u64>())
}

/// 16 hex chars of SHA-256 over this process's PATH, SHELL, LANG, LC_ALL and TMPDIR.
#[must_use]
pub fn shell_env_digest() -> String {
    let vars: Vec<(&str, String)> =
        SHELL_ENV_NAMES.iter().map(|name| (*name, std::env::var(name).unwrap_or_default())).collect();
    let vars: Vec<(&str, &str)> = vars.iter().map(|(name, value)| (*name, value.as_str())).collect();
    shell_env_digest_of(&vars)
}

/// 16 hex chars of SHA-256 over the fixed variable order, each as `name=value\n`, a missing
/// variable as `name=\n`. The order and the variables are part of the environment identity.
#[must_use]
pub fn shell_env_digest_of(vars: &[(&str, &str)]) -> String {
    let mut text = String::new();
    for name in SHELL_ENV_NAMES {
        let value = vars.iter().find(|(key, _)| *key == name).map_or("", |(_, value)| *value);
        let _ = writeln!(text, "{name}={value}");
    }
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Detects the environment. Free disk space is measured where `workspace` lives. `sandbox` is
/// what [`crate::sandbox::Sandboxes::probe`] found. `boot` is this process's identity; the repo
/// capability flags are set when `repo_actions` says this build understands the guarded repo
/// actions (`checkout_commit`, `verify_checkout`, and `tree`/`clean` in repo answers).
#[must_use]
pub fn detect(
    workspace: &Path,
    labels: &[String],
    slots: u32,
    tools: Vec<String>,
    sandbox: SandboxCaps,
    boot: &BootIdentity,
    repo_actions: bool,
) -> Capabilities {
    Capabilities {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        hostname: hostname(),
        cpus: std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX)),
        memory_mb: memory_mb().0,
        disk_free_mb: disk(workspace).free_mb,
        isolation: isolation(),
        tools,
        labels: labels.to_vec(),
        slots,
        sandbox,
        cert_renewal: true,
        boot_id: boot.boot_id.clone(),
        shell_env_digest: boot.shell_env_digest.clone(),
        checkout_commit: repo_actions,
        verify_checkout: repo_actions,
        gate_cleanup: repo_actions,
        gate_listing: repo_actions,
        task_cleanup: repo_actions,
        task_cleanup_draining: repo_actions,
        forgets_projects: repo_actions,
        // The caller knows whether this worker can be updated.
        build: BuildInfo::default(),
        services: true,
    }
}

/// How busy the worker is now and how much room `workspace` has, with its egress proxy's requests
/// so far.
#[must_use]
pub fn load(running: u32, egress: EgressTotals, workspace: &Path) -> Load {
    load_of(running, egress, disk(workspace))
}

/// As [`load`], reporting the tighter of the workspace's disk and `data_dir`'s: the worker's git
/// directories, tool store, package mirror and journal live in the data directory.
#[must_use]
pub(crate) fn load_at(running: u32, egress: EgressTotals, workspace: &Path, data_dir: &Path) -> Load {
    load_of(running, egress, crate::disk::worst(disk(workspace), disk(data_dir)))
}

fn load_of(running: u32, egress: EgressTotals, disk: Disk) -> Load {
    let load_avg_1m = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0);
    let (total, available) = memory_mb();
    Load {
        running,
        load_avg_1m,
        memory_used_mb: total.saturating_sub(available),
        egress,
        disk_free_mb: disk.free_mb,
        disk_total_mb: disk.total_mb,
        disk_free_files: disk.free_files,
        disk_total_files: disk.total_files,
    }
}

/// A worker name from the host name: letters, digits, `-`, `_` and `.`, at most 64.
#[must_use]
pub fn default_name() -> String {
    let name: String = hostname()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' })
        .take(64)
        .collect();
    if name.is_empty() { "worker".to_owned() } else { name }
}

fn hostname() -> String {
    if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let h = h.trim();
        if !h.is_empty() {
            return h.to_owned();
        }
    }
    std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "worker".to_owned())
}

/// `Container` inside Docker, Podman or LXC, `Vm` under a hypervisor, else `Host`.
fn isolation() -> Isolation {
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return Isolation::Container;
    }
    if let Ok(cg) = std::fs::read_to_string("/proc/1/cgroup")
        && (cg.contains("/docker/") || cg.contains("/kubepods") || cg.contains("/lxc/"))
    {
        return Isolation::Container;
    }
    if let Ok(cpu) = std::fs::read_to_string("/proc/cpuinfo")
        && cpu.lines().any(|l| l.starts_with("flags") && l.split_whitespace().any(|f| f == "hypervisor"))
    {
        return Isolation::Vm;
    }
    Isolation::Host
}

/// Total and available memory in MiB, from `/proc/meminfo`; zeros where it does not exist.
pub(crate) fn memory_mb() -> (u64, u64) {
    let Ok(info) = std::fs::read_to_string("/proc/meminfo") else { return (0, 0) };
    let field = |name: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(name)?.split_whitespace().next()?.parse::<u64>().ok())
            .map_or(0, |kb| kb / 1024)
    };
    (field("MemTotal:"), field("MemAvailable:"))
}

/// A disk: how much is free and how much it has, in MiB and in files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Disk {
    pub(crate) free_mb: u64,
    pub(crate) total_mb: u64,
    pub(crate) free_files: u64,
    pub(crate) total_files: u64,
}

/// The disk `path` is on; zeros where that cannot be told.
#[cfg(unix)]
#[allow(clippy::useless_conversion)] // the statvfs field types differ between platforms
pub(crate) fn disk(path: &Path) -> Disk {
    let Ok(st) = nix::sys::statvfs::statvfs(path) else { return Disk::default() };
    let mb = |blocks: u64| blocks.saturating_mul(u64::from(st.fragment_size())) / (1024 * 1024);
    Disk {
        free_mb: mb(u64::from(st.blocks_available())),
        total_mb: mb(u64::from(st.blocks())),
        free_files: u64::from(st.files_available()),
        total_files: u64::from(st.files()),
    }
}

#[cfg(not(unix))]
pub(crate) fn disk(_path: &Path) -> Disk {
    Disk::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_gives_something_sensible() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = SandboxCaps { ready: true, image: "i".into(), ..SandboxCaps::default() };
        let boot = BootIdentity { boot_id: new_boot_id(), shell_env_digest: shell_env_digest() };
        let c = detect(dir.path(), &["nl".into()], 4, vec!["shell".into()], sandbox.clone(), &boot, true);
        assert_eq!(c.sandbox, sandbox);
        assert!(c.cpus >= 1);
        assert_eq!((c.labels.as_slice(), c.slots), (["nl".to_owned()].as_slice(), 4));
        assert!(!c.hostname.is_empty());
        if cfg!(target_os = "linux") {
            assert!(c.memory_mb > 0);
            assert!(c.disk_free_mb > 0);
        }
        assert_eq!(
            (c.boot_id.as_str(), c.shell_env_digest.as_str()),
            (boot.boot_id.as_str(), boot.shell_env_digest.as_str())
        );
        assert_eq!(boot.boot_id.len(), 32);
        assert_eq!(boot.shell_env_digest.len(), 16);
        assert!(c.checkout_commit && c.verify_checkout && c.gate_cleanup && c.gate_listing && c.services);
        let both = load_at(2, EgressTotals::default(), dir.path(), dir.path());
        assert_eq!((both.running, both.disk_free_mb), (2, load(2, EgressTotals::default(), dir.path()).disk_free_mb));
        let load = load(2, EgressTotals::default(), dir.path());
        assert_eq!(load.running, 2);
        assert!(load.disk_free_mb <= load.disk_total_mb && (cfg!(not(unix)) || load.disk_total_mb > 0), "{load:?}");
        assert!(load.disk_free_files <= load.disk_total_files, "{load:?}");
        let name = default_name();
        assert!(!name.is_empty() && name.len() <= 64);
    }

    #[test]
    fn boot_ids_are_random_per_call() {
        let a = new_boot_id();
        let b = new_boot_id();
        assert_ne!(a, b);
        assert!((a.len(), b.len()) == (32, 32));
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert!(b.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn shell_env_digest_is_order_independent_and_follows_path() {
        let a = [("PATH", "/bin:/usr/bin"), ("LANG", "C.UTF-8")];
        let b = [("LANG", "C.UTF-8"), ("PATH", "/bin:/usr/bin")];
        let base = shell_env_digest_of(&a);
        assert_eq!(base, shell_env_digest_of(&b), "the digest follows the fixed order, not the input order");
        assert_eq!(base.len(), 16);
        assert!(base.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(base, shell_env_digest_of(&[("PATH", "/usr/bin:/bin"), ("LANG", "C.UTF-8")]));
        assert_ne!(base, shell_env_digest_of(&[("PATH", "/bin:/usr/bin"), ("LANG", "C")]));
        assert_ne!(base, shell_env_digest_of(&[("PATH", "/bin:/usr/bin"), ("LANG", "C.UTF-8"), ("TMPDIR", "/tmp")]));
        assert_ne!(base, shell_env_digest_of(&[("PATH", "/bin:/usr/bin"), ("LANG", "C.UTF-8"), ("LC_ALL", "C")]));
        assert_eq!(base, shell_env_digest_of(&[("PATH", "/bin:/usr/bin"), ("LANG", "C.UTF-8"), ("LC_ALL", "")]));
        assert_eq!(
            base,
            shell_env_digest_of(&[("HOME", "/x"), ("PATH", "/bin:/usr/bin"), ("LANG", "C.UTF-8")]),
            "only the five environment variables are digested"
        );
    }
}
