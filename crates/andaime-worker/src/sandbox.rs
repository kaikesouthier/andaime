//! Sandboxes: one long-lived Docker container per agent, which sees only the agent's
//! folder, and one per checkout of the merge gate, which sees only that checkout.
//!
//! - **Shell calls run in the container** through `docker exec`, as the user that owns the
//!   agent's folder, never root. The container's own processes (`docker-init`, and
//!   `sleep infinity` or the egress relay) run as `nobody`, so the agent's processes cannot
//!   signal them.
//! - **The container** is made on first use with `docker run`: every capability dropped,
//!   `no-new-privileges`, limits on processes, memory and CPUs, a read-only root file system with
//!   a tmpfs `/tmp` when the image's [`READ_ONLY_LABEL`] says it allows that, the image's
//!   entrypoint reset, and the agent's folder at [`WORK_DIR`]: nothing else of the worker but
//!   the tools it installed for repositories, read-only ([`crate::tools`]). Commands may run
//!   programs from `/tmp`, as test runners and build scripts do. The
//!   image is never pulled: the worker builds it ([`crate::image`]). The container is reused across calls, and made again when it stopped
//!   or its settings (the image's id included) changed; its [`LABEL_SPEC`] label records them.
//! - **One shell call per agent at a time, and none while the agent's file tools run** (the
//!   lock from [`Sandboxes::hold`]). After every shell call, however it ended, the worker
//!   freezes the container through its cgroup (`docker pause`: nothing in it runs or forks
//!   then, whatever its signals, threads or tracers), lists what the cgroup holds (`docker
//!   top`), and thaws it if none of that is the agent's ([`Sandboxes::settle`]). If something
//!   is, or that cannot be told, the container is removed, which kills all it holds, and must be
//!   gone; if even that fails, the call fails and the agent stays marked, and its lock is given
//!   to no one before a later check succeeds. So no agent process runs while the worker's file
//!   tools work in the agent's folder. They do not count on that alone: they also open paths
//!   there without following links (see `andaime_tools`).
//! - **The checkouts' git directories** (in the worker's data directory: see [`crate::repo`])
//!   of the agent's folder are mounted read-only at [`crate::repo::CONTAINER_GIT_DIRS`], where
//!   the `.git` files the repo tool writes for sandboxed checkouts lead, so the agent's
//!   read-only git (`status`, `diff`, `log`) works and no host path of the worker shows.
//! - **A gate checkout** is treated as an agent of its own, named after its folder
//!   ([`andaime_proto::gate_sandbox_name`]). Its `.git` file names its git directory by the path
//!   the worker uses, so that one directory is mounted read-only at the same path. Which it is
//!   comes from the checkout's path, never from the file, which the code under test can write.
//! - **Networks:** `default` is Docker's bridge, `none` has no network, and `proxy` has none
//!   either but a relay to the worker's egress proxy, which allows what the agent's profile
//!   allows ([`crate::egress`]). The image must have the relay ([`RELAY_LABEL`]).
//! - **Removal:** when the worker starts and stops ([`Sandboxes::reset`]), when it drains, on
//!   `RemoveSandbox`, and past [`MAX_SANDBOXES`] containers, where the least recently used idle
//!   one goes. A gate checkout's goes with the checkout, or after [`GATE_IDLE`] without a call
//!   ([`Sandboxes::sweep_gate_containers`]); an agent's after [`AGENT_IDLE`] without a call, when
//!   nothing holds it ([`Sandboxes::sweep_idle_agents`]), and its folder stays. Removal takes the
//!   container's anonymous volumes too.
//! - **Docker is driven through its CLI**, every command with a timeout and a cap on the
//!   output kept.

mod container;
mod exec_args;
mod folder;
mod prune;
mod removal;
mod run_spec;
mod settle;
mod shell;
mod stop;
#[cfg(test)]
mod testkit;

pub use andaime_proto::DEFAULT_IMAGE;
pub(crate) use container::{ImageInfo, Stopped};
#[cfg(test)]
pub(crate) use exec_args::top_args;
pub use folder::agent_dir;
pub(crate) use folder::mountable;
pub(crate) use run_spec::{SLICE_UNIT, in_slice, user_of};
#[cfg(test)]
pub(crate) use settle::agents_processes;
pub(crate) use shell::{CheckoutTools, SandboxShell};

