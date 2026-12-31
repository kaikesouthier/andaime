//! What a try on main found: it is stored, and the owner hears of what changed.

use super::Prover;
use super::state::Round;
use crate::run::RunEvent;
use crate::run::done::short;
use crate::run::prove::next::Case;
use crate::run::prove::script::Seen;
use crate::run::prove::{Standing, shaky, standing, took};
use andaime_store::{Level, NewEvent, NewProofRun, OutcomeState, ProofResult, StoreError};

impl Prover {
    /// Whether the store has an answer about the outcome `id` on a main that was read after `since`.
    pub(super) async fn newer(&self, id: &str, since: i64) -> Result<bool, StoreError> {
        let runs = self.ctx.store.proof_runs_on_main(&self.ctx.settings.project, id, since).await?;
        Ok(runs.iter().any(|r| r.run.began > since))
    }

    /// Stores what a proof found on main, and says so when it changes how the outcome stands.
    pub(in crate::run::prove) async fn found(
        &self,
        case: &Case,
        round: &Round,
        ms: i64,
        seen: Seen,
    ) -> Result<(), StoreError> {
        let row = &case.row;
        let seen = took::judged(&self.ctx, row, case.version, seen).await?;
        if !seen.notes.is_empty() {
            tracing::info!(outcome = %row.id, notes = %seen.notes, "a proof's notes");
        }
        if self.newer(&row.id, round.since).await? {
            tracing::info!(outcome = %row.id, result = %seen.result, "an outcome was tried on a newer main meanwhile");
            return Ok(());
        }
        let run = NewProofRun {
            project: row.project.clone(),
            outcome: row.id.clone(),
            proof: case.version,
            recipe: round.recipe,
            commit: round.commit.clone(),
            worker: round.worker.clone(),
            task: None,
            result: seen.result,
            green: seen.green,
            detail: seen.detail.clone(),
            log: seen.log,
            began: round.since,
            ms,
        };
        self.ctx.store.add_proof_run(run).await?;
        if let Some(chance) = &seen.chance {
            shaky::note(&self.ctx, &row.id, chance).await?;
        }
        let works = seen.result == ProofResult::Green;
        if works || seen.green > row.best {
            self.ctx.store.outcome_reached(&row.project, &row.id, seen.green).await?;
        }
        if works && row.state == OutcomeState::Stuck {
            self.ctx.store.set_outcome_state(&row.project, &row.id, OutcomeState::Active, "").await?;
        }
        if works && standing(row, case.last.as_ref()) != Standing::Works {
            self.ctx.emit(RunEvent::Works { outcome: row.id.clone() });
        }
        tracing::info!(outcome = %row.id, result = %seen.result, green = seen.green, commit = %short(&round.commit), ms,
            "an outcome was tried on main");
        if let Some((level, title)) = news(case, seen.result, seen.green) {
            let detail = if works { row.data.says.clone() } else { format!("{}\n{}", row.data.says, seen.detail) };
            self.tell(level, &row.id, title, detail).await;
        }
        Ok(())
    }

    pub(in crate::run::prove) async fn tell(&self, level: Level, outcome: &str, title: String, detail: String) {
        let event = NewEvent { level, kind: "outcome", subject: outcome.to_owned(), title, detail, link: "overview" };
        if let Err(error) = self.ctx.store.add_event(event).await {
            tracing::warn!(%error, "could not record an outcome's news");
        }
        self.ctx.emit(RunEvent::Run);
    }
}

/// What a run changed, for the owner: a new step works, all of them do, or they no longer do.
fn news(case: &Case, result: ProofResult, green: u32) -> Option<(Level, String)> {
    let row = &case.row;
    let was = standing(row, case.last.as_ref());
    let steps = row.steps();
    match result {
        ProofResult::Green if was != Standing::Works => Some((Level::Info, format!("{} works now", row.id))),
        ProofResult::Green => None,
        ProofResult::Broken if case.last.as_ref().is_some_and(|l| l.run.result == ProofResult::Broken) => None,
        ProofResult::Broken => Some((Level::Warn, format!("The test of {} failed by itself", row.id))),
        ProofResult::TimedOut => None,
        _ if was == Standing::Works => {
            Some((Level::Warn, format!("{} does not work any more: step {} of {steps}", row.id, green + 1)))
        }
        _ if green > row.best => Some((Level::Info, format!("{}: step {green} of {steps} works now", row.id))),
        _ => None,
    }
}
