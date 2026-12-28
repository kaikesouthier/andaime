//! Signed releases of the `andaime` binary, and the root side that installs one on a worker.
//!
//! A worker cannot be reached from outside, so a new version travels over the connection the
//! worker itself opened to the controller. Neither the controller nor that connection is trusted
//! with the decision to install it:
//!
//! - **The owner signs.** A release is the binary, a manifest that names its exact bytes
//!   ([`Manifest`]) and an Ed25519 signature of that manifest ([`SecretKey::sign`]). The secret
//!   key stays on the owner's computer. Each worker machine holds the public key in a file only
//!   root can write.
//! - **The worker stages.** The worker's user receives a release and puts it in its own folder
//!   ([`Staging`]). Nothing it writes there is believed.
//! - **Root installs.** `andaime-update.path` sees the request and starts `andaime apply-update`
//!   ([`apply::Updater`]) as root: it copies what was staged to a file only root can write, checks
//!   the copy, swaps it in by a rename, restarts the worker, and waits for the new version to
//!   reach the controller. If it does not, the version before comes back.
//!
//! **What the signature protects.** It stops a taken-over controller, and code that runs as the
//! worker's user, from installing a binary. It cannot do so where that user is as good as root by
//! other means: a worker set up with `install-worker.sh --docker` is in the `docker` group.
//!
//! **The build number** (unix seconds of the build) only goes up. The number of an installed
//! binary is read from a mark inside the file ([`Identity::of_file`]), so root need not run the
//! binary, or trust a note about it, to know what it is.

pub mod apply;
pub mod cli;
mod files;
mod identity;
mod keys;
mod manifest;
mod owner_only;
mod stage;
mod systemd;

pub use apply::{Outcome, Report, read_report};
pub use identity::{BUILD, COMMIT, Identity, TARGET, VERSION, version_line};
pub use keys::{PublicKey, SecretKey};
pub use manifest::{
    BINARY_FILE, MANIFEST_FILE, Manifest, Release, SIGNATURE_FILE, check_release, read_release, sign_release,
};
pub use stage::Staging;
pub use systemd::Systemd;

use std::io;
use std::path::{Path, PathBuf};

/// Why a release was not made, not accepted or not installed. No variant ever holds key material.
#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    /// A key file is missing something, or is not one.
    #[error("{path}: {reason}")]
    Key { path: PathBuf, reason: String },
    /// The release is not one this machine, or anyone, should accept.
    #[error("{0}")]
    Refused(String),
    /// `apply-update` ended without the release installed. The text says what the machine runs now.
    #[error("{0}")]
    NotInstalled(String),
    #[error("the system random generator failed")]
    Random,
}

impl ReleaseError {
    pub(crate) fn io(path: &Path) -> impl FnOnce(io::Error) -> Self + '_ {
        move |source| Self::Io { path: path.to_owned(), source }
    }

    pub(crate) fn refused(why: impl Into<String>) -> Self {
        Self::Refused(why.into())
    }
}
