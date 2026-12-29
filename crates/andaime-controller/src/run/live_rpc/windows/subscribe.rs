//! A window opens: it is read once and answered at once.

use super::{
    AgentSub, MAX_SUBSCRIPTIONS, Retry, Subscription, Subscriptions, WorkerSub, cursor_of, is_final, is_thinking,
    session_of, transcript_meta,
};
use crate::auth::{Permission, Principal, authorize};
use crate::panel::{ApiError, PanelState};
use crate::run::live_rpc::{RpcError, subscription_error_frame, transcript_frame, worker_frame};
use crate::run::window::{agent_messages_data, worker_agents_data};
use serde_json::Value;
use tokio::time::Instant;

/// Who opens a window, and what the answer names.
struct Opening<'a> {
    st: &'a PanelState,
    demo: bool,
    principal: &'a Principal,
    project: &'a str,
    id: &'a str,
}

/// A window that stays subscribed with the first frame for it, or the frame that refuses it.
type Opened = Result<(Subscription, String), String>;

impl Subscriptions {
    /// Adds or replaces one subscription and returns the frame to send now: the current window,
    /// or a `subscription_error`. A refused replacement leaves no subscription under `id`; one
    /// whose first read failed in passing (see [`is_final`]) stays, and is read again.
    #[allow(clippy::too_many_arguments)]
    pub async fn subscribe(
        &mut self,
        st: &PanelState,
        demo: bool,
        principal: &Principal,
        project: &str,
        id: String,
        what: &str,
        target: Option<String>,
    ) -> String {
        let replacing = self.subs.remove(&id).is_some();
        let opening = Opening { st, demo, principal, project, id: &id };
        if !replacing && self.subs.len() >= MAX_SUBSCRIPTIONS {
            return opening.refusal("too many window subscriptions", 429);
        }
        if !st.projects.contains(project) {
            return opening.refusal("no such project", 404);
        }
        let opened = match what {
            "agent" => opening.agent(target).await,
            "worker" => opening.worker(target).await,
            other => Err(opening.refusal(&format!("unknown subscription kind `{other}`"), 400)),
        };
        match opened {
            Ok((sub, frame)) => {
                self.subs.insert(id, sub);
                frame
            }
            Err(refusal) => refusal,
        }
    }
}

impl Opening<'_> {
    async fn agent(&self, target: Option<String>) -> Opened {
        self.allow(Permission::AgentRead, Some(self.project))?;
        let Some(agent) = target.filter(|s| !s.is_empty()) else {
            return Err(self.refusal("subscribe needs an agent id", 400));
        };
        let read = agent_messages_data(self.st, self.project, self.demo, &agent, None, None).await;
        let mut sub = AgentSub {
            project: self.project.to_owned(),
            agent,
            session: 0,
            cursor: None,
            thinking: false,
            last_meta: String::new(),
            dirty: false,
            last_build: Instant::now(),
            retry: Retry::default(),
        };
        let frame = match read {
            Ok(data) => {
                // The run's events name it in full.
                if let Some(full) = data.get("agent").and_then(Value::as_str) {
                    full.clone_into(&mut sub.agent);
                }
                sub.session = session_of(&data);
                sub.cursor = cursor_of(&data);
                sub.thinking = is_thinking(&data);
                sub.last_meta = transcript_meta(&data);
                transcript_frame(self.id, self.project, &data)
            }
            Err(e) => {
                let frame = self.unread(e)?;
                sub.dirty = true;
                sub.retry.failed(Instant::now());
                frame
            }
        };
        Ok((Subscription::Agent(sub), frame))
    }

    async fn worker(&self, target: Option<String>) -> Opened {
        self.allow(Permission::SystemFleetRead, None)?;
        let Some(worker) = target.filter(|s| !s.is_empty()) else {
            return Err(self.refusal("subscribe needs a worker id", 400));
        };
        let read = worker_agents_data(self.st, self.project, self.demo, &worker).await;
        let mut sub = WorkerSub {
            project: self.project.to_owned(),
            worker,
            last: String::new(),
            dirty: false,
            last_build: Instant::now(),
            retry: Retry::default(),
        };
        let frame = match read {
            Ok(data) => {
                sub.last = worker_frame(self.id, self.project, &data);
                sub.last.clone()
            }
            Err(e) => {
                let frame = self.unread(e)?;
                sub.dirty = true;
                sub.retry.failed(Instant::now());
                frame
            }
        };
        Ok((Subscription::Worker(sub), frame))
    }

    /// Refuses the window to somebody who may not see it.
    fn allow(&self, permission: Permission, project: Option<&str>) -> Result<(), String> {
        authorize(self.principal, permission, project).map_err(|e| {
            let e = RpcError::from(e);
            self.refusal(&e.error, e.status)
        })
    }

    /// The first read failed: what the window is told, as the refusal if that is final.
    fn unread(&self, e: ApiError) -> Result<String, String> {
        let e = RpcError::from(e);
        let frame = self.refusal(&e.error, e.status);
        if is_final(e.status) { Err(frame) } else { Ok(frame) }
    }

    fn refusal(&self, error: &str, status: u16) -> String {
        subscription_error_frame(self.id, self.project, error, status)
    }
}
