//! The five pages on the live socket. The panel says which page it shows with
//! `{"type":"watch","page":"fleet"|"providers"|"network"|"improve"|"settings","detail":null}`;
//! the socket then pushes `{"type":"<page>","data":<the page>}` when the page may have changed,
//! only when the text differs from the last one sent, and no more often than the page's gap:
//!
//! - `fleet`, at most every 2 s: after the hub's worker events (a worker connects, disconnects,
//!   sends a heartbeat, drains, is revoked), after a token is made or revoked, and every 2 s for
//!   what no event announces (a token used, the seconds since a heartbeat);
//! - `providers`, every 2 s (the limiters' counters move all the time), and at once after a budget
//!   state change;
//! - `network`, `improve` and `settings`, at most twice a second: after run events (network:
//!   agents start and stop), a token made or revoked, a budget change; for settings every 2 s
//!   (the day's spend moves with each request), and for network every 30 s so the last hour's
//!   refusals age out while the run is idle.
//!
//! While nobody sees the panel ([`Watcher::set_hidden`]), all of them wait for
//! [`LIVE_HIDDEN_GAP`].
//!
//! A page that could not be built goes out as a `page_error`, and is tried again after the gap or
//! 2 s, whichever is longer.
//!
//! [`Watcher::wait`] only waits, so the socket's loop can drop it at any time; the loop then
//! builds and sends the message with [`Watcher::message`] outside its `select!`.

use super::{Page, PageError, build};
use crate::hub::HubEvent;
use crate::panel::{ApiError, LIVE_HIDDEN_GAP, PanelState, page_error_frame};
use crate::run::RunEvent;
use serde_json::json;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::watch;
use tokio::time::{Instant, Interval, MissedTickBehavior};

/// The pages pushed at most this often by default: twice a second.
const GAP: Duration = Duration::from_millis(500);
/// The Fleet and Providers pages: at most every 2 s.
const SLOW_GAP: Duration = Duration::from_secs(2);
/// How often the pages whose data moves without an event are built again.
const POLL: Duration = Duration::from_secs(2);
/// How often the Network page is built again while no event arrives, so the hour window ages out.
const NETWORK_POLL: Duration = Duration::from_secs(30);

impl Page {
    fn gap(self) -> Duration {
        match self {
            Self::Fleet | Self::Providers => SLOW_GAP,
            Self::Network | Self::Improve | Self::Settings => GAP,
        }
    }

    /// How often its data is built again without an event saying it moved; `None` if it waits
    /// for events only.
    fn poll_every(self) -> Option<Duration> {
        match self {
            Self::Fleet | Self::Providers | Self::Settings => Some(POLL),
            Self::Network => Some(NETWORK_POLL),
            Self::Improve => None,
        }
    }

    /// Whether the hub's worker events change it (the Settings page lists the tokens, whose uses
    /// count up when a worker enrolls).
    fn follows_hub(self) -> bool {
        matches!(self, Self::Fleet | Self::Settings)
    }

    fn follows_run(self) -> bool {
        matches!(self, Self::Network | Self::Providers)
    }

    fn follows_budget(self) -> bool {
        matches!(self, Self::Providers | Self::Settings)
    }
}

/// What one live socket pushes of the five pages.
pub struct Watcher {
    page: Option<Page>,
    demo: bool,
    project: String,
    /// Nobody sees the panel.
    hidden: bool,
    /// The page may have changed: build it once the gap allows.
    dirty: bool,
    /// No push before this.
    next: Instant,
    /// The last message sent, so an unchanged page is not sent again.
    last: Option<String>,
    poll: Interval,
    slow_poll: Interval,
    hub: Option<broadcast::Receiver<HubEvent>>,
    run: Option<broadcast::Receiver<(String, RunEvent)>>,
    budget: Option<watch::Receiver<u64>>,
    changes: Option<watch::Receiver<u64>>,
}

