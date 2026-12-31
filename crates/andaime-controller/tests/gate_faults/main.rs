//! The merge gate under faults: workers that misbehave or keep failing, main moving under the
//! gate, audits that end without a verdict, restarts in the middle of a round. A review
//! wrote these first as failing tests; each now names the behaviour
//! it keeps. The harness is the one of `tests/gate` (a real bare repository on the
//! controller, fake workers that answer from a journal by exec id, a scripted audit model),
//! with knobs to make the fake workers misbehave.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod audits;
mod bare;
mod batched;
mod checks;
mod landing;
mod models;
mod worker;
mod world;
