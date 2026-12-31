//! The run's panel API over loopback: the Agents and Tasks pages in the contract's shapes, with
//! and without a run, the owner's changes and the events they send, and the live socket's
//! `watch` pushes.
//!
//! Nothing here sleeps to wait: waits follow messages and events, under a generous timeout that
//! only fires when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod decisions;
mod live;
mod logout;
mod pages;
mod rig;
mod sign_in;
mod tasks;
