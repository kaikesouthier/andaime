//! The agents of a run that starts: made, placed on workers, and carried on where a stop cut them short.

use super::Wired;
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::supervisor::SupervisorError;
use andaime_store::{LeasePolicy, Level, NewAgent, NewEvent, StoreError};

impl Wired {
    /// Has every agent there and at work. With `desk`, the owner's desk has one too.
    pub(super) async fn begin(&self, desk: bool) -> Result<(), SupervisorError> {
        self.move_leases().await?;
        self.make_center(desk).await?;
        let agents = self.supervisor.ensure_agents().await?;
        let placed = self.supervisor.place().await?;
        let resumed = self.supervisor.resume_all().await?;
        let settings = &self.ctx.settings;
        tracing::info!(
            run = self.ctx.run_id,
            project = %settings.project,
            agents = agents.len(),
            placed = placed.len(),
            resumed = resumed.len(),
            excluded = ?settings.exclude_workers,
            sandboxes = settings.sandbox.is_some(),
            "the run starts"
        );
        Ok(())
    }

    /// One-shot migration under `lease_model = "optimistic"`: stored serial build tasks become
    /// optimistic write intent before agents are resumed or dispatched (the marker lives in
    /// the same transaction as the conversion).
    async fn move_leases(&self) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        if ctx.settings.lease_policy == LeasePolicy::Optimistic
            && let Some(migrated) = ctx.store.migrate_leases_to_optimistic(ctx.run_id).await?
        {
            let event = NewEvent {
                level: Level::Info,
                kind: "lease",
                subject: ctx.settings.project.clone(),
                title: "Leases moved to optimistic".into(),
                detail: format!(
                    "{} legacy tasks now run with optimistic write intent; exclusive scopes stay hard.",
                    migrated.len()
                ),
                link: "tasks",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(error = %e, "could not record the lease migration event");
            }
            tracing::info!(run = ctx.run_id, migrated = migrated.len(), "leases moved to optimistic");
        }
        Ok(())
    }

    /// The agents of the center cluster, there from the start: the panel shows them, and pausing the center
    /// holds them.
    async fn make_center(&self, desk: bool) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let desk = desk.then(|| (ctx.names.desk(), "desk"));
        for (id, role) in
            [(ctx.names.overseer(), "overseer"), (ctx.names.planner(1), "planner")].into_iter().chain(desk)
        {
            let agent = NewAgent { id, run_id: ctx.run_id, cluster: CONTROL_CLUSTER.into(), role: role.into() };
            ctx.store.upsert_agent(agent).await?;
        }
        Ok(())
    }
}
