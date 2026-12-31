//! Agent sandboxes, the controller's side: the sandbox each agent's calls carry, and which
//! workers can run it.
//!
//! `[sandbox]` turns sandboxes on and sets their limits; `[network.profiles.<name>]` define
//! the network profiles clusters name (see [`crate::config`]). With sandboxes on, every call an
//! agent of a cluster makes on its worker carries the same [`Sandbox`]: named after the agent,
//! its folder exactly `agents/<agent>`, and the cluster's profile as its network. A sandbox is
//! made from the settings alone, so a call asked again after a restart carries the same one.
//!
//! Whether a worker can run it is [`fit`]: the worker reports sandboxes ready, has the run's
//! image ([`image_on`]), and runs the egress proxy when the profile is an allowlist. The supervisor places
//! agents only on workers that fit, and the hub sends a sandboxed call only to one: a call
//! never runs without its sandbox once sandboxes are on.

use crate::reading::NOWHERE;
use andaime_proto::{
    Capabilities, EgressProfile, Network, Sandbox, SandboxCaps, SandboxError, gate_sandbox_name, sandbox_image_version,
};
use std::collections::BTreeMap;

/// The image a sandbox runs unless `[sandbox] image` names another: the one the workers build
/// from the files in their own binary. A worker with another build of the same version has its
/// own ([`image_on`]).
pub use andaime_proto::DEFAULT_IMAGE;

/// Whether the gate's commands run in sandboxes on the worker that says `caps`. One that is not connected says
/// nothing and counts as one where they do: just after a restart of the controller none is back yet, and seen live,
/// tests that began then ran for an hour as the worker itself. Nor is one whose sandboxes are not ready (Docker
/// missing or failing, the image not built, the worker running as root) or an older worker that does not run gate
/// checkouts in sandboxes one where they do: its calls never fall back to the worker itself, where the tools a
/// repository declares are not brought.
pub(crate) fn sandboxes(caps: Option<&Capabilities>) -> bool {
    caps.is_none_or(|c| c.sandbox.gate && c.sandbox.ready)
}

/// Why a worker that says `caps` cannot run a gate checkout in its sandbox now, for a message.
pub(crate) fn cannot_sandbox(worker: &str, caps: &SandboxCaps) -> String {
    let problem = caps.problem.as_deref().map(str::trim).filter(|p| !p.is_empty());
    match problem {
        Some(why) => format!("the worker {worker} cannot run a checkout in a sandbox now: {why}"),
        None if !caps.gate => format!(
            "the worker {worker} cannot run a checkout in a sandbox now: it is older than gate sandboxes, or has no \
             Docker"
        ),
        None => format!("the worker {worker} cannot run a checkout in a sandbox now"),
    }
}

/// The built-in profile with the network unfiltered (Docker's bridge).
pub const DIRECT: &str = "direct";
/// The built-in profile with no network at all.
pub const OFFLINE: &str = "offline";
/// The profile of a project that names the sites it may open itself (`[project] sites`).
pub const OWN_SITES: &str = "own-sites";
/// Where the checkouts lie in which something is only tried out.
const TRIED_OUT: &str = "preflight/";
/// Where a sandbox sees its folder: what `pwd` answers in the sandbox of a gate checkout.
pub const WORKDIR: &str = "/work";

/// What a network profile lets a sandbox reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetProfile {
    /// Everything: Docker's bridge network, unfiltered (the sandbox's `default` network).
    Direct,
    /// Nothing but loopback (the `none` network).
    Offline,
    /// Only these hosts, through the worker's egress proxy (the `proxy` network). Each is a
    /// rule as [`andaime_proto::HostRule`] reads it, such as `pypi.org` or `*.example.com:443`.
    Allowlist {
        hosts: Vec<String>,
        /// Whether `web_search` is there all the same. Its words leave from the controller, past the proxy.
        web_search: bool,
    },
    /// No site by itself: the pages of these hosts come from the controller, which fetches them under the
    /// limit of [`crate::reading`].
    Read { hosts: Vec<String> },
}

