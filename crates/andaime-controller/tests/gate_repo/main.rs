//! Merge-verification and no-op/empty-branch handling against a real repository on the
//! controller and fake workers that answer from a journal by exec id.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::large_futures)]

mod bare;
mod batches;
mod merges;
mod worker;
mod world;
