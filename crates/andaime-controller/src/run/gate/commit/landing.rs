//! One attempt lands: what is asked before main moves, the move itself, and what becomes of an attempt that main
//! went on without.

mod merged;

use super::outcome::{LandOutcome, MoveDelta};
use super::standing::{Standing, TO_LAND, superseded};
use super::{GateCommitter, Landed};
use crate::git::{MAIN, full_sha};
use crate::run::gate::attempt::{Candidate, base_on_main, ms_since};
use crate::run::gate::end::End;
use crate::run::gate::{GateError, below, groups, move_cause};
use crate::run::repo::{plan_fingerprint, task_branch};
use andaime_store::{AttemptState, GateAttemptRow, GateRow};
use std::time::Instant;

/// An attempt that is to land, and what it would land on.
struct Landing<'a> {
    committer: &'a GateCommitter,
    at: Standing,
    /// The task's branch.
    branch: String,
    /// Where main is, if it has a commit.
    main: Option<String>,
    /// Whether an attempt that cannot land as it is stays ready, as in [`GateCommitter::land_or_keep`].
    keep: bool,
}

impl GateCommitter {
    pub(super) async fn land_as(
        &self,
        attempt: &GateAttemptRow,
        entry: &GateRow,
        keep: bool,
    ) -> Result<LandOutcome, GateError> {
        let _guard = self.control.lock().await;
        self.land_locked(attempt.id, entry.id, keep).await.or_else(End::outcome)
    }

    async fn land_locked(&self, attempt: i64, entry: i64, keep: bool) -> Landed {
        self.not_paused().await?;
        let at = self.standing(attempt, entry, &TO_LAND).await?;
        let landing = Landing::of(self, at, keep).await?;
        // A recovered landing (or a ready attempt whose CAS already moved main) is finalized
        // books-only as soon as the candidate is on main, before the plan, task branch and
        // candidate re-verification of a not-yet-landed attempt: those may have changed while
        // the attempt was landing and must not supersede a commit main already holds.
        if let Some((commit, main)) = landing.landed_before().await? {
            landing.trusted(commit, main).await?;
            return Ok(self.finalize(&landing.at, main).await?);
        }
        landing.left_nothing().await?;
        let on = landing.candidate().await?;
        let main = landing.grounded(&on.base).await?;
        if main == on.base { landing.moves_main(&on).await } else { landing.lost_main(&on, main).await }
    }

    /// Whether `main` has `commit`.
    pub(super) async fn has(&self, main: &str, commit: &str) -> Result<bool, GateError> {
        Ok(main == commit || self.ctx.repos.is_ancestor(self.project(), commit, main).await?)
    }

    /// Whether the repository bears out that `base` had the work at `head` before anything was merged, and has `tree`.
    async fn is_no_op(&self, base: &str, head: &str, tree: &str) -> Result<bool, GateError> {
        let (repos, project) = (&self.ctx.repos, self.project());
        Ok(full_sha(head)
            && repos.has_commit(project, head).await?
            && repos.is_ancestor(project, head, base).await?
            && repos.tree(project, base).await? == tree)
    }

    /// Whether the repository still has the merge `on` as it was recorded.
    async fn verifies(&self, on: &Candidate) -> Result<bool, GateError> {
        let (repos, project) = (&self.ctx.repos, self.project());
        let Candidate { base, head, commit, tree } = on;
        if !full_sha(commit) || !repos.has_commit(project, commit).await? {
            return Ok(false);
        }
        if commit == base {
            return self.is_no_op(base, head, tree).await;
        }
        Ok(repos.parents(project, commit).await? == [base.as_str(), head.as_str()]
            && repos.tree(project, commit).await? == *tree)
    }
}

impl<'a> Landing<'a> {
    async fn of(committer: &'a GateCommitter, at: Standing, keep: bool) -> Landed<Self> {
        let branch = task_branch(&at.task);
        let main = committer.ctx.repos.rev(committer.project(), MAIN).await?;
        Ok(Self { committer, at, branch, main, keep })
    }
}

