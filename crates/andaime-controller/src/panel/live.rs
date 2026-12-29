//! The live socket: what changed goes to the open panel as it happens.

mod client;
mod due;
mod events;
mod run_page;
mod sign_in;

use super::PanelState;
use super::error::ApiError;
use super::frames::{Lists, page_permission};
use super::origin::same_origin;
use super::overview::{OverviewCache, OverviewPushes};
use super::views::default_project;
use crate::auth::policy::*;
use crate::auth::{Principal, PrincipalExtractor, Via, authorize};
use crate::hub::HubEvent;
use crate::packed::LiveSocket;
use crate::pages::Page;
use crate::run::RunEvent;
use crate::run::api::next_event;
use crate::run::live_rpc::Subscriptions;
use axum::Extension;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use run_page::RunPage;
use serde::Deserialize;
use sign_in::signature;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior, sleep_until};

/// How often a socket that is sent so little says that it is there. The panel asks after 15 s.
const HIDDEN_ALIVE: Duration = Duration::from_secs(10);

/// How often a live socket checks its sign-in: a revoked one is closed within this.
const AUTH_EVERY: Duration = Duration::from_secs(5);

/// How often the windows are looked at for what changed in them.
const WINDOWS_EVERY: Duration = Duration::from_millis(250);

#[derive(Deserialize)]
pub(super) struct LiveQuery {
    demo: Option<String>,
    /// The panel reads packed messages and an Overview's changes, see [`LiveSocket`].
    small: Option<String>,
}

pub(super) async fn live(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
    Query(q): Query<LiveQuery>,
    Extension(hold): Extension<crate::serve::Hold>,
    Extension(overviews): Extension<Arc<OverviewCache>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // A browser cannot add the request header to a WebSocket upgrade, so a cookie sign-in
    // proves itself with the Origin instead: another site's page gets nothing.
    if principal.via == Via::Cookie && !same_origin(&headers) {
        tracing::warn!(origin = ?headers.get(header::ORIGIN), "refused a live socket from another origin");
        return ApiError::Forbidden("the live socket is only for the panel's own pages").into_response();
    }
    let demo_mode = q.demo.is_some();
    ws.on_upgrade(move |socket| async move {
        let socket = LiveSocket::new(socket, q.small.is_some());
        Live::new(st, overviews, socket, demo_mode, principal).follow().await;
        drop(hold);
    })
}

/// Says that the socket is there, when there is nothing else to say. The panel ignores what it does
/// not know, this too: that something came is the message.
const ALIVE: &str = r#"{"type":"alive"}"#;
/// The answer to a `ping`.
const PONG: &str = r#"{"type":"pong"}"#;

/// The socket is closed, or whoever was at its other end is gone: nothing more can be pushed.
struct Gone;

/// Sends `text`, if there is somebody to get it.
async fn send(socket: &mut LiveSocket, text: String) -> Result<(), Gone> {
    went_out(socket.text(text).await)
}

fn went_out(sent: bool) -> Result<(), Gone> {
    if sent { Ok(()) } else { Err(Gone) }
}

/// An [`Interval`] that does not make up for the ticks it missed.
fn every(gap: Duration) -> Interval {
    let mut ticks = tokio::time::interval(gap);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks
}

/// What wakes a live socket, beside what its panel sends.
struct Feeds {
    hub: broadcast::Receiver<HubEvent>,
    /// The projects' lifecycle and configuration.
    projects: watch::Receiver<u64>,
    /// `None` once nobody sends them any more.
    run: Option<broadcast::Receiver<(String, RunEvent)>>,
    overview: Interval,
    sign_in: Interval,
    alive: Interval,
    windows: Interval,
}

impl Feeds {
    fn new(st: &PanelState) -> Self {
        Self {
            hub: st.hub.subscribe(),
            projects: st.projects.subscribe_changes(),
            run: Some(st.projects.subscribe_events()),
            overview: tokio::time::interval(st.live_every),
            sign_in: every(AUTH_EVERY),
            alive: every(HIDDEN_ALIVE),
            windows: every(WINDOWS_EVERY),
        }
    }
}