impl NetProfile {
    /// The profiles every configuration has.
    #[must_use]
    pub fn built_in() -> BTreeMap<String, Self> {
        BTreeMap::from([(DIRECT.to_owned(), Self::Direct), (OFFLINE.to_owned(), Self::Offline)])
    }

    /// Whether who has it may search the web.
    #[must_use]
    pub fn searches(&self) -> bool {
        matches!(self, Self::Direct | Self::Allowlist { web_search: true, .. })
    }
}

/// The run's sandbox settings, validated: present only when sandboxes are on.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxPlan {
    pub image: String,
    pub cpus: f64,
    pub memory_mb: u32,
    pub pids: u32,
    /// Every profile by name, the built-in ones included.
    pub profiles: BTreeMap<String, NetProfile>,
    /// The sandboxes the merge gate's checks run in.
    pub gate: GateSandbox,
}

/// The limits of a gate checkout's sandbox. A check may use the whole machine, as it could when
/// it ran without one: a test suite that runs its parts side by side needs that.
#[derive(Clone, Debug, PartialEq)]
pub struct GateSandbox {
    pub cpus: f64,
    pub memory_mb: u32,
    pub pids: u32,
    /// The network profile of the checks.
    pub profile: String,
}

impl Default for GateSandbox {
    fn default() -> Self {
        Self { cpus: 256.0, memory_mb: 12_288, pids: 8192, profile: DIRECT.to_owned() }
    }
}

/// Why an agent has no sandbox: it must then run nothing on a worker.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoSandbox {
    #[error("its cluster `{0}` is not configured")]
    NoCluster(String),
    #[error("its network profile `{0}` is not defined")]
    UnknownProfile(String),
    #[error("its sandbox is not valid: {0}")]
    Invalid(#[from] SandboxError),
}

/// Why a worker cannot run a sandbox.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unfit {
    #[error("it cannot run sandboxes{}", .0.as_deref().map(|p| format!(" ({p})")).unwrap_or_default())]
    NotReady(Option<String>),
    #[error("it has the sandbox image `{has}`, and this run's is `{wants}`")]
    Image { has: String, wants: String },
    #[error("it has no egress proxy for sandboxes, which the network profile `{0}` needs")]
    NoEgress(String),
    #[error("the sandbox is not valid: {0}")]
    Invalid(SandboxError),
}

/// An agent's folder, relative to a worker's workspace: its sandbox's folder, and the parent
/// of its task checkouts.
#[must_use]
pub fn agent_dir(agent: &str) -> String {
    format!("agents/{agent}")
}

impl SandboxPlan {
    /// The sandbox `agent`'s calls carry when its cluster names the profile `profile`.
    ///
    /// # Errors
    /// The profile is not defined, or the agent's name cannot name a sandbox.
    pub fn sandbox(&self, agent: &str, profile: &str) -> Result<Sandbox, NoSandbox> {
        let (network, egress) = self.network(profile)?;
        let sandbox = Sandbox {
            name: agent.to_owned(),
            dir: agent_dir(agent),
            image: self.image.clone(),
            cpus: self.cpus,
            memory_mb: self.memory_mb,
            pids: self.pids,
            network,
            egress,
        };
        sandbox.validate()?;
        Ok(sandbox)
    }

    /// The sandbox of the gate checkout `dir`: one per checkout, which sees nothing else. `None`
    /// when `dir` is not a gate checkout.
    ///
    /// # Errors
    /// The gate's profile is not defined, or its limits are not ones a sandbox may have.
    pub fn gate_sandbox(&self, dir: &str) -> Result<Option<Sandbox>, NoSandbox> {
        let Some(name) = gate_sandbox_name(dir) else { return Ok(None) };
        let (network, egress) = self.network(&self.gate.profile)?;
        let sandbox = Sandbox {
            name,
            dir: dir.to_owned(),
            image: self.image.clone(),
            cpus: self.gate.cpus,
            memory_mb: self.gate.memory_mb,
            pids: self.gate.pids,
            network,
            egress,
        };
        sandbox.validate()?;
        Ok(Some(sandbox))
    }

