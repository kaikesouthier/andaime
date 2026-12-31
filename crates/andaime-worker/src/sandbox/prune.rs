//! Docker disk hygiene: stopped containers, dangling images and build cache that nothing uses.
//!
//! A worker that builds a new sandbox image with each version, and makes images with declared
//! packages, kept every build layer for ever. Seen live: 7.6 GB of images and build cache on a
//! 148 GB disk. The prunes below only remove what Docker says is unused: stopped containers of
//! this worker, dangling (untagged) images, and build cache. A build running now is left alone.

use super::{LABEL_WORKER, Sandboxes};
use crate::tools::LABEL_INSTALL;
use crate::tools::{IMAGES_LIMIT, STORE_LIMIT};
use std::time::Duration;

/// A prune may take a while on a busy disk, but not minutes.
const PRUNE: Duration = Duration::from_secs(120);

/// What one Docker prune ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DockerPruned {
    pub(crate) commands: u32,
    pub(crate) failed: u32,
}

/// The `docker ... prune` commands for the worker `worker`. Normal prunes leave images and cache
/// made in the last day (a week for build cache); `aggressive` removes all unused cache and
/// dangling images.
fn prune_commands(worker: &str, aggressive: bool) -> Vec<Vec<String>> {
    let container = |label: &str| {
        [
            "container".to_owned(),
            "prune".to_owned(),
            "-f".to_owned(),
            "--filter".to_owned(),
            format!("label={label}={worker}"),
        ]
        .to_vec()
    };
    let mut commands = vec![container(LABEL_WORKER), container(LABEL_INSTALL)];
    let mut images = vec!["image".to_owned(), "prune".to_owned(), "-f".to_owned()];
    if !aggressive {
        images.extend(["--filter".to_owned(), "until=24h".to_owned()]);
    }
    commands.push(images);
    let mut builder = vec!["builder".to_owned(), "prune".to_owned(), "-f".to_owned()];
    if !aggressive {
        builder.extend(["--filter".to_owned(), "until=168h".to_owned()]);
    }
    commands.push(builder);
    commands
}

impl Sandboxes {
    /// Removes stopped containers of this worker, dangling images and unused build cache. The
    /// image builder's cache is skipped while an image is being built.
    pub(crate) async fn prune_docker(&self, aggressive: bool) -> DockerPruned {
        let mut pruned = DockerPruned::default();
        let commands = prune_commands(&self.settings.worker, aggressive);
        let count = commands.len();
        for (n, args) in commands.into_iter().enumerate() {
            if n + 1 == count && self.builder.is_building() {
                continue;
            }
            match self.docker.run_long("prune", &args, PRUNE).await {
                Ok(ran) if ran.ok() => {
                    pruned.commands = pruned.commands.saturating_add(1);
                    tracing::debug!(args = %args.join(" "), "docker prune ran");
                }
                Ok(ran) => {
                    pruned.failed = pruned.failed.saturating_add(1);
                    tracing::debug!(args = %args.join(" "), detail = %ran.detail(), "docker prune was refused");
                }
                Err(e) => {
                    pruned.failed = pruned.failed.saturating_add(1);
                    tracing::debug!(args = %args.join(" "), error = %e, "docker prune could not run");
                }
            }
        }
        pruned
    }

    /// Keeps the declared tool store and package images within their limits, lower while the
    /// disk is short. Without Docker's image id only the tool store is trimmed.
    pub(crate) async fn trim_storage(&self, aggressive: bool) {
        let store_limit = if aggressive { STORE_LIMIT / 4 } else { STORE_LIMIT };
        let images_limit = if aggressive { IMAGES_LIMIT / 4 } else { IMAGES_LIMIT };
        let base = match self.image(&self.settings.image).await {
            Ok(image) => Some(crate::tools::Base { name: self.settings.image.clone(), id: image.id }),
            Err(_) => None,
        };
        let installer = base.as_ref().map(|base| self.tools.installer(base, "1000:1000"));
        self.tools.trim_to(installer.as_ref(), store_limit, images_limit).await;
    }
}

#[cfg(all(test, unix))]
impl Sandboxes {
    pub(super) fn set_building_for_tests(&self) {
        self.builder.begin();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unused_containers_images_and_cache_of_this_worker_are_pruned() {
        let normal = prune_commands("w-01", false);
        let flat: Vec<String> = normal.iter().map(|c| c.join(" ")).collect();
        assert_eq!(
            flat,
            [
                "container prune -f --filter label=andaime.worker=w-01",
                "container prune -f --filter label=andaime.install=w-01",
                "image prune -f --filter until=24h",
                "builder prune -f --filter until=168h",
            ]
        );
        let hard: Vec<String> = prune_commands("w-02", true).iter().map(|c| c.join(" ")).collect();
        assert_eq!(hard[2], "image prune -f");
        assert_eq!(hard[3], "builder prune -f", "all unused build cache under pressure");
        for c in prune_commands("w-01", false) {
            let line = c.join(" ");
            assert!(!line.contains(" -a") && !line.contains("--all") && !line.contains("volume"), "{line}");
        }
    }

    #[cfg(unix)]
    const PRUNE_DOCKER: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >>"$d/calls"
case "$1 $2" in
  "container prune"|"image prune"|"builder prune") echo "Total reclaimed space: 1MB" ;;
esac
"#;

    #[cfg(unix)]
    fn fake_docker_runs(dir: &std::path::Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(dir).unwrap().uid() != 0
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_runs_the_decided_commands_and_skips_cache_while_building() {
        use crate::sandbox::SandboxSettings;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        if !fake_docker_runs(dir.path()) {
            return;
        }
        let docker = dir.path().join("docker");
        std::fs::write(&docker, PRUNE_DOCKER).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let settings = SandboxSettings { docker, ..SandboxSettings::new("w-01") };
        let sb = Sandboxes::new(settings, &std::fs::canonicalize(&ws).unwrap(), &dir.path().join("data"));
        let pruned = sb.prune_docker(false).await;
        assert_eq!((pruned.commands, pruned.failed), (4, 0), "{pruned:?}");
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 4, "{calls}");
        assert!(calls.lines().any(|l| l == "container prune -f --filter label=andaime.worker=w-01"), "{calls}");
        assert!(calls.lines().any(|l| l == "builder prune -f --filter until=168h"), "{calls}");
        // While the image builder runs its cache is not pruned.
        sb.set_building_for_tests();
        let pruned = sb.prune_docker(true).await;
        assert_eq!(pruned.commands, 3, "the builder prune is skipped");
    }
}
