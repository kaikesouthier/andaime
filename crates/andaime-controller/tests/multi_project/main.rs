//! Multi-project M0: config split/legacy mapping, project registry lifecycle, project-scoped
//! HTTP routes and legacy defaults, member/admin visibility and permissions, and the
//! project-scoped `/api/live` socket.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod deletion;
mod files;
mod live;
mod people;
mod rig;
mod runs;