impl Watcher {
    /// For a socket of `st`'s panel; `demo` for the sample run's pages.
    #[must_use]
    pub fn new(st: &PanelState, demo: bool, project: &str) -> Self {
        let mut poll = tokio::time::interval(POLL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut slow_poll = tokio::time::interval(NETWORK_POLL);
        slow_poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            page: None,
            demo,
            project: project.to_owned(),
            hidden: false,
            dirty: false,
            next: Instant::now(),
            last: None,
            poll,
            slow_poll,
            hub: Some(st.hub.subscribe()),
            run: Some(st.projects.subscribe_events()),
            budget: Some(st.projects.model_hub().budget().changes()),
            changes: Some(st.pages.changes()),
        }
    }

    /// Switches the project the page payloads describe, clearing the last-sent cache so the new
    /// project's page is pushed at once.
    pub fn set_project(&mut self, project: &str) {
        if self.project == project {
            self.watch_page(self.page.map_or("", Page::name));
            return;
        }
        self.project = project.to_owned();
        self.last = None;
        self.dirty = self.page.is_some();
        self.next = Instant::now();
    }

    /// The project whose page this watcher builds.
    #[must_use]
    pub fn project(&self) -> &str {
        &self.project
    }

    /// Applies the page of an already-parsed `watch` message. Returns whether it watches one of
    /// the five pages, which is then pushed at once; any other page stops these pushes.
    pub fn watch_page(&mut self, name: &str) -> bool {
        self.last = None;
        self.page = Page::from_name(name);
        self.dirty = self.page.is_some();
        self.next = Instant::now();
        self.page.is_some()
    }

    /// Whether nobody sees the panel. One that is seen again gets its page at once, if it changed.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
        self.dirty |= self.page.is_some() && !hidden;
        self.next = Instant::now() + if hidden { LIVE_HIDDEN_GAP } else { Duration::ZERO };
    }

    fn gap(&self, page: Page) -> Duration {
        if self.hidden { LIVE_HIDDEN_GAP } else { page.gap() }
    }

    /// Whether the watched page should be built and pushed now.
    #[must_use]
    pub fn due(&self) -> bool {
        self.page.is_some() && self.dirty && Instant::now() >= self.next
    }

    /// The watched page's message, or why it could not be built, if it differs from the last one
    /// sent. Clears [`due`](Self::due) until the page's gap has passed and something changed again.
    pub async fn message(&mut self, st: &PanelState) -> Option<String> {
        let page = self.page?;
        let built = build(st, page, self.demo, &self.project).await;
        self.dirty = false;
        self.next = Instant::now() + self.gap(page);
        let encoded = built.and_then(|data| {
            serde_json::to_string(&json!({ "type": page.name(), "project": self.project, "data": data }))
                .map_err(PageError::from)
        });
        let text = match encoded {
            Ok(text) => text,
            Err(e) => {
                tracing::warn!(error = %e, page = page.name(), "could not build a live page");
                // Tried again without waiting for an event: some pages have none for a long time.
                self.dirty = true;
                self.next = Instant::now() + self.gap(page).max(POLL);
                let (status, why) = ApiError::from(e).parts();
                page_error_frame(&self.project, page.name(), None, &why, status.as_u16())
            }
        };
        if self.last.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.last = Some(text.clone());
        Some(text)
    }

    /// Waits until the watched page is [`due`](Self::due); never ready while none of the five is
    /// watched. Safe to drop at any point: it only waits and marks the page.
    pub async fn wait(&mut self) {
        let Some(page) = self.page else { return std::future::pending().await };
        loop {
            let (dirty, next) = (self.dirty, self.next);
            if self.demo {
                // The sample run never changes: its page goes out once.
                if dirty {
                    tokio::time::sleep_until(next).await;
                }
                return std::future::pending().await;
            }
            // Events are still read while a push waits for its gap: a budget change cuts it short.
            tokio::select! {
                () = sleep_if(dirty, next) => return,
                _ = self.poll.tick(), if page.poll_every() == Some(POLL) => self.dirty = true,
                _ = self.slow_poll.tick(), if page.poll_every() == Some(NETWORK_POLL) => self.dirty = true,
                event = recv(&mut self.hub), if page.follows_hub() => match event {
                    Ok(HubEvent::Workers | HubEvent::Event) | Err(RecvError::Lagged(_)) => self.dirty = true,
                    Ok(HubEvent::ExecOutput { .. } | HubEvent::ExecDone { .. }) => {}
                    Err(RecvError::Closed) => self.hub = None,
                },
                event = recv(&mut self.run), if page.follows_run() => match event {
                    Ok((project, _)) if project == self.project => self.dirty = true,
                    Ok(_) | Err(RecvError::Lagged(_)) => self.dirty = true,
                    Err(RecvError::Closed) => self.run = None,
                },
                changed = changed(&mut self.budget), if page.follows_budget() => {
                    if changed {
                        self.dirty = true;
                        // A budget state change goes out at once, if there is somebody to see it.
                        if !self.hidden {
                            self.next = Instant::now();
                        }
                    } else {
                        self.budget = None;
                    }
                }
                changed = changed(&mut self.changes) => {
                    if changed {
                        self.dirty = true;
                    } else {
                        self.changes = None;
                    }
                }
            }
        }
    }
}