use crate::docker::{Docker, QUICK};
use crate::egress::{Egress, EgressError, EgressLimits};
use crate::image::ImageBuilder;
use crate::services::Relay;
use crate::tools::Tools;
use andaime_proto::SandboxCaps;
use run_spec::running_as_root;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Where the container mounts the agent's folder. The file tools take it as a name for the
/// folder too, so paths read the same in both.
pub const WORK_DIR: &str = "/work";
/// An image label: `"true"` when the image works with a read-only root file system.
pub const READ_ONLY_LABEL: &str = "andaime.sandbox.read-only-root";
/// An image label: `"socat"` when the image has the relay the `proxy` network needs.
pub const RELAY_LABEL: &str = "andaime.sandbox.egress-relay";
/// The most connections the relay in a container passes on at once.
const RELAY_CHILDREN: u32 = 64;
/// Container labels: the agent, the worker that made it, and the settings it was made with.
pub const LABEL_AGENT: &str = "andaime.agent";
pub const LABEL_WORKER: &str = "andaime.worker";
pub const LABEL_SPEC: &str = "andaime.spec";
/// The most containers one worker keeps.
pub const MAX_SANDBOXES: usize = 128;

/// How long a gate checkout's container stays without a call.
pub const GATE_IDLE: Duration = Duration::from_secs(600);
/// How long an agent's container stays without a call before the worker removes it. Its folder
/// stays, and the next call makes a container again.
pub const AGENT_IDLE: Duration = Duration::from_secs(3600);

/// Who runs the container's own processes: `nobody`, which agent processes cannot signal.
const INIT_USER: &str = "65534:65534";
/// Where the lists of users lie, below the worker's data ([`Sandboxes::users_of`]).
const USERS_DIR: &str = "users";
/// How many seconds the package mirror has to answer a container the first time.
const MIRROR_WITHIN: &str = "10";
/// One that did not is tried again after this long.
const MIRROR_AGAIN: Duration = Duration::from_secs(900);
/// The user the web tools' programs (curl, the browser) run as in the container: not the
/// agent's, so a page that took the browser over cannot touch the agent's files, and not the
/// container's own, so [`Sandboxes::settle`] counts what they leave.
pub const WEB_USER: &str = "65533:65533";
/// [`INIT_USER`]'s uid: a process in the container that runs as anyone else is the agent's.
pub(crate) const INIT_UID: u32 = 65_534;

/// Lock entries kept before unused ones are pruned.
const PRUNE_LOCKS_AT: usize = 256;

/// Why a sandbox could not be used. Messages are for the model and the owner.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error(transparent)]
    Invalid(#[from] andaime_proto::SandboxError),
    #[error("sandboxes need a Linux worker")]
    Unsupported,
    #[error("cannot run {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("docker {what} did not finish within {} s", .timeout.as_secs())]
    Timeout { what: &'static str, timeout: Duration },
    #[error("docker {what} failed: {detail}")]
    Docker { what: &'static str, detail: String },
    #[error("the agent folder {}: {problem}", path.display())]
    Folder { path: PathBuf, problem: String },
    #[error("the image {0} is not on this worker")]
    NoImage(String),
    #[error("a container named {0} exists but another worker made it; it was left alone")]
    Foreign(String),
    #[error("this worker already keeps {0} sandboxes and none is idle; try again later")]
    Full(usize),
    #[error("the image {0} has no egress relay, which the `proxy` network needs")]
    NoRelay(String),
    #[error(transparent)]
    Egress(#[from] EgressError),
    #[error(
        "the processes the agent's last shell call left in its sandbox could not be confirmed stopped ({0}); \
         nothing else of the agent runs until they are"
    )]
    Leftovers(String),
    #[error(
        "the sandbox `{name}` must have the folder `agents/{name}`, or be named after its gate checkout, not `{dir}`"
    )]
    NotItsFolder { name: String, dir: String },
}

/// What the worker's machine has.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Host {
    pub(crate) cpus: u32,
    /// In MiB, 0 when unknown.
    pub(crate) memory_mb: u64,
}

impl Host {
    fn this() -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
        Self { cpus, memory_mb: crate::caps::memory_mb().0 }
    }

    /// The most memory one sandbox gets here, whatever it asks for: half of the machine's, so that
    /// no sandbox alone can leave the worker, or a controller on the same machine, without any.
    fn memory_for_one(self) -> u32 {
        match self.memory_mb / 2 {
            0 => u32::MAX,
            half => u32::try_from(half).unwrap_or(u32::MAX).max(512),
        }
    }
}

/// How a worker runs sandboxes.
#[derive(Clone, Debug)]
pub struct SandboxSettings {
    /// The worker's name: it labels the worker's containers and is part of their names.
    pub worker: String,
    /// The `docker` command.
    pub docker: PathBuf,
    /// The image the capability check looks for.
    pub image: String,
    /// Whether the worker builds the image when it is missing.
    pub build_image: bool,
    /// The egress proxy's limits.
    pub egress: EgressLimits,
    /// Tests only: let names a profile allows lead to private addresses, such as the test's
    /// own servers. Never in production: a name could then lead into the worker's network.
    pub egress_private_names: bool,
}

