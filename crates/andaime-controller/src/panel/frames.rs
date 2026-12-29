//! The frames of the live socket, and who may watch which page over it.

use super::PanelState;
use super::error::ApiError;
use super::overview::LIVE_SLOW_GAP;
use super::views::{me_data, projects_data};
use crate::auth::policy::*;
use crate::auth::{Principal, authorize};
use crate::packed::LiveSocket;
use serde_json::json;
use tokio::time::Instant;

pub(super) fn page_permission(page: crate::pages::Page) -> Permission {
    match page {
        crate::pages::Page::Fleet => Permission::SystemFleetRead,
        crate::pages::Page::Providers => Permission::SystemProvidersRead,
        crate::pages::Page::Network => Permission::SystemSettingsRead,
        crate::pages::Page::Improve => Permission::SystemPlaybooksRead,
        crate::pages::Page::Settings => Permission::SystemSettingsRead,
    }
}

pub(super) fn run_page_permission(page: crate::run::api::WatchPage) -> Permission {
    match page {
        crate::run::api::WatchPage::Overview => Permission::ProjectRead,
        crate::run::api::WatchPage::Agents => Permission::AgentRead,
        crate::run::api::WatchPage::Tasks => Permission::TaskRead,
    }
}

/// The projects list and who is signed in, still to be sent to a live socket. When the store
/// fails nothing goes out, so the panel keeps what it has, and the next try is a moment later.
pub(super) struct Lists {
    pub(super) projects: bool,
    pub(super) me: bool,
    pub(super) next: Instant,
}

impl Lists {
    pub(super) fn due(&self) -> bool {
        (self.projects || self.me) && Instant::now() >= self.next
    }

    /// Sends what is still to be sent. `false`: the socket is gone.
    pub(super) async fn send(&mut self, st: &PanelState, socket: &mut LiveSocket, principal: &Principal) -> bool {
        if self.projects {
            match projects_data(st, principal).await {
                Ok(data) => {
                    if !socket.text(json!({"type": "projects", "data": data}).to_string()).await {
                        return false;
                    }
                    self.projects = false;
                }
                Err(e) => tracing::warn!(error = ?e, "could not build the projects list"),
            }
        }
        if self.me {
            match me_data(st, principal).await {
                Ok(data) => {
                    if !socket.text(json!({"type": "me", "data": data}).to_string()).await {
                        return false;
                    }
                    self.me = false;
                }
                Err(e) => tracing::warn!(error = ?e, "could not build the principal"),
            }
        }
        self.next = Instant::now() + LIVE_SLOW_GAP;
        true
    }
}

/// The live message for a project the socket cannot follow: it is gone, or not this user's.
#[must_use]
pub fn watch_error_frame(project: &str, error: &str, status: u16) -> String {
    json!({"type": "watch_error", "project": project, "error": error, "status": status}).to_string()
}

/// The live message for a page that could not be built, or the agent or task open on it
/// (`detail`). The page says so until its next good message.
#[must_use]
pub fn page_error_frame(project: &str, page: &str, detail: Option<&str>, error: &str, status: u16) -> String {
    json!({"type": "page_error", "project": project, "page": page, "detail": detail, "error": error, "status": status})
        .to_string()
}

pub(super) fn response_error_frame(id: &str, project: &str, error: &str, status: u16) -> String {
    json!({"type": "response", "id": id, "project": project, "ok": false, "error": error, "status": status}).to_string()
}

pub(super) fn subscription_error_text(id: &str, project: &str, error: &str, status: u16) -> String {
    json!({"type": "subscription_error", "id": id, "project": project, "error": error, "status": status}).to_string()
}

/// The project a message is about: the one it names, or the one the socket follows. Before the first
/// project there is none, and what needs none (who is signed in, the machines) is answered all the same:
/// what needs one looks for it itself.
pub(super) fn frame_project(
    st: &PanelState,
    principal: &Principal,
    requested: Option<&str>,
    selected: &str,
) -> Result<String, ApiError> {
    let target = requested.map_or_else(|| selected.to_owned(), str::to_owned);
    if !st.projects.contains(&target) && !(requested.is_none() && st.projects.ids().is_empty()) {
        return Err(ApiError::NotFound("no such project"));
    }
    if requested.is_some() {
        authorize(principal, Permission::ProjectRead, Some(&target))?;
    }
    Ok(target)
}