/// Ready at `next` when `dirty`; never otherwise.
pub(super) async fn sleep_if(dirty: bool, next: Instant) {
    if dirty {
        tokio::time::sleep_until(next).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// The next message of `rx`; never ready once it is `None`.
pub(super) async fn recv<T: Clone>(rx: &mut Option<broadcast::Receiver<T>>) -> Result<T, RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Whether `rx`'s value changed (`false`: its sender is gone); never ready once it is `None`.
pub(super) async fn changed(rx: &mut Option<watch::Receiver<u64>>) -> bool {
    match rx {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_watch_messages_name_a_page() {
        use crate::run::live_rpc::{ClientMsg, MAX_CLIENT_MESSAGE, parse_client};
        let watched = |text: &str| -> Option<String> {
            match parse_client(text)? {
                ClientMsg::Watch { page, .. } => Some(page),
                _ => None,
            }
        };
        assert_eq!(watched(r#"{"type":"watch","page":"fleet","detail":null}"#).as_deref(), Some("fleet"));
        assert_eq!(watched(r#"{"type":"watch","page":"agents","detail":"builder-01"}"#).as_deref(), Some("agents"));
        assert_eq!(watched(r#"{"type":"watch"}"#).as_deref(), Some(""));
        assert_eq!(watched(r#"{"type":"ping"}"#), None);
        assert_eq!(watched("not json"), None);
        let long = format!(r#"{{"type":"watch","page":"fleet","detail":"{}"}}"#, "x".repeat(MAX_CLIENT_MESSAGE));
        assert_eq!(watched(&long), None);
    }

    #[tokio::test]
    async fn a_hidden_panels_page_waits_and_then_goes_out_only_if_it_changed() {
        let rig = crate::run::live_rpc::tests::Rig::start(true).await;
        let mut w = Watcher::new(&rig.state, false, "demo");
        assert!(w.watch_page("settings") && w.due());
        assert!(w.message(&rig.state).await.is_some());

        w.set_hidden(true);
        w.dirty = true;
        assert!(!w.due() && w.next > Instant::now() + LIVE_HIDDEN_GAP / 2);
        w.next = Instant::now();
        let _ = w.message(&rig.state).await;
        assert!(w.next > Instant::now() + LIVE_HIDDEN_GAP / 2, "and the next one as long");

        w.set_hidden(false);
        assert!(w.due(), "seen again: looked at once");
        assert_eq!(w.message(&rig.state).await, None, "the same page is not sent twice");
        w.dirty = true;
        assert!(w.next < Instant::now() + LIVE_HIDDEN_GAP / 2);
        rig.shutdown.cancel();
    }

    #[test]
    fn the_fleet_and_providers_pages_go_out_at_most_every_two_seconds() {
        for page in Page::ALL {
            let gap = if matches!(page, Page::Fleet | Page::Providers) { SLOW_GAP } else { GAP };
            assert_eq!(page.gap(), gap, "{page:?}");
        }
        assert_eq!(Page::Providers.poll_every(), Some(POLL));
        assert!(Page::Providers.follows_budget());
        assert_eq!(Page::Network.poll_every(), Some(NETWORK_POLL), "the hour window ages out while idle");
        assert!(!Page::Network.follows_hub() && Page::Network.follows_run());
        assert_eq!(Page::Improve.poll_every(), None);
        assert!(!Page::Improve.follows_hub() && !Page::Improve.follows_run());
    }
}
