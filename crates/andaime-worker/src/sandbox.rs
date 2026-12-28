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
//!   ([`Sandboxes::sweep_gate_containers`]). Removal takes the container's anonymous volumes too.
//! - **Docker is driven through its CLI**, every command with a timeout and a cap on the
//!   output kept.

use crate::docker::{Docker, MAX_OUTPUT, QUICK, parse_first};
use crate::egress::{CONTAINER_DIR, Egress, EgressError, EgressLimits, RELAY_HOST, RELAY_PORT, SOCKET};
use crate::image::ImageBuilder;
use crate::packages::{NPM_FILE, NPM_SETTINGS, PIP_FILE, PIP_SETTINGS};
use crate::repo::CONTAINER_GIT_DIRS;
use crate::services::Relay;
use crate::tools::{Environment, STORE_DIR, Tools};
use andaime_proto::{Network, Sandbox, SandboxCaps, gate_sandbox_name};
use andaime_tools::{Prepared, RemoteStop, ShellHost};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub use andaime_proto::DEFAULT_IMAGE;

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
/// The weight of a gate checkout's container on the processors, about four times an agent's (which has
/// Docker's default). A check that shares them evenly with ten agents at work takes three times as
/// long, runs out of its time and sends good work back. Nothing is held back while cores are free.
const GATE_SHARES: &str = "10240";

/// Whether `dir` is one of the merge gate's own checkouts, where work that is done waits for its
/// checks. What agents try out before that (`preflight/`) has a checkout like it, but no hurry.
fn goes_first(dir: &str) -> bool {
    dir.starts_with("gate-") && gate_sandbox_name(dir).is_some()
}

/// How long a gate checkout's container stays without a call.
pub const GATE_IDLE: Duration = Duration::from_secs(600);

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
/// What `docker top` asks `ps` for, per process: its effective uid, its thread count and its
/// state. Every process (`-e`): Docker keeps those its container's cgroup holds.
const TOP_COLUMNS: &str = "pid,uid,nlwp,stat";
/// The same for what ran when a command's time was over: for how long, how much of that it computed, and what it is.
const RAN_COLUMNS: &str = "pid,uid,etimes,times,args";
/// So long the look at them may take, while the command goes on.
const LOOK: Duration = Duration::from_secs(5);
/// So much of each of them is named, and about so many bytes in all: a shell call keeps room for them.
const RAN_CHARS: usize = 60;
const RAN_BYTES: usize = 800;
/// For `docker run`.
const CREATE: Duration = Duration::from_secs(120);
/// How much later than a container's end Docker may say that its memory had run out.
const OOM_NEWS: Duration = Duration::from_secs(1);
/// The systemd slice for all sandboxes of a machine, where its installation made one
/// (`deploy/andaime.slice`): together they never take what the worker itself needs.
const SLICE: &str = "andaime.slice";
pub(crate) const SLICE_UNIT: &str = "/etc/systemd/system/andaime.slice";
/// Lock entries kept before unused ones are pruned.
const PRUNE_LOCKS_AT: usize = 256;
/// Runs a shell call in the container as `sh -c WRAPPER andaime-shell <command>`: the command
/// runs in bash (sh without it). When it has exited, whatever it left running is given a
/// second, then killed. `kill -1` reaches every process of the agent's user in the container
/// and nothing else: not the container's own processes (another user), and nothing outside the
/// container (another process namespace).
///
/// This runs as the agent's user, so the agent can stop it (`kill -9 $PPID`): it is a courtesy
/// that lets a command's background jobs finish their second. What the worker counts on is
/// [`Sandboxes::settle`], which runs after it.
///
/// `left` looks for those processes in `/proc` (a process's folder belongs to its user), not
/// with `kill -0 -1`: that succeeds whenever the namespace holds any other process, even one it
/// may not signal, such as the container's own.
///
/// `greedy` names those that took much, so that whoever wrote the command learns what he left behind: a
/// server that outlived its test takes a processor and gigabytes from every test after it, and nothing says
/// so. A program whose name holds a line break is passed over.
///
/// `count` reads how often the container met one of its limits. A program that cannot start
/// another thread, or that the system stops for want of memory, ends without a word (Node aborts,
/// a build says nothing at all), and its failure looks like chance: the output says what it was.
/// Shell built-ins alone, since a sandbox full of processes starts no other. `oom` counts how often the
/// container's own limit was met: a process that was stopped without that paid for its neighbours
/// ([`SLICE`]).
const WRAPPER: &str = r#"s=/bin/sh
[ -x /bin/bash ] && s=/bin/bash
g=/sys/fs/cgroup
count() {
  r=0
  [ -r "$g/$1" ] && while read -r k v; do [ "$k" = "$2" ] && r=$v; done < "$g/$1"
}
count pids.events max; p=$r
count memory.events oom_kill; m=$r
count memory.events oom; o=$r
"$s" -c "$1"
c=$?
count pids.events max
if [ "$r" -gt "$p" ]; then
  read -r l < "$g/pids.max"
  echo "[the sandbox's limit of $l processes and threads was reached: a program that could not start one more may have ended without a word. Run less at once.]" >&2
fi
count memory.events oom_kill; k=$((r - m))
if [ "$k" -gt 0 ]; then
  count memory.events oom
  if [ "$r" -gt "$o" ]; then
    read -r l < "$g/memory.max"
    echo "[the sandbox's memory of $((l / 1048576)) MB ran out and $k of its processes were killed. Run less at once, or use less memory.]" >&2
  else
    echo "[the worker's memory ran out, with all that runs there, and $k of this sandbox's processes were killed. Nothing is wrong with the command: run it again.]" >&2
  fi
fi
left() {
  for d in /proc/[0-9]*; do
    [ "${d#/proc/}" != "$$" ] && [ -O "$d" ] && return 0
  done
  return 1
}
greedy() {
  w=; i=0
  for d in /proc/[0-9]*; do
    [ "${d#/proc/}" != "$$" ] && [ -O "$d" ] && { read -r l < "$d/stat"; } 2>/dev/null || continue
    n=${l#*\(}; n=${n%\) *}
    set -f; set -- ${l##*\) }; set +f
    [ $# -ge 22 ] || continue
    case "${12}${13}${22}" in *[!0-9]*) continue ;; esac
    t=$(((${12} + ${13}) / 100)); b=$((${22} / 256))
    [ "$t" -ge 10 ] || [ "$b" -ge 200 ] || continue
    i=$((i + 1))
    [ "$i" -gt 5 ] || w="$w, $n ($t s of processor time, $b MB)"
  done
  [ -z "$w" ] || w="; the greediest of them: ${w#, }"
}
if left; then
  sleep 1
  if left; then
    greedy
    kill -s KILL -- -1 2>/dev/null
    echo "[processes the command left running in the background were killed$w]" >&2
  fi
fi
exit "$c""#;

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

/// How a container was found after a shell call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// Nothing of the agent's was left.
    Clean,
    /// Something was, and is killed: the container is gone.
    Killed,
    /// It had stopped by then.
    Stopped(Stopped),
}

/// Why a container stopped under a shell call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// Its processes used up its memory, and the kernel killed the container's own. A command can
    /// do that by itself, so it is the command's failure.
    OutOfMemory,
    /// Someone or something on the machine stopped it: an agent's processes may not signal the
    /// container's own.
    Outside,
}