impl SandboxSettings {
    /// The settings for the worker called `worker`: `docker` from `PATH`, [`DEFAULT_IMAGE`].
    #[must_use]
    pub fn new(worker: &str) -> Self {
        Self {
            worker: worker.to_owned(),
            docker: PathBuf::from("docker"),
            image: DEFAULT_IMAGE.to_owned(),
            build_image: true,
            egress: EgressLimits::default(),
            egress_private_names: false,
        }
    }
}

/// A worker's sandboxes.
#[derive(Debug)]
pub struct Sandboxes {
    settings: SandboxSettings,
    pub(crate) docker: Docker,
    /// Canonical.
    workspace: PathBuf,
    /// Canonical when it exists.
    data_dir: PathBuf,
    host: Host,
    /// Each agent's call lock, while someone holds or waits for it.
    locks: Mutex<HashMap<String, Weak<RwLock<()>>>>,
    /// When each agent's container was last used, for choosing which one to remove when full.
    used: Mutex<HashMap<String, Instant>>,
    /// The agents whose container may hold processes of a shell call: marked before the call
    /// starts, cleared once [`Sandboxes::settle`] confirmed none is left.
    dirty: Mutex<HashMap<String, Running>>,
    /// The gate checkouts this worker ran calls in, by sandbox name: their folders.
    gates: Mutex<HashMap<String, PathBuf>>,
    /// The image with a repository's packages an agent's container was last made from, and the
    /// id of the sandbox image below it.
    packaged: Mutex<HashMap<String, (String, ImageInfo)>>,
    /// By image and uid: the list of users with the one commands run as in it, `None` if the image has it.
    users: Mutex<HashMap<(String, u32), Option<PathBuf>>>,
    /// Why the container of an agent was found stopped after the last shell call in it.
    stopped: Mutex<HashMap<String, Stopped>>,
    /// The proxy of the agents on the `proxy` network.
    egress: Arc<Egress>,
    /// Where sandboxes on the `default` network reach the package mirror.
    relay: OnceLock<Arc<Relay>>,
    /// Whether they do, by its address, and when that was tried.
    mirrors: tokio::sync::Mutex<HashMap<String, (bool, Instant)>>,
    /// The tools repositories declare.
    tools: Arc<Tools>,
    builder: ImageBuilder,
}

/// An agent's call lock, held for a whole call: shared by file tools, exclusive for a shell
/// call or a removal.
#[derive(Debug)]
pub struct Held {
    _shared: Option<OwnedRwLockReadGuard<()>>,
    _exclusive: Option<OwnedRwLockWriteGuard<()>>,
}

