//! The sandbox image: a worker with Docker that does not have it builds it by itself, from the
//! Dockerfile in its own binary ([`andaime_proto::IMAGE_FILES`]), and removes the older ones.
//!
//! One build runs at a time, in the background; [`Sandboxes::probe`] says meanwhile that the
//! worker is preparing. The image gets its name only once it passed the checks below, so whatever
//! has the name works. A build that fails is tried again, later each time.
//!
//! A new version of Andaime with the same Dockerfile builds nothing: the image gets the new name too. It keeps its id, and
//! the images with a project's packages on top are made from that one. Seen live: with each new version every worker made
//! all of them anew, some gigabytes each, while their agents waited.
//!
//! [`Sandboxes::probe`]: crate::sandbox::Sandboxes::probe

use crate::docker::Docker;
use crate::sandbox::{SandboxError, lock};
use crate::tools::LABEL_PACKAGES;
use andaime_proto::{IMAGE_FILES, sandbox_image_recipe, sandbox_image_version};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

/// How long a build may take: most of it is downloading Debian packages.
const BUILD: Duration = Duration::from_secs(1800);
/// How long each check of a new image may take.
const CHECK: Duration = Duration::from_secs(120);
/// The wait after the first failed build; it doubles with each, up to the longest.
const FIRST_RETRY: Duration = Duration::from_secs(60);
const LONGEST_RETRY: Duration = Duration::from_secs(1800);
/// An image as old as this is built anew for a new version, for what Debian mended since.
const FRESH_DAYS: i64 = 30;
/// The label with the image's title, which its Dockerfile sets.
const LABEL_TITLE: &str = "org.opencontainers.image.title";

/// The image must work the way the worker runs it: read-only, as `nobody`, with nothing allowed.
const CHECK_COMMANDS: &str = "git --version && python3 --version && python --version && \
     python3 -c 'import unittest' && python3 -m pytest --version && cc --version && curl --version && socat -V && \
     mise --version && touch /tmp/ok";
/// And the browser `browse` drives must start the same way, as the web tools' user.
const CHECK_BROWSER: &str = "command -v Xvfb >/dev/null && timeout 60 chromium --headless=new --no-sandbox \
     --disable-gpu --user-data-dir=/tmp/check --dump-dom 'data:text/html,<p>browser-ok</p>' 2>/dev/null | \
     grep -q browser-ok";

/// Where the build of the image is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Progress {
    #[default]
    NotNeeded,
    Building,
    Failed {
        why: String,
        again: Instant,
    },
}

/// Builds one image when it is missing.
#[derive(Debug)]
pub(crate) struct ImageBuilder {
    docker: Docker,
    /// The image's name.
    image: String,
    /// The worker's name: it is part of the names of the containers that check an image.
    worker: String,
    /// Where the build's files are written.
    context: PathBuf,
    progress: Mutex<Progress>,
    failures: Mutex<u32>,
}

impl ImageBuilder {
    pub(crate) fn new(docker: Docker, image: &str, worker: &str, data_dir: &Path) -> Self {
        Self {
            docker,
            image: image.to_owned(),
            worker: worker.to_owned(),
            context: data_dir.join("sandbox-image"),
            progress: Mutex::default(),
            failures: Mutex::default(),
        }
    }

    /// What there is to say while the image is missing.
    pub(crate) fn status(&self) -> String {
        match &*lock(&self.progress) {
            Progress::NotNeeded => format!("the sandbox image {} is about to be built", self.image),
            Progress::Building => format!("building the sandbox image {}, which takes some minutes", self.image),
            Progress::Failed { why, .. } => {
                format!("the sandbox image {} could not be built; the worker tries again by itself. {why}", self.image)
            }
        }
    }

    /// When the next build may start, if the last one failed.
    pub(crate) fn again_at(&self) -> Option<Instant> {
        match &*lock(&self.progress) {
            Progress::Failed { again, .. } => Some(*again),
            _ => None,
        }
    }

    /// Whether a build is running now; its build cache must not be pruned then.
    pub(crate) fn is_building(&self) -> bool {
        matches!(*lock(&self.progress), Progress::Building)
    }

    /// Marks a build as started: [`ImageBuilder::status`] says so from now on.
    pub(crate) fn begin(&self) {
        *lock(&self.progress) = Progress::Building;
    }