/// Which image a call's container is made from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CallImage {
    /// The one the call's checkout asks for: the sandbox image, or this one with its packages.
    Declared(Option<String>),
    /// Whichever the container has: the call runs nothing of a checkout.
    Current,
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

    /// Builds the image if `caps` ([`Sandboxes::probe`]) says that it is what is missing, unless
    /// a build failed so lately that it is not time for another. `started` is told right before
    /// a build. Returns whether there was one.
    pub(crate) async fn build_missing_image(&self, caps: &SandboxCaps, started: impl AsyncFnOnce()) -> bool {
        if !caps.preparing || self.builder.again_at().is_some_and(|again| again > Instant::now()) {
            return false;
        }
        self.builder.begin();
        started().await;
        self.builder.build().await;
        true
    }

    /// The folder of `sandbox`'s agent: `agents/<name>` in the workspace, created if missing.
    /// The controller names it too (`sandbox.dir`); anything but exactly that is refused, so an
    /// agent never reaches another's folder, nor the one that holds them all. Or the gate
    /// checkout the sandbox is named after, which must be there.
    ///
    /// # Errors
    /// `sandbox.dir` is not the sandbox's own folder, or the folder is not usable.
    pub fn folder_of(&self, sandbox: &Sandbox) -> Result<PathBuf, SandboxError> {
        if sandbox.dir == agent_dir(&sandbox.name) {
            return self.agent_root(&sandbox.dir);
        }
        if gate_sandbox_name(&sandbox.dir).as_ref() != Some(&sandbox.name) {
            return Err(SandboxError::NotItsFolder { name: sandbox.name.clone(), dir: sandbox.dir.clone() });
        }
        let root = self.own_folder(&sandbox.dir, false)?;
        lock(&self.gates).insert(sandbox.name.clone(), root.clone());
        Ok(root)
    }

    /// The agent folder `dir` (relative to the workspace), created if missing.
    ///
    /// # Errors
    /// `dir` is not a plain relative folder, or the folder is not usable.
    pub fn agent_root(&self, dir: &str) -> Result<PathBuf, SandboxError> {
        self.own_folder(dir, true)
    }

    /// The folder `dir` of a sandbox (relative to the workspace). It must be a real
    /// folder: no component may be a link, since the container mounts it and the file tools are
    /// confined to it. It must not hold the worker's own files, nor lie among them.
    ///
    /// # Errors
    /// `dir` is not a plain relative folder, or the folder is not usable.
    fn own_folder(&self, dir: &str, create: bool) -> Result<PathBuf, SandboxError> {
        let probe = Sandbox { dir: dir.to_owned(), ..placeholder() };
        probe.validate()?;
        let expected = dir.split('/').fold(self.workspace.clone(), |path, part| path.join(part));
        let folder = |problem: String| SandboxError::Folder { path: expected.clone(), problem };
        if create {
            std::fs::create_dir_all(&expected).map_err(|e| folder(format!("cannot be created: {e}")))?;
        }
        let real = std::fs::canonicalize(&expected).map_err(|e| folder(format!("cannot be resolved: {e}")))?;
        if real != expected {
            return Err(folder(format!("is a link (to {}); it must be a real folder", real.display())));
        }
        if self.data_dir.starts_with(&real) || real.starts_with(&self.data_dir) {
            return Err(folder("overlaps the worker's data directory".to_owned()));
        }
        Ok(real)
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

    fn is_dirty(&self, name: &str) -> bool {
        lock(&self.dirty).contains_key(name)
    }

    /// Marks the agent's container as holding a shell call's processes. The caller holds the
    /// agent's lock alone.
    fn mark_dirty(&self, name: &str, running: &Running) {
        lock(&self.dirty).insert(name.to_owned(), running.clone());
    }

    /// If the agent is marked, kills what its shell call left and clears the mark. The caller
    /// holds the agent's lock alone.
    ///
    /// # Errors
    /// What is left could not be confirmed gone; the agent stays marked.
    pub(crate) async fn settle_dirty(&self, name: &str) -> Result<(), SandboxError> {
        let marked = lock(&self.dirty).get(name).cloned();
        match marked {
            Some(running) => self.settle(name, &running).await.map(drop),
            None => Ok(()),
        }
    }

    /// Checks that no process of the agent's is left in `running`'s container
    /// ([`Sandboxes::agents_left`]). If one is, or that cannot be told, the container is
    /// removed, which kills everything in it, and checked gone. (Docker thaws a frozen container
    /// as it kills it, so what was left may run a moment longer, but never past the removal, and
    /// the caller holds the agent's lock throughout.) Clears the agent's mark on success.
    /// Returns how the container was found.
    ///
    /// # Errors
    /// Neither could be confirmed.
    pub(crate) async fn settle(&self, name: &str, running: &Running) -> Result<Settled, SandboxError> {
        let problem = match self.agents_left(&running.container).await {
            Ok(None) => {
                lock(&self.dirty).remove(name);
                return Ok(Settled::Clean);
            }
            Ok(Some(left)) => format!("the agent's processes were left running: {left}"),
            Err(e) => e.to_string(),
        };
        // A container that is not running holds no process.
        if let Ok(found @ (None | Some(Found { running: false, .. }))) = self.container(&running.container).await {
            lock(&self.dirty).remove(name);
            return Ok(Settled::Stopped(self.why_stopped(&running.container, found).await));
        }
        tracing::warn!(container = %running.container, problem = %problem, "removing a sandbox to kill what a shell call left");
        match self.docker.remove(&running.container).await {
            Ok(()) => match self.container(&running.container).await {
                Ok(None) => {
                    lock(&self.dirty).remove(name);
                    lock(&self.used).remove(name);
                    Ok(Settled::Killed)
                }
                Ok(Some(_)) => Err(SandboxError::Leftovers(format!("{problem}; the container is still there"))),
                Err(e) => Err(SandboxError::Leftovers(format!("{problem}; {e}"))),
            },
            Err(e) => Err(SandboxError::Leftovers(format!("{problem}; {e}"))),
        }
    }

    /// The agent's processes in the container, `None` if it holds none. The container is frozen
    /// through its cgroup first (`docker pause`: no process in it runs or forks until it is
    /// thawed, and no signal or tracer changes that), so the list is complete: what its cgroup
    /// holds (`docker top`, from `cgroup.procs`, which keeps a process whose main thread exited
    /// while others run). It is thawed only if none is the agent's; otherwise it stays frozen
    /// for the caller to remove.
    ///
    /// # Errors
    /// Docker could not freeze, list or thaw the container, or its list was not as asked or was
    /// cut off.
    async fn agents_left(&self, container: &str) -> Result<Option<String>, SandboxError> {
        self.docker.run_ok("pause", &["pause".to_owned(), container.to_owned()]).await?;
        let listed = self.docker.run_ok("top", &top_args(container)).await?;
        if listed.stdout.len() >= MAX_OUTPUT {
            // Its end was cut off, and with it maybe a process of the agent's.
            return Err(SandboxError::Docker { what: "top", detail: "the list is too long to read whole".to_owned() });
        }
        if let Some(left) = agents_processes(&listed.stdout)? {
            return Ok(Some(left));
        }
        self.docker.run_ok("unpause", &["unpause".to_owned(), container.to_owned()]).await?;
        Ok(None)
    }

    /// The agent's container, running with `sandbox`'s settings and `root` at [`WORK_DIR`]:
    /// reused, or made (again). The caller holds the agent's lock exclusively.
    pub(crate) async fn ensure(
        &self,
        sandbox: &Sandbox,
        root: &Path,
        choice: &CallImage,
    ) -> Result<Running, SandboxError> {
        sandbox.validate()?;
        let (uid, gid) = owner(root)?;
        let container = self.container_name(&sandbox.name);
        let (image, existing) = tokio::join!(self.image(&sandbox.image), self.container(&container));
        let image = self.chosen_image(&sandbox.name, image?, choice).await?;
        let egress = if let (Network::Proxy, Some(profile)) = (&sandbox.network, &sandbox.egress) {
            if !image.relay {
                return Err(SandboxError::NoRelay(sandbox.image.clone()));
            }
            // Served before the container starts, and switched to a new profile at once.
            Some(self.egress.serve(&sandbox.name, profile)?)
        } else {
            self.egress.stop(&sandbox.name);
            None
        };
        let packages = if sandbox.network == Network::Default { self.packages(&image).await } else { None };
        let tools = self.tools.store_dir().map_err(|e| SandboxError::Folder {
            path: self.data_dir.clone(),
            problem: format!("cannot hold the declared tools: {e}"),
        })?;
        let spec = RunSpec {
            folder_id: folder_id(root),
            git_dirs: self.git_dirs_of(sandbox, root)?,
            tools: Some(tools),
            users: self.users_of(&image, (uid, gid)).await,
            egress,
            packages,
            gate: goes_first(&sandbox.dir),
            ..RunSpec::new(sandbox, &container, &self.settings.worker, &image, root.to_path_buf(), self.host)
        };
        let fingerprint = spec.fingerprint();
        match existing? {
            Some(found) if found.worker != self.settings.worker => return Err(SandboxError::Foreign(container)),
            Some(found) if found.running && found.spec == fingerprint => {}
            Some(found) => {
                tracing::info!(%container, running = found.running, "the sandbox changed or stopped; making it again");
                self.docker.remove(&container).await?;
                self.create(&spec).await?;
            }
            None => self.create(&spec).await?,
        }
        lock(&self.used).insert(sandbox.name.clone(), Instant::now());
        Ok(Running { container, user: format!("{uid}:{gid}") })
    }

    /// The settings that send a sandbox on the `default` network to the package mirror, once a container
    /// of `image` got an answer there: with a firewall between them, npm and pip would get nothing at all.
    async fn packages(&self, image: &ImageInfo) -> Option<PathBuf> {
        let (base, settings) = self.relay.get()?.packages_on_bridge(&self.docker).await?;
        // Whoever comes meanwhile waits for the answer.
        let mut mirrors = self.mirrors.lock().await;
        let known = mirrors.get(&base).filter(|(reached, at)| *reached || at.elapsed() < MIRROR_AGAIN);
        let reached = if let Some((reached, _)) = known {
            *reached
        } else {
            let args =
                ["run", "--rm", "--pull", "never", "--network", "bridge", "--user", INIT_USER, "--cap-drop", "ALL"]
                    .into_iter()
                    .chain(["--log-driver", "none", "--entrypoint", "curl", &image.id])
                    .chain(["-sS", "--output", "/dev/null", "--max-time", MIRROR_WITHIN, &base])
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
            let problem = match self.docker.run("run", &args, CREATE).await {
                Ok(ran) if ran.ok() => None,
                Ok(ran) => Some(ran.detail()),
                Err(error) => Some(error.to_string()),
            };
            match &problem {
                None => tracing::info!(%base, "npm and pip in the sandboxes ask this worker's package mirror"),
                Some(problem) => tracing::warn!(
                    %base, %problem,
                    "a sandbox does not reach this worker's package mirror, so npm and pip ask the registries; a \
                     firewall must let containers in on docker0"
                ),
            }
            mirrors.insert(base, (problem.is_none(), Instant::now()));
            problem.is_none()
        };
        reached.then_some(settings)
    }

    /// The image a call of the agent `name` runs in, on top of the sandbox image `base`.
    async fn chosen_image(&self, name: &str, base: ImageInfo, choice: &CallImage) -> Result<ImageInfo, SandboxError> {
        match choice {
            CallImage::Declared(None) => {
                lock(&self.packaged).remove(name);
                Ok(base)
            }
            CallImage::Declared(Some(image)) => {
                let image = self.image(image).await?;
                lock(&self.packaged).insert(name.to_owned(), (base.id, image.clone()));
                Ok(image)
            }
            CallImage::Current => {
                let packaged = lock(&self.packaged).get(name).cloned();
                Ok(packaged.filter(|(below, _)| *below == base.id).map_or(base, |(_, image)| image))
            }
        }
    }

    /// The git directories the sandbox gets to see, read-only, and where. For an agent, those of
    /// all checkouts in its folder (the folder is made if missing); for a gate checkout, its own,
    /// if it has one, where the worker has it: its `.git` file names that path.
    fn git_dirs_of(&self, sandbox: &Sandbox, root: &Path) -> Result<Option<(PathBuf, String)>, SandboxError> {
        if self.is_gate(&sandbox.name) {
            let git = crate::repo::git_dir_of(&self.data_dir, &self.workspace, root);
            if !git.is_dir() {
                return Ok(None);
            }
            let shown = mountable(&git)?.to_owned();
            return Ok(Some((git, shown)));
        }
        let path = crate::repo::agent_git_dirs(&self.data_dir, &sandbox.name);
        std::fs::create_dir_all(&path).map_err(|e| SandboxError::Folder {
            path: path.clone(),
            problem: format!("(for the agent's git directories) cannot be created: {e}"),
        })?;
        Ok(Some((path, CONTAINER_GIT_DIRS.to_owned())))
    }

    /// Why `container`, `found` stopped, did.
    async fn why_stopped(&self, container: &str, found: Option<Found>) -> Stopped {
        let out_of_memory = |found: &Option<Found>| found.as_ref().is_some_and(|f| f.out_of_memory);
        if out_of_memory(&found) {
            return Stopped::OutOfMemory;
        }
        // Docker may hear that the memory ran out a moment after it hears of the end.
        tokio::time::sleep(OOM_NEWS).await;
        match self.container(container).await {
            Ok(found) if out_of_memory(&found) => Stopped::OutOfMemory,
            _ => Stopped::Outside,
        }
    }

    /// Why the container of the agent `name` stopped under its last shell call, if it did. Asked
    /// once per call, by the call, which holds the agent's lock.
    pub(crate) fn take_stopped(&self, name: &str) -> Option<Stopped> {
        lock(&self.stopped).remove(name)
    }

    /// Whether the sandbox `name` is a gate checkout's.
    pub(crate) fn is_gate(&self, name: &str) -> bool {
        lock(&self.gates).contains_key(name)
    }

    /// Removes the containers of gate checkouts that are gone, and those without a call for
    /// `idle`. One with a call running stays. Returns how many went.
    pub async fn sweep_gate_containers(&self, idle: Duration) -> usize {
        let gates: Vec<(String, PathBuf)> = lock(&self.gates).iter().map(|(n, d)| (n.clone(), d.clone())).collect();
        let mut removed = 0;
        for (name, dir) in gates {
            let quiet = lock(&self.used).get(&name).is_none_or(|used| used.elapsed() >= idle);
            if dir.is_dir() && !quiet {
                continue;
            }
            let Ok(held) = self.lock_of(&name).try_write_owned() else { continue };
            match self.docker.remove(&self.container_name(&name)).await {
                Ok(()) => {
                    self.forget(&name);
                    lock(&self.gates).remove(&name);
                    removed += 1;
                }
                Err(e) => tracing::warn!(sandbox = %name, error = %e, "could not remove a gate checkout's sandbox"),
            }
            drop(held);
        }
        removed
    }

    /// The container of `name` is gone, and with it every process in it.
    fn forget(&self, name: &str) {
        lock(&self.used).remove(name);
        lock(&self.dirty).remove(name);
        lock(&self.packaged).remove(name);
        self.egress.stop(name);
    }

    /// The users of `image` with the one its commands run as, `uid`, as a file to mount over its own list.
    /// That user is the owner of the agents' folders on this machine, whom no image knows, and programs that
    /// ask who runs them give up: `ssh`, `whoami`, the first start of `PostgreSQL`. `None` if the image has it,
    /// or its list could not be had: everything else works without.
    async fn users_of(&self, image: &ImageInfo, (uid, gid): (u32, u32)) -> Option<PathBuf> {
        let key = (image.id.clone(), uid);
        if let Some(known) = lock(&self.users).get(&key) {
            return known.clone();
        }
        let args = ["run", "--rm", "--pull", "never", "--network", "none", "--user", INIT_USER, "--cap-drop", "ALL"]
            .into_iter()
            .chain(["--log-driver", "none", "--entrypoint", "cat", &image.id, "/etc/passwd"])
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let listed = match self.docker.run("run", &args, CREATE).await {
            Ok(ran) if ran.ok() => ran.stdout,
            Ok(ran) => {
                tracing::warn!(image = %image.id, detail = %ran.detail(), "could not read an image's users");
                return None;
            }
            Err(error) => {
                tracing::warn!(image = %image.id, %error, "could not read an image's users");
                return None;
            }
        };
        let file = match with_user(&listed, uid, gid) {
            None => None,
            Some(users) => match self.keep_users(&image.id, uid, &users) {
                Ok(path) => Some(path),
                Err(error) => {
                    tracing::warn!(%error, "could not write the users of an image");
                    return None;
                }
            },
        };
        lock(&self.users).insert(key, file.clone());
        file
    }

    /// Writes `users` where a container can have it. Whoever has the last one mounted keeps that.
    fn keep_users(&self, image: &str, uid: u32, users: &str) -> std::io::Result<PathBuf> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let folder = self.data_dir.join(USERS_DIR);
        std::fs::create_dir_all(&folder)?;
        let plain: String = image.chars().filter(char::is_ascii_alphanumeric).collect();
        let path = folder.join(format!("{plain}-{uid}"));
        // Two calls may write it at once, each its own, and the same.
        let new = folder.join(format!("{plain}-{uid}.{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&new, users)?;
        #[cfg(unix)]
        std::fs::set_permissions(&new, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
        std::fs::rename(&new, &path)?;
        Ok(path)
    }

    /// Makes a container, first removing an idle one if this worker keeps too many.
    async fn create(&self, spec: &RunSpec) -> Result<(), SandboxError> {
        let ours = self.list().await?;
        if ours.len() >= MAX_SANDBOXES {
            self.evict_one(&ours, &spec.agent).await?;
        }
        let args = in_slice(spec.args()?, Path::new(SLICE_UNIT));
        let mut ran = self.docker.run("run", &args, CREATE).await?;
        // Docker finished a start that took too long to be waited for, or is still taking the last one away.
        if !ran.ok() && ran.stderr.contains("is already in use by container") {
            if self.container(&spec.container).await?.is_some_and(|c| c.worker != self.settings.worker) {
                return Err(SandboxError::Foreign(spec.container.clone()));
            }
            tracing::info!(container = %spec.container, "a container nobody waits for has the name; removing it");
            self.docker.remove(&spec.container).await?;
            ran = self.docker.run("run", &args, CREATE).await?;
        }
        if !ran.ok() {
            return Err(SandboxError::Docker { what: "run", detail: ran.detail() });
        }
        tracing::info!(container = %spec.container, "sandbox started");
        Ok(())
    }

    /// Removes the least recently used container whose agent has no call running.
    async fn evict_one(&self, ours: &[String], except: &str) -> Result<(), SandboxError> {
        let mut candidates: Vec<(Option<Instant>, &String)> = {
            let used = lock(&self.used);
            ours.iter().filter(|a| *a != except).map(|a| (used.get(a).copied(), a)).collect()
        };
        // Never used since this worker started first, then the oldest use.
        candidates.sort();
        for (_, agent) in candidates {
            let Ok(held) = self.lock_of(agent).try_write_owned() else { continue };
            tracing::info!(agent = %agent, "too many sandboxes: removing the least recently used");
            self.docker.remove(&self.container_name(agent)).await?;
            self.forget(agent);
            drop(held);
            return Ok(());
        }
        Err(SandboxError::Full(ours.len()))
    }

    /// Removes the agent's container, and stops its egress proxy, once its running call, if
    /// any, has finished. The agent's folder stays.
    ///
    /// # Errors
    /// The name is not valid, or Docker failed.
    pub async fn remove(&self, name: &str) -> Result<(), SandboxError> {
        Sandbox { name: name.to_owned(), ..placeholder() }.validate()?;
        let held = self.lock_of(name).write_owned().await;
        self.docker.remove(&self.container_name(name)).await?;
        self.forget(name);
        drop(held);
        Ok(())
    }

    /// For when the worker starts and stops: removes every container this worker made (with
    /// whatever ran in them: a worker that stopped part way may have left processes) and, at
    /// start, the egress folders a previous run left. Returns how many containers it removed.
    ///
    /// # Errors
    /// Docker could not list the containers.
    pub async fn reset(&self, starting: bool) -> Result<usize, SandboxError> {
        let removed = self.remove_all().await;
        if starting {
            self.egress.remove_stale_dirs();
            let _ = std::fs::remove_dir_all(self.data_dir.join(USERS_DIR));
            self.tools.reset().await;
        }
        removed
    }

    /// Removes every container this worker made, one agent at a time. Returns how many it
    /// removed; one that cannot be removed is logged and skipped.
    ///
    /// # Errors
    /// Docker could not list them.
    pub async fn remove_all(&self) -> Result<usize, SandboxError> {
        let mut removed = 0;
        for agent in self.list().await? {
            match self.remove(&agent).await {
                Ok(()) => removed += 1,
                Err(e) => tracing::warn!(%agent, error = %e, "could not remove a sandbox"),
            }
        }
        Ok(removed)
    }

    /// The agents whose containers this worker made, from Docker.
    async fn list(&self) -> Result<Vec<String>, SandboxError> {
        let args = [
            "ps".to_owned(),
            "--all".to_owned(),
            "--filter".to_owned(),
            format!("label={LABEL_WORKER}={}", self.settings.worker),
            "--format".to_owned(),
            format!("{{{{.Label \"{LABEL_AGENT}\"}}}}"),
        ];
        self.docker.list("ps", &args).await
    }

    /// The image's id and whether it allows a read-only root.
    pub(crate) async fn image(&self, image: &str) -> Result<ImageInfo, SandboxError> {
        let args = ["image".to_owned(), "inspect".to_owned(), image.to_owned()];
        let ran = self.docker.run("image inspect", &args, QUICK).await?;
        let found = parse_first(&ran.stdout);
        match found {
            Some(v) if ran.ok() => {
                let id = v.get("Id").and_then(Value::as_str).unwrap_or_default().to_owned();
                if id.is_empty() {
                    return Err(SandboxError::Docker { what: "image inspect", detail: "no image id".to_owned() });
                }
                let label = |name: &str| v.pointer(&format!("/Config/Labels/{}", name.replace('/', "~1"))).cloned();
                let read_only = label(READ_ONLY_LABEL) == Some(Value::from("true"));
                let relay = label(RELAY_LABEL) == Some(Value::from("socat"));
                Ok(ImageInfo { id, read_only, relay })
            }
            _ if ran.stderr.contains("No such image") => Err(SandboxError::NoImage(image.to_owned())),
            _ => Err(SandboxError::Docker { what: "image inspect", detail: ran.detail() }),
        }
    }

    /// The container's state and labels, `None` if there is none.
    async fn container(&self, container: &str) -> Result<Option<Found>, SandboxError> {
        let args = ["container".to_owned(), "inspect".to_owned(), container.to_owned()];
        let ran = self.docker.run("inspect", &args, QUICK).await?;
        match parse_first(&ran.stdout) {
            Some(v) if ran.ok() => {
                let label = |name: &str| {
                    v.get("Config")
                        .and_then(|c| c.get("Labels"))
                        .and_then(|l| l.get(name))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                };
                Ok(Some(Found {
                    running: v.pointer("/State/Running").and_then(Value::as_bool).unwrap_or(false),
                    out_of_memory: v.pointer("/State/OOMKilled").and_then(Value::as_bool).unwrap_or(false),
                    worker: label(LABEL_WORKER),
                    spec: label(LABEL_SPEC),
                }))
            }
            _ if ran.stderr.contains("No such") => Ok(None),
            _ => Err(SandboxError::Docker { what: "inspect", detail: ran.detail() }),
        }
    }
}

/// The folder of the agent `name`, relative to the workspace.
#[must_use]
pub fn agent_dir(name: &str) -> String {
    format!("agents/{name}")
}

/// A sandbox with valid fields, for checking one field at a time.
fn placeholder() -> Sandbox {
    Sandbox {
        name: "agent".to_owned(),
        dir: "agent".to_owned(),
        image: DEFAULT_IMAGE.to_owned(),
        cpus: 1.0,
        memory_mb: 1024,
        pids: 256,
        network: Network::Disabled,
        egress: None,
    }
}

/// What `docker image inspect` said about an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImageInfo {
    pub(crate) id: String,
    pub(crate) read_only: bool,
    /// Whether it has the `proxy` network's relay ([`RELAY_LABEL`]).
    pub(crate) relay: bool,
}

/// What `docker container inspect` said about a container.
#[derive(Debug)]
struct Found {
    running: bool,
    /// Whether the kernel killed a process in it for using up its memory, since it started.
    out_of_memory: bool,
    worker: String,
    spec: String,
}

/// The list of users `listed` with one more who has `uid`. `None` if it has one, or is no such list.
fn with_user(listed: &str, uid: u32, gid: u32) -> Option<String> {
    let users: Vec<Vec<&str>> = listed.lines().map(|line| line.split(':').collect()).collect();
    let has = |id: &str| users.iter().any(|user| user.len() == 7 && user.get(2) == Some(&id));
    if !has("0") || has(&uid.to_string()) {
        return None;
    }
    let name = if users.iter().any(|user| user.first() == Some(&"agent")) { "builder" } else { "agent" };
    Some(format!("{}\n{name}:x:{uid}:{gid}::/tmp:/bin/bash\n", listed.trim_end()))
}

/// The uid and gid that own the agent's folder: the user its commands run as.
#[cfg(unix)]
fn owner(root: &Path) -> Result<(u32, u32), SandboxError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(root)
        .map_err(|e| SandboxError::Folder { path: root.to_owned(), problem: format!("cannot be read: {e}") })?;
    let (uid, gid) = (meta.uid(), meta.gid());
    if uid == 0 || uid == 65_534 {
        return Err(SandboxError::Folder {
            path: root.to_owned(),
            problem: format!("is owned by uid {uid}; its commands would run as that user, which is not allowed"),
        });
    }
    Ok((uid, gid))
}

