//! A merge that a worker made, held against what was asked for and against the controller's own repository.

mod no_op;

use super::AttemptOutcome;
use super::candidate::Candidate;
use super::verdict::text;
use crate::git::{GitError, MAIN, full_sha};
use crate::run::gate::GateError;
use crate::run::repo::short_commit;
use serde_json::Value;

/// A merge candidate the controller's own repository bears out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::gate) struct CheckedMerge {
    pub base: String,
    /// The task-branch head the worker merged (the recorded `task_head_sha`).
    pub head: String,
    /// The merge commit: `base` itself for a verified no-op.
    pub commit: String,
    pub tree: String,
    pub no_op: bool,
}

/// What the controller made of a worker's merge answer.
pub(in crate::run::gate) enum MergeVerdict {
    Accepted(CheckedMerge),
    /// The task branch moved while the merge ran: a clean supersession, not a failure.
    BranchMoved(String),
    /// The answer does not describe a valid merge of the controller's repository: a worker fault.
    Invalid(String),
}

/// What a merge answer is expected to say: the batch step's base and recorded head, the gate
/// branch it is pushed to, the task branch and its head read before the merge call.
pub(in crate::run::gate) struct MergeExpect<'a> {
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub gate_branch: &'a str,
    pub branch: &'a str,
    pub branch_before: Option<&'a str>,
}

/// Why a merge is not accepted.
enum Refused {
    Moved(String),
    Invalid(String),
    /// Nobody could tell.
    Unknown(GateError),
}

impl From<GitError> for Refused {
    fn from(e: GitError) -> Self {
        Self::Unknown(e.into())
    }
}

fn invalid<T>(why: String) -> Result<T, Refused> {
    Err(Refused::Invalid(why))
}

/// Whether a check that could not run failed because its worker lost the checkout (as opposed
/// to a missing toolchain or another infrastructure fault): a worker fault, not the task's.
pub(in crate::run::gate) fn broken_check_is_lost_checkout(why: &str) -> bool {
    let lower = why.to_ascii_lowercase();
    (lower.contains("working directory") && lower.contains("does not exist"))
        || lower.contains("not a checkout")
        || lower.contains("no git directory")
}

/// Whether `base` is on main's history (main itself or an ancestor of main).
pub(in crate::run::gate) async fn base_on_main(
    repos: &crate::git::Repos,
    project: &str,
    main: Option<&str>,
    base: &str,
) -> Result<bool, GateError> {
    let Some(main) = main else { return Ok(false) };
    if base == main {
        return Ok(true);
    }
    if !full_sha(base) || !repos.has_commit(project, base).await? {
        return Ok(false);
    }
    Ok(repos.is_ancestor(project, base, main).await?)
}

/// Assesses a worker's `repo merge` answer against the controller's own repository. A no-op
/// (the task head is already contained in the base) is accepted without a gate branch; a real
/// merge must be a fresh two-parent commit `[base, head]` pushed to the gate branch; a task
/// branch that moved while the merge ran is a clean supersession; anything else is invalid.
pub(in crate::run::gate) async fn assess_merge(
    ctx: &crate::run::RunCtx,
    expect: &MergeExpect<'_>,
    merged: &Value,
) -> Result<MergeVerdict, GateError> {
    match assessed(ctx, expect, merged).await {
        Ok(checked) => Ok(MergeVerdict::Accepted(checked)),
        Err(Refused::Moved(reason)) => Ok(MergeVerdict::BranchMoved(reason)),
        Err(Refused::Invalid(reason)) => Ok(MergeVerdict::Invalid(reason)),
        Err(Refused::Unknown(e)) => Err(e),
    }
}

async fn assessed(ctx: &crate::run::RunCtx, expect: &MergeExpect<'_>, merged: &Value) -> Result<CheckedMerge, Refused> {
    let answer = Answer::read(ctx, expect, merged).await?;
    if answer.says_no_op || answer.commit == answer.base { answer.no_op().await } else { answer.merge().await }
}

/// What a worker says of a merge it made, and how things stood when it had said so.
struct Answer<'a> {
    ctx: &'a crate::run::RunCtx,
    expect: &'a MergeExpect<'a>,
    base: String,
    commit: String,
    /// The task head it merged, when it says so.
    head: Option<String>,
    says_no_op: bool,
    /// Where the task branch is now.
    branch_now: Option<String>,
    base_on_main: bool,
}

impl<'a> Answer<'a> {
    async fn read(ctx: &'a crate::run::RunCtx, expect: &'a MergeExpect<'a>, merged: &Value) -> Result<Self, Refused> {
        let (repos, project) = (&ctx.repos, &ctx.settings.project);
        let (Some(base), Some(commit)) = (text(merged, "base"), text(merged, "commit")) else {
            return invalid(format!("the merge answered without its commits: {merged}"));
        };
        if !full_sha(&base) || !full_sha(&commit) {
            return invalid(format!("the merge answered {base:?} and {commit:?}, not commit ids"));
        }
        if let Some(want) = expect.base
            && base != want
        {
            return invalid(format!("the merge merged onto {base}, not the expected {want}"));
        }
        let branch_now = repos.rev(project, expect.branch).await?;
        let main_now = repos.rev(project, MAIN).await?;
        let base_on_main = base_on_main(repos, project, main_now.as_deref(), &base).await.map_err(Refused::Unknown)?;
        let head = text(merged, "head").filter(|h| full_sha(h));
        let says_no_op = merged.get("no_op").and_then(Value::as_bool) == Some(true);
        Ok(Self { ctx, expect, base, commit, head, says_no_op, branch_now, base_on_main })
    }

