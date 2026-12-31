//! The tools a repository declares: read from its files, installed once per worker, and given to
//! every command that runs in one of its checkouts, an agent's or the merge gate's.
//!
//! - [`call`] decides, call by call, what a command gets and whether something is missing.
//! - [`declare`] reads what a checkout's root declares: language tools and Debian packages.
//! - [`install`] puts a language tool into the [`store`], which sandboxes mount read-only.
//! - [`packages`] makes an image with Debian packages on top of the sandbox image.
//! - [`container`] runs both in throw-away containers that see no repository.
//!
//! A repository's files are written by people and models nobody vouches for. They are read as
//! data, by the worker, without following links; what they may ask for is a tool by its name and
//! version, and nothing they say reaches a shell, a Docker option or mise unchecked. What is
//! installed depends on the name and version alone, never on who asked, so one project cannot
//! change what another gets.
//!
//! An install is shared by everyone who waits for it and goes on when they stop waiting. When a
//! declaration cannot be met the command does not run, and the reason says whether its author must
//! fix it ([`Unready::Invalid`]) or not ([`Unready::Unavailable`]).

mod call;
mod container;
mod declare;
mod flight;
mod install;
mod packages;
mod store;

pub(crate) use call::{Need, Start, cut_short, not_run, with_metadata, with_tools};
pub(crate) use container::LABEL_INSTALL;
pub(crate) use packages::LABEL_PACKAGES;
pub(crate) use store::STORE_DIR;

use self::declare::{Declared, MAX_FILE, Mistake};
use self::flight::Flights;
use self::install::Installer;
use self::store::{Lease, Store, Unit, Wanted};
use crate::docker::Docker;
use crate::sandbox::lock;
use andaime_tools::PathGuard;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// How long an install may take.
pub(crate) const INSTALL_LIMIT: Duration = Duration::from_secs(600);
/// What the installed tools, and the images with declared packages, may take on the disk.
pub(crate) const STORE_LIMIT: u64 = 20 << 30;
pub(crate) const IMAGES_LIMIT: u64 = 10 << 30;
/// Installs that run at once.
const INSTALLS: usize = 3;
/// How long a failure answers for the same declaration without another try: a mistake stays one
/// for a while, a network comes back.
const INVALID_FOR: Duration = Duration::from_secs(300);
const UNAVAILABLE_FOR: Duration = Duration::from_secs(20);
/// Tries at an install that fails for a reason that may pass, and the wait before each but the
/// first.
const TRIES: u32 = 3;
const TRY_AGAIN: Duration = Duration::from_secs(3);
/// The `PATH` of the sandbox image.
const BASE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The tools of the worker whose commands get what the repository declares.
const TOOLS_WITH_COMMANDS: [&str; 4] = ["shell", "test", "env", "look"];

/// Whether calls of the tool `name` run commands of the repository.
pub(crate) fn wants_tools(name: &str) -> bool {
    TOOLS_WITH_COMMANDS.contains(&name)
}

/// Why the declared tools are not there. The message is for whoever wrote the declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unready {
    /// The declaration is wrong: its author must fix it.
    Invalid(String),
    /// The network or Docker failed: worth trying again, or on another worker.
    Unavailable(String),
}

impl Unready {
    fn invalid(why: impl Into<String>) -> Self {
        Self::Invalid(why.into())
    }

    fn unavailable(why: impl Into<String>) -> Self {
        Self::Unavailable(why.into())
    }

    /// The word for it in a result's `metadata.environment`.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid",
            Self::Unavailable(_) => "unavailable",
        }
    }
}

impl From<Mistake> for Unready {
    fn from(mistake: Mistake) -> Self {
        Self::Invalid(mistake.to_string())
    }
}

impl fmt::Display for Unready {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(
                f,
                "the command did not run: the tools this repository declares are not right.\n{why}\nCorrect the \
                 file and run the command again."
            ),
            Self::Unavailable(why) => write!(
                f,
                "the command did not run: the tools this repository declares are not there.\n{why}\nThis is not a \
                 mistake in the repository; try again in a moment."
            ),
        }
    }
}

