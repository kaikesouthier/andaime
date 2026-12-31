//! What a project shows of itself: how it stands, which run it is in, how far it got and whether it
//! needs the owner.

use super::ProjectRegistry;
use crate::run::desk::cards_on_desk;
use crate::run::prove::{self, Standing};
use andaime_store::{CardKind, ProjectState, StoreError};
use futures::try_join;
use serde::Serialize;
use std::sync::PoisonError;

/// The lifecycle status a project shows in the switcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Created,
    Starting,
    Running,
    Paused,
    Stopping,
    Done,
    Archived,
    Error,
}

impl ProjectStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopping => "stopping",
            Self::Done => "done",
            Self::Archived => "archived",
            Self::Error => "error",
        }
    }
}

/// A project's public description, without the caller-specific role/permissions fields.
#[derive(Clone, Debug, Serialize)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub state: ProjectState,
    pub status: ProjectStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<u32>,
    pub paused: bool,
    pub done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_test: Option<String>,
}

/// What a list of projects says of each beside how it stands: what is being done, how far it got,
/// and whether the owner is needed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProjectWork {
    /// Agents that think, use a tool or wait for a model now, the center's among them.
    pub agents_working: u32,
    pub agents_total: u32,
    /// Outcomes whose proof was green when it last ran on main, or that the owner said yes to.
    pub outcomes_proven: u32,
    /// Outcomes that are there and only wait for the owner's look: each has a card on the desk.
    pub outcomes_looks: u32,
    /// The outcomes that count.
    pub outcomes_total: u32,
    /// What only the owner can answer: open questions on the desk, and outcomes that wait for a
    /// word.
    pub waits_for_owner: u32,
}

impl ProjectRegistry {
    /// Base info for one project, including its derived status/run.
    ///
    /// # Errors
    /// The store failed.
    pub async fn info(&self, id: &str) -> Result<Option<ProjectInfo>, StoreError> {
        let entry = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state.entries.get(id).cloned()
        };
        let Some(entry) = entry else { return Ok(None) };
        let mut info = ProjectInfo {
            id: entry.id.clone(),
            name: entry.name.clone(),
            description: entry.description.clone(),
            state: entry.state,
            status: ProjectStatus::Created,
            run: None,
            paused: false,
            done: false,
            error: entry.error.clone().or_else(|| entry.failed.clone()),
            goal: entry.config.as_ref().map(|c| c.project.goal.clone()),
            done_test: entry.config.as_ref().and_then(|c| c.project.done_test.clone()),
        };
        if entry.error.is_some() {
            info.status = ProjectStatus::Error;
            return Ok(Some(info));
        }
        if entry.state == ProjectState::Archived {
            info.status = ProjectStatus::Archived;
        } else if let Some(phase) = entry.phase {
            info.status = phase;
        } else if entry.failed.is_some() {
            info.status = ProjectStatus::Error;
        } else if entry.runtime.is_none() && entry.state == ProjectState::Paused {
            info.status = ProjectStatus::Paused;
        }
        if let Some(rt) = &entry.runtime
            && let Some(run) = rt.ctx.store.run_by_id(rt.ctx.run_id).await?
        {
            info.run = Some(rt.ctx.store.run_number(&run).await?);
            info.paused = run.paused;
            info.done = run.is_done();
            if entry.phase.is_none() && entry.state != ProjectState::Archived {
                info.status = if run.is_done() {
                    ProjectStatus::Done
                } else if run.paused {
                    ProjectStatus::Paused
                } else {
                    ProjectStatus::Running
                };
            }
        }
        Ok(Some(info))
    }

    /// What is done and waits in one project now. One that does not run has agents, and none at work.
    ///
    /// # Errors
    /// The store failed.
    pub async fn work(&self, id: &str) -> Result<ProjectWork, StoreError> {
        let store = &self.shared.store;
        let mut work = ProjectWork::default();
        let run = async {
            let Some(run) = store.open_run(id).await? else { return Ok(None) };
            try_join!(store.agent_counts(run.id), cards_on_desk(store, &run)).map(Some)
        };
        let (run, outcomes) = try_join!(run, prove::list_of(store, id))?;
        if let Some((agents, cards)) = run {
            let runs = self.runtime(id).is_some();
            for count in agents {
                work.agents_total = work.agents_total.saturating_add(count.n);
                if runs && matches!(count.state.as_str(), "thinking" | "tool" | "queued") {
                    work.agents_working = work.agents_working.saturating_add(count.n);
                }
            }
            let asked = cards.into_iter().filter(|c| c.kind == CardKind::Decision).count();
            work.waits_for_owner = u32::try_from(asked).unwrap_or(u32::MAX);
        }
        for (row, last) in outcomes {
            let state = prove::standing(&row, last.as_ref());
            work.outcomes_total = work.outcomes_total.saturating_add(1);
            work.outcomes_proven = work.outcomes_proven.saturating_add(u32::from(state == Standing::Works));
            work.outcomes_looks = work.outcomes_looks.saturating_add(u32::from(row.data.look.is_open()));
            work.waits_for_owner = work.waits_for_owner.saturating_add(u32::from(prove::asks(&row, state)));
        }
        Ok(work)
    }

    /// Every configured project's base info, sorted by id.
    ///
    /// # Errors
    /// The store failed.
    pub async fn list_infos(&self) -> Result<Vec<ProjectInfo>, StoreError> {
        let ids = self.ids();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(info) = self.info(&id).await? {
                out.push(info);
            }
        }
        Ok(out)
    }
}
