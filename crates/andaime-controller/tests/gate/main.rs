//! The merge gate's state machine against a real repository on the controller, a fake set of
//! workers (git plumbing stands in for the worker's merge) and a scripted audit model.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod audits;
mod bare;
mod models;
mod paused;
mod rounds;
mod send_backs;
mod worker;
mod world;
