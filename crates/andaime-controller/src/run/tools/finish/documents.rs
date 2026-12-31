//! What a research task wrote: documents go to main without a gate attempt of their own.

use super::commit::Work;
use super::ending::Ending;
use super::{Over, finished, refused};
use crate::run::RunEvent;
use crate::run::dispatch::landing;
use crate::run::tools::closing::{outside_lease, refusal};
use andaime_agent::HostResult;
use andaime_store::{FinishOutcome, StoreError};
use serde_json::json;

impl Ending<'_> {
    /// Ends research here, unless its files have to go through the gate.
    pub(super) async fn end_with_documents(&mut self, work: &Work) -> Result<(), Over> {
        if work.changed.is_empty() {
            let done = "Finished: your notes are in the shared memory; you wrote no file to put on main.";
            return Err(Over::Told(self.close(done).await?));
        }
        if !work.outside.is_empty() || !landing::documents_only(&work.changed) {
            return Ok(());
        }
        let Self { tool, ctx, caller, exec_id, .. } = *self;
        match tool.inspect(ctx, caller, exec_id, &self.task, &work.place, &work.sha).await? {
            landing::Finding::Plain => Err(Over::Told(self.hold_documents(work).await?)),
            landing::Finding::Secret(place) => Err(refused(format!(
                "Error: {place} looks like it holds a key, token or password, so the task is not finished. \
                 Take it out (write `<token>` in its place), then call `finish` again."
            ))),
            landing::Finding::Unfit(why) => {
                tracing::info!(task = %self.task.id, %why, "research files go through the merge gate");
                Ok(())
            }
        }
    }

    /// Has the documents wait until they land with those of others.
    async fn hold_documents(&mut self, work: &Work) -> Result<HostResult, Over> {
        // They land without the gate, but not without its quick checks: what these
        // find would come back much later, from a check of many tasks' files.
        self.quick_checks(work, &work.sha).await?;
        let mut result = self.status.clone();
        if let Some(fields) = result.as_object_mut() {
            fields.insert(landing::COMMIT.into(), json!(work.sha));
        }
        let (ctx, id) = (self.ctx, &self.task.id);
        let policy = ctx.settings.lease_policy;
        let held =
            match ctx.store.hold_research(ctx.run_id, id, &self.caller.agent, &result, &work.changed, policy).await {
                Ok(outcome) => outcome,
                Err(StoreError::LeaseOutside { files }) => return Ok(outside_lease(&files)),
                Err(e) => return Err(e.into()),
            };
        match held {
            FinishOutcome::Done(_) => {}
            refused => return Ok(refusal(ctx, id, refused).await?),
        }
        ctx.emit(RunEvent::Task { id: id.clone() });
        Ok(finished(format!(
            "Finished: your notes are in the shared memory, and the {} file(s) you wrote go to main soon.",
            work.changed.len()
        )))
    }
}
