//! What `docker run` is told: how a container is locked down, and by what its settings are known again.

use super::container::ImageInfo;
use super::folder::{mountable, owner};
use super::{Host, INIT_USER, LABEL_AGENT, LABEL_SPEC, LABEL_WORKER, RELAY_CHILDREN, SandboxError, WORK_DIR};
use crate::egress::{CONTAINER_DIR, RELAY_HOST, RELAY_PORT, SOCKET};
use crate::packages::{NPM_FILE, NPM_SETTINGS, PIP_FILE, PIP_SETTINGS};
use crate::tools::STORE_DIR;
use andaime_proto::{Network, Sandbox, gate_sandbox_name};
use std::path::{Path, PathBuf};

/// The weight of a gate checkout's container on the processors, about four times an agent's (which has
/// Docker's default). A check that shares them evenly with ten agents at work takes three times as
/// long, runs out of its time and sends good work back. Nothing is held back while cores are free.
const GATE_SHARES: &str = "10240";

/// Whether `dir` is one of the merge gate's own checkouts, where work that is done waits for its
/// checks. What agents try out before that (`preflight/`) has a checkout like it, but no hurry.
pub(super) fn goes_first(dir: &str) -> bool {
    dir.starts_with("gate-") && gate_sandbox_name(dir).is_some()
}

/// The systemd slice for all sandboxes of a machine, where its installation made one
/// (`deploy/andaime.slice`): together they never take what the worker itself needs.
pub(super) const SLICE: &str = "andaime.slice";
pub(crate) const SLICE_UNIT: &str = "/etc/systemd/system/andaime.slice";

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
pub(super) const WRAPPER: &str = r#"s=/bin/sh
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

/// `uid:gid` of whoever owns the folder `root`: who its commands, and installs into the worker's
/// own folders, run as.
///
/// # Errors
/// The folder cannot be looked at, or belongs to root.
pub(crate) fn user_of(root: &Path) -> Result<String, SandboxError> {
    owner(root).map(|(uid, gid)| format!("{uid}:{gid}"))
}

/// Whether this process runs as root (Linux: the effective uid in `/proc/self/status`).
pub(super) fn running_as_root() -> bool {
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

/// What no container may do, whatever its settings are.
const LOCKED_DOWN: [&str; 10] = [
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
];

/// Where a container starts and with which variables, before those of its own ways out.
const ENVIRONMENT: [&str; 14] = [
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
];

/// The arguments of a `docker run`, in the slice for sandboxes if `unit`, its file, is there.
pub(crate) fn in_slice(mut args: Vec<String>, unit: &Path) -> Vec<String> {
    if unit.exists() && !args.is_empty() {
        args.splice(1..1, ["--cgroup-parent".to_owned(), SLICE.to_owned()]);
    }
    args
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
        let mut args = self.named();
        args.extend(LOCKED_DOWN.map(str::to_owned));
        args.extend(self.limits());
        args.extend(["--network", self.docker_network()].map(str::to_owned));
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
        args.extend(self.read_only_mounts()?);
        args.extend(ENVIRONMENT.map(str::to_owned));
        args.extend(self.ways_out());
        args.push(self.image_id.clone());
        if self.egress.is_some() {
            args.extend(relay_command());
        } else {
            args.extend(["sleep", "infinity"].map(str::to_owned));
        }
        Ok(args)
    }

    /// The start of the command: how the container runs, its name, and by what it is known again.
    fn named(&self) -> Vec<String> {
        [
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
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// How many processes it may have, and how much of the memory and the processors.
    fn limits(&self) -> [String; 8] {
        [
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
        ]
        .map(str::to_owned)
    }

    /// The network as Docker calls it.
    fn docker_network(&self) -> &'static str {
        // The `proxy` network has no network either: only the relay leads out.
        match self.network {
            Network::Default => "bridge",
            Network::Disabled | Network::Sealed | Network::Proxy | Network::Unknown(_) => "none",
        }
    }

    /// The mounts of the worker's own files, which the container only reads.
    fn read_only_mounts(&self) -> Result<Vec<String>, SandboxError> {
        let mut args = Vec::new();
        let mut mount = |source: &str, target: &str| {
            args.extend(["--mount".to_owned(), format!("type=bind,source={source},target={target},readonly")]);
        };
        if let Some((git_dirs, target)) = &self.git_dirs {
            mount(mountable(git_dirs)?, target);
        }
        if let Some(tools) = &self.tools {
            mount(mountable(tools)?, STORE_DIR);
        }
        if let Some(users) = &self.users {
            mount(mountable(users)?, "/etc/passwd");
        }
        if let Some(packages) = &self.packages {
            let path = mountable(packages)?;
            for (file, target) in [(NPM_FILE, NPM_SETTINGS), (PIP_FILE, PIP_SETTINGS)] {
                mount(&format!("{path}/{file}"), target);
            }
        }
        if let Some(egress) = &self.egress {
            mount(mountable(egress)?, CONTAINER_DIR);
        }
        Ok(args)
    }

    /// The variables that lead programs to the package mirror and to the egress proxy, where there are such.
    fn ways_out(&self) -> Vec<String> {
        let mut args = Vec::new();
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
        args
    }
}

#[cfg(test)]
#[path = "run_spec_tests.rs"]
mod tests;
