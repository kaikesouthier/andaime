//! Debian packages: an image made from the sandbox image with a repository's packages on top.
//!
//! The image is named after what is in it, the base image's id and the packages, so the same list
//! is the same image, and a new base makes new ones. Docker says which are in use: it does not
//! remove an image a container was made from.

use super::Unready;
use super::container::{self, As, Job};
use super::declare::PackageRequest;
use super::install::Installer;
use super::store::{Store, read_json, records, touch, write_json};
use crate::docker::parse_first;
use crate::sandbox::SandboxError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// The repository of these images; the tag is the hash of what is in them.
const REPOSITORY: &str = "andaime-sandbox-packages";
/// The label of these images: the worker that made them.
pub(crate) const LABEL_PACKAGES: &str = "andaime.sandbox.packages";
const INSTALL: &str = include_str!("packages.sh");
/// For `docker commit`, which copies what was installed.
const COMMIT: Duration = Duration::from_secs(120);

/// An image made here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Derived {
    /// Its name.
    pub(crate) image: String,
    /// The id of the image it was made from.
    base: String,
    packages: Vec<String>,
    /// What it takes beyond its base.
    bytes: u64,
}

/// The name of the image `installer`'s worker makes for `packages`: the workers of one machine do
/// not share theirs, so none removes what another is about to use.
pub(crate) fn image_name(installer: &Installer, packages: &[PackageRequest]) -> String {
    let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    let content = format!("{}\n{}\n{}", installer.worker, installer.image, names.join("\n"));
    format!("{REPOSITORY}:{}", super::hash(&content, 12))
}

fn record(store: &Store, image: &str) -> std::path::PathBuf {
    let tag = image.rsplit_once(':').map_or(image, |(_, tag)| tag);
    store.images().join(format!("{tag}.json"))
}

/// Whether the worker made `image`, as far as its records say; it is then marked as used.
pub(crate) fn is_made(store: &Store, image: &str) -> bool {
    let record = record(store, image);
    let made = read_json::<Derived>(&record).is_some_and(|derived| derived.image == image);
    if made {
        touch(&record);
    }
    made
}

/// The image is gone, whatever its record says.
pub(crate) fn forget(store: &Store, image: &str) {
    let _ = std::fs::remove_file(record(store, image));
}

/// Makes the image for `packages`.
///
/// # Errors
/// A package does not exist, they do not go together, or they could not be downloaded.
pub(crate) async fn make(
    installer: &Installer,
    store: &Store,
    packages: &[PackageRequest],
    limit: Duration,
) -> Result<(), Unready> {
    let names: Vec<String> = packages.iter().map(|p| p.name.clone()).collect();
    let image = image_name(installer, packages);
    tracing::info!(packages = %names.join(" "), %image, "installing the Debian packages a repository declares");
    let failed =
        |e: SandboxError| Unready::unavailable(format!("the declared Debian packages could not be installed: {e}"));
    let job = Job {
        worker: &installer.worker,
        image: &installer.image,
        user: As::Installer,
        env: Vec::new(),
        folder: None,
        script: INSTALL,
        args: names.clone(),
        keep: true,
    };
    let done = container::run(&installer.docker, &job, installer.host_cpus, limit).await.map_err(failed)?;
    let made = match done.ran.code {
        Some(0) => commit(installer, &done.name, &image).await.map_err(failed),
        code => Err(refused(code, &done.ran.stdout, &done.ran.last_words(), packages)),
    };
    if let Err(e) = installer.docker.remove(&done.name).await {
        tracing::warn!(container = %done.name, error = %e, "could not remove an install's container");
    }
    made?;
    let bytes = size(installer, &image).await.saturating_sub(size(installer, &installer.image).await);
    let derived = Derived { image: image.clone(), base: installer.image.clone(), packages: names, bytes };
    write_json(&record(store, &image), &derived)
        .map_err(|e| Unready::unavailable(format!("the image of the declared packages cannot be recorded: {e}")))
}

/// Makes the image `image` of the container, with the sandbox image's own user and command.
async fn commit(installer: &Installer, container: &str, image: &str) -> Result<(), SandboxError> {
    let args = commit_args(&installer.worker, container, image);
    let ran = installer.docker.run("commit", &args, COMMIT).await?;
    if ran.ok() { Ok(()) } else { Err(SandboxError::Docker { what: "commit", detail: ran.detail() }) }
}

