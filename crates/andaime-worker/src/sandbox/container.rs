//! An agent's container: used again, or made anew when it stopped or its settings changed.

use super::folder::{folder_id, owner};
use super::run_spec::{RunSpec, SLICE_UNIT, goes_first, in_slice};
use super::{
    INIT_USER, LABEL_SPEC, LABEL_WORKER, MAX_SANDBOXES, MIRROR_AGAIN, MIRROR_WITHIN, READ_ONLY_LABEL, RELAY_LABEL,
    Running, SandboxError, Sandboxes, USERS_DIR, lock,
};
use crate::docker::{QUICK, parse_first};
use andaime_proto::{Network, Sandbox, SandboxCaps};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::Instant;

/// For `docker run`.
const CREATE: Duration = Duration::from_secs(120);
/// How much later than a container's end Docker may say that its memory had run out.
const OOM_NEWS: Duration = Duration::from_secs(1);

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

impl Sandboxes {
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

    /// Why `container`, `found` stopped, did.
    pub(super) async fn why_stopped(&self, container: &str, found: Option<Found>) -> Stopped {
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
    pub(super) async fn create(&self, spec: &RunSpec) -> Result<(), SandboxError> {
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
    pub(super) async fn container(&self, container: &str) -> Result<Option<Found>, SandboxError> {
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
pub(super) struct Found {
    pub(super) running: bool,
    /// Whether the kernel killed a process in it for using up its memory, since it started.
    out_of_memory: bool,
    worker: String,
    spec: String,
}

/// The list of users `listed` with one more who has `uid`. `None` if it has one, or is no such list.
pub(super) fn with_user(listed: &str, uid: u32, gid: u32) -> Option<String> {
    let users: Vec<Vec<&str>> = listed.lines().map(|line| line.split(':').collect()).collect();
    let has = |id: &str| users.iter().any(|user| user.len() == 7 && user.get(2) == Some(&id));
    if !has("0") || has(&uid.to_string()) {
        return None;
    }
    let name = if users.iter().any(|user| user.first() == Some(&"agent")) { "builder" } else { "agent" };
    Some(format!("{}\n{name}:x:{uid}:{gid}::/tmp:/bin/bash\n", listed.trim_end()))
}
