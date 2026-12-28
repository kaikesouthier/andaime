//! The commands: `andaime release keygen|sign|verify` for the owner, and `andaime apply-update` for
//! `andaime-update.service`. Each returns what to print.

use crate::apply::{Limits, Outcome, Paths, Report, Updater};
use crate::{PublicKey, ReleaseError, SecretKey, Systemd, TARGET, check_release, sign_release};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `andaime release ...`: what needs no controller.
#[derive(Debug, clap::Subcommand)]
pub enum ReleaseCmd {
    /// Make the key that signs releases, on your own computer. Whoever has it can install code on
    /// every worker: keep it off the controller, the workers and every repository, and back it up.
    Keygen {
        /// The new file for the secret key. The public key goes beside it, with `.pub` added.
        #[arg(long)]
        out: PathBuf,
    },
    /// Sign a built binary: the version, commit, build and target come from the binary itself.
    Sign {
        /// The secret key file.
        #[arg(long)]
        key: PathBuf,
        /// The `andaime` binary, built with ANDAIME_BUILD (unix seconds) and ANDAIME_COMMIT set.
        #[arg(long)]
        binary: PathBuf,
        /// A new or empty folder for the release.
        #[arg(long)]
        out: PathBuf,
    },
    /// Check a release: its signature, its manifest and its binary.
    Verify {
        /// The public key file.
        #[arg(long = "pub")]
        public_key: PathBuf,
        /// The release's folder.
        dir: PathBuf,
    },
}

/// `andaime apply-update`.
#[derive(Debug, clap::Args)]
pub struct ApplyArgs {
    /// Only say whether this binary could install updates on this machine.
    #[arg(long)]
    self_test: bool,
    /// How long a new version may take to reach the controller before it is undone.
    #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u64).range(10..=600))]
    health_timeout_secs: u64,
}

/// Runs `andaime release ...` and returns the text to print.
///
/// # Errors
/// The command failed; the text of the error never holds key material.
pub fn release(cmd: &ReleaseCmd) -> Result<String, ReleaseError> {
    match cmd {
        ReleaseCmd::Keygen { out } => keygen(out),
        ReleaseCmd::Sign { key, binary, out } => {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let release = sign_release(&SecretKey::load(key)?, binary, out, now)?;
            Ok(format!("Signed {}\nin {}", describe(&release.manifest), out.display()))
        }
        ReleaseCmd::Verify { public_key, dir } => {
            let release = check_release(dir, &PublicKey::load(public_key)?)?;
            Ok(format!("Good: {}", describe(&release.manifest)))
        }
    }
}

fn keygen(out: &Path) -> Result<String, ReleaseError> {
    let mut public_path = out.as_os_str().to_owned();
    public_path.push(".pub");
    let public_path = PathBuf::from(public_path);
    // Asked first, so that a refusal leaves no half of a pair.
    if public_path.exists() {
        return Err(ReleaseError::Refused(format!("{}: exists already", public_path.display())));
    }
    let public = SecretKey::create(out)?.public();
    crate::files::replace(&public_path, format!("{public}\n").as_bytes(), 0o644)
        .map_err(ReleaseError::io(&public_path))?;
    Ok(public.to_string())
}

fn describe(manifest: &crate::Manifest) -> String {
    let crate::Manifest { version, commit, build, target, sha256, size, .. } = manifest;
    format!("andaime {version} (build {build}, commit {commit}) for {target}, {size} bytes, sha256 {sha256}")
}

/// Runs `andaime apply-update`: as root, from `andaime-update.service`. Returns the text to print.
///
/// # Errors
/// The release was not installed; the text says what the machine runs now.
pub fn apply_update(args: &ApplyArgs) -> Result<String, ReleaseError> {
    let paths = Paths::default();
    if args.self_test {
        return self_test(&paths);
    }
    let limits = Limits { health: Duration::from_secs(args.health_timeout_secs), ..Limits::default() };
    let mut machine = Systemd::default();
    let report = Updater { paths: &paths, limits, machine: &mut machine, key_owner: 0 }.run()?;
    conclusion(report)
}

/// What the version that installs this one asks of it first: that it starts here, and can read what
/// an update needs. Later versions must keep answering this, or they are never installed.
fn self_test(paths: &Paths) -> Result<String, ReleaseError> {
    PublicKey::load(&paths.public_key)?;
    Ok(format!("andaime {} works on this machine ({TARGET})", crate::version_line()))
}

