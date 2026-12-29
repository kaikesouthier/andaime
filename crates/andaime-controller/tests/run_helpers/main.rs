//! Helper tasks (W5) end to end inside the controller: a research helper is dispatched in the
//! parent's cluster and merges without a commit; a live parent receives the child's close message
//! in its inbox; defaults off change nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::needless_pass_by_value)]

mod dispatch;
mod messages;
mod rig;
