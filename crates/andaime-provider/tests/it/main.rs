//! Integration tests: the OpenAI client against an in-process mock server on a loopback port,
//! and the limited provider over it.
//!
//! Waits on the server are signals (watch channels), never sleeps. Timeout tests run on tokio's
//! paused clock, which only advances when every task waits.

// Helpers outside `#[test]` functions may fail loudly too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod errors;
mod limited;
mod mock;
mod stream;
mod timeouts;