/// A live socket, and what the panel at its other end is shown.
///
/// Pushes the Overview (see [`OverviewPushes`]; at least every `live_every`), the projects list
/// when project lifecycle/config changes, the watched run page or one of the five pages, and
/// multiplexes window subscriptions and read requests. Every message a client can send only
/// reads, so the sign-in is checked every [`AUTH_EVERY`] and not with each of them: what changes
/// something goes over HTTP, which checks it with each request.
///
/// A panel that says nobody sees it keeps its socket, and with it its place in every page and
/// window: it gets the Overview and its page every [`LIVE_HIDDEN_GAP`] at most, and nothing for its
/// windows, until it is seen again. Then all that changed goes out at once.
///
/// [`LIVE_HIDDEN_GAP`]: super::overview::LIVE_HIDDEN_GAP
struct Live {
    st: PanelState,
    overviews: Arc<OverviewCache>,
    socket: LiveSocket,
    demo_mode: bool,
    principal: Principal,
    /// What `principal` could see and do when the panel was told of it last.
    signature: String,
    feeds: Feeds,
    /// Nobody sees the panel.
    hidden: bool,
    /// The project that the socket follows.
    selected: String,
    overview: OverviewPushes,
    /// The projects list goes out once on connect and again on lifecycle/config changes.
    lists: Lists,
    /// The Agents or Tasks page.
    run_page: RunPage,
    /// The Fleet, Providers, Network, Playbooks and Settings pages.
    pages: crate::pages::live::Watcher,
    /// Which of those five is watched.
    global: Option<Page>,
    /// "All work", which shows no single project.
    all: crate::pages::all::Feed,
    /// Floating windows and read requests multiplexed on this same socket.
    windows: Subscriptions,
}

impl Live {
    fn new(
        st: PanelState,
        overviews: Arc<OverviewCache>,
        socket: LiveSocket,
        demo_mode: bool,
        principal: Principal,
    ) -> Self {
        let feeds = Feeds::new(&st);
        let selected = default_project(&st);
        Self {
            signature: signature(&principal),
            feeds,
            hidden: false,
            overview: OverviewPushes::new(Instant::now(), false),
            lists: Lists { projects: true, me: false, next: Instant::now() },
            run_page: RunPage::none(),
            pages: crate::pages::live::Watcher::new(&st, demo_mode, &selected),
            global: None,
            all: crate::pages::all::Feed::new(demo_mode),
            windows: Subscriptions::new(),
            selected,
            st,
            overviews,
            socket,
            demo_mode,
            principal,
        }
    }

    /// Serves the socket until it is gone.
    async fn follow(mut self) {
        while self.turn().await.is_ok() {}
    }

    /// Pushes what is due, then waits for the next thing that happens and takes it in.
    async fn turn(&mut self) -> Result<(), Gone> {
        self.push_due().await?;
        tokio::select! {
            changed = self.feeds.projects.changed() => self.projects_changed(changed)?,
            _ = self.feeds.sign_in.tick() => self.check_sign_in().await?,
            _ = self.feeds.overview.tick() => self.overview.dirty = true,
            event = self.feeds.hub.recv() => self.hub_event(&event)?,
            event = next_event(&mut self.feeds.run) => self.run_event(event),
            msg = self.socket.recv() => self.received(msg).await?,
            _ = self.feeds.alive.tick(), if self.hidden => send(&mut self.socket, ALIVE.to_owned()).await?,
            // A thinking agent's text and a tool's pictures wait until somebody sees them.
            _ = self.feeds.windows.tick(), if !self.hidden && !self.windows.is_empty() => self.push_windows().await?,
            () = sleep_until(self.lists.next), if self.lists.projects || self.lists.me => {}
            () = sleep_until(self.overview.next), if self.overview.dirty => {}
            () = sleep_until(self.run_page.next), if self.run_page.dirty => {}
            () = self.pages.wait() => {}
            () = self.all.wait() => {}
            () = self.st.shutdown.cancelled() => {
                self.socket.close(None).await;
                return Err(Gone);
            }
        }
        Ok(())
    }

    /// Whether the person may do that in the project the socket follows.
    fn may(&self, permission: Permission) -> bool {
        authorize(&self.principal, permission, Some(&self.selected)).is_ok()
    }

    /// Whether the person may see one of the five pages.
    fn may_open(&self, page: Page) -> bool {
        authorize(&self.principal, page_permission(page), None).is_ok()
    }

    /// Whether there is a project to follow, and it is this person's to see.
    fn has_project(&self) -> bool {
        self.st.projects.contains(&self.selected) && self.may(Permission::ProjectRead)
    }

    /// Watches no page any more, neither one of the five nor one of the run.
    fn watch_none(&mut self) {
        self.global = None;
        self.pages.watch_page("");
        self.run_page = RunPage::none();
    }
}
