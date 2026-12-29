//! Services with a hidden key, from a command's side to the service and back: a real controller,
//! a worker's real relay between them, and two services that stand in for the ones this was made
//! for. A data API of which one question may be asked, with its key from the environment; and a
//! Proxmox with a certificate of its own, its key from a file, and places. Both repeat every
//! header they are sent, so a key that could come back would.
//!
//! The worker's session is scripted, over the real channel, so the tests hold the call open and
//! play its command: what they have is what a sandbox has. The whole way with a worker that runs a
//! real command needs its `shell`, so it needs Unix; the last test of `calls` says so elsewhere.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr, clippy::indexing_slicing)]

mod calls;
mod stand_in;
mod worker;
mod world;
