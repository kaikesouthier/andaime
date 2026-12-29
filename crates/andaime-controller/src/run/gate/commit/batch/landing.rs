//! A batch lands: what is asked of it and of its members before main moves, the move itself, and what becomes of a
//! batch that main went on without.

use super::member::Member;
use crate::git::{MAIN, full_sha};
use crate::run::gate::commit::outcome::LandOutcome;
use crate::run::gate::commit::standing::superseded;
use crate::run::gate::commit::{GateCommitter, Landed};
use crate::run::gate::end::End;
use crate::run::repo::batch_plan_fingerprint;
use andaime_store::{BatchState, GateBatchEntryRow, GateBatchRow};
use std::time::Instant;

/// A batch that is to land, and what it would land on.
pub(super) struct Landing<'a> {
    pub(super) committer: &'a GateCommitter,
    pub(super) batch: GateBatchRow,
    pub(super) entries: Vec<GateBatchEntryRow>,
    /// Where main is, if it has a commit.
    main: Option<String>,
}

impl GateCommitter {
    pub(super) async fn land_batch_locked(&self, id: i64) -> Landed {
        self.not_paused().await?;
        let mut landing = Landing::of(self, id).await?;
        if let Some(outcome) = landing.taken_up().await? {
            return Ok(outcome);
        }
        landing.same_plan().await?;
        for entry in &landing.entries {
            landing.member_stands(entry).await?;
        }
        let head = landing.candidate().await?;
        let Some(main) = landing.main.as_deref() else {
            return Err(End::With(LandOutcome::Refused { reason: "main has no commit".into() }));
        };
        if main == landing.batch.base_sha {
            landing.moves_main(head).await
        } else {
            landing.not_moved(head, main).await
        }
    }
}

impl<'a> Landing<'a> {
    /// The batch `id` with its members, unless it ended or is not ready yet.
    async fn of(committer: &'a GateCommitter, id: i64) -> Landed<Self> {
        let store = &committer.ctx.store;
        let Some(batch) = store.gate_batch(id).await? else {
            return Err(superseded("the batch no longer exists"));
        };
        if batch.state == BatchState::Merged {
            return Err(superseded("the batch is already merged"));
        }
        if !matches!(batch.state, BatchState::Ready | BatchState::Landing) {
            return Err(superseded(format!("the batch is {} not ready to land", batch.state)));
        }
        let entries = store.gate_batch_entries(batch.id).await?;
        if entries.is_empty() {
            committer.abort_batch(&batch, "the batch has no entries").await?;
            return Err(superseded("the batch has no entries"));
        }
        let main = committer.ctx.repos.rev(committer.project(), MAIN).await?;
        Ok(Self { committer, batch, entries, main })
    }
}

