//! What one live socket pushes of the page, while it watches it.

use super::PAGE;
use super::known::{LIFE, Since};
use super::numbers::PULSE;
use super::sent::Sent;
use crate::auth::{Permission, Principal, authorize};
use crate::hub::HubEvent;
use crate::pages::live::{changed, recv, sleep_if};
use crate::pages::{PageError, demo};
use crate::panel::{ApiError, LIVE_HIDDEN_GAP, LIVE_MIN_GAP, LIVE_SLOW_GAP, PanelState};
use crate::run::RunEvent;
use andaime_store::StoreError;
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::watch;
use tokio::time::{Instant, Interval, MissedTickBehavior};

/// Between two messages.
const GAP: Duration = Duration::from_secs(1);

/// What one live socket pushes of "All work", while it watches it.
///
/// [`wait`](Self::wait) only waits, so that the socket's loop can drop it at any time; the message is
/// made outside of its `select!`.
pub struct Feed {
    demo: bool,
    on: bool,
    /// Nobody sees the panel.
    hidden: bool,
    pub(super) dirty: bool,
    /// No message before this, and none before `soonest` even if somebody waits for it.
    pub(super) next: Instant,
    soonest: Instant,
    /// The page as it was sent; `None`: the whole goes out next.
    sent: Option<Sent>,
    /// The last error sent, until a page went out again.
    failed: Option<String>,
    pub(super) since: HashMap<String, Since>,
    /// Everything read before this is old: the projects changed, or events were lost.
    old: Instant,
    poll: Interval,
    pulse: Interval,
    events: Option<broadcast::Receiver<(String, RunEvent)>>,
    changes: Option<watch::Receiver<u64>>,
    hub: Option<broadcast::Receiver<HubEvent>>,
}

impl Feed {
    /// For a socket that does not show the page yet; `demo` for the sample run's.
    #[must_use]
    pub fn new(demo: bool) -> Self {
        let every = |time| {
            let mut every = tokio::time::interval(time);
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
            every
        };
        let now = Instant::now();
        Self {
            demo,
            on: false,
            hidden: false,
            dirty: false,
            next: now,
            soonest: now,
            sent: None,
            failed: None,
            since: HashMap::new(),
            old: now,
            poll: every(LIFE),
            pulse: every(PULSE),
            events: None,
            changes: None,
            hub: None,
        }
    }

    #[must_use]
    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Starts to follow every project, and sends the whole page at once; or stops.
    pub fn watch(&mut self, st: &PanelState, on: bool) {
        *self = Self { hidden: self.hidden, on, dirty: on, ..Self::new(self.demo) };
        if on && !self.demo {
            self.events = Some(st.projects.subscribe_events());
            self.changes = Some(st.projects.subscribe_changes());
            self.hub = Some(st.hub.subscribe());
        }
    }

