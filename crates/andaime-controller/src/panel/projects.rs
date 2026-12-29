//! Projects: made, changed, started, paused, put away and deleted.

use super::PanelState;
use super::error::ApiError;
use super::run::{PauseBody, checkout_at, set_run_paused};
use super::views::{project_view, projects_data};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::policy::*;
use crate::auth::{Auth, Principal, PrincipalExtractor, authorize};
use crate::brief::Brief;
use crate::project::team::{Reach, TeamPatch};
use crate::project::{ProjectError, ProjectPatch};
use andaime_store::AuditOutcome;
use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

// ---- projects: list, create, read, edit, lifecycle ---------------------------------------------

pub(super) async fn list_projects(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(projects_data(&st, &principal).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateProjectBody {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    goal: String,
    #[serde(default)]
    done_test: Option<String>,
    /// What the project is for, in the owner's words. Without one the goal is taken for it.
    #[serde(default)]
    brief: String,
    /// The owner sees the list made from it before more than its first outcome is worked on.
    #[serde(default)]
    show_list_first: bool,
    /// The brief stays out of the repository that is imported.
    #[serde(default)]
    brief_outside: bool,
    #[serde(default)]
    import_path: Option<String>,
    /// How many agents work on it at once. Without a number: what suits the workers and the models.
    #[serde(default)]
    agents: Option<u32>,
    /// The network profile of all its agents and of its checks. Without one: `direct`.
    #[serde(default)]
    network: Option<String>,
    /// Or the only sites they may open.
    #[serde(default)]
    sites: Option<Vec<String>>,
    /// The files and folders no agent may change.
    #[serde(default)]
    owned: Vec<String>,
}

impl CreateProjectBody {
    /// The goal and the brief of the new project.
    fn asked(&self) -> Result<(String, Brief), ApiError> {
        let from_goal = self.brief.trim().is_empty();
        let text = if from_goal { &self.goal } else { &self.brief };
        if self.brief_outside && self.import_path.is_none() {
            return Err(ApiError::BadRequest(
                "an empty repository begins with the brief: it cannot lie outside".into(),
            ));
        }
        let text = match text.trim().is_empty() {
            true => String::new(),
            false => crate::brief::check(text).map_err(ApiError::BadRequest)?,
        };
        let goal = if self.goal.trim().is_empty() { crate::brief::goal(&text) } else { self.goal.clone() };
        let (outside, show_first) = (self.brief_outside, self.show_list_first);
        Ok((goal, Brief { text, outside, from_goal, show_first, ..Brief::default() }))
    }
}

/// Takes the brief that came with an imported repository, if nobody wrote one.
pub(super) async fn adopt_brief(st: &PanelState, project: &str) -> Result<(), ApiError> {
    let taken = crate::brief::adopt(&st.store, &st.repos, project).await.map_err(ProjectError::from)?;
    let Some(taken) = taken else { return Ok(()) };
    if st.projects.info(project).await?.and_then(|p| p.goal).is_none_or(|goal| goal.trim().is_empty()) {
        let goal_of_brief = Some(crate::brief::goal(&taken.text));
        let patch = ProjectPatch { goal_of_brief, ..Default::default() };
        st.projects.update_project(project, patch).await?;
    }
    Ok(())
}

/// What a request asks for, in a line for the activity list: only what it names.
fn told(parts: impl IntoIterator<Item = (&'static str, Option<String>)>) -> String {
    let named = parts.into_iter().filter_map(|(what, value)| Some(format!("{what}: {}", value?)));
    named.collect::<Vec<_>>().join(", ")
}

pub(super) async fn create_project(
    State(st): State<PanelState>,
    auth: Auth<SystemProjectsCreate>,
    Json(b): Json<CreateProjectBody>,
) -> Result<Json<Value>, ApiError> {
    // Before the project is there: one without its code would be in the way of the next try.
    let checkout = b.import_path.as_deref().map(checkout_at).transpose()?;
    let id = b.id.trim().to_owned();
    let (goal, brief) = b.asked()?;
    let (name, done_test) = (b.name.as_deref(), b.done_test.as_deref());
    let reach = Reach::asked(b.network, b.sites).map_err(ApiError::BadRequest)?;
    let said = told([
        ("name", Some(b.name.clone().unwrap_or_else(|| id.clone()))),
        ("agents", b.agents.map(|n| n.to_string())),
        ("network", reach.as_ref().map(Reach::to_string)),
        ("only the owner changes", (!b.owned.is_empty()).then(|| b.owned.join(" "))),
    ]);
    let limits = (b.agents, reach.as_ref(), b.owned);
    st.projects.create_project(&id, name, &b.description, (&goal, brief), done_test, limits).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.create",
        Some(&id),
        &id,
        AuditOutcome::Ok,
        &said,
    )
    .await;
    if let Some(path) = checkout {
        let commit = st.repos.import(&id, &path).await.map_err(|e| ApiError::BadRequest(e.to_string()))?;
        adopt_brief(&st, &id).await?;
        crate::project::record_project_event(
            &st.store,
            &id,
            "repo",
            format!("Imported the code of {id}"),
            format!("main is {commit}"),
            "tasks",
        )
        .await;
        record_audit(
            &st,
            &AuditActor::from_principal(&auth.principal),
            "project.import",
            Some(&id),
            &id,
            AuditOutcome::Ok,
            &format!("commit={commit}"),
        )
        .await;
    }
    let detail = project_view(&st, &auth.principal, &id).await?.ok_or(ApiError::Internal)?;
    Ok(Json(detail))
}

pub(super) async fn get_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectRead>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let detail = project_view(&st, &auth.principal, project).await?.ok_or(ApiError::NotFound("no such project"))?;
    Ok(Json(detail))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PatchProjectBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    done_test: Option<String>,
    /// How many agents each cluster has at all times, by its id: `{"research": 10, "plan": 10}`.
    #[serde(default)]
    team: std::collections::BTreeMap<String, u32>,
    /// The most agents of all clusters together, while there is work for them.
    #[serde(default)]
    max_agents: Option<u32>,
    /// The most documents the first wave may write.
    #[serde(default)]
    wave_tasks: Option<u32>,
    /// The network profile of all its agents and of its checks: `offline`, or one of `[network.profiles]`.
    #[serde(default)]
    network: Option<String>,
    /// Or the only sites they may open, in place of those it had.
    #[serde(default)]
    sites: Option<Vec<String>>,
    /// The one model its agents work with, or several with commas: of those `[roles.worker]` names.
    #[serde(default)]
    model: Option<String>,
    /// The only AI servers and models that get anything of it, in whatever role; an empty list lifts that.
    #[serde(default)]
    ai_only: Option<Vec<String>>,
    /// Its agents only read, and write nothing but answers in these folders: no command line, no web, and all of
    /// it offline. An empty list lifts that.
    #[serde(default)]
    fills_in: Option<Vec<String>>,
    /// Whether an agent reviews each piece before it is merged. `false` only where agents only read.
    #[serde(default)]
    reviewer: Option<bool>,
    /// Whether what works is looked at for more than its goals ask, by the critic and the types of agents.
    #[serde(default)]
    critic: Option<bool>,
    /// Whether the tasks handed in by the owner keep their title, text and test.
    #[serde(default)]
    as_written: Option<bool>,
    /// Its part of the models where several projects want them, 0.1 to 10; 1 is the usual.
    #[serde(default)]
    weight: Option<f64>,
    /// What every change must meet, as its builders, reviewers and planner read it; empty: nothing of its own.
    #[serde(default)]
    standards: Option<String>,
    /// The files and folders no agent may change, in place of those it had; an empty list frees all.
    #[serde(default)]
    owned: Option<Vec<String>>,
    /// The commit on main as of which those are put back first.
    #[serde(default)]
    owned_from: Option<String>,
}

/// Changes a project's name, words or team. The answer's `takes_effect` says when a new team counts.
pub(super) async fn patch_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    Json(b): Json<PatchProjectBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let done_test = b.done_test.map(|value| {
        let trimmed = value.trim().to_owned();
        if trimmed.is_empty() { None } else { Some(trimmed) }
    });
    let goal = b.goal.clone();
    let reach = Reach::asked(b.network, b.sites).map_err(ApiError::BadRequest)?;
    let team = TeamPatch {
        agents: b.team,
        most: b.max_agents,
        wave_tasks: b.wave_tasks,
        reach,
        model: b.model,
        ai_only: b.ai_only,
        fills_in: b.fills_in,
        reviewer: b.reviewer,
        critic: b.critic,
        as_written: b.as_written,
        weight: b.weight,
        standards: b.standards,
        owned: b.owned,
        owned_from: b.owned_from,
    };
    st.projects
        .update_project(
            &project,
            ProjectPatch { name: b.name, description: b.description, goal: b.goal, done_test, ..Default::default() },
        )
        .await?;
    if let Some(goal) = goal {
        crate::brief::follow_goal(&st.store, &project, &goal).await.map_err(ProjectError::from)?;
    }
    let (mut takes_effect, mut said) = (None, String::new());
    if !team.is_empty() {
        let (projects, id) = (st.projects.clone(), project.clone());
        let TeamPatch {
            agents,
            most,
            wave_tasks,
            reach,
            model,
            ai_only,
            fills_in,
            reviewer,
            critic,
            as_written,
            weight,
            standards,
            owned,
            owned_from,
        } = &team;
        let clusters = || agents.iter().map(|(id, n)| format!("{id} {n}")).collect::<Vec<_>>().join(" ");
        said = told([
            ("team", (!agents.is_empty()).then(clusters)),
            ("at most", most.map(|n| format!("{n} agents"))),
            ("first documents", wave_tasks.map(|n| n.to_string())),
            ("network", reach.as_ref().map(Reach::to_string)),
            ("model", model.clone()),
            ("only these AI servers", ai_only.as_ref().map(|names| names.join(" "))),
            ("agents only read, and fill in", fills_in.as_ref().map(|folders| folders.join(" "))),
            ("a reviewer", reviewer.map(|on| if on { "yes" } else { "no" }.to_owned())),
            ("a critic", critic.map(|on| if on { "yes" } else { "no" }.to_owned())),
            ("tasks stay as handed in", as_written.map(|on| if on { "yes" } else { "no" }.to_owned())),
            ("weight", weight.map(|w| w.to_string())),
            (
                "what every change must meet",
                standards.as_ref().map(|text| format!("{} characters", text.trim().chars().count())),
            ),
            ("only the owner changes", owned.as_ref().map(|files| files.join(" "))),
            ("as of", owned_from.clone()),
        ]);
        takes_effect = Some(to_its_end(async move { projects.set_team(&id, &team).await }).await?);
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.update",
        Some(&project),
        &project,
        AuditOutcome::Ok,
        &said,
    )
    .await;
    let mut detail = project_view(&st, &auth.principal, &project).await?.ok_or(ApiError::Internal)?;
    if let (Some(when), Some(detail)) = (takes_effect, detail.as_object_mut()) {
        detail.insert("takes_effect".into(), json!(when));
    }
    Ok(Json(detail))
}