    /// The sandbox of the checkout `dir` in which an agent runs whatever it likes: without a network, also for
    /// what the checkout declares, whatever the gate's profile says, and with the limits of an agent. `None` when `dir` is not one
    /// that is made for trying something out: the merge gate's own checkouts are never closed off, and
    /// nobody plays in them.
    ///
    /// # Errors
    /// The limits are not ones a sandbox may have.
    pub fn sealed_sandbox(&self, dir: &str) -> Result<Option<Sandbox>, NoSandbox> {
        let Some(name) = gate_sandbox_name(dir).filter(|_| dir.starts_with(TRIED_OUT)) else { return Ok(None) };
        let sandbox = Sandbox {
            name,
            dir: dir.to_owned(),
            image: self.image.clone(),
            cpus: self.cpus,
            memory_mb: self.memory_mb,
            pids: self.pids,
            network: Network::Sealed,
            egress: None,
        };
        sandbox.validate()?;
        Ok(Some(sandbox))
    }

    pub(crate) fn network(&self, profile: &str) -> Result<(Network, Option<EgressProfile>), NoSandbox> {
        Ok(match self.profiles.get(profile).ok_or_else(|| NoSandbox::UnknownProfile(profile.to_owned()))? {
            NetProfile::Direct => (Network::Default, None),
            NetProfile::Offline => (Network::Disabled, None),
            NetProfile::Allowlist { hosts, .. } => {
                (Network::Proxy, Some(EgressProfile { name: profile.to_owned(), allow: hosts.clone() }))
            }
            // The proxy's network without a site: the way to the controller goes through it.
            NetProfile::Read { .. } => {
                (Network::Proxy, Some(EgressProfile { name: profile.to_owned(), allow: vec![NOWHERE.to_owned()] }))
            }
        })
    }
}

/// The image that serves a run that asks for `wanted` on a worker that has `has`, if it does:
/// `wanted` itself, or the worker's own build of Andaime's image when that is what is wanted,
/// whatever its version. The controller is updated first and its workers after it, one after
/// another: were only its own version good enough, no agent could work until they all have it.
#[must_use]
pub fn image_on<'i>(has: &'i str, wanted: &str) -> Option<&'i str> {
    let ours = |image: &str| sandbox_image_version(image).is_some();
    (has == wanted || (ours(has) && ours(wanted))).then_some(has)
}