/// What a command runs with: the declared tools, ready to use.
#[derive(Debug)]
pub(crate) struct Environment {
    /// The version of each declared tool, the first of several.
    pub(crate) tools: BTreeMap<String, String>,
    pub(crate) packages: Vec<String>,
    /// Variables for the command, the `PATH` among them.
    pub(crate) env: Vec<(String, String)>,
    /// The image with the declared packages, if there are any.
    pub(crate) image: Option<String>,
    /// The same for the same image, tools and packages.
    pub(crate) digest: String,
    /// Keeps the tools from being removed meanwhile.
    _lease: Option<Lease>,
}

impl Environment {
    /// What is in it, for the model.
    pub(crate) fn listed(&self) -> Vec<String> {
        let tools = self.tools.iter().map(|(tool, version)| format!("{tool} {version}"));
        tools.chain(self.packages.iter().map(|package| format!("{package} (Debian package)"))).collect()
    }
}

/// What a repository declares, read and checked.
#[derive(Clone, Debug)]
pub(crate) struct Declaration {
    declared: Arc<Declared>,
}

impl Declaration {
    /// Whether nothing is declared: the command then runs as if this module did not exist.
    pub(crate) fn is_empty(&self) -> bool {
        self.declared.is_empty()
    }

    /// The same for repositories that declare the same.
    fn key(&self) -> String {
        let mut text = String::new();
        for request in &self.declared.tools {
            text.push_str(&request.key());
            text.push('\n');
        }
        hash(&text, 16)
    }
}

/// The tools of one worker.
#[derive(Debug)]
pub(crate) struct Tools {
    docker: Docker,
    worker: String,
    host_cpus: u32,
    store: Store,
    /// Installs of whole declarations, of single tools, and of package lists.
    sets: Flights<Result<(), Unready>>,
    units: Flights<Result<(), Unready>>,
    images: Flights<Result<(), Unready>>,
    /// Declarations that failed lately.
    failed: Mutex<HashMap<String, (Instant, Unready)>>,
    /// What each sealed checkout declared when its first sealed call came.
    sealed: Mutex<HashMap<PathBuf, Declaration>>,
    slots: Semaphore,
}

/// The sandbox image a declaration is met with.
#[derive(Clone, Debug)]
pub(crate) struct Base {
    pub(crate) name: String,
    pub(crate) id: String,
}

impl Tools {
    pub(crate) fn new(docker: Docker, worker: &str, host_cpus: u32, data_dir: &Path) -> Self {
        Self {
            docker,
            worker: worker.to_owned(),
            host_cpus,
            store: Store::new(data_dir),
            sets: Flights::default(),
            units: Flights::default(),
            images: Flights::default(),
            failed: Mutex::default(),
            sealed: Mutex::default(),
            slots: Semaphore::new(INSTALLS),
        }
    }

    /// For when the worker starts: clears what installs of an earlier run left.
    pub(crate) async fn reset(&self) {
        if let Err(e) = self.store.open() {
            tracing::warn!(error = %e, "could not prepare the folder of the declared tools");
        }
        if let Err(e) = container::remove_leftovers(&self.docker, &self.worker).await {
            tracing::debug!(error = %e, "could not look for the containers of earlier installs");
        }
    }

    /// The folder sandboxes mount read-only at [`STORE_DIR`], made if missing.
    ///
    /// # Errors
    /// It cannot be made.
    pub(crate) fn store_dir(&self) -> std::io::Result<PathBuf> {
        self.store.make_folders()?;
        Ok(self.store.units())
    }

    /// Reads what the checkout at `root` declares. `guard` confines the caller to the folder of
    /// its agent or gate checkout; no link is followed.
    ///
    /// # Errors
    /// [`Unready::Invalid`]: a declaration is wrong.
    pub(crate) fn read(guard: &PathGuard, root: &Path) -> Result<Declaration, Unready> {
        let declared = declare::read(|name| root_file(guard, root, name))?;
        Ok(Declaration { declared: Arc::new(declared) })
    }

