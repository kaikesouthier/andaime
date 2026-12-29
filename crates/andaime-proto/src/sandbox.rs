//! Agent sandboxes: the container an agent's tool calls run in on its worker.
//!
//! The controller sends a [`Sandbox`] with every exec of a sandboxed agent. The worker keeps one
//! long-lived container per agent, created on first use, that sees only the agent's folder. The
//! worker reports whether it can run sandboxes in [`SandboxCaps`].
//!
//! On the `proxy` network the container has no network of its own and reaches
//! out only through the worker's egress proxy, as its [`EgressProfile`] allows.

use crate::egress::EgressProfile;
use serde::{Deserialize, Serialize};
use std::fmt;

/// The smallest and largest CPU share a sandbox may ask for.
pub(crate) const CPUS: (f64, f64) = (0.1, 256.0);
/// The smallest and largest memory limit, in MiB.
pub(crate) const MEMORY_MB: (u32, u32) = (128, 262_144);
/// The smallest and largest process limit.
pub(crate) const PIDS: (u32, u32) = (32, 65_536);
/// The longest agent name.
const MAX_NAME: usize = 64;
/// The longest folder, in bytes, and its most components.
const MAX_DIR: usize = 255;
const MAX_DIR_PARTS: usize = 8;
/// The longest image reference.
const MAX_IMAGE: usize = 255;

/// The folders of a worker's workspace that hold the merge gate's checkouts, each two or three
/// names deep (`gate-attempts/<project>/<attempt>`, `preflight/<project>/<task>/<head>`).
pub const GATE_ROOTS: [&str; 7] =
    ["gate-attempts", "gate-audit", "gate-baselines", "gate-batches", "gate-main", "gate-test", "preflight"];

/// The sandbox name of the gate checkout `dir`, such as `gate-3f2a…`: one container per
/// checkout. `None` when `dir` is not a gate checkout.
#[must_use]
pub fn gate_sandbox_name(dir: &str) -> Option<String> {
    let (root, rest) = dir.split_once('/')?;
    let depth = if root == "preflight" { 3 } else { 2 };
    if !GATE_ROOTS.contains(&root) || rest.split('/').count() != depth || check_dir(dir).is_err() {
        return None;
    }
    // FNV-1a: the names only have to differ between checkouts that exist at the same time.
    let hash = dir.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    Some(format!("gate-{hash:016x}"))
}

/// Where an agent's tool calls run: its own container on the worker.
///
/// `shell` runs inside the container, which mounts only `dir` (at `/work`). The file tools run
/// in the worker but may only touch `dir`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sandbox {
    /// The agent's id, such as `builder-03`. It names and labels the container.
    pub name: String,
    /// The agent's folder, relative to the worker's workspace, such as `agents/builder-03`.
    pub dir: String,
    /// The container image. It must already be on the worker: it is never pulled.
    pub image: String,
    /// The CPUs the container may use, such as `2` or `0.5`.
    pub cpus: f64,
    pub memory_mb: u32,
    /// The most processes the container may run at once.
    pub pids: u32,
    pub network: Network,
    /// With [`Network::Proxy`], and only then: what the sandbox may reach. Older workers ignore
    /// the field and refuse the exec for its unknown network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<EgressProfile>,
}

/// What network a sandbox has.
///
/// It travels as a string. A worker that gets a value it does not know keeps it as
/// [`Network::Unknown`] and refuses the exec, instead of failing to read the whole message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Network {
    /// Docker's default bridge network: unfiltered access out.
    Default,
    /// No network at all, only loopback.
    Disabled,
    /// [`Network::Disabled`] for good, for somebody who tries to get out: the worker fetches nothing for
    /// such a sandbox either, whatever its checkout declares. It keeps what was there before.
    Sealed,
    /// No network of its own: only the worker's egress proxy, for what [`Sandbox::egress`]
    /// allows.
    Proxy,
    /// A value this build does not know.
    Unknown(String),
}

impl Network {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Default => "default",
            Self::Disabled => "none",
            Self::Sealed => "sealed",
            Self::Proxy => "proxy",
            Self::Unknown(s) => s,
        }
    }
}

