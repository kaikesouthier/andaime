//! Several projects at once in one controller, wired as it starts them: `andaime-fake` serves the
//! providers all of them share, and real workers connect over loopback and serve all of them.
//!
//! - `projects_run_side_by_side_and_each_sees_only_its_own` runs everywhere: three projects with the
//!   same clusters and roles plan and are placed over the same workers, one that cannot start leaves
//!   the others alone, and what happens in one is in no other's overview, events or desk. One is
//!   paused and one archived while the third goes on.
//! - `what_ran_runs_again_after_a_restart` runs everywhere: the controller starts again what was not
//!   stopped, under the same names, and one that cannot start any more stops nothing.
//! - `a_repair_leaves_the_agents_of_every_project_spread_again` runs everywhere.
//! - `three_projects_merge_at_once_on_shared_workers` needs a unix worker, as in `run_e2e.rs`: each
//!   project merges its task, in folders of its own, and archiving one leaves the others' checkouts.
//!
//! Nothing here sleeps to wait: waits look again after every event of the hub or a short while, under
//! a generous timeout that only fires when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod again;
mod rig;
mod side_by_side;