#[cfg(not(unix))]
fn owner(_root: &Path) -> Result<(u32, u32), SandboxError> {
    Err(SandboxError::Unsupported)
}

/// What tells the folder `root` from another made later at the same path: a container mounts the
/// folder itself, not the path, and would go on showing one that was deleted.
#[cfg(unix)]
fn folder_id(root: &Path) -> String {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(root).map_or_else(
        |_| "-".to_owned(),
        |meta| {
            let made = meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            format!("{}.{}", meta.ino(), made.unwrap_or_default().as_nanos())
        },
    )
}

#[cfg(not(unix))]
fn folder_id(_root: &Path) -> String {
    "-".to_owned()
}

/// `uid:gid` of whoever owns the folder `root`: who its commands, and installs into the worker's
/// own folders, run as.
///
/// # Errors
/// The folder cannot be looked at, or belongs to root.
pub(crate) fn user_of(root: &Path) -> Result<String, SandboxError> {
    owner(root).map(|(uid, gid)| format!("{uid}:{gid}"))
}

/// Whether this process runs as root (Linux: the effective uid in `/proc/self/status`).
fn running_as_root() -> bool {
    std::fs::read_to_string("/proc/self/status").is_ok_and(|status| {
        status
            .lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .and_then(|ids| ids.split_whitespace().nth(1))
            .is_some_and(|euid| euid == "0")
    })
}