impl From<String> for Network {
    fn from(s: String) -> Self {
        match s.as_str() {
            "default" => Self::Default,
            "none" => Self::Disabled,
            "sealed" => Self::Sealed,
            "proxy" => Self::Proxy,
            _ => Self::Unknown(s),
        }
    }
}

impl From<Network> for String {
    fn from(n: Network) -> Self {
        match n {
            Network::Default | Network::Disabled | Network::Sealed | Network::Proxy => n.as_str().to_owned(),
            Network::Unknown(s) => s,
        }
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a [`Sandbox`] is refused. The message names the field.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("sandbox.{field}: {problem}")]
pub struct SandboxError {
    pub field: &'static str,
    pub problem: String,
}

fn invalid(field: &'static str, problem: impl Into<String>) -> SandboxError {
    SandboxError { field, problem: problem.into() }
}

impl Sandbox {
    /// Checks every field: plain names and relative folders without `..`, limits in range,
    /// a network this build knows, and an egress profile exactly when the network is `proxy`.
    ///
    /// # Errors
    /// The first field that is wrong.
    pub fn validate(&self) -> Result<(), SandboxError> {
        if !is_name(&self.name) {
            return Err(invalid(
                "name",
                format!("must be 1 to {MAX_NAME} letters, digits, '-', '_' or '.', starting with a letter or digit"),
            ));
        }
        check_dir(&self.dir)?;
        if !is_image(&self.image) {
            return Err(invalid(
                "image",
                format!("must be 1 to {MAX_IMAGE} letters, digits and `._/:@-`, starting with a letter or digit"),
            ));
        }
        if !self.cpus.is_finite() || !(CPUS.0..=CPUS.1).contains(&self.cpus) {
            return Err(invalid("cpus", format!("must be between {} and {}", CPUS.0, CPUS.1)));
        }
        if !(MEMORY_MB.0..=MEMORY_MB.1).contains(&self.memory_mb) {
            return Err(invalid("memory_mb", format!("must be between {} and {}", MEMORY_MB.0, MEMORY_MB.1)));
        }
        if !(PIDS.0..=PIDS.1).contains(&self.pids) {
            return Err(invalid("pids", format!("must be between {} and {}", PIDS.0, PIDS.1)));
        }
        match (&self.network, &self.egress) {
            (Network::Unknown(other), _) => Err(invalid(
                "network",
                format!(
                    "`{other}` is not a network this worker knows (it knows `default`, `none`, `sealed` and `proxy`)"
                ),
            )),
            (Network::Proxy, Some(profile)) => profile.validate(),
            (Network::Proxy, None) => Err(invalid("egress", "the `proxy` network needs an egress profile")),
            (Network::Default | Network::Disabled | Network::Sealed, Some(_)) => {
                Err(invalid("egress", "an egress profile goes only with the `proxy` network"))
            }
            (Network::Default | Network::Disabled | Network::Sealed, None) => Ok(()),
        }
    }
}

/// An agent name: also part of a container name, so Docker's rules apply.
fn is_name(s: &str) -> bool {
    (1..=MAX_NAME).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A folder below the workspace: `/`-separated plain names, no `.` or `..`, no empty parts.
/// The characters are few because the path ends up in a Docker mount option.
fn check_dir(dir: &str) -> Result<(), SandboxError> {
    let bad = |problem: &str| Err(invalid("dir", format!("`{dir}` {problem}")));
    if dir.is_empty() || dir.len() > MAX_DIR {
        return bad(&format!("must be 1 to {MAX_DIR} bytes"));
    }
    let parts: Vec<&str> = dir.split('/').collect();
    if parts.len() > MAX_DIR_PARTS {
        return bad(&format!("has more than {MAX_DIR_PARTS} parts"));
    }
    for part in parts {
        if part.is_empty() {
            return bad("must be relative, without empty parts");
        }
        if part == "." || part == ".." {
            return bad("must not contain `.` or `..`");
        }
        if !part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) {
            return bad("may hold only letters, digits, '-', '_', '.' and '/'");
        }
    }
    Ok(())
}

/// A Docker image reference, such as `andaime-sandbox:0.1.0` or `registry:5000/x/y@sha256:…`.
/// It must not start with `-`, so it can never be read as an option.
fn is_image(s: &str) -> bool {
    (1..=MAX_IMAGE).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'@' | b'-'))
}