fn commit_args(worker: &str, container: &str, image: &str) -> Vec<String> {
    [
        "commit",
        "--change",
        "USER 1000:1000",
        "--change",
        "WORKDIR /work",
        "--change",
        "CMD [\"sleep\", \"infinity\"]",
        "--change",
        &format!("LABEL {LABEL_PACKAGES}={worker}"),
        container,
        image,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// The image's size in bytes; 0 when Docker does not say.
async fn size(installer: &Installer, image: &str) -> u64 {
    let args = ["image", "inspect", image].map(str::to_owned);
    let inspected = installer.docker.run_ok("image inspect", &args).await.ok();
    inspected.and_then(|ran| parse_first(&ran.stdout)).and_then(|v| v.get("Size").and_then(Value::as_u64)).unwrap_or(0)
}

/// What a failed `packages.sh` means.
fn refused(code: Option<i32>, printed: &str, said: &str, packages: &[PackageRequest]) -> Unready {
    match code {
        Some(3) => {
            let problems: Vec<String> = printed
                .lines()
                .filter_map(|line| {
                    let mut words = line.strip_prefix("missing ")?.split_whitespace();
                    let name = words.next()?;
                    let near: Vec<String> = words.map(|w| format!("`{w}`")).collect();
                    let near = if near.is_empty() { String::new() } else { format!("; there are {}", near.join(", ")) };
                    let request = packages.iter().find(|p| p.name == name)?;
                    let problem = format!("Debian 13 (trixie) has no package `{name}`{near}");
                    Some(request.place.mistake(problem).to_string())
                })
                .collect();
            Unready::invalid(problems.join("\n"))
        }
        Some(5) => Unready::invalid(format!("the packages in Aptfile cannot be installed: {said}")),
        _ => Unready::unavailable(format!("the declared Debian packages could not be downloaded: {said}")),
    }
}

/// Removes the images made from another base than the current one, and then those used longest ago
/// until the rest takes at most `limit` bytes. One that a container uses stays: Docker says so.
pub(crate) async fn trim(installer: &Installer, store: &Store, limit: u64) {
    let mut made: Vec<(_, Derived)> = match records(&store.images()) {
        Ok(made) => made,
        Err(e) => {
            tracing::warn!(error = %e, "could not list the images of declared packages");
            return;
        }
    };
    made.sort_by_key(|(used, _)| *used);
    let mut total: u64 = made.iter().map(|(_, derived)| derived.bytes).sum();
    for (_, derived) in made {
        if derived.base == installer.image && total <= limit {
            continue;
        }
        match installer.docker.remove_image(&derived.image).await {
            Ok(()) => {
                forget(store, &derived.image);
                total = total.saturating_sub(derived.bytes);
                tracing::info!(image = %derived.image, packages = %derived.packages.join(" "), "removed an image of declared packages");
            }
            Err(e) => tracing::debug!(image = %derived.image, error = %e, "an image of declared packages stays"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::declare::Place;
    use super::*;
    use crate::docker::Docker;

    fn packages(names: &[&str]) -> Vec<PackageRequest> {
        let place = |line| Place { file: "Aptfile", line };
        names.iter().enumerate().map(|(i, n)| PackageRequest { name: (*n).into(), place: place(i + 1) }).collect()
    }

    fn installer(worker: &str, image: &str) -> Installer {
        Installer {
            docker: Docker { bin: "docker".into(), socket: None },
            worker: worker.into(),
            host_cpus: 4,
            image: image.into(),
            user: "1000:1000".into(),
        }
    }

    #[test]
    fn an_image_is_named_after_all_that_is_in_it() {
        let name = image_name(&installer("w", "sha256:a"), &packages(&["ffmpeg", "jq"]));
        assert!(name.starts_with("andaime-sandbox-packages:") && name.len() == "andaime-sandbox-packages:".len() + 24);
        assert_eq!(name, image_name(&installer("w", "sha256:a"), &packages(&["ffmpeg", "jq"])));
        for other in [
            image_name(&installer("w", "sha256:b"), &packages(&["ffmpeg", "jq"])),
            image_name(&installer("v", "sha256:a"), &packages(&["ffmpeg", "jq"])),
            image_name(&installer("w", "sha256:a"), &packages(&["ffmpeg"])),
        ] {
            assert_ne!(name, other);
        }
    }

    #[test]
    fn the_image_runs_as_the_sandbox_image_does() {
        let line = commit_args("w1", "c", "i:t").join(" ");
        assert!(
            line.contains("--change USER 1000:1000")
                && line.ends_with("--change LABEL andaime.sandbox.packages=w1 c i:t")
        );
    }

    #[test]
    fn a_missing_package_names_its_line_and_what_is_like_it() {
        let asked = packages(&["jq", "postgres"]);
        let said = refused(Some(3), "missing postgres postgresql postgresql-17 \n", "", &asked);
        assert_eq!(
            said,
            Unready::Invalid(
                "Aptfile, line 2: Debian 13 (trixie) has no package `postgres`; there are `postgresql`, `postgresql-17`"
                    .into()
            )
        );
        assert!(matches!(refused(Some(5), "", "held broken packages", &asked), Unready::Invalid(_)));
        assert!(matches!(refused(Some(4), "", "Temporary failure resolving", &asked), Unready::Unavailable(_)));
        assert!(matches!(refused(Some(137), "", "exit code 137", &asked), Unready::Unavailable(_)));
        assert!(matches!(refused(None, "", "killed by a signal", &asked), Unready::Unavailable(_)));
    }

    #[test]
    fn a_made_image_is_known_until_it_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.open().unwrap();
        let image = "andaime-sandbox-packages:0123";
        assert!(!is_made(&store, image));
        let derived = Derived { image: image.into(), base: "sha256:a".into(), packages: vec!["jq".into()], bytes: 1 };
        write_json(&record(&store, image), &derived).unwrap();
        assert!(is_made(&store, image));
        forget(&store, image);
        assert!(!is_made(&store, image));
    }
}
