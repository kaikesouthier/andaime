//! The Overview as each person may see it, built once for all who watch it.

use super::error::ApiError;
use super::{DemoQuery, PanelState, signed_in};
use crate::auth::policy::*;
use crate::auth::{Auth, Principal, Via};
use crate::overview::{Overview, demo};
use andaime_store::{GlobalRole, ProjectRole};
use axum::Json;
use axum::extract::{Query, State};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Two live pushes of one kind are at least this far apart, however busy the hub is.
pub(crate) const LIVE_MIN_GAP: Duration = Duration::from_millis(500);
/// The gap for what is large or changes all the time in a busy run (the Overview, the Tasks page)
/// and before another try of what could not be built.
pub(crate) const LIVE_SLOW_GAP: Duration = Duration::from_secs(2);
/// The gap for everything while nobody sees the panel: enough to draw it nearly right the moment it
/// is looked at, and next to nothing for the controller however many tabs are left open.
pub(crate) const LIVE_HIDDEN_GAP: Duration = Duration::from_secs(30);

/// How long the live sockets of a project share one built Overview.
const OVERVIEW_LIFE: Duration = Duration::from_secs(1);
/// The same for the sockets of hidden panels, whose pushes are far apart.
const HIDDEN_OVERVIEW_LIFE: Duration = Duration::from_secs(15);

async fn overview_now(st: &PanelState, project: &str, demo_mode: bool, via: Via) -> Result<Overview, ApiError> {
    if demo_mode {
        return Ok(demo());
    }
    let spend = st.projects.model_hub().budget().spend();
    let Some(config) = st.projects.project_config(project) else {
        return Err(ApiError::Conflict(format!("project `{project}` has a configuration error")));
    };
    let mut overview = st.overview.snapshot_for(&config, signed_in(via), spend.clone()).await?;
    overview.results = st.overview.results.stamp(&st.repos, project).await.unwrap_or_else(|e| {
        tracing::warn!(%project, error = %e, "could not look for the project's own numbers");
        None
    });
    Ok(overview.with_spend(spend))
}

/// What a caller with `role` globally and `project_role` in the project may see: global permissions
/// stay global-only, while project permissions also come from their project membership.
fn may_see(role: GlobalRole, project_role: Option<ProjectRole>, permission: Permission) -> bool {
    global_role_grants(role, permission) || project_role.is_some_and(|project| project_role_grants(project, permission))
}

/// The Overview as this caller may see it: a project's member gets neither the machine's events
/// nor what its accounts spend.
pub(crate) async fn overview_for(
    st: &PanelState,
    project: &str,
    demo_mode: bool,
    principal: &Principal,
) -> Result<Overview, ApiError> {
    let whole = overview_now(st, project, demo_mode, principal.via).await?;
    let project_role = principal.role_in(project);
    Ok(whole.seen_by(|p| may_see(principal.global_role, project_role, p)))
}

/// Each project's Overview as last built, shared by its live sockets: ten open tabs cost one
/// build, not ten.
#[derive(Default)]
pub(super) struct OverviewCache {
    projects: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<BuiltOverview>>>>>,
}

struct BuiltOverview {
    /// When its build began: a change seen before that is in it.
    at: Instant,
    data: Overview,
}

impl OverviewCache {
    /// The Overview for a caller signed in by `via`, as `role` globally and `project_role` in the
    /// project, and when its build began: the last one built if it is younger than `life` and not
    /// older than `since`. One caller builds, the others wait for its copy.
    pub(super) async fn get(
        &self,
        st: &PanelState,
        project: &str,
        demo_mode: bool,
        (via, role, project_role): (Via, GlobalRole, Option<ProjectRole>),
        since: Option<Instant>,
        life: Duration,
    ) -> Result<(Instant, Overview), ApiError> {
        if demo_mode {
            return Ok((Instant::now(), demo()));
        }
        let slot = {
            let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(projects.entry(project.to_owned()).or_default())
        };
        let mut last = slot.lock().await;
        let built = match last.take() {
            Some(b) if b.at.elapsed() < life && since.is_none_or(|s| s <= b.at) => b,
            _ => {
                let at = Instant::now();
                BuiltOverview { at, data: overview_now(st, project, false, via).await? }
            }
        };
        let built = last.insert(built);
        let mut data = built.data.clone();
        // All that differs between two callers: how they signed in, and what they may see.
        data.controller.signed_in = signed_in(via);
        Ok((built.at, data.seen_by(|p| may_see(role, project_role, p))))
    }
}

/// When a live socket pushes the Overview. A question for the owner or a change of the run goes
/// out as soon as [`LIVE_MIN_GAP`] allows. The rest (a heartbeat, a call that ended, an agent's
/// state: many a second in a busy run) waits for the next push, [`LIVE_SLOW_GAP`] after the last.
/// While nobody sees the panel, all of it waits for [`LIVE_HIDDEN_GAP`].
pub(super) struct OverviewPushes {
    hidden: bool,
    pub(super) dirty: bool,
    pub(super) next: Instant,
    /// Nothing goes out before this.
    soonest: Instant,
    /// The last change seen: a copy built before it leaves the Overview dirty.
    changed: Option<Instant>,
    /// The last change that does not wait: the next copy must show it.
    pub(super) urgent: Option<Instant>,
}

impl OverviewPushes {
    /// The first push is due at once.
    pub(super) fn new(now: Instant, hidden: bool) -> Self {
        Self { hidden, dirty: true, next: now, soonest: now, changed: None, urgent: None }
    }

    /// Nobody sees the panel any more, or somebody does: that one is brought up to date at once.
    pub(super) fn set_hidden(&mut self, now: Instant, hidden: bool) {
        self.hidden = hidden;
        self.dirty |= !hidden;
        self.next = if hidden { now + LIVE_HIDDEN_GAP } else { now };
    }

    pub(super) fn life(&self) -> Duration {
        if self.hidden { HIDDEN_OVERVIEW_LIFE } else { OVERVIEW_LIFE }
    }

    pub(super) fn change(&mut self, now: Instant) {
        self.dirty = true;
        self.changed = Some(now);
    }

    pub(super) fn urgent(&mut self, now: Instant) {
        self.change(now);
        self.urgent = Some(now);
        if !self.hidden {
            self.next = self.next.min(self.soonest);
        }
    }

    pub(super) fn due(&self, now: Instant) -> bool {
        self.dirty && now >= self.next
    }

    /// The copy whose build began at `built` went out, or none could be built: then it is tried
    /// again.
    pub(super) fn pushed(&mut self, now: Instant, built: Option<Instant>) {
        self.dirty = built.is_none_or(|at| self.changed.is_some_and(|c| c > at));
        if built.is_some() {
            self.urgent = None;
        }
        self.next = now + if self.hidden { LIVE_HIDDEN_GAP } else { LIVE_SLOW_GAP };
        self.soonest = now + LIVE_MIN_GAP;
    }
}

pub(super) async fn overview(
    State(st): State<PanelState>,
    auth: Auth<ProjectRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Overview>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(overview_for(&st, project, q.demo.is_some(), &auth.principal).await?))
}

#[cfg(test)]
#[path = "overview_tests.rs"]
mod tests;