    /// The declaration's environment on `base`, if everything it needs is installed.
    pub(crate) fn ready(&self, declaration: &Declaration, base: &Base, user: &str) -> Option<Environment> {
        let declared = &declaration.declared;
        let (units, lease) = if declared.tools.is_empty() {
            (Vec::new(), None)
        } else {
            let tools = self.store.settled(&declaration.key())?;
            let (units, lease) = self.store.lease(&tools).ok()?;
            (units, Some(lease))
        };
        let image = if declared.packages.is_empty() {
            None
        } else {
            let image = packages::image_name(&self.installer(base, user), &declared.packages);
            Some(image).filter(|image| packages::is_made(&self.store, image)).map(Some)?
        };
        let packages: Vec<String> = declared.packages.iter().map(|p| p.name.clone()).collect();
        Some(Environment {
            tools: units.iter().rev().map(|u| (u.tool.clone(), u.version.clone())).collect(),
            digest: digest(&base.name, &units, &packages),
            env: variables(&units),
            packages,
            image,
            _lease: lease,
        })
    }

    /// The digest of a command that runs in `base` with nothing declared.
    pub(crate) fn bare_digest(base: &str) -> String {
        digest(base, &[], &[])
    }

    /// An image [`Tools::ready`] named is not there: it is made again when next needed.
    pub(crate) fn forget_image(&self, image: &str) {
        packages::forget(&self.store, image);
    }

    /// Installs what the declaration needs and is not there, together with everyone else who
    /// wants the same. Letting go of the result does not stop the install.
    ///
    /// # Errors
    /// Why it cannot be met.
    pub(crate) async fn prepare(
        self: &Arc<Self>,
        declaration: &Declaration,
        base: &Base,
        user: &str,
    ) -> Result<(), Unready> {
        let installer = self.installer(base, user);
        let names: Vec<&str> = declaration.declared.packages.iter().map(|p| p.name.as_str()).collect();
        let key = hash(&format!("{}\n{}\n{}", declaration.key(), base.id, names.join("\n")), 16);
        if let Some(failure) = self.failed_lately(&key) {
            return Err(failure);
        }
        let waiter = self.sets.join(&key, || {
            let (tools, declaration, key) = (Arc::clone(self), declaration.clone(), key.clone());
            async move {
                let done = match tokio::time::timeout(INSTALL_LIMIT, tools.install(&declaration, &installer)).await {
                    Ok(done) => done,
                    Err(_) => Err(Unready::unavailable(format!(
                        "installing them took longer than {} minutes",
                        INSTALL_LIMIT.as_secs() / 60
                    ))),
                };
                match &done {
                    Ok(()) => tools.trim(&installer).await,
                    Err(e) => {
                        tracing::warn!(kind = e.kind(), error = %e, "the tools a repository declares are not there");
                        lock(&tools.failed).insert(key, (Instant::now(), e.clone()));
                    }
                }
                done
            }
        });
        waiter.done().await.unwrap_or_else(|| Err(Unready::unavailable("the install ended without a result")))
    }

    pub(crate) fn installer(&self, base: &Base, user: &str) -> Installer {
        Installer {
            docker: self.docker.clone(),
            worker: self.worker.clone(),
            host_cpus: self.host_cpus,
            image: base.id.clone(),
            user: user.to_owned(),
        }
    }

    /// The failure of the same declaration, if it is so recent that another try would be the same.
    fn failed_lately(&self, key: &str) -> Option<Unready> {
        let mut failed = lock(&self.failed);
        failed.retain(|_, (at, failure)| {
            let counts = match failure {
                Unready::Invalid(_) => INVALID_FOR,
                Unready::Unavailable(_) => UNAVAILABLE_FOR,
            };
            at.elapsed() < counts
        });
        failed.get(key).map(|(_, failure)| failure.clone())
    }