fn conclusion(report: Option<Report>) -> Result<String, ReleaseError> {
    let Some(Report { outcome, version, build, reason, .. }) = report else {
        return Ok("No update is waiting.".into());
    };
    let release = match (version, build) {
        (Some(version), Some(build)) => format!("andaime {version} (build {build})"),
        _ => "the staged release".into(),
    };
    match outcome {
        Outcome::Installed => Ok(format!("Installed {release}.")),
        Outcome::Refused => Err(ReleaseError::NotInstalled(format!("{release} was not installed: {reason}"))),
        Outcome::RolledBack => {
            Err(ReleaseError::NotInstalled(format!("{release} was undone, the version before runs again: {reason}")))
        }
        Outcome::Failed => {
            Err(ReleaseError::NotInstalled(format!("{release} failed, and this worker needs a person: {reason}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::fs;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(subcommand)]
        cmd: Cmd,
    }

    #[derive(Debug, clap::Subcommand)]
    enum Cmd {
        #[command(subcommand)]
        Release(ReleaseCmd),
        ApplyUpdate(ApplyArgs),
    }

    fn run(args: &[&str]) -> Result<String, ReleaseError> {
        match Cli::try_parse_from([&["andaime"], args].concat()).unwrap().cmd {
            Cmd::Release(cmd) => release(&cmd),
            Cmd::ApplyUpdate(args) => apply_update(&args),
        }
    }

    #[test]
    fn the_owner_makes_a_key_signs_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let printed = run(&["release", "keygen", "--out", &at("release.key")]).unwrap();
        let secret = fs::read_to_string(at("release.key")).unwrap();
        assert_eq!(fs::read_to_string(at("release.key.pub")).unwrap().trim(), printed);
        assert!(!printed.contains(secret.split(':').nth(1).unwrap()));

        // Neither half is ever written over.
        assert!(run(&["release", "keygen", "--out", &at("release.key")]).is_err());
        fs::remove_file(at("release.key.pub")).unwrap();
        assert!(run(&["release", "keygen", "--out", &at("release.key")]).is_err());
        assert_eq!(fs::read_to_string(at("release.key")).unwrap(), secret);
        fs::write(at("other.pub"), "mine").unwrap();
        assert!(run(&["release", "keygen", "--out", &at("other")]).is_err());
        assert!(!dir.path().join("other").exists());

        fs::write(at("public"), printed).unwrap();
        let identity = crate::Identity {
            version: "0.2.0".into(),
            commit: "7ca4855".into(),
            build: 1_766_390_000,
            ..crate::Identity::own()
        };
        fs::write(at("built"), crate::identity::mark_of(&identity)).unwrap();
        let signed =
            run(&["release", "sign", "--key", &at("release.key"), "--binary", &at("built"), "--out", &at("out")])
                .unwrap();
        assert!(signed.contains("andaime 0.2.0 (build 1766390000, commit 7ca4855)"), "{signed}");
        let good = run(&["release", "verify", "--pub", &at("public"), &at("out")]).unwrap();
        assert!(good.starts_with("Good: andaime 0.2.0"), "{good}");
        fs::write(at("out/andaime"), "other").unwrap();
        assert!(run(&["release", "verify", "--pub", &at("public"), &at("out")]).is_err());
    }

    #[test]
    fn only_an_installed_update_counts_as_success() {
        let report = |outcome| {
            let reason = "because".into();
            Some(Report { request: "r".into(), outcome, version: Some("0.2.0".into()), build: Some(5), reason, at: 1 })
        };
        assert_eq!(conclusion(report(Outcome::Installed)).unwrap(), "Installed andaime 0.2.0 (build 5).");
        for outcome in [Outcome::Refused, Outcome::RolledBack, Outcome::Failed] {
            let error = conclusion(report(outcome)).unwrap_err().to_string();
            assert!(error.contains("andaime 0.2.0 (build 5)") && error.contains("because"), "{error}");
        }
        assert!(conclusion(None).is_ok());
    }

    #[test]
    fn the_unit_runs_a_command_this_version_understands() {
        let unit = include_str!("../../../deploy/andaime-update.service");
        let command = unit.lines().find_map(|l| l.strip_prefix("ExecStart=")).unwrap();
        let mut words = command.split(' ');
        assert_eq!(words.next(), Paths::default().updater.to_str());
        Cli::try_parse_from(std::iter::once("andaime").chain(words)).unwrap();
    }
}
