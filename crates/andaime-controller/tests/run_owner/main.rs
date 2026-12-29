//! The owner's actions on live agents, through the panel and the run's supervisor: a pause
//! stops a session at its next turn boundary and a resume carries it on, a reassign ends the
//! owner's session before another agent takes the task, a message reaches the session, and
//! pausing the center holds the plan master's and the overseer's sessions.
//!
//! Sessions run against a scripted provider and a fake worker link whose writes wait for the
//! test. Nothing sleeps to wait: waits follow events and requests, under a generous timeout
//! that only fires when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

mod agent;
mod center;
mod provider;
mod rig;
mod tasks;
mod tools;
