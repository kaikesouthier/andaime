//! W4 Phase 2 benchmark fixture: serial vs parallel vs batched landing on K disjoint tasks.
//!
//! Run with:
//! `cargo test -p andaime-controller --test gate_parallel_bench -- --ignored --nocapture`
//!
//! Environment knobs:
//! - `GATE_BENCH_K` (default 8): number of disjoint tasks;
//! - `GATE_BENCH_DELAY_MS` (default 150): simulated latency per check/merge/done-test call;
//! - `GATE_BENCH_ASSERT` (default unset): when `1`, assert the batch speedup and parallel margin.
//!
//! Deterministic selection/atomicity coverage lives in `run::gate::select` unit tests and the
//! store `gate_batches` tests, so CI never depends on wall-clock assertions.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod bare;
mod fakes;
mod landing;
mod world;
