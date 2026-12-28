//! The throw-away containers tools and packages are installed in. They are the worker's own: no
//! file of any repository is in one, and what a repository declares reaches it only as checked
//! arguments of a fixed script.

use crate::docker::{Docker, Ran};
use crate::sandbox::{SLICE_UNIT, SandboxError, in_slice};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The label of these containers, with the worker's name: what a worker that starts finds and
/// removes of the one before.
pub(crate) const LABEL_INSTALL: &str = "andaime.install";
/// What an install may use.
const MEMORY_MB: u32 = 4096;
const CPUS: u32 = 4;
const PIDS: u32 = 2048;

/// Who runs in the container, and with what power.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum As {
    /// The worker's user (`uid:gid`), with a read-only root and no capability at all.
    Worker(String),
    /// Root with what `dpkg` needs to unpack and configure packages, and nothing else.
    Installer,
}

/// The capabilities of [`As::Installer`]: to own files as others do, and to become the users
/// `apt` and the packages' own scripts run programs as.
const INSTALLER_CAPS: [&str; 7] = ["CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID"];

/// One run of a fixed script.
#[derive(Clone, Debug)]
pub(crate) struct Job<'a> {
    pub(crate) worker: &'a str,
    /// The image's id.
    pub(crate) image: &'a str,
    pub(crate) user: As,
    pub(crate) env: Vec<(&'a str, String)>,
    /// A folder of the worker, and where the script finds it, to write to.
    pub(crate) folder: Option<(PathBuf, String)>,
    pub(crate) script: &'static str,
    pub(crate) args: Vec<String>,
    /// Keep the container when the script has ended, for making an image of it.
    pub(crate) keep: bool,
}

impl Job<'_> {
    /// The `docker run` arguments.
    ///
    /// # Errors
    /// The folder's path cannot be written in a Docker mount option.
    pub(crate) fn docker_args(&self, name: &str, host_cpus: u32) -> Result<Vec<String>, SandboxError> {
        let mut args: Vec<String> = [
            "run",
            "--init",
            "--pull",
            "never",
            "--name",
            name,
            "--label",
            &format!("{LABEL_INSTALL}={}", self.worker),
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--ulimit",
            "core=0",
            "--pids-limit",
            &PIDS.to_string(),
            "--memory",
            &format!("{MEMORY_MB}m"),
            "--memory-swap",
            &format!("{MEMORY_MB}m"),
            "--cpus",
            &CPUS.min(host_cpus.max(1)).to_string(),
            "--network",
            "bridge",
            "--entrypoint",
            "",
            "--workdir",
            "/",
        ]
        .map(str::to_owned)
        .to_vec();
        if !self.keep {
            args.push("--rm".to_owned());
        }
        match &self.user {
            As::Worker(user) => {
                args.extend(["--user", user, "--read-only"].map(str::to_owned));
                args.extend(["--tmpfs", "/tmp:rw,exec,nosuid,nodev,size=1024m,mode=1777"].map(str::to_owned));
            }
            As::Installer => {
                args.extend(["--user", "0:0"].map(str::to_owned));
                for cap in INSTALLER_CAPS {
                    args.extend(["--cap-add", cap].map(str::to_owned));
                }
            }
        }
        for (name, value) in &self.env {
            args.extend(["--env".to_owned(), format!("{name}={value}")]);
        }
        if let Some((source, target)) = &self.folder {
            let source = crate::sandbox::mountable(source)?;
            args.extend(["--mount".to_owned(), format!("type=bind,source={source},target={target}")]);
        }
        args.extend([self.image, "/bin/sh", "-c", self.script, "andaime-install"].map(str::to_owned));
        args.extend(self.args.iter().cloned());
        Ok(args)
    }
}

/// A container that ended, removed when this is told to or dropped by a caller that fails.
#[derive(Debug)]
pub(crate) struct Finished {
    pub(crate) name: String,
    pub(crate) ran: Ran,
}

/// Runs `job` for at most `limit`. Without [`Job::keep`] the container is gone afterwards,
/// however the run ended.
///
/// # Errors
/// Docker could not run it, or it did not end in time.
pub(crate) async fn run(
    docker: &Docker,
    job: &Job<'_>,
    host_cpus: u32,
    limit: Duration,
) -> Result<Finished, SandboxError> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let name =
        format!("andaime-install-{}-{}-{}", job.worker, std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let ran = docker.run_long("run", &in_slice(job.docker_args(&name, host_cpus)?, Path::new(SLICE_UNIT)), limit).await;
    // Ending the `docker` command does not end the container.
    if (!job.keep || ran.is_err())
        && let Err(e) = docker.remove(&name).await
    {
        tracing::warn!(container = %name, error = %e, "could not remove an install's container");
    }
    Ok(Finished { name, ran: ran? })
}

/// Removes the install containers a worker of this name left when it was stopped part way.
///
/// # Errors
/// Docker could not list or remove them.
pub(crate) async fn remove_leftovers(docker: &Docker, worker: &str) -> Result<(), SandboxError> {
    let filter = format!("label={LABEL_INSTALL}={worker}");
    let args = ["ps", "--all", "--quiet", "--filter", &filter].map(str::to_owned);
    for container in docker.list("ps", &args).await? {
        docker.remove(&container).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job<'static> {
        Job {
            worker: "w1",
            image: "sha256:abc",
            user: As::Worker("1000:1000".into()),
            env: vec![("HOME", "/tmp".into())],
            folder: Some(("/data/tools/staging/node@22".into(), "/opt/andaime/tools/node@22".into())),
            script: "echo \"$1\"",
            args: vec!["node".into(), "$(id); --privileged".into()],
            keep: false,
        }
    }

    #[test]
    fn an_install_has_one_folder_and_no_power() {
        let args = job().docker_args("c", 16).unwrap();
        let line = args.join(" ");
        assert!(
            line.starts_with("run --init --pull never --name c --label andaime.install=w1 --cap-drop ALL"),
            "{line}"
        );
        for part in [
            "--security-opt no-new-privileges",
            "--user 1000:1000 --read-only --tmpfs /tmp:rw,exec,nosuid,nodev",
            "--cpus 4 ",
            "--rm",
            "--mount type=bind,source=/data/tools/staging/node@22,target=/opt/andaime/tools/node@22",
        ] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert_eq!(args.iter().filter(|a| *a == "--mount").count(), 1, "nothing else of the worker");
        assert!(!line.contains("--cap-add") && !args.contains(&"--privileged".to_owned()));
        // What was declared comes after the script, each in one argument.
        let tail: Vec<&str> = args.iter().rev().take(6).rev().map(String::as_str).collect();
        assert_eq!(tail, ["/bin/sh", "-c", "echo \"$1\"", "andaime-install", "node", "$(id); --privileged"]);
    }

    #[test]
    fn packages_are_installed_by_a_root_that_can_do_little() {
        let job = Job { user: As::Installer, folder: None, keep: true, ..job() };
        let line = job.docker_args("c", 2).unwrap().join(" ");
        assert!(line.contains("--cap-drop ALL") && line.contains("--user 0:0 --cap-add CHOWN"), "{line}");
        assert!(!line.contains("SYS_ADMIN") && !line.contains("--rm") && !line.contains("--mount"), "{line}");
        assert!(line.contains("--cpus 2 "), "{line}");
    }
}