/// A running container to exec into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Running {
    pub(crate) container: String,
    /// `uid:gid` for `docker exec --user`.
    pub(crate) user: String,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Sandboxes {
    /// The sandboxes of a worker whose tools run in `workspace` (canonical) and whose own files
    /// are in `data_dir`.
    #[must_use]
    pub fn new(settings: SandboxSettings, workspace: &Path, data_dir: &Path) -> Self {
        let data_dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_owned());
        let egress = Egress::new(&data_dir, settings.egress);
        let egress = if settings.egress_private_names { egress.allowing_private_names() } else { egress };
        let docker = Docker::new(settings.docker.clone());
        let host = Host::this();
        Self {
            tools: Arc::new(Tools::new(docker.clone(), &settings.worker, host.cpus, &data_dir)),
            builder: ImageBuilder::new(docker.clone(), &settings.image, &settings.worker, &data_dir),
            docker,
            settings,
            workspace: workspace.to_owned(),
            data_dir,
            host,
            gates: Mutex::new(HashMap::new()),
            packaged: Mutex::new(HashMap::new()),
            users: Mutex::new(HashMap::new()),
            stopped: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            used: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashMap::new()),
            egress: Arc::new(egress),
            relay: OnceLock::new(),
            mirrors: tokio::sync::Mutex::default(),
        }
    }

    /// Has the sandboxes made from now on fetch their packages through `relay`'s mirror.
    pub(crate) fn mirror_with(&self, relay: Arc<Relay>) {
        // The first stays: a worker has one.
        let _ = self.relay.set(relay);
    }

    /// The egress proxy of the agents on the `proxy` network.
    #[must_use]
    pub fn egress(&self) -> &Arc<Egress> {
        &self.egress
    }

    /// The tools repositories declare.
    pub(crate) fn tools(&self) -> &Arc<Tools> {
        &self.tools
    }

    #[must_use]
    pub fn settings(&self) -> &SandboxSettings {
        &self.settings
    }

    /// The container name of the agent `name` on this worker.
    #[must_use]
    pub fn container_name(&self, name: &str) -> String {
        format!("andaime-{}-{name}", self.settings.worker)
    }

    /// Whether sandboxes work here: Docker answers, the image is present, and the worker does
    /// not run as root. The `proxy` network works too when the image has the relay. A machine
    /// with Docker is to run the gate's checks in sandboxes too, also while they do not work.
    pub async fn probe(&self) -> SandboxCaps {
        let mut caps = SandboxCaps { image: self.settings.image.clone(), ..SandboxCaps::default() };
        if !cfg!(target_os = "linux") {
            caps.problem = Some(SandboxError::Unsupported.to_string());
            return caps;
        }
        let version = ["version", "--format", "{{.Server.Version}}"].map(str::to_owned);
        let answer = self.docker.run("version", &version, QUICK).await;
        caps.gate = !matches!(&answer, Err(SandboxError::Spawn { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound);
        caps.sealed = caps.gate;
        if running_as_root() {
            caps.problem = Some(
                "the worker runs as root; sandboxed commands run as the owner of the agent's folder, which must \
                 not be root"
                    .to_owned(),
            );
            return caps;
        }
        match answer {
            Ok(ran) if ran.ok() => caps.docker = ran.stdout.trim().to_owned(),
            Ok(ran) => {
                caps.problem = Some(format!("Docker does not answer: {}", ran.detail()));
                return caps;
            }
            Err(e) => {
                caps.problem = Some(format!("Docker does not answer: {e}"));
                return caps;
            }
        }
        match self.image(&self.settings.image).await {
            Ok(image) => {
                caps.ready = true;
                caps.egress = image.relay && cfg!(unix);
            }
            Err(SandboxError::NoImage(_)) if self.settings.build_image => {
                caps.preparing = true;
                caps.problem = Some(self.builder.status());
            }
            Err(e) => caps.problem = Some(e.to_string()),
        }
        caps
    }

    /// Marks the agent's container as used just now, when its call ends or its cleanup settles:
    /// the idle time counts from the end of a call, not its start.
    pub(crate) fn mark_used(&self, name: &str) {
        if let Some(at) = lock(&self.used).get_mut(name) {
            *at = Instant::now();
        }
    }

    /// The lock of the agent `name`.
    fn lock_of(&self, name: &str) -> Arc<RwLock<()>> {
        let mut locks = lock(&self.locks);
        if locks.len() >= PRUNE_LOCKS_AT {
            locks.retain(|_, l| l.strong_count() > 0);
        }
        if let Some(l) = locks.get(name).and_then(Weak::upgrade) {
            return l;
        }
        let l = Arc::new(RwLock::new(()));
        locks.insert(name.to_owned(), Arc::downgrade(&l));
        l
    }

    #[cfg(test)]
    pub(crate) fn set_used_at(&self, name: &str, at: Instant) {
        lock(&self.used).insert(name.to_owned(), at);
    }

    #[cfg(test)]
    pub(crate) fn used_at(&self, name: &str) -> Option<Instant> {
        lock(&self.used).get(name).copied()
    }

    /// Waits for the agent's call lock: `exclusive` for a shell call, shared for a file tool.
    /// `Ok(None)` if `cancel` fires first. If a shell call of the agent's left its container
    /// unconfirmed (it was dropped part way, or its cleanup failed), the cleanup runs first, with
    /// the lock held alone.
    ///
    /// # Errors
    /// That cleanup failed: nothing of the agent's may run.
    pub async fn hold(
        &self,
        name: &str,
        exclusive: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<Held>, SandboxError> {
        let l = self.lock_of(name);
        let wait = async {
            if !exclusive {
                let shared = Arc::clone(&l).read_owned().await;
                // Only a shell call marks the agent, and it holds the lock alone: no one can
                // mark it while this is held.
                if !self.is_dirty(name) {
                    return Ok(Held { _shared: Some(shared), _exclusive: None });
                }
            }
            let alone = l.write_owned().await;
            self.settle_dirty(name).await?;
            Ok(if exclusive {
                Held { _shared: None, _exclusive: Some(alone) }
            } else {
                Held { _shared: Some(alone.downgrade()), _exclusive: None }
            })
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(None),
            held = wait => held.map(Some),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "sandbox_cleanup_tests.rs"]
mod cleanup_tests;