/// Whether a worker whose sandboxes can do `caps` can run `sandbox`: sandboxes ready, the
/// sandbox's image on it ([`image_on`]), and the egress proxy for the `proxy` network.
///
/// # Errors
/// The first reason it cannot.
pub fn fit(caps: &SandboxCaps, sandbox: &Sandbox) -> Result<(), Unfit> {
    sandbox.validate().map_err(Unfit::Invalid)?;
    if !caps.ready {
        return Err(Unfit::NotReady(caps.problem.clone().filter(|p| !p.trim().is_empty())));
    }
    if image_on(&caps.image, &sandbox.image).is_none() {
        return Err(Unfit::Image { has: caps.image.clone(), wants: sandbox.image.clone() });
    }
    if sandbox.network == Network::Proxy && !caps.egress {
        let profile = sandbox.egress.as_ref().map_or_else(String::new, |e| e.name.clone());
        return Err(Unfit::NoEgress(profile));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(hosts: &[&str]) -> NetProfile {
        NetProfile::Allowlist { hosts: hosts.iter().map(|h| (*h).to_owned()).collect(), web_search: false }
    }

    fn plan() -> SandboxPlan {
        let mut profiles = NetProfile::built_in();
        profiles.insert("builders".into(), limited(&["pypi.org", "*.github.com:443"]));
        let gate = GateSandbox::default();
        SandboxPlan { image: DEFAULT_IMAGE.into(), cpus: 2.0, memory_mb: 4096, pids: 512, profiles, gate }
    }

    fn caps(ready: bool, egress: bool) -> SandboxCaps {
        SandboxCaps { ready, image: DEFAULT_IMAGE.into(), egress, ..SandboxCaps::default() }
    }

    #[test]
    fn a_gate_sandbox_needs_a_worker_that_runs_it_and_is_ready() {
        let caps = |ready: bool, gate: bool| Capabilities {
            sandbox: SandboxCaps { ready, gate, ..SandboxCaps::default() },
            ..Capabilities::default()
        };
        assert!(sandboxes(None), "not back yet: the call waits with its sandbox");
        assert!(sandboxes(Some(&caps(true, true))));
        for (ready, gate) in [(false, true), (true, false), (false, false)] {
            assert!(!sandboxes(Some(&caps(ready, gate))), "ready={ready} gate={gate}");
        }
        let old = cannot_sandbox("w-1", &SandboxCaps::default());
        assert!(old.contains("w-1") && old.contains("older than gate sandboxes"), "{old}");
        let down = SandboxCaps {
            gate: true,
            problem: Some("Docker does not answer: daemon down".into()),
            ..SandboxCaps::default()
        };
        assert!(cannot_sandbox("w-2", &down).contains("Docker does not answer"));
        assert_eq!(
            cannot_sandbox("w-3", &caps(true, true).sandbox),
            "the worker w-3 cannot run a checkout in a sandbox now"
        );
    }

    #[test]
    fn an_agent_gets_its_own_folder_and_its_clusters_network() {
        let s = plan().sandbox("builder-03", "builders").unwrap();
        assert_eq!(
            (s.name.as_str(), s.dir.as_str(), s.image.as_str()),
            ("builder-03", "agents/builder-03", DEFAULT_IMAGE)
        );
        assert_eq!((s.cpus, s.memory_mb, s.pids), (2.0, 4096, 512));
        assert_eq!(s.network, Network::Proxy);
        let egress = s.egress.unwrap();
        assert_eq!(
            (egress.name.as_str(), egress.allow.as_slice()),
            ("builders", &["pypi.org".to_owned(), "*.github.com:443".to_owned()][..])
        );

        let direct = plan().sandbox("builder-03", DIRECT).unwrap();
        assert_eq!((direct.network, direct.egress), (Network::Default, None));
        let offline = plan().sandbox("research-01", OFFLINE).unwrap();
        assert_eq!(
            (offline.network, offline.egress, offline.dir.as_str()),
            (Network::Disabled, None, "agents/research-01")
        );
    }

    #[test]
    fn a_gate_checkout_gets_a_sandbox_of_its_own_with_the_gates_limits() {
        let mut plan = plan();
        let s = plan.gate_sandbox("gate-attempts/demo/7.0.01abc").unwrap().unwrap();
        assert_eq!(Some(s.name.clone()), gate_sandbox_name("gate-attempts/demo/7.0.01abc"));
        assert_eq!((s.dir.as_str(), s.network.clone()), ("gate-attempts/demo/7.0.01abc", Network::Default));
        assert_eq!((s.memory_mb, s.pids), (plan.gate.memory_mb, plan.gate.pids));
        assert_eq!(plan.gate_sandbox("agents/builder-01/T-1"), Ok(None), "an agent's folder is not the gate's");
        plan.gate.profile = "builders".into();
        assert_eq!(plan.gate_sandbox("gate-main/demo/1").unwrap().unwrap().network, Network::Proxy);
        plan.gate.profile = "gone".into();
        assert!(matches!(plan.gate_sandbox("gate-main/demo/1"), Err(NoSandbox::UnknownProfile(_))));
    }

    #[test]
    fn a_sealed_checkout_has_no_network_whatever_the_gates_profile_says() {
        let mut plan = plan();
        let dir = "preflight/demo/red-team/0123456789ab-01abc";
        for profile in [DIRECT, OFFLINE, "builders", "gone"] {
            plan.gate.profile = profile.into();
            let s = plan.sealed_sandbox(dir).unwrap().unwrap();
            assert_eq!((s.network, s.egress), (Network::Sealed, None), "{profile}");
            assert_eq!((s.dir.as_str(), Some(s.name)), (dir, gate_sandbox_name(dir)), "{profile}");
            assert_eq!((s.cpus, s.memory_mb, s.pids), (2.0, 4096, 512), "an agent's limits, not the gate's");
        }
        for other in ["gate-attempts/demo/7.0.01abc", "gate-main/demo/1", "agents/builder-01/T-1", "preflight/demo/x"] {
            assert_eq!(plan.sealed_sandbox(other), Ok(None), "{other}");
        }
    }

    #[test]
    fn an_unknown_profile_or_a_bad_name_gives_no_sandbox() {
        assert_eq!(plan().sandbox("builder-01", "open"), Err(NoSandbox::UnknownProfile("open".into())));
        assert!(matches!(plan().sandbox("../x", OFFLINE), Err(NoSandbox::Invalid(e)) if e.field == "name"));
    }

    #[test]
    fn a_worker_runs_its_own_build_of_our_image() {
        let (plain, one, two) = ("andaime-sandbox:0.1.0", "andaime-sandbox:0.1.0-0123456789ab", DEFAULT_IMAGE);
        let next = "andaime-sandbox:9.9.9-0123456789ab";
        assert_eq!(image_on(plain, one), Some(plain));
        assert_eq!(image_on(one, plain), Some(one));
        assert_eq!(image_on(two, two), Some(two));
        // While an update goes round, some workers have the version before or the next.
        assert_eq!((image_on(next, one), image_on(one, next)), (Some(next), Some(one)));
        // An image of the owner's is only itself.
        assert_eq!(image_on("mine:1", "mine:1"), Some("mine:1"));
        assert_eq!(
            (image_on("mine:1", "mine:2"), image_on(one, "mine:0.1.0"), image_on("mine:1", one)),
            (None, None, None)
        );
    }

    #[test]
    fn a_worker_fits_only_when_it_can_run_the_sandbox_as_sent() {
        let allowlisted = plan().sandbox("builder-01", "builders").unwrap();
        let offline = plan().sandbox("builder-01", OFFLINE).unwrap();
        assert_eq!(fit(&caps(true, true), &allowlisted), Ok(()));
        assert_eq!(fit(&caps(true, false), &offline), Ok(()), "no network needs no proxy");
        assert_eq!(fit(&caps(true, false), &allowlisted), Err(Unfit::NoEgress("builders".into())));
        let down = SandboxCaps { problem: Some("docker: not found".into()), ..caps(false, true) };
        let err = fit(&down, &offline).unwrap_err();
        assert_eq!(err.to_string(), "it cannot run sandboxes (docker: not found)");
        assert_eq!(fit(&SandboxCaps::default(), &offline).unwrap_err().to_string(), "it cannot run sandboxes");
        let older = SandboxCaps { image: "andaime-sandbox:0.0.1".into(), ..caps(true, true) };
        assert_eq!(fit(&older, &offline), Ok(()), "a worker that is updated later works on until then");
        let owners = SandboxCaps { image: "mine:1".into(), ..caps(true, true) };
        assert!(matches!(fit(&owners, &offline), Err(Unfit::Image { .. })));
        let own_build = SandboxCaps { image: "andaime-sandbox:0.1.0-0123456789ab".into(), ..caps(true, true) };
        let run = Sandbox { image: "andaime-sandbox:0.1.0".into(), ..offline.clone() };
        assert_eq!(fit(&own_build, &run), Ok(()), "a config that names the version keeps working");
        let bad = Sandbox { dir: "/etc".into(), ..offline };
        assert!(matches!(fit(&caps(true, true), &bad), Err(Unfit::Invalid(_))));
    }
}
