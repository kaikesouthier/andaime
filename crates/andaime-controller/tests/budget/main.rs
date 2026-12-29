//! The paid account's budget against the model routes and the run configuration, end to end
//! through `ProviderModels` (review M2-A: every test of `cap` but the last failed before its fix), and
//! the dollars it counts proven against a fake DeepSeek over HTTP: a recorded answer books
//! exactly what the prices make of its usage, and every attempt is booked once, never twice,
//! never dropped, never low.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod cap;
mod dollars;
mod fake;
mod rig;
