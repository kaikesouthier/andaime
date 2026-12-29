//! Agent sessions and task dispatch when something goes wrong around them: a setup that
//! fails or is paused, work the merge gate sends back (also after its agent did other tasks,
//! and across a restart before the first turn), a task taken from its agent while its session
//! still runs, a call that gets no answer, and a workspace whose path is not known. Each test
//! is a regression test for a review finding.
//!
//! Sessions run against a scripted provider and a fake worker link that, like the store and
//! the worker's journal, answers a repeated exec id with its first result. No real provider or
//! worker is called.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value, clippy::too_many_lines)]

mod calls;
mod checkouts;
mod dispatch;
mod link;
mod rig;
mod sent_back;