impl Landing<'_> {
    /// Supersedes the attempt for `cause`, with `reason` in its row, and says `why` it does not land.
    async fn gone(&self, cause: &str, reason: &str, why: &str) -> End<LandOutcome> {
        self.committer.gives_up(&self.at.attempt, cause, reason, why).await
    }

    /// The attempt's merge and main, if main has that merge already.
    async fn landed_before(&self) -> Landed<Option<(&str, &str)>> {
        let (Some(commit), Some(main)) = (self.at.attempt.merged_sha.as_deref(), self.main.as_deref()) else {
            return Ok(None);
        };
        Ok(self.committer.has(main, commit).await?.then_some((commit, main)))
    }

    /// Whether what `main` has at `commit` is this attempt's doing, as far as its row and the repository say.
    async fn trusted(&self, commit: &str, main: &str) -> Landed<()> {
        let Some(base) = self.at.attempt.base_sha.as_deref() else { return Ok(()) };
        // A no-op candidate (`merged_sha == base_sha`) never moved main: only finalize it
        // when the controller's own repository proves the task head is already contained in
        // base and the task branch has not advanced past that head since.
        if base == commit {
            return self.trusted_no_op(base).await;
        }
        let GateCommitter { ctx, .. } = self.committer;
        if base_on_main(&ctx.repos, self.committer.project(), Some(main), base).await? {
            return Ok(());
        }
        let reason = format!("the recorded merge base {base} is not on main's history; the merge is not trusted");
        Err(self.gone("worker_fault", &reason, &reason).await)
    }

    async fn trusted_no_op(&self, base: &str) -> Landed<()> {
        let (row, branch) = (&self.at.attempt, &self.branch);
        let head = row.task_head_sha.as_deref().unwrap_or_default();
        let tree = row.tree_sha.as_deref().unwrap_or_default();
        self.branch_still_at(head).await?;
        if self.committer.is_no_op(base, head, tree).await? {
            return Ok(());
        }
        let reason = format!("the recorded no-op merge of {base} with {branch} at {head} does not verify");
        Err(self.gone("worker_fault", &reason, &reason).await)
    }

    async fn branch_still_at(&self, head: &str) -> Landed<()> {
        let GateCommitter { ctx, .. } = self.committer;
        let branch = &self.branch;
        if ctx.repos.rev(self.committer.project(), branch).await?.as_deref() == Some(head) {
            return Ok(());
        }
        let reason = format!("the task branch {branch} moved while the attempt ran");
        Err(self.gone("task_branch_changed", &reason, "the task branch moved").await)
    }

    /// An attempt lands by itself only when it ran every check. What it left to its group was seen by nobody yet.
    async fn left_nothing(&self) -> Landed<()> {
        if !groups::left(&self.at.attempt) {
            return Ok(());
        }
        let reason = "what it left to its group was checked by nobody";
        if self.keep {
            return Err(End::With(LandOutcome::Refused { reason: reason.to_owned() }));
        }
        Err(self.gone("checks_left", reason, reason).await)
    }

    /// The merge that was checked, if all it was checked for is as it was: the plan, the task's branch and the merge
    /// itself.
    async fn candidate(&self) -> Landed<Candidate> {
        let row = &self.at.attempt;
        let (Some(base), Some(head), Some(commit), Some(tree)) =
            (row.base_sha.clone(), row.task_head_sha.clone(), row.merged_sha.clone(), row.tree_sha.clone())
        else {
            return Err(superseded("the attempt has no recorded candidate"));
        };
        if plan_fingerprint(&self.committer.ctx.settings, &self.at.task) != row.plan_fp {
            let reason = "the check plan changed while the attempt ran";
            return Err(self.gone("plan_changed", reason, "the check plan changed").await);
        }
        self.branch_still_at(&head).await?;
        let on = Candidate { base, head, commit, tree };
        if !self.committer.verifies(&on).await? {
            let reason = "the attempt's merge candidate is no longer the repository's merge of its base and task head";
            return Err(self.gone("worker_fault", reason, "the merge candidate is gone").await);
        }
        Ok(on)
    }

    /// Where main is, if the merge was made onto it, or onto a main of before.
    async fn grounded(&self, base: &str) -> Landed<&str> {
        let Some(main) = self.main.as_deref() else {
            return Err(End::With(LandOutcome::Refused { reason: "main has no commit".into() }));
        };
        if base_on_main(&self.committer.ctx.repos, self.committer.project(), Some(main), base).await? {
            return Ok(main);
        }
        let (cause, reason) = below::moved(&self.at.task).unwrap_or_else(|| {
            let why = "is not on main's history; the worker's merge is not trusted";
            ("worker_fault", format!("the attempt's merge base {base} {why}"))
        });
        Err(self.gone(cause, &reason, &reason).await)
    }

    /// Moves main to the merge, unless somebody else moves it first, and writes the books.
    async fn moves_main(&self, on: &Candidate) -> Landed {
        let (ctx, project) = (&self.committer.ctx, self.committer.project());
        let row = &self.at.attempt;
        if row.state == AttemptState::Ready && !ctx.store.attempt_landing(row.id).await? {
            return Err(superseded("the attempt changed before landing"));
        }
        let started = Instant::now();
        match ctx.repos.move_main(project, &on.commit, &on.base).await {
            Ok(true) => {
                let mut timings = row.timings;
                timings.landing_ms = ms_since(started);
                let _ = ctx.store.attempt_timings(row.id, &timings).await;
                Ok(self.committer.merged(&self.at, &on.commit, &on.commit, true).await?)
            }
            Ok(false) => {
                let new_main = ctx.repos.rev(project, MAIN).await?.unwrap_or_default();
                self.lost_main(on, &new_main).await
            }
            Err(e) => {
                if row.state == AttemptState::Landing {
                    let _ = ctx.store.attempt_back_to_ready(row.id).await;
                }
                Err(e.into())
            }
        }
    }

    /// Main is at `main` and not where the merge `on` was made: it moved between reading it and the CAS, or was
    /// ahead already.
    async fn lost_main(&self, on: &Candidate, main: &str) -> Landed {
        let row = &self.at.attempt;
        if self.committer.has(main, &on.commit).await? {
            return Ok(self.committer.finalize(&self.at, main).await?);
        }
        if self.keep {
            // Marked as landing by now, or never: `false` says that it is ready already.
            self.committer.ctx.store.attempt_back_to_ready(row.id).await?;
            return Ok(LandOutcome::Refused { reason: "main moved on; it lands with a batch".into() });
        }
        let kind = self.committer.classify_main(main).await?;
        let (cause, reason) = move_cause(kind, &self.at.task.id, main);
        self.committer.supersede(row, cause, &reason, MoveDelta::of(kind), 0).await?;
        Ok(LandOutcome::Stale { new_main: main.to_owned(), kind })
    }
}
