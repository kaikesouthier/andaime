//! What a part of a group that failed has to run of the long checks.
//!
//! A group that fails is parted until the one at fault is found ([`super::parting`]), and each part ran all of
//! the long check again: a quarter of an hour, to fail in the very tests the group failed in, or to pass all
//! those that had passed with the group. Seen live: in 20 hours 59 groups were parts that failed in the same tests
//! as the group they came from, 18 minutes each, where these tests alone take two. For each change that landed the
//! long check ran two and a half times.
//!
//! The group's run says of each test how it went with all of them together. So a part runs those that failed. All
//! others it passed with the group, and as with what is carried, what comes of it on main is checked in full with
//! the next group. That holds only
//!
//! - where every failure is known by its file, and the check can run a part of its tests ([`super::again`]),
//! - where the run came to its end, by what it says of its tests ([`pace::ran_all`]): one that stops at the first
//!   failure tells nothing of those behind it,
//! - as long as the gate has more work that is checked after it.
//!
//! Where what the group broke is something that works for a customer, all its checks had passed: a part runs none
//! of the long ones, and is only tried on that.

use super::again;
use super::batch::BatchOutcome;
use crate::run::{Check, RunCtx, pace};
use andaime_core::ToolOutput;

/// What a check says of itself where a part ran only the tests that failed for its group.
pub(super) const REST: &str = "the tests that failed for the group pass; all others passed with it";

/// The check that failed for a group, and the files that its failures were in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rest {
    /// The check's name.
    pub check: String,
    /// The test files, as the check takes them.
    pub files: Vec<String>,
}

/// What the members of a batch passed of the long checks before, together.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Before {
    /// Nothing that counts: all of them run.
    #[default]
    Nothing,
    /// All of them, with the group that this is a part of. It broke something that works for a customer.
    Checks,
    /// Those before this one, and of this one all but what failed for the group that this is a part of.
    But(Rest),
    /// All of them, and what works for a customer too, on a main the run has moved since or on this very one.
    All,
}

/// What runs of a check.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Runs<'a> {
    Whole,
    Nothing,
    Only(&'a [String]),
}

impl Before {
    /// What runs of the check at `index` of `checks`: a short one always runs.
    pub(super) fn of(&self, checks: &[Check], index: usize) -> Runs<'_> {
        if !checks.get(index).is_some_and(Check::long) {
            return Runs::Whole;
        }
        match self {
            Self::Nothing => Runs::Whole,
            Self::Checks | Self::All => Runs::Nothing,
            Self::But(rest) => match checks.iter().position(|check| check.name == rest.check) {
                Some(failed) if index < failed => Runs::Nothing,
                Some(failed) if index == failed => Runs::Only(&rest.files),
                _ => Runs::Whole,
            },
        }
    }
}

/// What the parts of a group have to run of `check`, which failed with `out` on `commit`, the group's work. `None`
/// if that is all of it.
pub(super) async fn rest(ctx: &RunCtx, check: &Check, out: &ToolOutput, commit: &str) -> Option<Rest> {
    if !check.long() || !pace::ran_all(ctx, &check.name, out).await {
        return None;
    }
    let files = again::files(ctx, &check.command, out, commit).await.filter(|files| !files.is_empty())?;
    Some(Rest { check: check.name.clone(), files })
}

/// `outcome` of a group, with what its parts have to run, where that is known and the group is at fault.
pub(super) fn parted(outcome: BatchOutcome, rest: Option<Rest>) -> BatchOutcome {
    match (outcome, rest) {
        (BatchOutcome::Failed { reason, cause: "check", .. }, Some(rest)) => BatchOutcome::Parted { reason, rest },
        (outcome, _) => outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_runs_what_failed_and_what_nobody_ran() {
        let check = |name: &str, timeout_secs| Check {
            name: name.into(),
            command: name.into(),
            timeout_secs,
            ..Check::default()
        };
        let checks = [check("lint", 60), check("build", 900), check("ci", 900), check("slow", 900)];
        let runs = |before: &Before| -> Vec<String> {
            (0..checks.len())
                .map(|i| match before.of(&checks, i) {
                    Runs::Whole => "whole".into(),
                    Runs::Nothing => "nothing".into(),
                    Runs::Only(files) => files.join(" "),
                })
                .collect()
        };
        assert_eq!(runs(&Before::Nothing), ["whole"; 4]);
        assert_eq!(runs(&Before::All), ["whole", "nothing", "nothing", "nothing"]);
        assert_eq!(runs(&Before::Checks), runs(&Before::All));
        let rest = |check: &str| Before::But(Rest { check: check.into(), files: vec!["a_test.py".into()] });
        assert_eq!(runs(&rest("ci")), ["whole", "nothing", "a_test.py", "whole"]);
        assert_eq!(runs(&rest("gone")), ["whole"; 4], "the checks are others now");
    }
}
