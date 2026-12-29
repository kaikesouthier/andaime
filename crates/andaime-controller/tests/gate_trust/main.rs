//! W3 Phase 0 foundations of the merge gate: the checkout is verified at the merge commit before
//! checks run, exec ids carry an environment tag when the worker reports a boot id, the audit
//! gets a dedicated clean checkout at the exact merge tree, and an audit workspace that cannot be
//! resolved fails closed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::large_futures)]

mod audits;
mod bare;
mod checkout;
mod models;
mod worker;
mod world;
