//! The Fleet page: the enrolled workers, the connected ones, the enrollment tokens and the
//! workers' updates, as `GET /api/workers`, `GET /api/tokens` and `GET /api/updates` answer them.
//! It needs no run.

use crate::hub::{LiveWorker, Rollout};
use crate::panel::PanelState;
use andaime_store::{StoreError, TokenRow, WorkerRow};
use serde::Serialize;

/// `GET /api/workers`.
#[derive(Clone, Debug, Serialize)]
pub struct Workers {
    /// In enrollment order, revoked ones included.
    pub enrolled: Vec<WorkerRow>,
    /// Sorted by id.
    pub live: Vec<LiveWorker>,
}

/// `GET /api/updates`.
#[derive(Clone, Debug, Serialize)]
pub struct Updates {
    /// Whether the controller has the owner's public key: without it it stores no release.
    pub key: bool,
    /// The stored releases, newest first.
    pub releases: Vec<Release>,
    /// The latest roll-out, under way or ended.
    pub rollout: Option<Rollout>,
}

/// A signed release the workers can be updated to.
#[derive(Clone, Debug, Serialize)]
pub struct Release {
    pub version: String,
    pub commit: String,
    pub build: u64,
    pub target: String,
    pub sha256: String,
    pub size: u64,
}

/// The `fleet` live message's data.
#[derive(Clone, Debug, Serialize)]
pub struct FleetData {
    pub workers: Workers,
    /// Newest first.
    pub tokens: Vec<TokenRow>,
    pub updates: Updates,
}

/// The stored releases and the latest roll-out. One that cannot be read, as another version may
/// have written it, is left out: the page has the workers to show as well.
pub async fn updates(st: &PanelState) -> Updates {
    let (key, releases) = st.hub.releases().await;
    let releases = releases
        .into_iter()
        .map(|m| Release {
            version: m.version,
            commit: m.commit,
            build: m.build,
            target: m.target,
            sha256: m.sha256,
            size: m.size,
        })
        .collect();
    let rollout = st.hub.rollout().await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read the latest roll-out");
        None
    });
    Updates { key, releases, rollout }
}

/// The fleet now.
///
/// # Errors
/// The store failed.
pub async fn data(st: &PanelState) -> Result<FleetData, StoreError> {
    let enrolled = st.store.list_workers().await?;
    let tokens = st.store.list_tokens().await?;
    let workers = Workers { enrolled, live: st.hub.live_workers() };
    Ok(FleetData { workers, tokens, updates: updates(st).await })
}
