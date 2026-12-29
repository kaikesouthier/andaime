//! What the panel says over its live socket.

mod watch;

use super::{Gone, Live, PONG, send};
use crate::panel::error::ApiError;
use crate::panel::frames::{frame_project, response_error_frame, subscription_error_text};
use crate::panel::overview::LIVE_HIDDEN_GAP;
use crate::run::live_rpc::{ClientMsg, parse_client, request_frame_for};
use axum::extract::ws::Message;
use serde_json::Value;
use tokio::time::Instant;

impl Live {
    pub(super) async fn received(&mut self, msg: Option<Result<Message, axum::Error>>) -> Result<(), Gone> {
        match msg {
            Some(Ok(Message::Close(_)) | Err(_)) | None => Err(Gone),
            Some(Ok(Message::Text(text))) => match parse_client(&text) {
                Some(msg) => self.answer(msg).await,
                None => Ok(()),
            },
            Some(Ok(_)) => Ok(()),
        }
    }

    async fn answer(&mut self, msg: ClientMsg) -> Result<(), Gone> {
        match msg {
            ClientMsg::Watch { project, page, detail } => self.watch(project.as_deref(), &page, detail).await,
            ClientMsg::Subscribe { project, id, what, target } => {
                self.subscribe(project.as_deref(), id, &what, target).await
            }
            ClientMsg::Unsubscribe { project: _, id } => {
                self.windows.unsubscribe(&id);
                Ok(())
            }
            ClientMsg::Visible { on } => {
                self.seen(on);
                Ok(())
            }
            ClientMsg::Ping => send(&mut self.socket, PONG.to_owned()).await,
            ClientMsg::Request { project, id, op, args } => self.request(project.as_deref(), &id, &op, &args).await,
        }
    }

    /// The project that a window or a request is about. It can name another one than the watched one: only a
    /// `watch` changes what the socket follows.
    fn named(&self, requested: Option<&str>) -> Result<String, ApiError> {
        frame_project(&self.st, &self.principal, requested, &self.selected)
    }

    /// Opens a window.
    async fn subscribe(
        &mut self,
        requested: Option<&str>,
        id: String,
        what: &str,
        target: Option<String>,
    ) -> Result<(), Gone> {
        let frame = match self.named(requested) {
            Ok(project) => {
                let (st, principal) = (&self.st, &self.principal);
                self.windows.subscribe(st, self.demo_mode, principal, &project, id, what, target).await
            }
            Err(e) => {
                let (status, why) = e.parts();
                subscription_error_text(&id, requested.unwrap_or(&self.selected), &why, status.as_u16())
            }
        };
        send(&mut self.socket, frame).await
    }

    async fn request(&mut self, requested: Option<&str>, id: &str, op: &str, args: &Value) -> Result<(), Gone> {
        let frame = match self.named(requested) {
            Ok(project) => request_frame_for(&self.st, self.demo_mode, &self.principal, &project, id, op, args).await,
            Err(e) => {
                let (status, why) = e.parts();
                response_error_frame(id, requested.unwrap_or(&self.selected), &why, status.as_u16())
            }
        };
        send(&mut self.socket, frame).await
    }

    /// Somebody sees the panel (`on`), or nobody does any more.
    fn seen(&mut self, on: bool) {
        if on != self.hidden {
            return;
        }
        self.hidden = !on;
        let now = Instant::now();
        self.feeds.alive.reset();
        self.overview.set_hidden(now, self.hidden || self.all.is_on());
        self.pages.set_hidden(self.hidden);
        self.all.set_hidden(self.hidden);
        if self.hidden {
            self.run_page.next = now + LIVE_HIDDEN_GAP;
        } else {
            self.run_page.next = now;
            self.run_page.changed();
        }
    }
}
