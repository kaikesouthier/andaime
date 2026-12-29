//! Agent sandboxes against a real Docker. They run only with `ANDAIME_DOCKER_TESTS=1`, on a Linux
//! machine whose Docker the test user can reach and that has the sandbox image
//! (`deploy/build-sandbox-image.sh`; `ANDAIME_SANDBOX_IMAGE` names another one). Otherwise each
//! test says why it skipped and passes.

// A test crate: its helpers fail by panicking and report skips and what they saw, like the tests
// themselves (clippy.toml allows this inside `#[test]` functions only).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::indexing_slicing
)]

mod checkouts;
mod look;
mod network;
mod shell;
mod world;
