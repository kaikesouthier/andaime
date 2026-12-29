//! Updating workers over their own connection, whole: a real controller, real workers over mutual
//! TLS, and on each made-up machine the real `apply-update`, with only systemd replaced. The
//! machine's binary is a file that says which build it is; "running" it starts a worker in this
//! process that says it is that build. A proxy between them cuts or holds a download.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod downloads;
mod machine;
mod middle;
mod proxy;
mod rig;
mod roll_out;
mod waits;
