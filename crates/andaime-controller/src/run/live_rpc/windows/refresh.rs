//! Open windows are read again when it is time, and sent what is new.

use super::{Retry, Subscription, Subscriptions, cursor_of, is_final, is_thinking, session_of, transcript_meta};
use crate::auth::{Permission, Principal, authorize};
use crate::panel::{ApiError, PanelState};
use crate::run::live_rpc::{RpcError, subscription_error_frame, transcript_frame, worker_frame};
use crate::run::window::{agent_messages_data, worker_agents_data};
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;

/// Worker windows are rebuilt at least this often for relative times and state.
const WORKER_POLL: Duration = Duration::from_secs(2);
/// How often an agent's window follows the turn it is thinking: the text grows many times a
/// second and each push carries all of it. What an event announces goes out at once.
const THINKING_POLL: Duration = Duration::from_secs(1);

fn extend_cursor(old: Option<i64>, new: Option<i64>) -> Option<i64> {
    match (old, new) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (None, b) => b,
        (a, None) => a,
    }
}

fn has_entries(data: &Value) -> bool {
    data.get("entries").and_then(Value::as_array).is_some_and(|entries| !entries.is_empty())
}

/// Who reads the windows again, and when.
struct Reader<'a> {
    st: &'a PanelState,
    demo: bool,
    principal: &'a Principal,
    now: Instant,
}

/// What of an agent is read: all that came after what its window has.
struct AgentRead {
    project: String,
    agent: String,
    session: u32,
    cursor: Option<i64>,
}

/// What a window that is due reads again.
enum Work {
    Agent(AgentRead),
    Worker { project: String, worker: String },
}

impl Subscription {
    /// What it reads again at `now`, if it is due.
    fn due(&self, now: Instant) -> Option<Work> {
        match self {
            Self::Agent(a)
                if !a.retry.waits(now) && (a.dirty || (a.thinking && now >= a.last_build + THINKING_POLL)) =>
            {
                Some(Work::Agent(AgentRead {
                    project: a.project.clone(),
                    agent: a.agent.clone(),
                    session: a.session,
                    cursor: a.cursor,
                }))
            }
            Self::Worker(w) if !w.retry.waits(now) && (w.dirty || now >= w.last_build + WORKER_POLL) => {
                Some(Work::Worker { project: w.project.clone(), worker: w.worker.clone() })
            }
            _ => None,
        }
    }
}

impl Subscriptions {
    /// Rebuilds the subscriptions due now: dirty agents, thinking agents once a second, dirty
    /// workers, and workers whose two-second poll has come round; one whose read failed, once its
    /// wait is over. Returns only frames that should be sent, in no particular order.
    pub async fn refresh_due(
        &mut self,
        st: &PanelState,
        demo: bool,
        principal: &Principal,
        now: Instant,
    ) -> Vec<String> {
        let ids: Vec<String> = self.subs.keys().cloned().collect();
        let reader = Reader { st, demo, principal, now };
        let mut out = Vec::new();
        for id in ids {
            let frame = match self.subs.get(&id).and_then(|sub| sub.due(now)) {
                Some(Work::Agent(read)) => self.refresh_agent(&id, &read, &reader).await,
                Some(Work::Worker { project, worker }) => self.refresh_worker(&id, &project, &worker, &reader).await,
                None => None,
            };
            out.extend(frame);
        }
        out
    }

    /// Reads an agent's window again. Returns the frame to send, if there is anything new.
    async fn refresh_agent(&mut self, id: &str, read: &AgentRead, by: &Reader<'_>) -> Option<String> {
        let AgentRead { project, agent, session, cursor } = read;
        let check = if by.st.projects.contains(project) {
            authorize(by.principal, Permission::AgentRead, Some(project))
        } else {
            Err(ApiError::NotFound("no such project"))
        };
        if let Err(e) = check {
            return Some(self.end(id, project, e));
        }
        match agent_messages_data(by.st, project, by.demo, agent, Some(*session), *cursor).await {
            Ok(data) => self.agent_was_read(id, read, &data, by.now),
            Err(e) => self.was_not_read(id, project, e, by.now),
        }
    }

    /// Notes how far an agent's window got with `data`.
    fn agent_was_read(&mut self, id: &str, read: &AgentRead, data: &Value, now: Instant) -> Option<String> {
        let session = session_of(data);
        let cursor =
            if session == read.session { extend_cursor(read.cursor, cursor_of(data)) } else { cursor_of(data) };
        let meta = transcript_meta(data);
        let frame = transcript_frame(id, &read.project, data);
        let Some(Subscription::Agent(a)) = self.subs.get_mut(id) else { return None };
        a.session = session;
        a.cursor = cursor;
        a.thinking = is_thinking(data);
        a.dirty = false;
        a.last_build = now;
        a.retry = Retry::default();
        if !has_entries(data) && a.last_meta == meta {
            return None;
        }
        a.last_meta = meta;
        Some(frame)
    }

    /// Reads a worker's window again. Returns the frame to send, if it differs from the last one.
    async fn refresh_worker(&mut self, id: &str, project: &str, worker: &str, by: &Reader<'_>) -> Option<String> {
        if let Err(e) = authorize(by.principal, Permission::SystemFleetRead, None) {
            return Some(self.end(id, project, e));
        }
        let data = match worker_agents_data(by.st, project, by.demo, worker).await {
            Ok(data) => data,
            Err(e) => return self.was_not_read(id, project, e, by.now),
        };
        let frame = worker_frame(id, project, &data);
        let Some(Subscription::Worker(w)) = self.subs.get_mut(id) else { return None };
        w.last_build = by.now;
        w.dirty = false;
        w.retry = Retry::default();
        if w.last == frame {
            return None;
        }
        w.last.clone_from(&frame);
        Some(frame)
    }

    /// Ends a subscription whose window may not be seen any more. Returns the frame that says so.
    fn end(&mut self, id: &str, project: &str, e: ApiError) -> String {
        let e = RpcError::from(e);
        self.subs.remove(id);
        subscription_error_frame(id, project, &e.error, e.status)
    }

    /// Returns the frame that tells the window of a failed read, if it is told of this one.
    fn was_not_read(&mut self, id: &str, project: &str, e: ApiError, now: Instant) -> Option<String> {
        let e = RpcError::from(e);
        self.failed(id, e.status, now).then(|| subscription_error_frame(id, project, &e.error, e.status))
    }

    /// Notes that a subscription could not be read. A final refusal ends it; any other failure
    /// keeps it, to be read again after a wait, and forgets what was last sent, so that the next
    /// good read goes out and clears the window's error. Returns whether to tell the window.
    fn failed(&mut self, id: &str, status: u16, now: Instant) -> bool {
        if is_final(status) {
            self.subs.remove(id);
            return true;
        }
        match self.subs.get_mut(id) {
            Some(Subscription::Agent(a)) => {
                a.dirty = true;
                a.last_meta.clear();
                a.retry.failed(now)
            }
            Some(Subscription::Worker(w)) => {
                w.dirty = true;
                w.last.clear();
                w.retry.failed(now)
            }
            None => false,
        }
    }
}
