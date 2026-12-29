//! Gate admission and batch scheduler behavior under optimistic leases and worker clamp.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod admission;
mod bare;
mod worker;
mod world;
