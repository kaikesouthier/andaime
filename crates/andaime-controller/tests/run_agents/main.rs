//! Agents on tasks, end to end inside the controller: the dispatcher hands a task to an idle
//! agent, the supervisor runs its session against a scripted provider and a fake worker link,
//! `finish` commits and enters the gate, and a session stopped by a restart carries on from the
//! journal with the same exec ids.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

mod restarts;
mod rig;
mod work;