    /// A branch-head race is a clean supersession, never a worker fault.
    fn branch_still_at(&self, head: &str) -> Result<(), Refused> {
        let branch = self.expect.branch;
        match self.branch_now.as_deref() {
            Some(now) if now == head => Ok(()),
            Some(now) => {
                let was = short_commit(head);
                Err(Refused::Moved(format!("the task branch {branch} moved from {was} to {now} while the merge ran")))
            }
            None => Err(Refused::Moved(format!("the task branch {branch} was deleted while the merge ran"))),
        }
    }

    /// Why a merge of another head than the recorded `want` is refused: the branch moved, or else for `what` it is.
    fn not_as_recorded(&self, want: &str, what: String) -> Refused {
        if self.branch_now.as_deref() == Some(want) {
            Refused::Invalid(what)
        } else {
            Refused::Moved(format!("the task branch {} moved while the merge ran", self.expect.branch))
        }
    }

    /// Accepts a real merge: the pushed gate branch must be the answered commit, with the base and the
    /// task's head as its parents.
    async fn merge(self) -> Result<CheckedMerge, Refused> {
        let Self { ctx, expect, base, commit, .. } = &self;
        let (repos, project) = (&ctx.repos, &ctx.settings.project);
        if !expect.gate_branch.is_empty() {
            let pushed = repos.rev(project, expect.gate_branch).await?;
            if pushed.as_deref() != Some(commit.as_str()) {
                let at = pushed.as_deref().unwrap_or("nothing");
                return invalid(format!("the merge answered {commit}, but {} is at {at}", expect.gate_branch));
            }
        }
        let parents = repos.parents(project, commit).await?;
        let head = self.merged_head(&parents)?;
        if parents != [base.clone(), head.clone()] {
            return invalid(format!(
                "{commit} is not {base} merged with {} at {head}: its parents are {}",
                expect.branch,
                parents.join(" ")
            ));
        }
        if let Some(want) = expect.head.filter(|want| head != *want) {
            let what = format!("the merge merged {head}, not the recorded task head {want}");
            return Err(self.not_as_recorded(want, what));
        }
        self.branch_still_at(&head)?;
        if expect.base.is_none() && !self.base_on_main {
            return invalid(format!(
                "the merge answered base {base}, which is not on main's history (the merge {commit} has parents {})",
                parents.join(" ")
            ));
        }
        let tree = repos.tree(project, commit).await?;
        Ok(CheckedMerge { base: self.base, head, commit: self.commit, tree, no_op: false })
    }

    /// The task's head that was merged: from the worker when it says, else the second of the merge commit's
    /// `parents` (an older worker).
    fn merged_head(&self, parents: &[String]) -> Result<String, Refused> {
        match (&self.head, parents) {
            (Some(head), _) => Ok(head.clone()),
            (None, [first, second]) if *first == self.base => Ok(second.clone()),
            _ => invalid(format!(
                "{} is not {} merged with {}: its parents are {}",
                self.commit,
                self.base,
                self.expect.branch,
                parents.join(" ")
            )),
        }
    }
}

/// Verifies a recorded candidate is still the repository's: the gate branch and commit exist,
/// the parents are `[base, task_head]` and the tree matches. A verified no-op candidate
/// (`commit == base`) has no merge commit: its head must be contained in `base`, the tree must
/// be `base`'s tree, and the task branch must still be at its head.
pub(super) async fn verify_candidate(
    ctx: &crate::run::RunCtx,
    on: &Candidate,
    gate_branch: &str,
    branch: &str,
) -> Result<(), AttemptOutcome> {
    let (repos, project) = (&ctx.repos, &ctx.settings.project);
    let Candidate { base, head, commit, tree } = on;
    let unread = |e: GitError| AttemptOutcome::Infra(e.into());
    let broken = |why: String| Err(AttemptOutcome::Infra(GateError::Worker(why)));
    if !repos.has_commit(project, commit).await.map_err(unread)? {
        return broken(format!("the attempt's merge commit {commit} is no longer in the repository"));
    }
    if commit == base {
        let contained = full_sha(head)
            && repos.has_commit(project, head).await.map_err(unread)?
            && repos.is_ancestor(project, head, base).await.map_err(unread)?;
        if !contained {
            return broken(format!("the attempt's no-op merge of {base} with {branch} at {head} is not a no-op"));
        }
        let actual_tree = repos.tree(project, base).await.map_err(unread)?;
        if actual_tree != *tree {
            return broken(format!("{base} has tree {actual_tree}, not {tree}"));
        }
        let branch_now = repos.rev(project, branch).await.map_err(unread)?;
        if branch_now.as_deref() != Some(head.as_str()) {
            return Err(AttemptOutcome::Superseded {
                cause: "task_branch_changed",
                reason: format!("the task branch {branch} moved while the attempt ran"),
            });
        }
        return Ok(());
    }
    let parents = repos.parents(project, commit).await.map_err(unread)?;
    if parents != [base.as_str(), head.as_str()] {
        return broken(format!(
            "{commit} is not {base} merged with {branch} at {head}: its parents are {}",
            parents.join(" ")
        ));
    }
    let actual_tree = repos.tree(project, commit).await.map_err(unread)?;
    if actual_tree != *tree {
        return broken(format!("{commit} has tree {actual_tree}, not {tree}"));
    }
    let pushed = repos.rev(project, gate_branch).await.map_err(unread)?;
    if pushed.as_deref() != Some(commit.as_str()) {
        let at = pushed.as_deref().unwrap_or("nothing");
        return broken(format!("the attempt's gate branch {gate_branch} is at {at}, not {commit}"));
    }
    Ok(())
}
