//! What the books are about: an attempt, its entry and its task, as they are under the landing lock.

use super::GateCommitter;
use super::outcome::{MoveDelta, Superseded};
use crate::run::gate::end::End;
use crate::run::gate::failure;
use andaime_store::{AttemptState, GateAttemptRow, GateRow, GateState, TaskRow, TaskState};

/// An attempt that its entry and its task still wait for.
pub(super) struct Standing {
    pub(super) attempt: GateAttemptRow,
    pub(super) entry: GateRow,
    pub(super) task: TaskRow,
}

/// What an attempt has to be for its books to be written, and what is said of one that is not.
pub(super) struct Needs {
    states: [AttemptState; 2],
    /// It is in neither of these states.
    otherwise: &'static str,
    /// Its entry has another attempt by now.
    replaced: &'static str,
    /// Its entry or its task went on without it.
    moved: &'static str,
}

/// One that lands has passed, or was landing already when the gate was stopped.
pub(super) const TO_LAND: Needs = Needs {
    states: [AttemptState::Ready, AttemptState::Landing],
    otherwise: "not ready to land",
    replaced: "the attempt is no longer the entry's active attempt",
    moved: "the gate entry or task is no longer waiting to land",
};

/// One that ends without landing is not on its way to main.
pub(super) const TO_END: Needs = Needs {
    states: [AttemptState::Running, AttemptState::Ready],
    otherwise: "no longer active",
    replaced: "the attempt is no longer active",
    moved: "the gate entry or task moved",
};

/// Ends what is about something that is no more, and says `why`.
pub(super) fn superseded<O: From<Superseded>>(why: impl Into<String>) -> End<O> {
    End::With(Superseded(why.into()).into())
}

impl GateCommitter {
    /// Reads the attempt again with its entry and its task: what the caller has is from before the lock. An attempt
    /// that lost one of them is superseded.
    pub(super) async fn standing<O: From<Superseded>>(
        &self,
        attempt: i64,
        entry: i64,
        needs: &Needs,
    ) -> Result<Standing, End<O>> {
        let store = &self.ctx.store;
        let Some(attempt) = store.gate_attempt(attempt).await? else {
            return Err(superseded("the attempt no longer exists"));
        };
        if !needs.states.contains(&attempt.state) {
            return Err(superseded(format!("the attempt is {} {}", attempt.state, needs.otherwise)));
        }
        let active = store.active_gate_attempt_for(entry).await?;
        if active.is_none_or(|active| active.id != attempt.id) {
            return Err(superseded(needs.replaced));
        }
        let Some(entry) = store.gate_row(entry).await? else {
            let why = "the gate entry no longer exists";
            return Err(self.gives_up(&attempt, "orphaned", why, why).await);
        };
        let Some(task) = store.task(&entry.task_id).await? else {
            let why = "the task no longer exists";
            return Err(self.gives_up(&attempt, "orphaned", why, why).await);
        };
        if entry.state != GateState::Checking || task.state != TaskState::Gate {
            return Err(self.gives_up(&attempt, "invalid_state", "the gate entry or task moved", needs.moved).await);
        }
        Ok(Standing { attempt, entry, task })
    }

    /// Supersedes `attempt` for `cause`, with `reason` in its row, and ends what was to be done with it: `why`.
    pub(super) async fn gives_up<O: From<Superseded>>(
        &self,
        attempt: &GateAttemptRow,
        cause: &str,
        reason: &str,
        why: &str,
    ) -> End<O> {
        match self.supersede(attempt, cause, reason, MoveDelta::NONE, u32::from(failure::bounds_retries(cause))).await {
            Ok(_) => superseded(why),
            Err(e) => End::Failed(e),
        }
    }
}