/// Everything that decides how an agent's container is made.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunSpec {
    pub(crate) container: String,
    pub(crate) worker: String,
    pub(crate) agent: String,
    pub(crate) image_id: String,
    /// The agent's folder on the worker, mounted at [`WORK_DIR`].
    pub(crate) source: PathBuf,
    /// Which folder that is ([`folder_id`]).
    pub(crate) folder_id: String,
    /// Clamped to the worker's CPUs: Docker refuses more.
    pub(crate) cpus: f64,
    /// At most [`Host::memory_for_one`].
    pub(crate) memory_mb: u32,
    pub(crate) pids: u32,
    pub(crate) network: Network,
    pub(crate) read_only: bool,
    /// The sandbox's git directories, mounted read-only, and where.
    pub(crate) git_dirs: Option<(PathBuf, String)>,
    /// The tools installed for repositories, mounted read-only at [`STORE_DIR`].
    pub(crate) tools: Option<PathBuf>,
    /// The list of users to mount over the image's own ([`Sandboxes::users_of`]).
    pub(crate) users: Option<PathBuf>,
    /// The folder of the agent's egress proxy socket, mounted read-only at [`CONTAINER_DIR`]:
    /// the container then runs the relay to it instead of sleeping.
    pub(crate) egress: Option<PathBuf>,
    /// The folder with npm's and pip's settings, which name the package mirror ([`crate::packages`]).
    pub(crate) packages: Option<PathBuf>,
    /// The merge gate's: it goes before the agents where the processors are short ([`GATE_SHARES`]).
    pub(crate) gate: bool,
}

/// The arguments of a `docker run`, in the slice for sandboxes if `unit`, its file, is there.
pub(crate) fn in_slice(mut args: Vec<String>, unit: &Path) -> Vec<String> {
    if unit.exists() && !args.is_empty() {
        args.splice(1..1, ["--cgroup-parent".to_owned(), SLICE.to_owned()]);
    }
    args
}

/// `path` as a Docker mount option takes it.
///
/// # Errors
/// It cannot be written in one.
pub(crate) fn mountable(path: &Path) -> Result<&str, SandboxError> {
    path.to_str().filter(|s| s.starts_with('/') && !s.contains([',', '"', '\n', '\r'])).ok_or_else(|| {
        SandboxError::Folder {
            path: path.to_owned(),
            problem: "must be an absolute path without commas, quotes or line breaks to be mounted".to_owned(),
        }
    })
}

/// The relay's command: connections to the proxy's address in the container go to its socket.
fn relay_command() -> Vec<String> {
    vec![
        "socat".to_owned(),
        format!("TCP-LISTEN:{RELAY_PORT},bind={RELAY_HOST},reuseaddr,fork,max-children={RELAY_CHILDREN}"),
        format!("UNIX-CONNECT:{CONTAINER_DIR}/{SOCKET}"),
    ]
}

impl RunSpec {
    pub(crate) fn new(
        sandbox: &Sandbox,
        container: &str,
        worker: &str,
        image: &ImageInfo,
        source: PathBuf,
        host: Host,
    ) -> Self {
        Self {
            container: container.to_owned(),
            worker: worker.to_owned(),
            agent: sandbox.name.clone(),
            image_id: image.id.clone(),
            source,
            folder_id: String::new(),
            cpus: sandbox.cpus.min(f64::from(host.cpus.max(1))),
            memory_mb: sandbox.memory_mb.min(host.memory_for_one()),
            pids: sandbox.pids,
            network: sandbox.network.clone(),
            read_only: image.read_only,
            git_dirs: None,
            tools: None,
            users: None,
            egress: None,
            packages: None,
            gate: false,
        }
    }

    /// The settings as one line, kept in the [`LABEL_SPEC`] label: a container whose label
    /// differs is made again.
    pub(crate) fn fingerprint(&self) -> String {
        let shown = |p: &Option<PathBuf>| p.as_ref().map_or_else(|| "-".to_owned(), |p| p.display().to_string());
        format!(
            "v8 image={} source={} folder={} cpus={:.2} memory={}m pids={} network={} read_only={} git_dirs={} \
             tools={} egress={} packages={} users={}{}",
            self.image_id,
            self.source.display(),
            self.folder_id,
            self.cpus,
            self.memory_mb,
            self.pids,
            self.network,
            self.read_only,
            shown(&self.git_dirs.as_ref().map(|(path, _)| path.clone())),
            shown(&self.tools),
            shown(&self.egress),
            shown(&self.packages),
            shown(&self.users),
            if self.gate { " gate" } else { "" },
        )
    }

    /// The `docker run` arguments.
    ///
    /// # Errors
    /// A folder's path cannot be written in a Docker mount option.
    pub(crate) fn args(&self) -> Result<Vec<String>, SandboxError> {
        let source = mountable(&self.source)?;
        // The `proxy` network has no network either: only the relay leads out.
        let network = match self.network {
            Network::Default => "bridge",
            Network::Disabled | Network::Proxy | Network::Unknown(_) => "none",
        };
        let mut args: Vec<String> = [
            "run",
            "--detach",
            "--init",
            "--pull",
            "never",
            "--restart",
            "no",
            "--log-driver",
            "none",
            "--name",
            &self.container,
            "--label",
            &format!("{LABEL_AGENT}={}", self.agent),
            "--label",
            &format!("{LABEL_WORKER}={}", self.worker),
            "--label",
            &format!("{LABEL_SPEC}={}", self.fingerprint()),
            "--user",
            INIT_USER,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--ipc",
            "private",
            // A program that crashes leaves no dump of its memory in the agent's folder.
            "--ulimit",
            "core=0",
            "--pids-limit",
            &self.pids.to_string(),
            "--memory",
            &format!("{}m", self.memory_mb),
            // Memory and swap together. `/tmp` is in memory, and what a test left there stays as long as the
            // sandbox: it held up to half of a machine's memory. With swap, what nobody reads goes to the disk.
            "--memory-swap",
            &format!("{}m", self.memory_mb + self.memory_mb / 2),
            "--cpus",
            &format!("{:.2}", self.cpus),
            "--network",
            network,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        if self.gate {
            args.extend(["--cpu-shares", GATE_SHARES].map(str::to_owned));
        }
        if self.read_only {
            // `/tmp` is in memory and counts against the memory limit. Programs may run from it:
            // `go test`, Rust's build scripts and many installers do that.
            let tmp_mb = (self.memory_mb / 2).max(64);
            args.extend(
                ["--read-only", "--tmpfs", &format!("/tmp:rw,exec,nosuid,nodev,size={tmp_mb}m,mode=1777")]
                    .map(str::to_owned),
            );
        }
        args.extend(["--mount".to_owned(), format!("type=bind,source={source},target={WORK_DIR}")]);
        if let Some((git_dirs, target)) = &self.git_dirs {
            let path = mountable(git_dirs)?;
            args.extend(["--mount".to_owned(), format!("type=bind,source={path},target={target},readonly")]);
        }
        if let Some(tools) = &self.tools {
            let path = mountable(tools)?;
            args.extend(["--mount".to_owned(), format!("type=bind,source={path},target={STORE_DIR},readonly")]);
        }
        if let Some(users) = &self.users {
            let path = mountable(users)?;
            args.extend(["--mount".to_owned(), format!("type=bind,source={path},target=/etc/passwd,readonly")]);
        }
        if let Some(packages) = &self.packages {
            for (file, target) in [(NPM_FILE, NPM_SETTINGS), (PIP_FILE, PIP_SETTINGS)] {
                let path = mountable(packages)?;
                args.extend(["--mount".to_owned(), format!("type=bind,source={path}/{file},target={target},readonly")]);
            }
        }
        if let Some(egress) = &self.egress {
            let path = mountable(egress)?;
            args.extend(["--mount".to_owned(), format!("type=bind,source={path},target={CONTAINER_DIR},readonly")]);
        }
        args.extend(
            [
                // The command below runs as it is, whatever entrypoint the image sets.
                "--entrypoint",
                "",
                "--workdir",
                WORK_DIR,
                "--env",
                "HOME=/tmp",
                "--env",
                "TERM=dumb",
                "--env",
                "NO_COLOR=1",
                "--env",
                "LANG=C.UTF-8",
                // Docker's own value is the container's name, which servers that read it (a built
                // Next.js app, say) then listen on alone: nothing answers on localhost.
                "--env",
                "HOSTNAME=",
            ]
            .map(str::to_owned),
        );
        if self.packages.is_some() {
            // npm looks for its global settings beside its programs, which are anywhere. A project's
            // own settings go before these, and before a variable for the registry they would not.
            args.extend(["--env".to_owned(), format!("NPM_CONFIG_GLOBALCONFIG={NPM_SETTINGS}")]);
        }
        if self.egress.is_some() {
            // Both spellings: tools read one or the other (curl only the lowercase `http_proxy`).
            let proxy = format!("http://{RELAY_HOST}:{RELAY_PORT}");
            for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                args.extend(["--env".to_owned(), format!("{name}={proxy}")]);
            }
            for name in ["NO_PROXY", "no_proxy"] {
                args.extend(["--env".to_owned(), format!("{name}=localhost,127.0.0.1,::1")]);
            }
        }
        args.push(self.image_id.clone());
        if self.egress.is_some() {
            args.extend(relay_command());
        } else {
            args.extend(["sleep", "infinity"].map(str::to_owned));
        }
        Ok(args)
    }
}