    /// Builds and checks the image, names it, and removes the older ones; or gives the name to one of another version
    /// that is the same. Whether it worked.
    pub(crate) async fn build(&self) -> bool {
        self.begin();
        let started = Instant::now();
        let made = if self.carry_over().await {
            Ok(())
        } else {
            tracing::info!(image = %self.image, "the sandbox image is not on this machine: building it");
            self.try_build().await
        };
        match made {
            Ok(()) => {
                tracing::info!(image = %self.image, secs = started.elapsed().as_secs(), "the sandbox image is ready");
                *lock(&self.progress) = Progress::NotNeeded;
                *lock(&self.failures) = 0;
                self.remove_older().await;
                true
            }
            Err(e) => {
                let failures = {
                    let mut failures = lock(&self.failures);
                    *failures += 1;
                    *failures
                };
                let wait = retry_after(failures);
                tracing::warn!(image = %self.image, error = %e, again_in_secs = wait.as_secs(), "could not build the sandbox image");
                *lock(&self.progress) = Progress::Failed { why: e.to_string(), again: Instant::now() + wait };
                false
            }
        }
    }

    /// Gives this image's name to one that was built from the same files for another version. Whether there was one.
    async fn carry_over(&self) -> bool {
        let Ok(found) = self.images().await else { return false };
        let Some(same) = built_before(&self.image, &found, today()) else { return false };
        let named = self.docker.run_ok("tag", &["tag".to_owned(), same.clone(), self.image.clone()]).await;
        match &named {
            Ok(_) => tracing::info!(image = %self.image, %same, "the sandbox image is the same as before"),
            Err(e) => tracing::warn!(%same, error = %e, "could not carry the sandbox image over"),
        }
        named.is_ok()
    }

    async fn try_build(&self) -> Result<(), SandboxError> {
        self.write_context().map_err(|e| SandboxError::Folder {
            path: self.context.clone(),
            problem: format!("(for building the sandbox image) cannot be written: {e}"),
        })?;
        // A name of its own until it is checked: whatever has the real one is used.
        let unchecked = format!("{}-unchecked", self.image);
        let version = sandbox_image_version(&self.image).unwrap_or(env!("CARGO_PKG_VERSION"));
        let args = build_args(&unchecked, version, &self.context);
        let ran = self.docker.run_long("build", &args, BUILD).await?;
        if !ran.ok() {
            return Err(SandboxError::Docker { what: "build", detail: ran.last_words() });
        }
        let checked = self.check(&unchecked).await;
        let named = match checked {
            Ok(()) => {
                let args = ["tag".to_owned(), unchecked.clone(), self.image.clone()];
                self.docker.run_ok("tag", &args).await.map(drop)
            }
            Err(e) => Err(e),
        };
        if let Err(e) = self.docker.remove_image(&unchecked).await {
            tracing::warn!(image = %unchecked, error = %e, "could not remove the name of an unchecked image");
        }
        named
    }

    /// Writes the files the image is built from. Docker copies their permissions, so they are
    /// readable to all, whatever the worker's own files are.
    fn write_context(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.context)?;
        for (name, text) in IMAGE_FILES {
            let path = self.context.join(name);
            std::fs::write(&path, text)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
            }
        }
        Ok(())
    }

    /// Runs what `deploy/build-sandbox-image.sh` runs in a new image.
    async fn check(&self, image: &str) -> Result<(), SandboxError> {
        for (what, user, script) in [
            ("commands do not run", "65534:65534", CHECK_COMMANDS),
            ("browser does not start", crate::sandbox::WEB_USER, CHECK_BROWSER),
        ] {
            let name = format!("andaime-check-{}-{}", self.worker, std::process::id());
            let ran = self.docker.run_long("run", &check_args(&name, image, user, script), CHECK).await;
            if ran.is_err()
                && let Err(e) = self.docker.remove(&name).await
            {
                tracing::warn!(container = %name, error = %e, "could not remove a check's container");
            }
            let ran = ran?;
            if !ran.ok() {
                return Err(SandboxError::Docker {
                    what: "build",
                    detail: format!("the image was built, but its {what}: {}", ran.last_words()),
                });
            }
        }
        Ok(())
    }

    /// Removes the older sandbox images of this machine that no container uses, but the one
    /// before this one: a worker put back to its previous version needs it at once.
    async fn remove_older(&self) {
        let found = match self.images().await {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(error = %e, "could not look for older sandbox images");
                return;
            }
        };
        for name in outdated(&self.image, &found) {
            match self.docker.remove_image(&name).await {
                Ok(()) => tracing::info!(image = %name, "removed an older sandbox image"),
                Err(e) => tracing::info!(image = %name, error = %e, "an older sandbox image stays"),
            }
        }
    }

    /// The images on this machine with the sandbox image's title.
    async fn images(&self) -> Result<Vec<Value>, SandboxError> {
        let filter = format!("label={LABEL_TITLE}={}", andaime_proto::IMAGE_NAME);
        let args = ["image", "ls", "--quiet", "--no-trunc", "--filter", &filter].map(str::to_owned);
        let mut ids = self.docker.list("image ls", &args).await?;
        ids.sort_unstable();
        ids.dedup();
        let mut found = Vec::new();
        // One at a time: an image that goes away meanwhile must not hide the others, and what
        // Docker says of many would be cut off.
        for id in ids {
            let args = ["image".to_owned(), "inspect".to_owned(), id];
            if let Ok(ran) = self.docker.run_ok("image inspect", &args).await {
                found.extend(crate::docker::parse_first(&ran.stdout));
            }
        }
        Ok(found)
    }
}

