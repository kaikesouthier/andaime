//! Floating windows: each is sent what is new since the last time.

mod refresh;
mod subscribe;

use super::{RpcError, encode, subscription_error_frame};
use crate::auth::{Permission, Principal, authorize};
use crate::panel::{ApiError, PanelState};
use crate::run::RunEvent;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;

/// Concurrent window subscriptions one socket may hold.
pub const MAX_SUBSCRIPTIONS: usize = 32;
/// The first wait after a window's read failed; each failure in a row doubles it.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

fn session_of(data: &Value) -> u32 {
    data.get("session").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn cursor_of(data: &Value) -> Option<i64> {
    data.get("entries").and_then(Value::as_array).and_then(|entries| {
        entries.iter().filter_map(|e| e.get("seq").and_then(Value::as_i64)).filter(|seq| *seq >= 0).max()
    })
}

fn is_thinking(data: &Value) -> bool {
    data.get("state").and_then(Value::as_str) == Some("thinking")
}

/// The transcript without its entries, to notice changes other than newly stored entries.
fn transcript_meta(data: &Value) -> String {
    let mut meta = data.clone();
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("entries".into(), json!([]));
    }
    encode(&meta)
}

struct AgentSub {
    project: String,
    agent: String,
    session: u32,
    cursor: Option<i64>,
    thinking: bool,
    /// The data other than its entries, as last sent: a push with no new entries goes out only
    /// when this changes.
    last_meta: String,
    dirty: bool,
    last_build: Instant,
    retry: Retry,
}

struct WorkerSub {
    project: String,
    worker: String,
    last: String,
    dirty: bool,
    last_build: Instant,
    retry: Retry,
}

/// Whether a refused read is final: signed out, not allowed, or nothing by that name. Any other
/// failure, such as a busy store, can pass, so its window stays subscribed.
fn is_final(status: u16) -> bool {
    matches!(status, 401 | 403 | 404)
}

/// The waits of a window whose reads fail.
#[derive(Default)]
struct Retry {
    failures: u32,
    at: Option<Instant>,
}

impl Retry {
    fn waits(&self, now: Instant) -> bool {
        self.at.is_some_and(|at| now < at)
    }

    /// Notes a failed read. Returns whether it is the first in a row, the one the window is told.
    fn failed(&mut self, now: Instant) -> bool {
        let wait = RETRY_FIRST.saturating_mul(1 << self.failures.min(5)).min(RETRY_MAX);
        self.at = Some(now + wait);
        self.failures = self.failures.saturating_add(1);
        self.failures == 1
    }
}

enum Subscription {
    Agent(AgentSub),
    Worker(WorkerSub),
}

/// One socket's floating-window subscriptions, by the client's window key.
#[derive(Default)]
pub struct Subscriptions {
    subs: HashMap<String, Subscription>,
}

impl Subscriptions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the socket has no window subscriptions left.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.subs.is_empty()
    }

    /// Removes a subscription; an unknown key is ignored.
    pub fn unsubscribe(&mut self, id: &str) {
        self.subs.remove(id);
    }

    /// A run event of `project` may change an agent's transcript or a worker window of that
    /// project.
    pub fn on_run_event(&mut self, project: &str, event: &RunEvent) {
        for sub in self.subs.values_mut() {
            match sub {
                Subscription::Agent(a) if a.project == project => match event {
                    RunEvent::Agent { id } | RunEvent::Escalation { agent: id, .. } if id == &a.agent => a.dirty = true,
                    _ => {}
                },
                Subscription::Worker(w) if w.project == project => w.dirty = true,
                _ => {}
            }
        }
    }

    /// Hub worker events may change any worker's window.
    pub fn workers_changed(&mut self) {
        for sub in self.subs.values_mut() {
            if let Subscription::Worker(w) = sub {
                w.dirty = true;
            }
        }
    }

    /// Re-checks every subscription against the current principal: any target the principal can
    /// no longer read is removed and answered with a `subscription_error` frame (403/404).
    pub fn revalidate(&mut self, st: &PanelState, principal: &Principal) -> Vec<String> {
        let ids: Vec<String> = self.subs.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            let (permission, project) = match self.subs.get(&id) {
                Some(Subscription::Agent(a)) => (Permission::AgentRead, a.project.clone()),
                Some(Subscription::Worker(w)) => (Permission::SystemFleetRead, w.project.clone()),
                None => continue,
            };
            let scope = (permission.scope() == crate::auth::Scope::Project).then_some(project.as_str());
            let check = if permission.scope() == crate::auth::Scope::Project && !st.projects.contains(&project) {
                Err(ApiError::NotFound("no such project"))
            } else {
                authorize(principal, permission, scope)
            };
            if let Err(e) = check {
                let e = RpcError::from(e);
                self.subs.remove(&id);
                out.push(subscription_error_frame(&id, &project, &e.error, e.status));
            }
        }
        out
    }

    /// Marks everything dirty, for a lagged event stream that may have dropped events.
    pub fn mark_all_dirty(&mut self) {
        for sub in self.subs.values_mut() {
            match sub {
                Subscription::Agent(a) => a.dirty = true,
                Subscription::Worker(w) => w.dirty = true,
            }
        }
    }
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;
