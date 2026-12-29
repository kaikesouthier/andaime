//! Which project a request is about: the one it names, or the only one there is.

use crate::panel::{ApiError, PanelState};
use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::request::Parts;

/// A project id named by an explicit `/api/projects/{project}/...` path, if any.
#[must_use]
pub fn project_from_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/projects/")?;
    let segment = rest.split('/').next().unwrap_or_default();
    (!segment.is_empty()).then(|| segment.to_owned())
}

/// A project id selected for a request, in order: explicit `/api/projects/{project}/...` path,
/// `?project=` query, `X-Andaime-Project` header, else the registry's default project (the legacy
/// inline project unless `controller.default_project` names another). An unknown id is 404; no
/// project at all with several configured is a 400 asking the caller to choose.
///
/// # Errors
/// 404 for an unknown/format-invalid project, 400 when no default can be chosen.
pub(super) fn resolve_project_id(
    st: &PanelState,
    path: Option<String>,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Result<String, ApiError> {
    let query = uri.query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "project")
            .map(|(_, v)| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    });
    let header = headers
        .get("x-andaime-project")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    if let Some(project) = path.or(query).or(header) {
        if !st.projects.contains(&project) {
            return Err(ApiError::NotFound("no such project"));
        }
        return Ok(project);
    }
    if let Some(project) = st.projects.default_project() {
        return Ok(project);
    }
    let ids = st.projects.ids();
    if ids.len() == 1 {
        return Ok(ids.into_iter().next().unwrap_or_default());
    }
    Err(ApiError::BadRequest("choose a project with ?project=<id> or the X-Andaime-Project header".into()))
}

/// The project a request resolves to, without a permission check (for global-permission pages
/// whose payload still includes the selected project's settings/clusters).
pub struct ResolvedProject(pub String);

impl FromRequestParts<PanelState> for ResolvedProject {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &PanelState) -> Result<Self, ApiError> {
        let path_project = project_from_path(parts.uri.path());
        match resolve_project_id(st, path_project, &parts.headers, &parts.uri) {
            // The machines and the providers are there before the first project.
            Err(ApiError::BadRequest(_)) if st.projects.ids().is_empty() => Ok(Self(crate::panel::default_project(st))),
            project => project.map(Self),
        }
    }
}
