//! A run's end (`run::done`, `run::gate::settle`): it is done when its done-test passed on main
//! with no task open, or when the overseer finishes a run without a done-test; then nothing
//! starts and no provider is called, across restarts too.
//!
//! The tests in `settle` drive the merge gate against a real repository on the controller and fake
//! workers (git plumbing stands in for the worker's merge), as `gate` does. The one in
//! `whole` starts the whole controller against `andaime-fake`, with no worker at all: it runs on every
//! platform.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::string_slice)]

mod bare;
mod settle;
mod whole;
mod worker;
mod world;