async fn project_lifecycle_response(
    st: &PanelState,
    principal: &Principal,
    project: &str,
    action: &str,
) -> Result<Json<Value>, ApiError> {
    record_audit(st, &AuditActor::from_principal(principal), action, Some(project), project, AuditOutcome::Ok, "")
        .await;
    let detail = project_view(st, principal, project).await?.ok_or(ApiError::NotFound("no such project"))?;
    Ok(Json(json!({"ok": true, "project": detail})))
}

/// Carries a lifecycle operation to its end though whoever asked is gone: half of a start would be a
/// run nobody knows of.
pub(crate) async fn to_its_end<T: Send + 'static>(
    operation: impl Future<Output = Result<T, crate::project::ProjectError>> + Send + 'static,
) -> Result<T, ApiError> {
    match tokio::spawn(operation).await {
        Ok(done) => Ok(done?),
        Err(e) => {
            tracing::error!(error = %e, "a project's lifecycle operation did not end");
            Err(ApiError::Internal)
        }
    }
}

pub(super) async fn start_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleStart>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.start(&id).await }).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "project.start").await
}

pub(super) async fn pause_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecyclePause>,
    Json(b): Json<PauseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    if !b.paused {
        authorize(&auth.principal, Permission::RunResume, Some(&project))?;
    }
    set_run_paused(&st, &project, b.paused).await?;
    project_lifecycle_response(&st, &auth.principal, &project, if b.paused { "run.pause" } else { "run.resume" }).await
}

pub(super) async fn run_new_project(State(st): State<PanelState>, auth: Auth<RunNew>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.run_new(&id).await }).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "run.new").await
}

pub(super) async fn archive_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleArchive>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.archive(&id).await }).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "project.archive").await
}

pub(super) async fn unarchive_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleUnarchive>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    st.projects.unarchive(&project).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "project.unarchive").await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteBody {
    /// The project's id, typed by the owner: it cannot be undone.
    confirm: String,
}

pub(super) async fn delete_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleDelete>,
    Json(b): Json<DeleteBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.delete(&id, &b.confirm).await }).await?;
    let actor = AuditActor::from_principal(&auth.principal);
    record_audit(&st, &actor, "project.delete", Some(&project), &project, AuditOutcome::Ok, "").await;
    Ok(Json(json!({"ok": true})))
}

#[cfg(test)]
#[path = "projects_tests.rs"]
mod tests;