/// `docker build` arguments for an image called `name` from the files in `context`.
fn build_args(name: &str, version: &str, context: &Path) -> Vec<String> {
    [
        "build",
        "--pull",
        "--tag",
        name,
        "--label",
        &format!("andaime.sandbox.version={version}"),
        &context.display().to_string(),
    ]
    .map(str::to_owned)
    .to_vec()
}

fn check_args(name: &str, image: &str, user: &str, script: &str) -> Vec<String> {
    [
        "run",
        "--rm",
        "--init",
        "--pull",
        "never",
        "--name",
        name,
        "--read-only",
        "--tmpfs",
        "/tmp",
        "--user",
        user,
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--network",
        "none",
        "--env",
        "HOME=/tmp",
        image,
        "sh",
        "-c",
        script,
    ]
    .map(str::to_owned)
    .to_vec()
}

fn retry_after(failures: u32) -> Duration {
    FIRST_RETRY.saturating_mul(1 << failures.saturating_sub(1).min(10)).min(LONGEST_RETRY)
}

/// The day today, counted from 1970.
fn today() -> i64 {
    let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |since| since.as_secs());
    i64::try_from(secs / 86_400).unwrap_or(i64::MAX)
}

/// The day of a time such as `2026-02-01T00:00:00Z`, counted from 1970 (Howard Hinnant's `days_from_civil`).
fn day_of(time: &str) -> Option<i64> {
    let mut parts = time.split('T').next()?.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (parts.next()?.ok()?, parts.next()?.ok()?, parts.next()?.ok()?);
    let year = if month <= 2 { year - 1 } else { year };
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    Some(year.div_euclid(400) * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468)
}

/// The name of the newest image in `found` that was built from the same files as `current`, and not long before `today`.
fn built_before(current: &str, found: &[Value], today: i64) -> Option<String> {
    let recipe = sandbox_image_recipe(current)?;
    let same = |image: &Value| {
        let day = day_of(image.get("Created")?.as_str()?).filter(|day| today.saturating_sub(*day) < FRESH_DAYS)?;
        let mut names = image.get("RepoTags")?.as_array()?.iter().filter_map(Value::as_str);
        Some((day, names.find(|name| sandbox_image_recipe(name) == Some(recipe))?.to_owned()))
    };
    found.iter().filter_map(same).max().map(|(_, name)| name)
}