/// `docker exec` arguments that run `script` through [`WRAPPER`] as `user` in `workdir`, with the
/// variables `env` of the tools its checkout declares. Those in `secret` are only named: `docker`
/// takes their values from its own environment, so no list of processes shows them, and only this
/// command has them, not the container.
pub(crate) fn exec_args(
    running: &Running,
    workdir: &str,
    env: &[(String, String)],
    secret: &[&str],
    script: &str,
) -> Vec<String> {
    let mut args: Vec<String> = ["exec", "--user", &running.user, "--workdir", workdir].map(str::to_owned).to_vec();
    for (name, value) in env {
        args.extend(["--env".to_owned(), format!("{name}={value}")]);
    }
    for name in secret {
        args.extend(["--env".to_owned(), (*name).to_owned()]);
    }
    args.extend([&running.container, "/bin/sh", "-c", WRAPPER, "andaime-shell", script].map(str::to_owned));
    args
}

/// Each web program runs in its own session and process group, with its leader's pid written
/// to a small file (below). Cleaning up after one program must not touch another program running
/// for the same agent or worker.
const WEB_WRAPPER: &str = r#"pidfile=$1
shift
exec setsid --wait /bin/sh -c 'printf "%s\n" "$$" > "$1"; shift; exec "$@"' andaime-web "$pidfile" "$@"
"#;

/// The pid file name for the next web program, unique within the container.
fn next_web_pidfile() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!("/tmp/.andaime-web-{}.pid", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// `docker exec` arguments that run a web tool's program, `argv`, as `running.user` (the
/// [`WEB_USER`]) in `/tmp`, with its standard input open (the browser reads its protocol there)
/// and in a session of its own whose pid is recorded at `pidfile`.
pub(crate) fn web_exec_args(running: &Running, argv: &[String], pidfile: &str, proxy: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> =
        ["exec", "--interactive", "--user", &running.user, "--workdir", "/tmp"].map(str::to_owned).to_vec();
    if let Some(proxy) = proxy {
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            args.push("--env".to_owned());
            args.push(format!("{name}={proxy}"));
        }
    }
    args.extend([&running.container, "/bin/sh", "-c", WEB_WRAPPER, "andaime-web", pidfile].map(str::to_owned));
    args.extend(argv.iter().cloned());
    args
}

/// Stops the web program whose session leader's pid is in `$1`, if it is still there, and
/// removes the pid file. Every process that program started is in its process group.
const WEB_KILL: &str = r#"p=$(cat "$1" 2>/dev/null)
if [ -n "$p" ]; then
  kill -s TERM -- -"$p" 2>/dev/null
  sleep 0.1
  kill -s KILL -- -"$p" 2>/dev/null
fi
rm -f "$1""#;

/// `docker exec` arguments that run [`WEB_KILL`] as `running.user` for the program recorded in
/// `pidfile`.
pub(crate) fn web_kill_args(running: &Running, pidfile: &str) -> Vec<String> {
    ["exec", "--user", &running.user, &running.container, "/bin/sh", "-c", WEB_KILL, "andaime-web", pidfile]
        .map(str::to_owned)
        .to_vec()
}

/// `docker exec` arguments that send SIGTERM (or SIGKILL) to every process of the agent's
/// user in the container.
pub(crate) fn signal_args(running: &Running, kill: bool) -> Vec<String> {
    let script = if kill { "kill -s KILL -- -1 2>/dev/null; exit 0" } else { "kill -s TERM -- -1 2>/dev/null; exit 0" };
    ["exec", "--user", &running.user, &running.container, "/bin/sh", "-c", script].map(str::to_owned).to_vec()
}

/// `docker top` arguments that list every process the container's cgroup holds, with
/// [`TOP_COLUMNS`].
pub(crate) fn top_args(container: &str) -> Vec<String> {
    ["top", container, "-e", "-o", TOP_COLUMNS].map(str::to_owned).to_vec()
}

/// The agent's processes in `docker top`'s list ([`top_args`]) of a frozen container, one
/// `pid <pid> uid <uid> <state>` each (host pids), or `None`: every process that does not run
/// as [`INIT_UID`], but the dead (a zombie with no thread left, which runs nothing). A process
/// whose main thread exited while others run shows as a zombie with more than one thread, and
/// counts. The list must show the container's own processes too, or it is not trusted.
///
/// # Errors
/// The list is not as [`TOP_COLUMNS`] asked.
pub(crate) fn agents_processes(listing: &str) -> Result<Option<String>, SandboxError> {
    let unexpected = |what: &str| SandboxError::Docker { what: "top", detail: format!("unexpected output: {what}") };
    let mut lines = listing.lines().filter(|l| !l.trim().is_empty());
    let header: Vec<&str> = lines.next().map(|l| l.split_whitespace().collect()).unwrap_or_default();
    if header != ["PID", "UID", "NLWP", "STAT"] {
        return Err(unexpected(&format!("the columns {header:?}")));
    }
    let mut own = 0_usize;
    let mut left = Vec::new();
    for line in lines {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [pid, uid, threads, state] = fields.as_slice() else { return Err(unexpected(line)) };
        let (Ok(uid), Ok(threads)) = (uid.parse::<u32>(), threads.parse::<u32>()) else {
            return Err(unexpected(line));
        };
        if uid == INIT_UID {
            own += 1;
            continue;
        }
        let dead = state.starts_with(['Z', 'X']) && threads <= 1;
        if !dead {
            left.push(format!("pid {pid} uid {uid} {state}"));
        }
    }
    if own == 0 {
        return Err(unexpected("not even the container's own processes"));
    }
    Ok(if left.is_empty() { None } else { Some(left.join(", ")) })
}

/// `host` (a directory inside `root`) as the container sees it, below [`WORK_DIR`].
pub(crate) fn container_path(root: &Path, host: &Path) -> Option<String> {
    let rest = host.strip_prefix(root).ok()?;
    let mut out = WORK_DIR.to_owned();
    for part in rest.components() {
        let Component::Normal(name) = part else { return None };
        out.push('/');
        out.push_str(name.to_str()?);
    }
    Some(out)
}

/// `shell` for one sandboxed call: runs the command in the agent's container.
#[derive(Debug)]
pub(crate) struct SandboxShell {
    pub(crate) sandboxes: Arc<Sandboxes>,
    pub(crate) sandbox: Sandbox,
    /// The agent's folder on the worker.
    pub(crate) root: PathBuf,
    /// What the call's checkout declares, `None` for a call that runs nothing of a checkout.
    pub(crate) checkout: Option<CheckoutTools>,
    /// The variables with the addresses of the call's services. Each has the call's token in it.
    pub(crate) services: Vec<(String, String)>,
}

/// What the commands of a call get of what their checkout declares.
#[derive(Clone, Debug)]
pub(crate) struct CheckoutTools {
    /// `None` when it declares nothing.
    pub(crate) environment: Option<Arc<Environment>>,
    /// Which image and tools that makes, as one value.
    pub(crate) digest: String,
}

impl SandboxShell {
    fn environment(&self) -> Option<&Environment> {
        self.checkout.as_ref()?.environment.as_deref()
    }

    fn image(&self) -> CallImage {
        match &self.checkout {
            Some(_) => CallImage::Declared(self.environment().and_then(|e| e.image.clone())),
            None => CallImage::Current,
        }
    }
}

#[async_trait]
impl ShellHost for SandboxShell {
    async fn prepare(&self, script: &str, cwd: &Path) -> Result<Prepared, String> {
        let workdir = container_path(&self.root, cwd)
            .ok_or_else(|| format!("the working directory {} is outside the agent's folder", cwd.display()))?;
        let running = self
            .sandboxes
            .ensure(&self.sandbox, &self.root, &self.image())
            .await
            .map_err(|e| format!("the agent's sandbox could not start: {e}"))?;
        // From here the container may hold the call's processes, until `settle` says it does not.
        self.sandboxes.mark_dirty(&self.sandbox.name, &running);
        let mut command = self.sandboxes.docker.command();
        let env = self.environment().map_or(&[][..], |e| e.env.as_slice());
        let secret: Vec<&str> = self.services.iter().map(|(name, _)| name.as_str()).collect();
        command.args(exec_args(&running, &workdir, env, &secret, script));
        command.envs(self.services.iter().map(|(name, value)| (name, value)));
        // What an earlier call may have left unasked is not this one's.
        lock(&self.sandboxes.stopped).remove(&self.sandbox.name);
        let stop = DockerStop::new(Arc::clone(&self.sandboxes), &self.sandbox.name, running);
        Ok(Prepared { command, remote: Some(Box::new(stop)) })
    }

    async fn prepare_web(&self, argv: &[String], proxy: Option<&str>) -> Result<Prepared, String> {
        if !matches!(self.sandbox.network, Network::Default | Network::Proxy) {
            return Err("this agent's sandbox has no network (its cluster's network profile is offline), so the \
                        web tools cannot reach the web"
                .to_owned());
        }
        self.web_program(argv, proxy).await
    }

