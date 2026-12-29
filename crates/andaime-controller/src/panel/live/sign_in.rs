//! Whether the person at a live socket is still signed in, and may still see what they watch.

use super::{Gone, Live, send};
use crate::auth::Principal;
use crate::panel::error::ApiError;
use crate::panel::frames::{Lists, run_page_permission, watch_error_frame};
use axum::extract::ws::CloseFrame;
use tokio::time::Instant;

/// All of a sign-in that decides what the person may see and do.
pub(super) fn signature(principal: &Principal) -> String {
    format!("{}|{}|{:?}|{}", principal.user_id, principal.global_role, principal.memberships, principal.via.as_str())
}

impl Live {
    pub(super) async fn check_sign_in(&mut self) -> Result<(), Gone> {
        match self.principal.revalidate(&self.st, !self.hidden).await {
            Ok(principal) => self.still_signed_in(principal).await,
            Err(ApiError::Unauthorized) => {
                let why = CloseFrame { code: crate::auth::WS_AUTH_CLOSE, reason: "sign in again".into() };
                self.socket.close(Some(why)).await;
                Err(Gone)
            }
            // The store failed, not the sign-in: the next tick checks again.
            Err(e) => {
                tracing::warn!(error = ?e, "could not check a live socket's sign-in");
                Ok(())
            }
        }
    }

    async fn still_signed_in(&mut self, principal: Principal) -> Result<(), Gone> {
        self.principal = principal;
        let signature = signature(&self.principal);
        if signature != self.signature {
            self.signature = signature;
            self.person_changed().await?;
        }
        self.drop_pages_taken_away();
        for frame in self.windows.revalidate(&self.st, &self.principal) {
            send(&mut self.socket, frame).await?;
        }
        Ok(())
    }

    /// The person may see or do other things than before.
    async fn person_changed(&mut self) -> Result<(), Gone> {
        self.all.person_changed();
        self.lists = Lists { projects: true, me: true, next: Instant::now() };
        self.send_lists().await?;
        if self.has_project() {
            return Ok(());
        }
        self.watch_none();
        send(&mut self.socket, watch_error_frame(&self.selected, "not allowed", 404)).await
    }

    /// Stops the pushes of a page that the person may not see any more.
    fn drop_pages_taken_away(&mut self) {
        if self.global.is_some_and(|page| !self.may_open(page)) {
            self.global = None;
            self.pages.watch_page("");
        }
        if !self.may(run_page_permission(self.run_page.watch.page)) {
            self.watch_none();
        }
    }
}
