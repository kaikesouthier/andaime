//! Updating a worker's own binary over its connection to the controller.
//!
//! The controller sends the owner's signed manifest ([`ControllerMsg::Update`]) and the worker
//! fetches the binary it names from [`RELEASE_PATH`], beside the control channel. It then hands both
//! to its machine's root, which trusts neither side and checks the owner's signature itself (see
//! `andaime_release`).
//!
//! The offer is also the question how far the update is: the controller repeats it, with the same
//! request id, on every connection until the update is over, and the worker answers from where it
//! is. So nothing is lost when a connection, the worker or the controller goes away in between.
//!
//! [`ControllerMsg::Update`]: crate::ControllerMsg::Update

use serde::{Deserialize, Serialize};

/// Where the worker port serves a release's binary: `{RELEASE_PATH}/<sha256>`, with byte ranges.
/// Only a worker whose update to that release is under way may fetch it.
pub const RELEASE_PATH: &str = "/v1/release";

/// Which build a worker runs, and whether it can be updated over its connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuildInfo {
    pub version: String,
    pub commit: String,
    /// Unix seconds of the build; 0 when it was built without a number.
    pub build: u64,
    /// The target it was built for, such as `x86_64-unknown-linux-gnu`.
    pub target: String,
    /// The machine has the owner's public key and root's updater. Only then may the controller
    /// send [`ControllerMsg::Update`](crate::ControllerMsg::Update): an older worker cannot read it.
    pub updates: bool,
}

/// How far a worker is with an update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateStatus {
    /// It has `received` of the binary's `total` bytes.
    Downloading { received: u64, total: u64 },
    /// The release is with root, which installs it and restarts the worker.
    Staged,
    /// The worker did not take the release, and changed nothing.
    Refused { reason: String },
    /// Given up because the controller asked for it, before root had it.
    Cancelled,
    /// Root is done with it.
    Ended { outcome: UpdateOutcome, reason: String },
}

/// How root ended an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOutcome {
    /// The new version runs.
    Installed,
    /// Nothing was changed.
    Refused,
    /// The new version was tried and undone: the one before runs.
    RolledBack,
    /// The machine needs a person.
    Failed,
}
