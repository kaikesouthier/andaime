//! W4 Phase 1: parallel gate attempts, scheduler, committer, pause/landing lock, kill switch,
//! cleanup and recovery.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod attempts;
mod audits;
mod bare;
mod batch_kit;
mod batch_lands;
mod batch_lanes;
mod batch_members;
mod batch_on_red_main;
mod batch_parts;
mod batch_restart;
mod cleanup;
mod ends;
mod landing;
mod models;
mod recovery;
mod room;
mod trials;
mod waiting_work;
mod worker;
mod worker_told;
mod world;