    async fn prepare_viewer(&self, argv: &[String]) -> Result<Prepared, String> {
        self.web_program(argv, None).await
    }

    fn declared(&self) -> Option<Vec<String>> {
        let environment = self.checkout.as_ref()?.environment.as_deref();
        Some(environment.map(Environment::listed).unwrap_or_default())
    }
}

impl SandboxShell {
    /// Runs `argv` in the agent's container as the user of the web tools' programs.
    async fn web_program(&self, argv: &[String], proxy: Option<&str>) -> Result<Prepared, String> {
        let running = self
            .sandboxes
            .ensure(&self.sandbox, &self.root, &self.image())
            .await
            .map_err(|e| format!("the agent's sandbox could not start: {e}"))?;
        if running.user.split(':').next() == WEB_USER.split(':').next() {
            return Err(format!(
                "the agent's folder belongs to the user the web tools run as ({WEB_USER}), so they cannot run \
                 apart from the agent"
            ));
        }
        // The call holds the agent's lock alone; what it starts is checked gone after it.
        self.sandboxes.mark_dirty(&self.sandbox.name, &running);
        let web = Running { container: running.container, user: WEB_USER.to_owned() };
        let pidfile = next_web_pidfile();
        let mut command = self.sandboxes.docker.command();
        command.args(web_exec_args(&web, argv, &pidfile, proxy));
        let mut stop = DockerStop::new_web(Arc::clone(&self.sandboxes), &self.sandbox.name, web, pidfile);
        stop.settle = false;
        Ok(Prepared { command, remote: Some(Box::new(stop)) })
    }
}

/// What a sandbox runs beside its own processes and the shells that only carry others, by `docker top`'s list with
/// [`RAN_COLUMNS`]: `python3 -m unittest tests.test_a (1203 s, computing for 4), …`, the oldest first, for what
/// everybody waits for has run the longest.
fn what_ran(listing: &str) -> Option<String> {
    let mut lines = listing.lines();
    let header: Vec<&str> = lines.next()?.split_whitespace().collect();
    if header != ["PID", "UID", "ELAPSED", "TIME", "COMMAND"] {
        return None;
    }
    let mut ran: Vec<(u64, u64, &str)> = lines.filter_map(of_the_agent).collect();
    ran.sort_by_key(|(age, ..)| std::cmp::Reverse(*age));
    let (mut named, mut bytes) = (Vec::new(), 0);
    for (age, busy, what) in &ran {
        let what: String = what.chars().map(|c| if c.is_control() { ' ' } else { c }).take(RAN_CHARS).collect();
        let one = format!("{} ({age} s, computing for {busy})", what.trim());
        bytes += one.len() + 2;
        if bytes > RAN_BYTES {
            named.push(format!("and {} more", ran.len() - named.len()));
            break;
        }
        named.push(one);
    }
    (!named.is_empty()).then(|| named.join(", "))
}

/// A line of [`what_ran`]'s list: age, time of the processor, command.
fn of_the_agent(line: &str) -> Option<(u64, u64, &str)> {
    let mut rest = line;
    let mut next = || {
        let (word, more) = rest.trim_start().split_once(char::is_whitespace)?;
        rest = more;
        Some(word)
    };
    let (_pid, uid, age, busy) = (next()?, next()?, next()?, next()?);
    let what = rest.trim();
    let mut words = what.split_whitespace();
    let program = words.next()?.rsplit('/').next()?;
    let carries = matches!(program, "sh" | "bash" | "dash" | "ash") && words.next().is_some_and(|w| w.starts_with('-'));
    // A name in brackets is a process that has ended, or one of the system's.
    let one = uid.parse() != Ok(INIT_UID) && !carries && !what.starts_with('[');
    one.then_some((age.parse().ok()?, busy.parse().ok()?, what))
}

/// Stops a shell call's processes in the container, or a web tool's program's.
struct DockerStop {
    sandboxes: Arc<Sandboxes>,
    agent: String,
    running: Running,
    /// Signals on their way.
    pending: Vec<tokio::task::JoinHandle<()>>,
    /// Over once [`RemoteStop::look`] has its answer: no signal goes out before.
    looked: Option<CancellationToken>,
    seen: Arc<Mutex<Option<String>>>,
    killed: bool,
    finished: bool,
    /// Whether [`RemoteStop::finish`] checks the container ([`Sandboxes::settle`]). A web
    /// tool's program only has its own session stopped, and waited for: one call may run
    /// several, and the worker checks the container once after the call.
    settle: bool,
    /// The web program's pid file, when this stops a web program.
    pidfile: Option<String>,
}

impl DockerStop {
    fn new(sandboxes: Arc<Sandboxes>, agent: &str, running: Running) -> Self {
        Self {
            sandboxes,
            agent: agent.to_owned(),
            running,
            pending: Vec::new(),
            looked: None,
            seen: Arc::default(),
            killed: false,
            finished: false,
            settle: true,
            pidfile: None,
        }
    }

    fn new_web(sandboxes: Arc<Sandboxes>, agent: &str, running: Running, pidfile: String) -> Self {
        Self {
            sandboxes,
            agent: agent.to_owned(),
            running,
            pending: Vec::new(),
            looked: None,
            seen: Arc::default(),
            killed: false,
            finished: false,
            settle: false,
            pidfile: Some(pidfile),
        }
    }
}

#[async_trait]
impl RemoteStop for DockerStop {
    fn look(&mut self) {
        let docker = self.sandboxes.docker.clone();
        let args = ["top", &self.running.container, "-e", "-o", RAN_COLUMNS].map(str::to_owned);
        let (seen, looked) = (Arc::clone(&self.seen), CancellationToken::new());
        self.looked = Some(looked.clone());
        let looked = looked.drop_guard();
        self.pending.push(tokio::spawn(async move {
            match docker.run("top", &args, LOOK).await {
                Ok(ran) if ran.ok() => *lock(&seen) = what_ran(&ran.stdout),
                Ok(ran) => tracing::debug!(error = %ran.detail(), "could not look at what still runs"),
                Err(e) => tracing::debug!(error = %e, "could not look at what still runs"),
            }
            drop(looked);
        }));
    }

    fn signal(&mut self, kill: bool) {
        if self.killed {
            return;
        }
        self.killed = kill;
        let (docker, running) = (self.sandboxes.docker.clone(), self.running.clone());
        let (looked, pidfile) = (self.looked.clone(), self.pidfile.clone());
        self.pending.push(tokio::spawn(async move {
            if let Some(looked) = looked {
                looked.cancelled().await;
            }
            match pidfile {
                Some(pidfile) => kill_web(docker, running, pidfile).await,
                None => signal_container(docker, running, kill).await,
            }
        }));
    }

    async fn finish(&mut self) -> Result<bool, String> {
        for task in self.pending.drain(..) {
            if let Err(e) = task.await {
                tracing::warn!(error = %e, "a signal to a sandbox failed");
            }
        }
        self.finished = true;
        if !self.settle {
            return Ok(false);
        }
        // However the `docker exec` client ended: the agent can make it end at once and leave
        // processes behind.
        let settled = self.sandboxes.settle(&self.agent, &self.running).await.map_err(|e| e.to_string())?;
        if let Settled::Stopped(why) = settled {
            lock(&self.sandboxes.stopped).insert(self.agent.clone(), why);
        }
        Ok(settled == Settled::Killed)
    }

    fn ran(&mut self) -> Option<String> {
        lock(&self.seen).take()
    }
}

impl Drop for DockerStop {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // The call was dropped part way. The agent stays marked, so its lock goes to no one
        // before `settle` confirms the container clean; meanwhile its processes are told to die.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let docker = self.sandboxes.docker.clone();
            match &self.pidfile {
                Some(pidfile) => {
                    runtime.spawn(kill_web(docker, self.running.clone(), pidfile.clone()));
                }
                None => {
                    runtime.spawn(signal_container(docker, self.running.clone(), true));
                }
            }
        }
    }
}

/// Stops the web program recorded in `pidfile` (its own session and process group), as that
/// user, so other web programs running for the same agent are left alone.
async fn kill_web(docker: Docker, running: Running, pidfile: String) {
    let failure = match docker.run("exec", &web_kill_args(&running, &pidfile), QUICK).await {
        Ok(ran) if ran.ok() => return,
        Ok(ran) => ran.detail(),
        Err(e) => e.to_string(),
    };
    tracing::warn!(container = %running.container, error = %failure, "could not stop a web tool's processes");
}

