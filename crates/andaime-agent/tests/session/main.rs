//! The session loop end to end, against a scripted provider: every kind of bad turn, resuming
//! after a restart, the path rules, compaction and the inbox.

// Helpers outside `#[test]` functions may fail loudly too.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value
)]

mod bad_turns;
mod booking;
mod compaction;
mod fallback;
mod half_prompts;
mod pictures;
mod reasoning;
mod routes;
mod script;
mod turns;
mod waiting;
mod world;
