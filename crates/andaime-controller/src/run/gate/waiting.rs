//! What a waiting entry is looked at for before an attempt is spent on it: its branch, its done-test,
//! and whether main has its work already.

use super::{Gate, GateError, SendBackCause, Step, UnmergedCause, attempt, failure};
use crate::git::{MAIN, full_sha};
use crate::run::repo::gist;
use crate::run::{RunEvent, repo};
use andaime_store::{GateProgress, GateRow, GateState, Level, TaskRow};

/// What the look at a waiting entry's branch found.
pub(in crate::run::gate) enum Precheck {
    /// The entry was ended without an attempt.
    Ended(Step),
    /// There may be something to merge; `None` when main or the branch has no commit to compare.
    Open(Option<BranchCheck>),
}

/// The two commits a waiting entry's branch was checked with. While neither moves, the check says
/// the same again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::gate) struct BranchCheck {
    pub head: String,
    pub main: String,
}

impl Gate {
    /// Whether `commit` is on main already. A commit the repository does not have is not.
    async fn on_main(&self, commit: &str) -> Result<bool, GateError> {
        let (repos, project) = (&self.ctx.repos, self.project());
        if !full_sha(commit) || !repos.has_commit(project, commit).await? {
            return Ok(false);
        }
        match repos.rev(project, MAIN).await? {
            Some(main) => Ok(repos.is_ancestor(project, commit, &main).await?),
            None => Ok(false),
        }
    }

    /// Classifies a waiting entry's task branch before an attempt is claimed: a missing branch
    /// is sent back as before, a branch still at main is sent back once with a clear reason
    /// (nothing to merge, not an infrastructure failure), and a branch whose head is already
    /// contained in main is finalized books-only without claiming an attempt or moving main.
    pub(in crate::run::gate) async fn precheck_waiting_branch(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        branch: &str,
    ) -> Result<Precheck, GateError> {
        let Some(head) = self.ctx.repos.rev(self.project(), branch).await? else {
            let reason = format!("The branch {branch} was never pushed: finish the task again.");
            self.sent_back_without_attempt(entry, task, &[], &reason, SendBackCause::Check).await?;
            return Ok(Precheck::Ended(Step::Done));
        };
        let Some(main) = self.ctx.repos.rev(self.project(), MAIN).await? else {
            return Ok(Precheck::Open(None));
        };
        if !full_sha(&head) || !full_sha(&main) {
            return Ok(Precheck::Open(None));
        }
        if head == main {
            let reason = format!(
                "The branch {branch} has no commits beyond main: nothing to merge. Make and commit the task's \
                 change, then finish again."
            );
            self.sent_back_without_attempt(entry, task, &[], &reason, SendBackCause::Check).await?;
            return Ok(Precheck::Ended(Step::Done));
        }
        if self.ctx.repos.has_commit(self.project(), &head).await?
            && self.ctx.repos.is_ancestor(self.project(), &head, &main).await?
        {
            let progress = self.ctx.store.gate_progress(entry.id).await?.unwrap_or_default();
            self.legacy_merged(entry, task, &head, &progress).await?;
            return Ok(Precheck::Ended(Step::Done));
        }
        Ok(Precheck::Open(Some(BranchCheck { head, main })))
    }

    /// Sends a waiting entry back whose done-test cannot be read by the shell, or by Python: no attempt of it could ever
    /// pass, so none is spent. Like every fault of the packet it is not charged to the task.
    /// Returns whether it did.
    pub(in crate::run::gate) async fn refuse_bad_done_test(
        &self,
        entry: &GateRow,
        task: &TaskRow,
    ) -> Result<bool, GateError> {
        let Some(why) = failure::unreadable_done_test(&task.data.done_test) else { return Ok(false) };
        let reason = attempt::unreadable_reason(&task.data.done_test, &why);
        let cause = UnmergedCause::PacketSyntax.cause_str();
        self.ctx.store.gate_sent_back_for(entry.id, &task.id, cause, &reason, &task.data).await?;
        tracing::warn!(task = %task.id, %cause, %why, "the gate sent a task back whose done-test cannot be read");
        let title = format!("{} sent back by the gate (invalid task packet)", task.id);
        self.event(Level::Note, &task.id, title, format!("invalid task packet: {}", gist(&reason))).await;
        self.ctx.emit(RunEvent::Task { id: task.id.clone() });
        self.ctx.emit(RunEvent::Gate);
        self.delete_gate_branches(task, entry).await;
        self.metrics.record_failure_class(failure::class_of(cause).as_str());
        self.metrics.record_send_back(SendBackCause::PacketInvalid);
        Ok(true)
    }

    /// Recovers a legacy post-CAS entry (an older controller moved main and stopped before the
    /// books): a `checking` row with no active attempt, `commit_sha` already on main. Books only.
    pub(in crate::run::gate) async fn recover_legacy_post_cas(
        &self,
        entry: &GateRow,
        task: &TaskRow,
    ) -> Result<bool, GateError> {
        if entry.state != GateState::Checking {
            return Ok(false);
        }
        let Some(commit) = entry.commit_sha.clone() else {
            return Ok(false);
        };
        if self.ctx.store.active_gate_attempt_for(entry.id).await?.is_some() || !self.on_main(&commit).await? {
            return Ok(false);
        }
        let progress = self.ctx.store.gate_progress(entry.id).await?.unwrap_or_default();
        self.legacy_merged(entry, task, &commit, &progress).await?;
        Ok(true)
    }

    /// Finalizes books for a legacy entry (an older controller moved main and stopped before the
    /// books): records a synthetic merged attempt and writes books only, never moving main.
    async fn legacy_merged(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        commit: &str,
        progress: &GateProgress,
    ) -> Result<(), GateError> {
        let attempt_no = self.ctx.store.gate_attempt_next_no(entry.id).await?;
        let dir = repo::gate_dir(self.project());
        let branch = progress.branch.clone().unwrap_or_default();
        let main = progress.main.as_ref().filter(|m| m.commit == commit);
        let Some(ready) = self
            .ctx
            .store
            .gate_attempt_legacy_merged(
                entry.id,
                &task.id,
                attempt_no,
                &dir,
                &branch,
                commit,
                &entry.checks,
                &task.data,
                progress.sample,
                main,
            )
            .await?
        else {
            return Err(GateError::Store(andaime_store::StoreError::Refused("legacy gate merge was refused")));
        };
        tracing::info!(task = %task.id, %commit, unblocked = ready.len(), "the gate recovered a legacy merge: main moved");
        let title = format!("{} merged", task.id);
        self.event(Level::Info, &task.id, title, task.title.clone()).await;
        self.ctx.emit(RunEvent::Task { id: task.id.clone() });
        for id in ready {
            self.ctx.emit(RunEvent::Task { id });
        }
        self.ctx.emit(RunEvent::Gate);
        self.delete_branch(&repo::task_branch(task)).await;
        self.delete_gate_branches(task, entry).await;
        self.metrics.record_attempt_merged();
        Ok(())
    }
}