/// The names (ids for those without one) of the images in `found` to remove: every one of
/// `current`'s repository, or once in it and now without a name, but `current` and the newest of
/// the others that have a name. Images with a repository's packages on top are not older ones.
fn outdated(current: &str, found: &[Value]) -> Vec<String> {
    let repository = current.rsplit_once(':').map_or(current, |(repository, _)| repository);
    let mut others: Vec<(&str, Vec<&str>, &str)> = Vec::new();
    for image in found {
        let text = |pointer: &str| image.pointer(pointer).and_then(Value::as_str).unwrap_or_default();
        let label = |name: &str| image.pointer("/Config/Labels").and_then(|l| l.get(name)).and_then(Value::as_str);
        let names: Vec<&str> =
            image.get("RepoTags").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let ours = if names.is_empty() {
            label(LABEL_TITLE) == Some(repository)
        } else {
            names.iter().all(|n| n.strip_prefix(repository).is_some_and(|tag| tag.starts_with(':')))
        };
        let busy = names.iter().any(|n| *n == current || n.ends_with("-unchecked"));
        if ours && !busy && label(LABEL_PACKAGES).is_none() && !text("/Id").is_empty() {
            others.push((text("/Created"), names, text("/Id")));
        }
    }
    // Docker's times sort as text. The newest first.
    others.sort_by(|a, b| b.0.cmp(a.0));
    let before = others.iter().position(|(_, names, _)| !names.is_empty());
    others
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != before)
        .flat_map(|(_, (_, names, id))| {
            if names.is_empty() { vec![(*id).to_owned()] } else { names.iter().map(|n| (*n).to_owned()).collect() }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn image(id: &str, names: &[&str], created: &str) -> Value {
        json!({"Id": id, "RepoTags": names, "Created": created, "Config": {"Labels": {LABEL_TITLE: "andaime-sandbox"}}})
    }

    /// Seen live: with each new version every worker made the images of all projects anew.
    #[test]
    fn an_image_of_another_version_that_is_built_from_the_same_is_taken_over() {
        let now = "andaime-sandbox:0.3.0-0123456789ab";
        let today = day_of("2026-03-01T12:00:00Z").unwrap();
        let of = |found: &[Value]| built_before(now, found, today);
        let old = |name: &str, created: &str| image("sha256:x", &[name], created);
        let same = "andaime-sandbox:0.2.0-0123456789ab";
        let found = [
            old("andaime-sandbox:0.1.0-0123456789ab", "2026-02-10T00:00:00.5Z"),
            old(same, "2026-02-20T00:00:00Z"),
            old("andaime-sandbox:0.2.1-ffffffffffff", "2026-02-28T00:00:00Z"),
            old("andaime-sandbox:0.2.2-0123456789ab-unchecked", "2026-02-28T00:00:00Z"),
            image("sha256:n", &[], "2026-02-28T00:00:00Z"),
        ];
        assert_eq!(of(&found).as_deref(), Some(same), "the newest that has its name");
        assert_eq!(of(&found[2..]), None, "another recipe, one that nobody checked, and one without a name");
        assert_eq!(of(&[old(same, "2026-01-30T00:00:00Z")]), None, "it lacks what was mended in a month");
        assert_eq!(built_before("mine:1", &found, today), None);
    }

    #[test]
    fn a_day_is_counted_by_the_calendar() {
        let days = ["1970-01-01T00:00:00Z", "2000-02-29T23:59:59Z", "2000-03-01", "2026-12-29T06:30:00.123456789Z"];
        assert_eq!(days.map(|time| day_of(time).unwrap()), [0, 11_016, 11_017, 20_816]);
        assert_eq!((day_of(""), day_of("yesterday"), day_of("2026-12")), (None, None, None));
    }

    #[test]
    fn older_images_go_but_the_one_before() {
        let mut packages = image("sha256:p", &[], "2026-05-05T00:00:00Z");
        packages["Config"]["Labels"][LABEL_PACKAGES] = "w1".into();
        let found = [
            image("sha256:a", &["andaime-sandbox:0.1.0"], "2026-01-01T00:00:00Z"),
            image("sha256:b", &["andaime-sandbox:0.2.0-0123456789ab"], "2026-02-01T00:00:00Z"),
            image("sha256:c", &["andaime-sandbox:0.3.0-0123456789ab"], "2026-03-01T00:00:00Z"),
            image("sha256:d", &[], "2026-04-01T00:00:00Z"),
            image("sha256:e", &["andaime-sandbox:0.3.0-ffffffffffff-unchecked"], "2026-04-02T00:00:00Z"),
            // Someone gave it another name: it is not only ours any more.
            image("sha256:f", &["andaime-sandbox:old", "mine:1"], "2025-01-01T00:00:00Z"),
            image("sha256:g", &["andaime-sandbox-packages:1"], "2025-01-01T00:00:00Z"),
            packages,
        ];
        assert_eq!(outdated("andaime-sandbox:0.3.0-0123456789ab", &found), ["sha256:d", "andaime-sandbox:0.1.0"]);
        // A worker with an image of another name leaves these alone.
        assert!(outdated("test-image:1", &found).is_empty());
    }

    #[test]
    fn a_failed_build_waits_longer_each_time() {
        let waits: Vec<u64> = (1..=8).map(|n| retry_after(n).as_secs()).collect();
        assert_eq!(waits, [60, 120, 240, 480, 960, 1800, 1800, 1800]);
        assert_eq!(retry_after(u32::MAX), LONGEST_RETRY);
    }

    #[test]
    fn the_checks_are_those_of_the_script() {
        let script = include_str!("../../../deploy/build-sandbox-image.sh");
        for part in [
            "mise --version",
            "socat -V",
            "python3 -m pytest --version",
            "browser-ok",
            "--user 65534:65534",
            "--user 65533:65533",
        ] {
            let ours =
                format!("{CHECK_COMMANDS} {CHECK_BROWSER} --user 65534:65534 --user {}", crate::sandbox::WEB_USER);
            assert!(script.contains(part) && ours.contains(part), "{part}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_status_says_how_far_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let docker = Docker::new(dir.path().join("no-docker"));
        let builder = ImageBuilder::new(docker, "andaime-sandbox:1-0123456789ab", "w", dir.path());
        assert!(builder.status().contains("is about to be built"));
        builder.begin();
        assert!(builder.status().contains("building the sandbox image andaime-sandbox:1-0123456789ab"));
        assert!(!builder.build().await);
        let status = builder.status();
        assert!(
            status.contains("could not be built; the worker tries again") && status.contains("cannot run"),
            "{status}"
        );
        assert_eq!(builder.again_at(), Some(Instant::now() + FIRST_RETRY));
        for (name, text) in IMAGE_FILES {
            assert_eq!(std::fs::read_to_string(dir.path().join("sandbox-image").join(name)).unwrap(), text);
        }
    }
}
