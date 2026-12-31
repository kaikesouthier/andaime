//! What a session hears of its task while it runs: that it matters more or less now, that nobody needs it any more, and
//! that the outcome it is for works already.

use crate::run::supervisor::{RETIRED, Supervisor};
use andaime_store::{TaskRow, TaskState};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A session whose task was taken out ends by itself within this time if it did that, by `finish`.
const TAKEN_OUT_AFTER: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });

/// What whoever works on `task` hears when its `outcome` works on main.
fn works_already(task: &TaskRow, outcome: &str) -> String {
    if task.writes_test().is_some() {
        return format!(
            "The test of {outcome} passes on main now: the machine has just tried it. If it was to be changed only because \
             it failed there, leave it as it is and call `finish` with `blocked` and that reason. If it asks for \
             something wrong whatever the product does, go on."
        );
    }
    format!(
        "{outcome} works on main now: the machine has just tried all its steps there. If your task asks for nothing \
         beyond that, there is nothing left to build: undo what you changed and call `finish` with `outcome` = \
         `already_satisfied`. Go on only with what the task asks for and main still does not do."
    )
}

impl Supervisor {
    /// Tells `agent` that `outcome` works on main when its `task` is for that: it would go on for an hour at what is done,
    /// and before others. Work that waits at the gate or landed is what made it work.
    pub(super) async fn hear_it_works(&self, agent: &str, task: &str, outcome: &str) {
        let Ok(Some(row)) = self.inner.ctx.store.task(task).await else { return };
        let at_work = matches!(row.state, TaskState::Running | TaskState::SentBack);
        if !at_work || row.data.outcome.as_deref() != Some(outcome) {
            return;
        }
        if !self.message(agent, &works_already(&row, outcome)) {
            tracing::warn!(%agent, %task, %outcome, "that its outcome works did not fit the session's inbox");
        }
        self.as_urgent_as(agent, &row).await;
    }

    /// Has the session of `agent` go on as urgent as its `task` is now.
    async fn as_urgent_as(&self, agent: &str, task: &TaskRow) {
        match self.urgency_of(task).await {
            Ok((priority, _)) => {
                if let Some(live) = self.live().get(agent).filter(|live| live.task == task.id) {
                    live.ctl.urgency.set(priority);
                }
            }
            Err(error) => tracing::warn!(%agent, task = %task.id, %error, "a session goes on as urgent as it was"),
        }
    }

    /// Brings what became of `task` to the session of `agent` on it. It goes on as urgent as the task is now, and it is
    /// stopped when somebody took the task out: nobody needs what it does. A session that ended the task itself is
    /// given time to end too.
    pub(super) async fn follow_task(&self, agent: &str, task: &str, gone: &CancellationToken) {
        let Ok(Some(row)) = self.inner.ctx.store.task(task).await else { return };
        if row.state != TaskState::Replaced {
            return self.as_urgent_as(agent, &row).await;
        }
        tokio::select! {
            () = gone.cancelled() => return,
            () = tokio::time::sleep(TAKEN_OUT_AFTER) => {}
        }
        match self.take_task(agent, task, RETIRED).await {
            Ok(_) => tracing::info!(%agent, %task, "its task was taken out, so its session ended"),
            Err(error) => tracing::warn!(%agent, %task, %error, "a session whose task was taken out goes on"),
        }
    }
}

#[cfg(test)]
#[path = "follow_tests.rs"]
mod tests;
