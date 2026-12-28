//! The live socket's watch messages for the run's pages.

use super::demo::{DEMO_AGENTS, DEMO_TASKS, demo_data};
use super::views::{TaskList, TaskPage, TasksPage, agent_detail, agents_page, task_detail_of, tasks_page_of};
use crate::panel::{ApiError, LIVE_MIN_GAP, LIVE_SLOW_GAP, PanelState, page_error_frame};
use andaime_store::StoreError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::broadcast;

/// Which page a live socket's panel shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchPage {
    #[default]
    Overview,
    Agents,
    Tasks,
}

impl WatchPage {
    fn name(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Agents => "agents",
            Self::Tasks => "tasks",
        }
    }

    /// Two pushes of the page are at least this far apart. A busy run changes its tasks many times
    /// a second, and the Tasks page is the largest of them.
    pub(crate) fn gap(self) -> Duration {
        match self {
            Self::Overview | Self::Agents => LIVE_MIN_GAP,
            Self::Tasks => LIVE_SLOW_GAP,
        }
    }
}

/// What a live socket's panel shows: a page, and the agent or task selected on it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Watch {
    pub page: WatchPage,
    #[serde(default)]
    pub detail: Option<String>,
}

impl Watch {
    /// The watched run page a parsed `watch` frame names, if its page is Overview, Agents or
    /// Tasks (the pages watcher handles the other five).
    #[must_use]
    pub(crate) fn from_parts(page: &str, detail: Option<String>) -> Option<Self> {
        let page: WatchPage = serde_json::from_value(Value::String(page.to_owned())).ok()?;
        Some(Self { page, detail })
    }
}

/// A client's `{"type":"watch",...}` message; `None` for anything else.
#[must_use]
pub fn parse_watch(text: &str) -> Option<Watch> {
    match crate::run::live_rpc::parse_client(text)? {
        crate::run::live_rpc::ClientMsg::Watch { page, detail, .. } => Watch::from_parts(&page, detail),
        _ => None,
    }
}

/// The next event of the run, if the panel has one; never ready otherwise.
///
/// # Errors
/// As [`broadcast::Receiver::recv`].
pub async fn next_event<T: Clone>(
    events: &mut Option<broadcast::Receiver<T>>,
) -> Result<T, broadcast::error::RecvError> {
    match events {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn message(kind: &'static str, project: &str, data: &impl Serialize) -> Option<String> {
    match serde_json::to_string(&json!({ "type": kind, "project": project, "data": data })) {
        Ok(text) => Some(text),
        Err(e) => {
            tracing::error!(error = %e, kind, "could not encode a live message");
            None
        }
    }
}

/// What one push of the watched page sends.
#[derive(Debug, Default)]
pub struct Round {
    /// The page, then the selected agent or task if there is one; a `page_error` in the place of
    /// whichever could not be built.
    pub frames: Vec<String>,
    /// The store failed: the same page may be read a moment later.
    pub failed: bool,
}

/// The live messages for what the panel watches. Nothing for the Overview, which has its own
/// pushes.
pub async fn watch_messages(st: &PanelState, project: &str, demo: bool, watch: &Watch) -> Round {
    let page = watch.page.name();
    let detail = watch.detail.as_deref().filter(|d| !d.is_empty());
    let missing = |id: &str, why: &'static str| {
        let (status, why) = ApiError::NotFound(why).parts();
        Some(page_error_frame(project, page, Some(id), &why, status.as_u16()))
    };
    let mut frames = Vec::new();
    let built: Result<(), StoreError> = async {
        match (watch.page, demo) {
            (WatchPage::Overview, _) => {}
            (WatchPage::Agents, true) => {
                let d = demo_data(DEMO_AGENTS);
                frames.extend(message("agents", project, &d.page));
                if let Some(id) = detail {
                    frames.extend(match d.details.get(id) {
                        Some(v) => message("agent", project, v),
                        None => missing(id, "no such agent"),
                    });
                }
            }
            (WatchPage::Tasks, true) => {
                let d = demo_data(DEMO_TASKS);
                frames.extend(message("tasks", project, &d.page));
                if let Some(id) = detail {
                    frames.extend(match d.details.get(id) {
                        Some(v) => message("task", project, v),
                        None => missing(id, "no such task"),
                    });
                }
            }
            (WatchPage::Agents, false) => {
                frames.extend(message("agents", project, &agents_page(st, project).await?));
                if let Some(id) = detail {
                    frames.extend(match agent_detail(st, project, id).await? {
                        Some(d) => message("agent", project, &d),
                        None => missing(id, "no such agent"),
                    });
                }
            }
            (WatchPage::Tasks, false) => {
                let Some(ctx) = st.projects.run_ctx(project) else {
                    frames.extend(message("tasks", project, &TasksPage::default()));
                    frames.extend(detail.and_then(|id| missing(id, "no such task")));
                    return Ok(());
                };
                // One read of the run's tasks for the page and the detail.
                let list = TaskList::read(&ctx, TaskPage::default()).await?;
                frames.extend(message("tasks", project, &tasks_page_of(st, project, &ctx, &list).await?));
                if let Some(id) = detail {
                    frames.extend(match task_detail_of(&ctx, &list, id).await? {
                        Some(d) => message("task", project, &d),
                        None => missing(id, "no such task"),
                    });
                }
            }
        }
        Ok(())
    }
    .await;
    let failed = built.is_err();
    if let Err(e) = built {
        let (status, why) = ApiError::from(e).parts();
        // With the page built, it is the selected agent or task that failed.
        let detail = detail.filter(|_| !frames.is_empty());
        frames.push(page_error_frame(project, page, detail, &why, status.as_u16()));
    }
    Round { frames, failed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_watch_messages_are_understood() {
        let w = parse_watch(r#"{"type":"watch","page":"agents","detail":"builder-17"}"#).unwrap();
        assert_eq!((w.page, w.detail.as_deref()), (WatchPage::Agents, Some("builder-17")));
        assert_eq!(parse_watch(r#"{"type":"watch","page":"tasks","detail":null}"#).unwrap().detail, None);
        assert_eq!(parse_watch(r#"{"type":"watch","page":"tasks"}"#).unwrap().page, WatchPage::Tasks);
        assert!(parse_watch(r#"{"type":"other"}"#).is_none());
        assert!(parse_watch(r#"{"type":"watch","page":"nowhere"}"#).is_none());
        assert!(
            parse_watch(&format!(
                r#"{{"type":"watch","page":"agents","detail":"{}"}}"#,
                "x".repeat(crate::run::live_rpc::MAX_CLIENT_MESSAGE)
            ))
            .is_none()
        );
    }
}
