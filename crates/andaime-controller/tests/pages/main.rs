//! The Fleet, Providers and limits, Network, Playbooks and improve, Skills and Settings pages over
//! loopback: every answer (real, without a run, and the demo's) checked against the panel's
//! schemas (`panel/src/schema.ts`, mirrored in `shapes`), sign-in required, and the live socket's
//! pushes of the watched page. The Overview's mesh is checked here too.
//!
//! Nothing here sleeps to wait: waits follow messages, under a generous timeout that only fires
//! when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod live;
mod overview;
mod reads;
mod rig;
mod schema;
mod shapes;
