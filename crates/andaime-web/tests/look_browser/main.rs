//! `look`'s driver and its measuring script against a real Chromium, on the small pages in
//! `tests/pages`: one that is fine, one where everything is wrong, one full of what only looks
//! wrong. Ignored by default, for they need a browser on the machine:
//!
//!   cargo test -p andaime-web --test look_browser -- --ignored
//!
//! `ANDAIME_TEST_BROWSER` names the browser; with `ANDAIME_TEST_PICTURES` set to a folder, every
//! picture is written there to be looked at.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stdout, clippy::indexing_slicing)]

#[path = "../common/mod.rs"]
mod common;
mod content;
mod order;
mod rig;
mod room;
mod whole;