/// Whether a worker can run sandboxes, reported in its capabilities. The controller schedules
/// sandboxed agents only on workers where `ready` is true.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCaps {
    /// Docker answers and the image is present.
    pub ready: bool,
    /// The image the worker checked: the one of its version ([`crate::DEFAULT_IMAGE`]).
    pub image: String,
    /// The Docker server's version; empty when Docker did not answer.
    #[serde(default)]
    pub docker: String,
    /// Why sandboxes do not work, when they do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// Not ready yet, but the worker is on it: it builds its image and will say when it is
    /// done. `problem` says how far it is. Older workers send none: false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preparing: bool,
    /// Sandboxes can use the `proxy` network: the worker runs the egress proxy and the image
    /// has its relay. Older workers send none: false.
    #[serde(default)]
    pub egress: bool,
    /// The worker runs the gate's checks in sandboxes too ([`gate_sandbox_name`]) and brings
    /// every sandbox the tools its repository declares. Older workers send none: false.
    #[serde(default)]
    pub gate: bool,
    /// The worker knows the `sealed` network. An older worker sends none, false, and refuses the exec.
    #[serde(default)]
    pub sealed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_gate_checkout_has_a_sandbox_name_of_its_own() {
        let name = gate_sandbox_name("gate-attempts/demo/12.0.01abc").unwrap();
        assert!(is_name(&name) && name.starts_with("gate-"), "{name}");
        assert_eq!(gate_sandbox_name("gate-attempts/demo/12.0.01abc"), Some(name.clone()));
        assert_ne!(gate_sandbox_name("gate-attempts/demo/12.1.01abc"), Some(name));
        assert!(gate_sandbox_name("preflight/demo/T-1/0123-01abc").is_some());
        for dir in
            ["agents/a", "gate-attempts/demo", "gate-attempts/demo/1/2", "gate-attempts/../x", "preflight/a/b", ""]
        {
            assert_eq!(gate_sandbox_name(dir), None, "{dir}");
        }
    }

    fn sandbox() -> Sandbox {
        Sandbox {
            name: "builder-03".into(),
            dir: "agents/builder-03".into(),
            image: "andaime-sandbox:0.1.0".into(),
            cpus: 2.0,
            memory_mb: 2048,
            pids: 512,
            network: Network::Default,
            egress: None,
        }
    }

    fn proxied() -> Sandbox {
        let egress = EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] };
        Sandbox { network: Network::Proxy, egress: Some(egress), ..sandbox() }
    }

    #[test]
    fn a_good_sandbox_passes() {
        assert_eq!(sandbox().validate(), Ok(()));
        let s = Sandbox { cpus: 0.5, network: Network::Disabled, dir: "a/b.c/d_e-f".into(), ..sandbox() };
        assert_eq!(s.validate(), Ok(()));
        assert_eq!(Sandbox { network: Network::Sealed, ..s }.validate(), Ok(()));
        let s = Sandbox { image: "registry.local:5000/team/img@sha256:abc".into(), ..sandbox() };
        assert_eq!(s.validate(), Ok(()));
        assert_eq!(proxied().validate(), Ok(()));
    }

    #[test]
    fn every_bad_field_is_named() {
        let cases: Vec<(Sandbox, &str)> = vec![
            (Sandbox { name: String::new(), ..sandbox() }, "name"),
            (Sandbox { name: "-x".into(), ..sandbox() }, "name"),
            (Sandbox { name: ".x".into(), ..sandbox() }, "name"),
            (Sandbox { name: "a b".into(), ..sandbox() }, "name"),
            (Sandbox { name: "a/b".into(), ..sandbox() }, "name"),
            (Sandbox { name: "n".repeat(65), ..sandbox() }, "name"),
            (Sandbox { dir: String::new(), ..sandbox() }, "dir"),
            (Sandbox { dir: "/abs".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "../up".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a/../b".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a/./b".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a//b".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a/".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a,b".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a:b".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a\\b".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "a/b/c/d/e/f/g/h/i".into(), ..sandbox() }, "dir"),
            (Sandbox { dir: "x".repeat(256), ..sandbox() }, "dir"),
            (Sandbox { image: String::new(), ..sandbox() }, "image"),
            (Sandbox { image: "--privileged".into(), ..sandbox() }, "image"),
            (Sandbox { image: "img name".into(), ..sandbox() }, "image"),
            (Sandbox { cpus: 0.0, ..sandbox() }, "cpus"),
            (Sandbox { cpus: f64::NAN, ..sandbox() }, "cpus"),
            (Sandbox { cpus: f64::INFINITY, ..sandbox() }, "cpus"),
            (Sandbox { cpus: 1000.0, ..sandbox() }, "cpus"),
            (Sandbox { memory_mb: 16, ..sandbox() }, "memory_mb"),
            (Sandbox { memory_mb: u32::MAX, ..sandbox() }, "memory_mb"),
            (Sandbox { pids: 0, ..sandbox() }, "pids"),
            (Sandbox { pids: 1_000_000, ..sandbox() }, "pids"),
            (Sandbox { network: Network::Unknown("vpn:office".into()), ..sandbox() }, "network"),
            (Sandbox { egress: None, ..proxied() }, "egress"),
            (Sandbox { network: Network::Default, ..proxied() }, "egress"),
            (Sandbox { network: Network::Disabled, ..proxied() }, "egress"),
            (Sandbox { network: Network::Sealed, ..proxied() }, "egress"),
            (
                Sandbox { egress: Some(EgressProfile { name: "b".into(), allow: vec!["*".into()] }), ..proxied() },
                "egress.allow",
            ),
            (
                Sandbox {
                    egress: Some(EgressProfile { name: "a b".into(), allow: vec!["x.org".into()] }),
                    ..proxied()
                },
                "egress.name",
            ),
        ];
        for (s, field) in cases {
            let err = s.validate().unwrap_err();
            assert_eq!(err.field, field, "{s:?}: {err}");
            assert!(err.to_string().starts_with(&format!("sandbox.{field}: ")), "{err}");
        }
    }

    #[test]
    fn networks_travel_as_strings_and_unknown_ones_survive_decoding() {
        assert_eq!(serde_json::to_value(Network::Default).unwrap(), "default");
        assert_eq!(serde_json::to_value(Network::Disabled).unwrap(), "none");
        assert_eq!(serde_json::to_value(Network::Proxy).unwrap(), "proxy");
        assert_eq!(serde_json::to_value(Network::Sealed).unwrap(), "sealed");
        assert_eq!(serde_json::from_value::<Network>("sealed".into()).unwrap(), Network::Sealed);
        let n: Network = serde_json::from_value(serde_json::json!("proxy")).unwrap();
        assert_eq!(n, Network::Proxy);
        let n: Network = serde_json::from_value(serde_json::json!("vpn:office")).unwrap();
        assert_eq!(n, Network::Unknown("vpn:office".into()));
        assert_eq!(serde_json::to_value(&n).unwrap(), "vpn:office");
        assert_eq!(Network::Disabled.to_string(), "none");
    }

    #[test]
    fn the_egress_profile_travels_only_with_the_proxy_network() {
        let v = serde_json::to_value(sandbox()).unwrap();
        assert!(v.get("egress").is_none(), "no profile, no field: older workers read it as before: {v}");
        let v = serde_json::to_value(proxied()).unwrap();
        assert_eq!(v["network"], "proxy");
        assert_eq!(v["egress"], serde_json::json!({"name": "builders", "allow": ["pypi.org"]}));
        assert_eq!(serde_json::from_value::<Sandbox>(v).unwrap(), proxied());
    }

    #[test]
    fn caps_from_an_older_worker_say_not_ready() {
        let caps: SandboxCaps = serde_json::from_str(r#"{"ready":false,"image":""}"#).unwrap();
        assert_eq!(caps, SandboxCaps::default());
        let caps: SandboxCaps = serde_json::from_str(r#"{"ready":true,"image":"i","docker":"26"}"#).unwrap();
        assert!(caps.ready && !caps.egress && !caps.sealed, "an old worker has no egress proxy, and seals nothing");
        let v = serde_json::to_value(SandboxCaps { ready: true, image: "i".into(), ..SandboxCaps::default() }).unwrap();
        assert!(v.get("problem").is_none(), "{v}");
    }
}