/// Sends SIGTERM (or SIGKILL) to every agent process in the container, as the agent's user: the
/// quick way, which the agent could dodge; [`Sandboxes::settle`] checks after it. If SIGKILL
/// cannot be delivered (the container may have no room for one more process), the container
/// itself is killed; the next call makes it again.
async fn signal_container(docker: Docker, running: Running, kill: bool) {
    let container = running.container.as_str();
    let failure = match docker.run("exec", &signal_args(&running, kill), QUICK).await {
        Ok(ran) if ran.ok() => return,
        Ok(ran) => ran.detail(),
        Err(e) => e.to_string(),
    };
    tracing::warn!(%container, kill, error = %failure, "could not signal the processes in a sandbox");
    if kill {
        let args = ["kill".to_owned(), container.to_owned()];
        match docker.run("kill", &args, QUICK).await {
            Ok(ran) if ran.ok() => tracing::info!(%container, "killed the sandbox instead"),
            Ok(ran) => tracing::warn!(%container, error = %ran.detail(), "could not kill the sandbox"),
            Err(e) => tracing::warn!(%container, error = %e, "could not kill the sandbox"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> Sandbox {
        Sandbox {
            name: "builder-03".into(),
            dir: "agents/builder-03".into(),
            image: DEFAULT_IMAGE.into(),
            cpus: 2.0,
            memory_mb: 2048,
            pids: 512,
            network: Network::Default,
            egress: None,
        }
    }

    fn spec() -> RunSpec {
        let image = ImageInfo { id: "sha256:abc".into(), read_only: true, relay: true };
        RunSpec::new(
            &sandbox(),
            "andaime-w-01-builder-03",
            "w-01",
            &image,
            PathBuf::from("/var/lib/andaime-workspace/agents/builder-03"),
            Host { cpus: 8, memory_mb: 16_384 },
        )
    }

    /// The value after `flag`, for flags given once.
    fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    fn values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].as_str()).collect()
    }

    /// Docker may finish a start that took too long to be waited for: the next one takes its name back.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_container_nobody_waits_for_gives_its_name_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (bin, held) = (dir.path().join("docker"), dir.path().join("held"));
        let script = |worker: &str| {
            format!(
                "#!/bin/sh\nheld={held}\ncase \"$1\" in\n\
                 run) [ -e $held ] && {{ echo 'The container name \"/x\" is already in use by container \"1\".' >&2; \
                 exit 125; }}; echo made >> {log}; exit 0;;\n\
                 rm) rm -f $held;;\n\
                 container) echo '[{{\"State\":{{\"Running\":true}},\"Config\":{{\"Labels\":{{\"{LABEL_WORKER}\":\"{worker}\"}}}}}}]';;\n\
                 esac\n",
                held = held.display(),
                log = dir.path().join("log").display(),
            )
        };
        let settings = SandboxSettings { docker: bin.clone(), ..SandboxSettings::new("w-01") };
        let sandboxes = Sandboxes::new(settings, dir.path(), dir.path());
        for (worker, taken_back) in [("w-01", true), ("w-02", false)] {
            std::fs::write(&bin, script(worker)).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(&held, "").unwrap();
            let made = sandboxes.create(&spec()).await;
            assert_eq!(made.is_ok(), taken_back, "{made:?}");
            assert_eq!(held.exists(), !taken_back, "what another worker made stays");
        }
        assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "made\n");
    }

    #[test]
    fn sandboxes_share_a_limit_where_the_machine_has_one() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("andaime.slice");
        let args = spec().args().unwrap();
        assert_eq!(in_slice(args.clone(), &unit), args, "the machine has none");
        std::fs::write(&unit, "[Slice]").unwrap();
        let shared = in_slice(args.clone(), &unit);
        assert_eq!((shared[0].as_str(), value(&shared, "--cgroup-parent")), ("run", Some(SLICE)));
        assert_eq!(shared[3..], args[1..]);
    }

    #[test]
    fn the_run_arguments_lock_the_container_down() {
        let args = spec().args().unwrap();
        assert_eq!(args[0], "run");
        for flag in ["--detach", "--init", "--read-only"] {
            assert!(args.iter().any(|a| a == flag), "{flag} missing: {args:?}");
        }
        assert_eq!(value(&args, "--name"), Some("andaime-w-01-builder-03"));
        assert_eq!(value(&args, "--user"), Some("65534:65534"), "the container's own processes run as nobody");
        assert_eq!(value(&args, "--cap-drop"), Some("ALL"));
        assert!(values(&args, "--cap-add").is_empty(), "no capability at all");
        assert_eq!(value(&args, "--entrypoint"), Some(""), "the image's entrypoint never runs");
        assert_eq!(value(&args, "--security-opt"), Some("no-new-privileges"));
        assert_eq!(value(&args, "--pull"), Some("never"));
        assert_eq!(value(&args, "--ulimit"), Some("core=0"), "no crash dumps");
        assert_eq!(value(&args, "--pids-limit"), Some("512"));
        assert_eq!(value(&args, "--memory"), Some("2048m"));
        assert_eq!(value(&args, "--memory-swap"), Some("3072m"), "half as much again in swap");
        assert_eq!(value(&args, "--cpus"), Some("2.00"));
        assert_eq!(value(&args, "--network"), Some("bridge"));
        assert_eq!(value(&args, "--tmpfs"), Some("/tmp:rw,exec,nosuid,nodev,size=1024m,mode=1777"));
        // The agent's folder is the only mount.
        assert_eq!(
            values(&args, "--mount"),
            ["type=bind,source=/var/lib/andaime-workspace/agents/builder-03,target=/work"]
        );
        assert!(!args.iter().any(|a| a == "-v" || a == "--volume" || a == "--privileged"));
        let labels = values(&args, "--label");
        assert_eq!(labels[0], "andaime.agent=builder-03");
        assert_eq!(labels[1], "andaime.worker=w-01");
        assert!(labels[2].starts_with("andaime.spec=v8 image=sha256:abc "), "{}", labels[2]);
        // The image by its id, then the command.
        assert_eq!(&args[args.len() - 3..], ["sha256:abc", "sleep", "infinity"]);
    }

    #[test]
    fn the_run_arguments_follow_the_settings() {
        let mut s = spec();
        s.network = Network::Disabled;
        s.read_only = false;
        s.memory_mb = 100;
        let args = s.args().unwrap();
        assert_eq!(value(&args, "--network"), Some("none"));
        assert!(!args.iter().any(|a| a == "--read-only" || a == "--tmpfs"));
        // An unknown network never gets a network.
        s.network = Network::Unknown("vpn:office".into());
        assert_eq!(value(&s.args().unwrap(), "--network"), Some("none"));
        // More CPUs than the worker has are clamped: Docker refuses them. So is more than half of
        // its memory.
        let image = ImageInfo { id: "sha256:x".into(), read_only: true, relay: false };
        let big = Sandbox { cpus: 64.0, memory_mb: 12_288, ..sandbox() };
        let on = |memory_mb| RunSpec::new(&big, "c", "w", &image, PathBuf::from("/w/a"), Host { cpus: 4, memory_mb });
        let s = on(7947);
        assert_eq!(value(&s.args().unwrap(), "--cpus"), Some("4.00"));
        assert_eq!(value(&s.args().unwrap(), "--memory"), Some("3973m"));
        assert_eq!((on(28_068).memory_mb, on(0).memory_mb), (12_288, 12_288), "room enough, or not known");
        // The gate's container goes first on the processors, and its label says so.
        assert_eq!(value(&s.args().unwrap(), "--cpu-shares"), None);
        let gate = RunSpec { gate: true, ..on(7947) };
        assert_eq!(value(&gate.args().unwrap(), "--cpu-shares"), Some(GATE_SHARES));
        assert_ne!(gate.fingerprint(), s.fingerprint());
        assert!(goes_first("gate-attempts/shop/12.0") && goes_first("gate-batches/shop/3"));
        for dir in ["agents/builder-03", "preflight/shop/T-1/abc", "gate-attempts", "gate-other/shop/1"] {
            assert!(!goes_first(dir), "{dir}");
        }
        let s = RunSpec { memory_mb: 128, ..s };
        assert_eq!(value(&s.args().unwrap(), "--tmpfs"), Some("/tmp:rw,exec,nosuid,nodev,size=64m,mode=1777"));
    }

    #[test]
    fn the_git_directories_are_mounted_read_only_where_the_git_files_say() {
        let git_dirs = PathBuf::from("/var/lib/andaime-worker/git-dirs/agents/builder-03");
        let tools = PathBuf::from("/var/lib/andaime-worker/tools/units");
        let shown = Some((git_dirs, CONTAINER_GIT_DIRS.to_owned()));
        let args = RunSpec { git_dirs: shown, tools: Some(tools), ..spec() }.args().unwrap();
        // Under paths of the container's own: the worker's data directory never shows.
        assert_eq!(
            values(&args, "--mount"),
            [
                "type=bind,source=/var/lib/andaime-workspace/agents/builder-03,target=/work",
                "type=bind,source=/var/lib/andaime-worker/git-dirs/agents/builder-03,target=/run/andaime-git,readonly",
                "type=bind,source=/var/lib/andaime-worker/tools/units,target=/opt/andaime/tools,readonly",
            ]
        );
        assert_eq!(&args[args.len() - 2..], ["sleep", "infinity"]);
        let env = values(&args, "--env");
        assert!(!env.iter().any(|e| e.to_lowercase().contains("proxy")));
        assert!(env.contains(&"HOSTNAME="), "a server that listens on $HOSTNAME answers on localhost: {env:?}");
    }

    #[test]
    fn npm_and_pip_are_sent_to_the_mirror_by_their_settings() {
        let without = spec().args().unwrap();
        assert!(!without.iter().any(|arg| arg.contains("NPM_CONFIG") || arg.contains("pip.conf")), "{without:?}");
        let s = RunSpec { packages: Some("/var/lib/w/packages/settings/at".into()), ..spec() };
        assert_ne!(s.fingerprint(), spec().fingerprint(), "a sandbox made without is made again");
        let args = s.args().unwrap();
        for (file, target) in [("npmrc", "/opt/andaime/packages/npmrc"), ("pip.conf", "/etc/pip.conf")] {
            let mount = format!("type=bind,source=/var/lib/w/packages/settings/at/{file},target={target},readonly");
            assert!(values(&args, "--mount").contains(&mount.as_str()), "{args:?}");
        }
        assert!(values(&args, "--env").contains(&"NPM_CONFIG_GLOBALCONFIG=/opt/andaime/packages/npmrc"));
    }

    #[test]
    fn the_proxy_network_has_no_network_but_the_relay_to_the_workers_proxy() {
        let egress = PathBuf::from("/var/lib/andaime-worker/egress/0123456789abcdef");
        let s = RunSpec { network: Network::Proxy, egress: Some(egress), ..spec() };
        let args = s.args().unwrap();
        assert_eq!(value(&args, "--network"), Some("none"), "no route out but the relay");
        assert_eq!(value(&args, "--user"), Some("65534:65534"), "the relay runs as nobody");
        assert!(values(&args, "--mount").contains(
            &"type=bind,source=/var/lib/andaime-worker/egress/0123456789abcdef,target=/run/andaime-egress,readonly"
        ));
        let env = values(&args, "--env");
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            assert!(env.contains(&format!("{name}=http://127.0.0.1:3128").as_str()), "{name}: {env:?}");
        }
        assert!(env.contains(&"no_proxy=localhost,127.0.0.1,::1"));
        let at = args.iter().position(|a| a == "sha256:abc").unwrap();
        assert_eq!(
            &args[at + 1..],
            [
                "socat",
                "TCP-LISTEN:3128,bind=127.0.0.1,reuseaddr,fork,max-children=64",
                "UNIX-CONNECT:/run/andaime-egress/proxy.sock"
            ]
        );
    }

    #[test]
    fn a_folder_that_cannot_be_mounted_is_refused() {
        for bad in ["/w/a,readonly=false", "/w/a\"b", "relative/a", "/w/a\nb"] {
            let s = RunSpec { source: PathBuf::from(bad), ..spec() };
            assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
            let s = RunSpec { git_dirs: Some((PathBuf::from(bad), "/g".into())), ..spec() };
            assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
            let s = RunSpec { tools: Some(PathBuf::from(bad)), ..spec() };
            assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
            let s = RunSpec { egress: Some(PathBuf::from(bad)), ..spec() };
            assert!(matches!(s.args(), Err(SandboxError::Folder { .. })), "{bad:?}");
        }
    }

    #[test]
    fn whoever_runs_the_commands_has_a_name_in_every_image() {
        let listed = "root:x:0:0:root:/root:/bin/bash\nagent:x:1000:1000::/tmp:/bin/bash\n";
        assert_eq!(with_user(listed, 1000, 1000), None, "the image has them");
        let more = with_user(listed, 999, 989).unwrap();
        assert_eq!(more, format!("{listed}builder:x:999:989::/tmp:/bin/bash\n"));
        assert_eq!(with_user(&more, 999, 989), None);
        assert_eq!(with_user("cat: /etc/passwd: No such file\n", 999, 989), None, "that is no list of users");
        let args = RunSpec { users: Some(PathBuf::from("/data/users/abc-999")), ..spec() }.args().unwrap();
        assert!(values(&args, "--mount").contains(&"type=bind,source=/data/users/abc-999,target=/etc/passwd,readonly"));
    }

    #[test]
    fn the_fingerprint_changes_with_every_setting_that_shapes_the_container() {
        let base = spec();
        let changed = [
            RunSpec { image_id: "sha256:new".into(), ..base.clone() },
            RunSpec { source: PathBuf::from("/elsewhere"), ..base.clone() },
            RunSpec { cpus: 1.0, ..base.clone() },
            RunSpec { memory_mb: 4096, ..base.clone() },
            RunSpec { pids: 64, ..base.clone() },
            RunSpec { network: Network::Disabled, ..base.clone() },
            RunSpec { network: Network::Proxy, ..base.clone() },
            RunSpec { read_only: false, ..base.clone() },
            RunSpec { git_dirs: Some((PathBuf::from("/g"), "/g".into())), ..base.clone() },
            RunSpec { tools: Some(PathBuf::from("/t")), ..base.clone() },
            RunSpec { folder_id: "made again".into(), ..base.clone() },
            RunSpec { egress: Some(PathBuf::from("/e")), ..base.clone() },
            RunSpec { users: Some(PathBuf::from("/u")), ..base.clone() },
        ];
        for other in changed {
            assert_ne!(other.fingerprint(), base.fingerprint(), "{other:?}");
        }
        assert_eq!(spec().fingerprint(), base.fingerprint(), "and it is stable");
    }

    #[test]
    fn exec_and_signal_arguments_run_as_the_agent_user() {
        let running = Running { container: "andaime-w-b".into(), user: "1000:1000".into() };
        let args = exec_args(&running, "/work/T-1", &[], &[], "echo 'hi' && ls");
        assert_eq!(&args[..6], ["exec", "--user", "1000:1000", "--workdir", "/work/T-1", "andaime-w-b"]);
        assert_eq!(&args[6..8], ["/bin/sh", "-c"]);
        assert_eq!(args[8], WRAPPER);
        assert!(WRAPPER.contains(andaime_core::LEFT_RUNNING), "the controller looks for it");
        // The command is an argument of its own: nothing quotes or splits it.
        assert_eq!(&args[9..], ["andaime-shell", "echo 'hi' && ls"]);
        assert!(!args.iter().any(|a| a == "--interactive" || a == "-i" || a == "--privileged"));
        let env = [("JAVA_HOME".to_owned(), "/opt/a b".to_owned())];
        let with_env = exec_args(&running, "/work", &env, &["TEST_API_URL"], "java");
        assert_eq!(&with_env[5..8], ["--env", "JAVA_HOME=/opt/a b", "--env"]);
        // A service's address is a secret of the call: docker finds its value in its environment.
        assert_eq!(&with_env[8..10], ["TEST_API_URL", "andaime-w-b"]);
        let term = signal_args(&running, false);
        assert_eq!(&term[..4], ["exec", "--user", "1000:1000", "andaime-w-b"]);
        assert!(term[6].starts_with("kill -s TERM -- -1"));
        assert!(signal_args(&running, true)[6].starts_with("kill -s KILL -- -1"));
    }

    #[test]
    fn web_programs_run_as_their_own_user_with_their_input_open() {
        let web = Running { container: "andaime-w-b".into(), user: WEB_USER.into() };
        let argv = ["curl".to_owned(), "-q".to_owned(), "--url".to_owned(), "https://example.org/ x".to_owned()];
        let pidfile = "/tmp/.andaime-web-7.pid";
        let args = web_exec_args(&web, &argv, pidfile, None);
        assert_eq!(&args[..7], ["exec", "--interactive", "--user", "65533:65533", "--workdir", "/tmp", "andaime-w-b"]);
        assert_eq!(&args[7..10], ["/bin/sh", "-c", WEB_WRAPPER]);
        assert_eq!(&args[10..12], ["andaime-web", pidfile]);
        assert_eq!(&args[12..], argv, "each argument passes as it is");
        assert!(WEB_WRAPPER.contains("setsid --wait"));
        assert_ne!(WEB_USER, INIT_USER);
        let kill = web_kill_args(&web, pidfile);
        assert_eq!(&kill[..4], ["exec", "--user", "65533:65533", "andaime-w-b"]);
        assert_eq!(&kill[6..], [WEB_KILL, "andaime-web", pidfile]);
        assert!(kill[6].contains("kill -s KILL -- -\"$p\"") && kill[6].contains("rm -f \"$1\""));
        assert!(!kill[6].contains("kill -s KILL -- -1"), "one program's group, not every process of the user");
        // What the web user leaves counts as the agent's when the container is checked.
        let listing = "PID UID NLWP STAT\n1 65534 1 Ss\n7 65533 4 Sl\n";
        assert_eq!(agents_processes(listing).unwrap().as_deref(), Some("pid 7 uid 65533 Sl"));
    }

    #[test]
    fn working_directories_map_into_the_container() {
        let root = Path::new("/ws/agents/b3");
        assert_eq!(container_path(root, root).as_deref(), Some("/work"));
        assert_eq!(container_path(root, &root.join("T-001")).as_deref(), Some("/work/T-001"));
        assert_eq!(container_path(root, &root.join("T-001").join("src")).as_deref(), Some("/work/T-001/src"));
        assert_eq!(container_path(root, &root.join("dir with space")).as_deref(), Some("/work/dir with space"));
        assert_eq!(container_path(root, Path::new("/ws/agents/b4")), None);
        assert_eq!(container_path(root, Path::new("/ws/agents")), None);
        assert_eq!(container_path(root, Path::new("/ws/agents/b3x")), None, "a shared prefix is not inside");
    }

    fn sandboxes(dir: &Path) -> Sandboxes {
        let ws = dir.join("ws");
        let data = dir.join("data");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        Sandboxes::new(SandboxSettings::new("w-01"), &std::fs::canonicalize(&ws).unwrap(), &data)
    }

    #[test]
    fn an_agent_gets_its_own_folder_only() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandboxes(dir.path());
        let own = Sandbox { name: "a".into(), dir: "agents/a".into(), ..placeholder() };
        assert_eq!(sb.folder_of(&own).unwrap(), sb.workspace.join("agents").join("a"));
        for dir in ["agents", "agents/b", "agents/a/T-1", "a", "other/a"] {
            let err = sb.folder_of(&Sandbox { dir: dir.into(), ..own.clone() }).unwrap_err();
            assert!(matches!(err, SandboxError::NotItsFolder { .. }), "{dir}: {err}");
        }
    }

    #[test]
    fn agent_folders_are_made_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandboxes(dir.path());
        let root = sb.agent_root("agents/builder-03").unwrap();
        assert!(root.is_dir());
        assert!(root.starts_with(&sb.workspace) && root.ends_with(Path::new("agents").join("builder-03")));
        assert_eq!(sb.agent_root("agents/builder-03").unwrap(), root, "and found again");
        for bad in ["", "../x", "/abs", "a/../../b", "a//b"] {
            assert!(matches!(sb.agent_root(bad), Err(SandboxError::Invalid(_))), "{bad:?}");
        }
        assert_eq!(sb.container_name("builder-03"), "andaime-w-01-builder-03");
    }

    #[test]
    fn a_workspace_holding_the_data_directory_cannot_be_mounted() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(ws.join("agents/a/data")).unwrap();
        let sb = Sandboxes::new(SandboxSettings::new("w"), &ws, &ws.join("agents/a/data"));
        assert!(matches!(sb.agent_root("agents/a"), Err(SandboxError::Folder { .. })), "it holds the data dir");
        assert!(matches!(sb.agent_root("agents/a/data/x"), Err(SandboxError::Folder { .. })), "it is inside");
        assert!(sb.agent_root("agents/b").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_folder_that_is_a_link_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandboxes(dir.path());
        std::fs::create_dir_all(sb.workspace.join("agents")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("data"), sb.workspace.join("agents/evil")).unwrap();
        let err = sb.agent_root("agents/evil").unwrap_err();
        assert!(matches!(err, SandboxError::Folder { .. }), "{err}");
        assert!(err.to_string().contains("is a link"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn file_tools_share_the_agent_lock_and_a_shell_call_has_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandboxes(dir.path());
        let cancel = CancellationToken::new();
        let read_a = sb.hold("a", false, &cancel).await.unwrap().unwrap();
        let read_b = sb.hold("a", false, &cancel).await.unwrap().unwrap();
        // A shell call waits for the file tools...
        let waiting = tokio::time::timeout(Duration::from_millis(20), sb.hold("a", true, &cancel)).await;
        assert!(waiting.is_err());
        // ...while another agent is not held up.
        let _other = sb.hold("b", true, &cancel).await.unwrap().unwrap();
        drop(read_a);
        drop(read_b);
        let shell = sb.hold("a", true, &cancel).await.unwrap().unwrap();
        let waiting = tokio::time::timeout(Duration::from_millis(20), sb.hold("a", false, &cancel)).await;
        assert!(waiting.is_err(), "file tools wait for the shell call");
        // A cancelled wait gives up.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(sb.hold("a", false, &cancelled).await.unwrap().is_none());
        drop(shell);
        assert!(sb.hold("a", false, &cancel).await.unwrap().is_some());
    }

    #[test]
    fn unused_locks_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandboxes(dir.path());
        let kept = sb.lock_of("kept");
        for i in 0..PRUNE_LOCKS_AT * 2 {
            drop(sb.lock_of(&format!("a-{i}")));
        }
        assert!(lock(&sb.locks).len() <= PRUNE_LOCKS_AT + 1);
        assert!(Arc::ptr_eq(&kept, &sb.lock_of("kept")), "a lock in use is never replaced");
    }

    #[tokio::test]
    async fn without_docker_the_probe_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = SandboxSettings::new("w");
        settings.docker = dir.path().join("no-docker-here");
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        let sb = Sandboxes::new(settings, &ws, &ws.join("data"));
        let caps = sb.probe().await;
        assert!(!caps.ready);
        assert_eq!(caps.image, DEFAULT_IMAGE);
        assert!(caps.problem.is_some_and(|p| !p.is_empty()));
    }
}

#[cfg(test)]
#[path = "sandbox_cleanup_tests.rs"]
mod cleanup_tests;