    /// Installs the language tools and the packages side by side.
    async fn install(self: &Arc<Self>, declaration: &Declaration, installer: &Installer) -> Result<(), Unready> {
        self.store
            .make_folders()
            .map_err(|e| Unready::unavailable(format!("the folder of the declared tools cannot be made: {e}")))?;
        let (tools, packages) =
            tokio::join!(self.install_tools(declaration, installer), self.install_packages(declaration, installer));
        // A mistake is worth more than a failure that may pass.
        match (tools, packages) {
            (Err(mistake @ Unready::Invalid(_)), _) => Err(mistake),
            (tools, packages) => packages.and(tools),
        }
    }

    async fn install_tools(self: &Arc<Self>, declaration: &Declaration, installer: &Installer) -> Result<(), Unready> {
        let requests = &declaration.declared.tools;
        if requests.is_empty() {
            return Ok(());
        }
        let key = declaration.key();
        let wanted = if let Some(wanted) = self.store.settled(&key) {
            wanted
        } else {
            let wanted = self.again(|| installer.resolve(requests)).await?;
            self.store
                .settle(&key, wanted.clone())
                .map_err(|e| Unready::unavailable(format!("the declared tools cannot be recorded: {e}")))?;
            wanted
        };
        let missing: Vec<Wanted> =
            wanted.into_iter().filter(|w| self.store.lease(std::slice::from_ref(w)).is_err()).collect();
        let installs = missing.into_iter().map(|wanted| {
            let waiter = self.units.join(&wanted.unit_name(), || {
                let (tools, installer) = (Arc::clone(self), installer.clone());
                async move { tools.again(|| installer.install(&tools.store, &wanted, INSTALL_LIMIT)).await }
            });
            async move {
                waiter.done().await.unwrap_or_else(|| Err(Unready::unavailable("an install ended without a result")))
            }
        });
        futures::future::join_all(installs).await.into_iter().collect()
    }

    async fn install_packages(
        self: &Arc<Self>,
        declaration: &Declaration,
        installer: &Installer,
    ) -> Result<(), Unready> {
        let packages = &declaration.declared.packages;
        if packages.is_empty() {
            return Ok(());
        }
        let image = packages::image_name(installer, packages);
        if packages::is_made(&self.store, &image) {
            return Ok(());
        }
        let waiter = self.images.join(&image, || {
            let (tools, installer, packages) = (Arc::clone(self), installer.clone(), packages.clone());
            async move { tools.again(|| packages::make(&installer, &tools.store, &packages, INSTALL_LIMIT)).await }
        });
        waiter.done().await.unwrap_or_else(|| Err(Unready::unavailable("an install ended without a result")))
    }

    /// Runs `work`, one of [`INSTALLS`] at a time, again when it fails for a reason that may pass.
    async fn again<T, F: Future<Output = Result<T, Unready>>>(&self, work: impl Fn() -> F) -> Result<T, Unready> {
        let mut tries = 1;
        loop {
            let slot = self.slots.acquire().await;
            let done = work().await;
            drop(slot);
            match done {
                Err(Unready::Unavailable(why)) if tries < TRIES => {
                    tracing::info!(%why, "an install failed; trying again");
                    tokio::time::sleep(TRY_AGAIN * tries).await;
                    tries += 1;
                }
                done => return done,
            }
        }
    }

    /// Keeps the store and the images within their limits.
    async fn trim(&self, installer: &Installer) {
        self.trim_to(Some(installer), STORE_LIMIT, IMAGES_LIMIT).await;
    }

    /// Keeps the store within `store_limit` bytes and, when the base image is known, the derived
    /// package images within `images_limit`. The least recently used go first, never one in use.
    pub(crate) async fn trim_to(&self, installer: Option<&Installer>, store_limit: u64, images_limit: u64) {
        match self.store.trim(store_limit) {
            Ok(removed) if removed.is_empty() => {}
            Ok(removed) => tracing::info!(tools = %removed.join(" "), "removed tools that were not used for long"),
            Err(e) => tracing::warn!(error = %e, "could not remove tools that were not used for long"),
        }
        if let Some(installer) = installer {
            packages::trim(installer, &self.store, images_limit).await;
        }
    }
}

