//! Integration tests: Andaime's own provider client (`andaime-provider`) talks to the fake over
//! loopback, for every behavior the fake scripts. What the client and the agent's classifier
//! make of each answer shows that the fake speaks the protocol real clients expect.
//!
//! The only waits on time are the ones a behavior is about (a slow first token, a token rate,
//! a retry-after); they assert lower bounds only, so a slow machine cannot fail them.

// Helpers outside `#[test]` functions may fail loudly too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;
mod faults;
mod protocol;
mod rules;
