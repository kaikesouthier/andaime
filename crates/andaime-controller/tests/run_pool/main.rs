//! The elastic worker pool inside the controller: idle agents of an exhausted cluster move to a
//! cluster with ready work, never disturbing held or busy agents, respecting sandbox capability
//! and worker placement, keeping the configured total, and cooling down between rebalances.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

mod ceilings;
mod extras;
mod grows;
mod kept;
mod moves;
mod rig;