/// The text of the file `name` at the root of a checkout, `None` when there is none.
fn root_file(guard: &PathGuard, root: &Path, name: &'static str) -> Result<Option<String>, Mistake> {
    let mistake = |problem: String| Mistake { file: name.to_owned(), line: None, problem };
    let read = andaime_tools::read_start(guard, &root.join(name), MAX_FILE).map_err(|e| mistake(e.to_string()))?;
    let Some((mut bytes, whole)) = read else { return Ok(None) };
    if !whole {
        match name {
            // What is asked of these is near the top, if it is there; they grow for other reasons.
            "go.mod" => bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').unwrap_or(0)),
            "package.json" => return Ok(None),
            _ => return Err(mistake(format!("it is longer than {} KB", MAX_FILE / 1024))),
        }
    }
    String::from_utf8(bytes).map(Some).map_err(|_| mistake("it is not text in UTF-8".to_owned()))
}

/// Where each tool may write, since the store is read-only: below the sandbox's `/tmp`.
fn writable(tool: &str) -> (&'static [(&'static str, &'static str)], &'static [&'static str]) {
    match tool {
        "node" | "npm" | "pnpm" | "yarn" | "bun" => (
            &[("NPM_CONFIG_PREFIX", "/tmp/.npm-global"), ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0")],
            &["/tmp/.npm-global/bin"],
        ),
        "rust" => (&[("CARGO_HOME", "/tmp/.cargo")], &["/tmp/.cargo/bin"]),
        "go" => (&[("GOPATH", "/tmp/go")], &["/tmp/go/bin"]),
        "ruby" => (&[("GEM_HOME", "/tmp/.gem"), ("BUNDLE_USER_HOME", "/tmp/.bundle")], &["/tmp/.gem/bin"]),
        "deno" => (&[("DENO_INSTALL_ROOT", "/tmp/.deno")], &["/tmp/.deno/bin"]),
        "java" | "maven" | "gradle" => {
            (&[("GRADLE_USER_HOME", "/tmp/.gradle"), ("MAVEN_OPTS", "-Duser.home=/tmp")], &[])
        }
        "dotnet" => (
            &[("DOTNET_CLI_HOME", "/tmp"), ("DOTNET_CLI_TELEMETRY_OPTOUT", "1"), ("DOTNET_NOLOGO", "1")],
            &["/tmp/.dotnet/tools"],
        ),
        _ => (&[], &[]),
    }
}

/// The variables for commands that use `units`: what each needs, places to write, and a `PATH`
/// with what a command installed for itself first, then the units, then the image's own.
fn variables(units: &[Unit]) -> Vec<(String, String)> {
    if units.is_empty() {
        return Vec::new();
    }
    let mut env = BTreeMap::new();
    let mut own = vec!["/tmp/.local/bin"];
    // The first version of a tool is the one that counts.
    for unit in units.iter().rev() {
        env.extend(unit.env.clone());
        let (variables, folders) = writable(&unit.tool);
        env.extend(variables.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())));
        for folder in folders {
            if !own.contains(folder) {
                own.push(folder);
            }
        }
    }
    // Node brings an npm of its own, which a declared one replaces.
    let (first, rest): (Vec<&Unit>, Vec<&Unit>) = units.iter().partition(|u| u.tool == "npm");
    let tools = first.into_iter().chain(rest).flat_map(|u| u.path.iter().map(String::as_str));
    let path: Vec<&str> = own.into_iter().chain(tools).chain([BASE_PATH]).collect();
    env.insert("PATH".to_owned(), path.join(":"));
    env.into_iter().collect()
}

/// The digest of an environment: of the image's name, which says what is in it, and of the tools
/// and packages on top.
fn digest(base: &str, units: &[Unit], packages: &[String]) -> String {
    let mut text = format!("environment 1\n{base}\n");
    for unit in units {
        text.push_str(&unit.name);
        text.push('\n');
    }
    for package in packages {
        text.push_str(package);
        text.push('\n');
    }
    hash(&text, 16)
}

/// The first `bytes` bytes of the SHA-256 of `text`, in hexadecimal.
fn hash(text: &str, bytes: usize) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(text.as_bytes()).iter().take(bytes).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