impl Landing<'_> {
    /// Ends the batch for `cause`, with `reason` in its row, and says `why` it does not land.
    async fn gone(&self, cause: &str, reason: &str, why: &str) -> End<LandOutcome> {
        match self.committer.abort_batch(&self.batch, &format!("{cause}: {reason}")).await {
            Ok(_) => superseded(why),
            Err(e) => End::Failed(e),
        }
    }

    /// Takes up a landing that the gate was stopped in: only the books are missing if main has the batch, and if
    /// main did not move at all, the batch is ready again.
    async fn taken_up(&mut self) -> Landed<Option<LandOutcome>> {
        if self.batch.state != BatchState::Landing {
            return Ok(None);
        }
        let main = self.main.as_deref();
        if let (Some(main), Some(head)) = (main, self.batch.head_sha.as_deref().filter(|head| !head.is_empty()))
            && self.committer.has(main, head).await?
        {
            return Ok(Some(self.merged(head, main, None).await?));
        }
        if main != Some(self.batch.base_sha.as_str()) {
            return Ok(Some(self.lost_main(main.unwrap_or_default()).await?));
        }
        if !self.committer.ctx.store.gate_batch_back_to_ready(self.batch.id).await? {
            return Err(superseded("the batch changed before landing"));
        }
        self.batch.state = BatchState::Ready;
        Ok(None)
    }

    async fn same_plan(&self) -> Landed<()> {
        if batch_plan_fingerprint(&self.committer.ctx.settings) == self.batch.plan_fp {
            return Ok(());
        }
        let reason = "the batch check plan changed while it ran";
        Err(self.gone("plan_changed", reason, "the batch check plan changed").await)
    }

    /// Whether the member `entry` waits to land with the very work that was merged for it.
    async fn member_stands(&self, entry: &GateBatchEntryRow) -> Landed<()> {
        let GateCommitter { ctx, .. } = self.committer;
        let member = match Member::read(&ctx.store, entry).await? {
            Ok(member) => member,
            Err(why) => return Err(self.gone("invalid_state", why, why).await),
        };
        if !member.waits() || !member.is_as_merged(&self.batch) {
            let reason = format!("a member of batch {} moved before landing", self.batch.id);
            return Err(self.gone("invalid_state", &reason, &reason).await);
        }
        if !member.same_plan(&ctx.settings) {
            let reason = "the check plan changed while the batch ran";
            return Err(self.gone("plan_changed", reason, reason).await);
        }
        let branch = member.branch();
        if ctx.repos.rev(self.committer.project(), &branch).await?.as_deref() == Some(entry.task_head_sha.as_str()) {
            return Ok(());
        }
        let (cause, reason) = ("task_branch_changed", format!("the task branch {branch} moved while the batch ran"));
        self.committer.abort_batch(&self.batch, &format!("{cause}: {reason}")).await?;
        Err(self.committer.gives_up(&member.attempt, cause, &reason, &reason).await)
    }

    /// The commit that lands: everybody's work, one merge on the other, as the repository still has it.
    async fn candidate(&self) -> Landed<&str> {
        let (Some(head), Some(tree)) = (self.batch.head_sha.as_deref(), self.batch.tree_sha.as_deref()) else {
            let reason = "the batch has no merged head or tree";
            return Err(self.gone("invalid_candidate", reason, "the batch has no merged candidate").await);
        };
        if self.is_there(head, tree).await? && self.is_everybodys(head).await {
            return Ok(head);
        }
        let reason = "the batch merge chain no longer verifies";
        Err(self.gone("invalid_candidate", reason, reason).await)
    }

    /// Whether the repository has `head` with its `tree`, and the batch's branch is there.
    async fn is_there(&self, head: &str, tree: &str) -> Landed<bool> {
        let (repos, project) = (&self.committer.ctx.repos, self.committer.project());
        Ok(full_sha(head)
            && repos.has_commit(project, head).await?
            && repos.rev(project, &self.batch.branch).await?.as_deref() == Some(head)
            && repos.tree(project, head).await? == tree)
    }

    /// Whether `head` is the batch's base with the work of each member merged onto it, in their order.
    async fn is_everybodys(&self, head: &str) -> bool {
        let (repos, project) = (&self.committer.ctx.repos, self.committer.project());
        let mut at = head.to_owned();
        for entry in self.entries.iter().rev() {
            let Ok(parents) = repos.parents(project, &at).await else { return false };
            match parents.as_slice() {
                [onto, work] if *work == entry.task_head_sha => at.clone_from(onto),
                _ => return false,
            }
        }
        at == self.batch.base_sha
    }

    /// Moves main to `head`, unless somebody else moves it first, and writes the books.
    async fn moves_main(&self, head: &str) -> Landed {
        let (ctx, project) = (&self.committer.ctx, self.committer.project());
        let GateBatchRow { id, base_sha, .. } = &self.batch;
        if !ctx.store.gate_batch_landing(*id).await? {
            return Err(superseded("the batch changed before landing"));
        }
        let began = Instant::now();
        // When git fails here, the batch stays marked as landing, and the next look takes it up from there.
        if ctx.repos.move_main(project, head, base_sha).await? {
            return Ok(self.merged(head, head, Some(began)).await?);
        }
        let new_main = ctx.repos.rev(project, MAIN).await?.unwrap_or_default();
        self.not_moved(head, &new_main).await
    }

    /// Main is at `main` and not at the batch's base. It has the batch already, or went on without it.
    async fn not_moved(&self, head: &str, main: &str) -> Landed {
        if full_sha(main) && self.committer.has(main, head).await? {
            return Ok(self.merged(head, main, None).await?);
        }
        self.lost_main(main).await
    }

    async fn lost_main(&self, main: &str) -> Landed {
        let kind = self.committer.batch_lost_main(&self.batch, main).await?;
        Ok(LandOutcome::Stale { new_main: main.to_owned(), kind })
    }
}