    /// Whether nobody sees the panel. One that is seen again is brought up to date at once.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
        self.dirty |= self.on && !hidden;
        self.next = Instant::now() + if hidden { LIVE_HIDDEN_GAP } else { Duration::ZERO };
    }

    /// Who the socket belongs to changed: what they may see goes out at once.
    pub fn person_changed(&mut self) {
        self.dirty |= self.on;
        self.next = Instant::now();
    }

    #[must_use]
    pub fn due(&self) -> bool {
        self.on && self.dirty && Instant::now() >= self.next
    }

    fn gap(&self) -> Duration {
        if self.hidden { LIVE_HIDDEN_GAP } else { GAP }
    }

    /// The next message for `principal`, if there is something new to tell.
    pub async fn message(&mut self, st: &PanelState, principal: &Principal) -> Option<String> {
        let now = if self.demo { None } else { Some(self.look(st, principal).await) };
        self.dirty = false;
        self.next = Instant::now() + self.gap();
        self.soonest = Instant::now() + LIVE_MIN_GAP;
        let text = match now {
            None => demo::all().map(|page| Some(json!({ "type": PAGE, "data": page }).to_string())),
            Some(Err(e)) => Err(e.into()),
            Some(Ok(now)) => {
                self.dirty = now.projects.values().any(|p| p.behind);
                self.since.retain(|id, _| now.projects.get(id).is_some_and(|p| p.behind));
                let text = match &self.sent {
                    None => now.whole().map(Some),
                    Some(was) => now.since(was),
                };
                self.sent = Some(now);
                text.map_err(PageError::from)
            }
        };
        match text {
            Ok(text) => {
                self.failed = None;
                text
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not build the page of all projects");
                // The next good one is whole again: it takes the error off the page.
                self.sent = None;
                self.dirty = true;
                self.next = Instant::now() + self.gap().max(LIVE_SLOW_GAP);
                let (status, why) = ApiError::from(e).parts();
                // It names no project: the one that failed may not be theirs.
                let frame = json!({"type": "page_error", "page": PAGE, "detail": null, "error": why,
                                   "status": status.as_u16()});
                let frame = frame.to_string();
                let new = self.failed.as_ref() != Some(&frame);
                self.failed = Some(frame.clone());
                new.then_some(frame)
            }
        }
    }

    /// Everything `principal` may see now.
    async fn look(&self, st: &PanelState, principal: &Principal) -> Result<Sent, StoreError> {
        let known = st.pages.all();
        let mut now = Sent::default();
        for id in st.projects.ids() {
            if authorize(principal, Permission::ProjectRead, Some(&id)).is_err() {
                continue;
            }
            let since = self.since.get(&id).copied().unwrap_or_default();
            let since = Since {
                team: since.team.max(Some(self.old)),
                tale: since.tale.max(Some(self.old)),
                at_once: since.at_once || self.sent.is_none(),
            };
            if let Some(shown) = known.project(st, &id, since).await? {
                now.projects.insert(id, shown);
            }
        }
        if authorize(principal, Permission::SystemFleetRead, None).is_ok() {
            now.machines = known.machines(st).await?;
        }
        if authorize(principal, Permission::SystemProvidersRead, None).is_ok() {
            now.numbers = Some(known.counted.now(st).await?);
        }
        Ok(now)
    }

    fn all_is_old(&mut self) {
        self.old = Instant::now();
        self.dirty = true;
    }

    pub(super) fn note(&mut self, project: String, event: &RunEvent) {
        let now = Some(Instant::now());
        let since = self.since.entry(project).or_default();
        match event {
            RunEvent::Agent { .. } => since.team = now,
            RunEvent::Task { .. } | RunEvent::Gate | RunEvent::Plan => {
                (since.team, since.tale) = (now, now);
            }
            RunEvent::Run | RunEvent::Desk => {
                *since = Since { team: now, tale: now, at_once: true };
                if !self.hidden {
                    self.next = self.next.min(self.soonest);
                }
            }
            RunEvent::Escalation { .. } | RunEvent::Works { .. } => return,
        }
        self.dirty = true;
    }

    /// Waits until a message is [`due`](Self::due); never ready while the page is not watched. Safe to
    /// drop at any point.
    pub async fn wait(&mut self) {
        if !self.on || (self.demo && !self.dirty) {
            return std::future::pending().await;
        }
        loop {
            tokio::select! {
                () = sleep_if(self.dirty, self.next) => return,
                _ = self.poll.tick() => self.dirty = true,
                // Only who is shown the numbers waits for them.
                _ = self.pulse.tick() => self.dirty |= self.sent.as_ref().is_some_and(|sent| sent.numbers.is_some()),
                event = recv(&mut self.events) => match event {
                    Ok((project, event)) => self.note(project, &event),
                    Err(RecvError::Lagged(_)) => self.all_is_old(),
                    Err(RecvError::Closed) => self.events = None,
                },
                changed = changed(&mut self.changes) => {
                    if changed {
                        self.all_is_old();
                        self.next = self.next.min(self.soonest.max(Instant::now()));
                    } else {
                        self.changes = None;
                    }
                }
                event = recv(&mut self.hub) => match event {
                    // Only who may see the machines is told of them.
                    Ok(HubEvent::Workers) | Err(RecvError::Lagged(_)) => {
                        self.dirty |= self.sent.as_ref().is_none_or(|sent| !sent.machines.is_empty());
                    }
                    Ok(_) => {}
                    Err(RecvError::Closed) => self.hub = None,
                },
            }
        }
    }
}
