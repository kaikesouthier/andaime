//! W3 Phase 1: verified gate check cache, toolchain probe, MainTest environment provenance and
//! settle reuse against a real controller repository and a journal-answering fake worker.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::large_futures)]

mod again;
mod bare;
mod blame;
mod done_test;
mod hits;
mod main_known;
mod unsteady;
mod worker;
mod world;
