//! What a live socket pushes once it is due.

use super::{ALIVE, Gone, Live, send, went_out};
use crate::panel::frames::{page_error_frame, run_page_permission};
use crate::panel::overview::{LIVE_HIDDEN_GAP, LIVE_SLOW_GAP};
use crate::run::api::watch_messages;
use tokio::time::Instant;

impl Live {
    pub(super) async fn push_due(&mut self) -> Result<(), Gone> {
        self.push_lists().await?;
        self.push_page().await?;
        self.push_all_work().await?;
        self.push_run_page().await?;
        self.push_overview().await
    }

    async fn push_lists(&mut self) -> Result<(), Gone> {
        if self.lists.due() { self.send_lists().await } else { Ok(()) }
    }

    pub(super) async fn send_lists(&mut self) -> Result<(), Gone> {
        went_out(self.lists.send(&self.st, &mut self.socket, &self.principal).await)
    }

    /// The one of the five pages that is watched.
    async fn push_page(&mut self) -> Result<(), Gone> {
        if !self.pages.due() {
            return Ok(());
        }
        if !self.global.is_some_and(|page| self.may_open(page)) {
            self.global = None;
            self.pages.watch_page("");
            return Ok(());
        }
        match self.pages.message(&self.st).await {
            Some(text) => send(&mut self.socket, text).await,
            None => Ok(()),
        }
    }

    async fn push_all_work(&mut self) -> Result<(), Gone> {
        if self.all.due()
            && let Some(text) = self.all.message(&self.st, &self.principal).await
        {
            return send(&mut self.socket, text).await;
        }
        Ok(())
    }

    async fn push_run_page(&mut self) -> Result<(), Gone> {
        if !self.run_page.due() {
            return Ok(());
        }
        self.run_page.dirty = false;
        let page = self.run_page.watch.page;
        let mut gap = if self.hidden { LIVE_HIDDEN_GAP } else { page.gap() };
        if self.may(run_page_permission(page))
            && self.st.projects.contains(&self.selected)
            && self.send_run_page().await?
        {
            self.run_page.dirty = true;
            gap = gap.max(LIVE_SLOW_GAP);
        }
        self.run_page.next = Instant::now() + gap;
        Ok(())
    }

    /// Sends what differs from the last round. Whether the store failed: then it is read again a moment later.
    async fn send_run_page(&mut self) -> Result<bool, Gone> {
        let round = watch_messages(&self.st, &self.selected, self.demo_mode, &self.run_page.watch).await;
        for text in round.frames.iter().filter(|text| !self.run_page.sent.contains(text)) {
            send(&mut self.socket, text.clone()).await?;
        }
        // A message the round did not repeat is forgotten: after an error the same page
        // goes out again, which clears the error.
        self.run_page.sent = round.frames;
        Ok(round.failed)
    }

    async fn push_overview(&mut self) -> Result<(), Gone> {
        if !self.overview.due(Instant::now()) {
            return Ok(());
        }
        let now = Instant::now();
        let built = if self.has_project() {
            self.send_overview().await?
        } else {
            // No project to follow. The panel takes a silent socket for a dead one and would
            // connect again and again; it ignores a type it does not know.
            send(&mut self.socket, ALIVE.to_owned()).await?;
            Some(now)
        };
        self.overview.pushed(Instant::now(), built);
        Ok(())
    }

    /// Sends the Overview. When its build began, or `None` when none could be built and the panel was told so.
    async fn send_overview(&mut self) -> Result<Option<Instant>, Gone> {
        let caller = (self.principal.via, self.principal.global_role, self.principal.role_in(&self.selected));
        let (urgent, life) = (self.overview.urgent, self.overview.life());
        match self.overviews.get(&self.st, &self.selected, self.demo_mode, caller, urgent, life).await {
            Ok((at, data)) => {
                went_out(self.socket.overview(&self.selected, &data).await)?;
                Ok(Some(at))
            }
            Err(e) => {
                tracing::warn!(error = ?e, "could not build the Overview");
                let (status, why) = e.parts();
                let frame = page_error_frame(&self.selected, "overview", None, &why, status.as_u16());
                send(&mut self.socket, frame).await?;
                Ok(None)
            }
        }
    }

    pub(super) async fn push_windows(&mut self) -> Result<(), Gone> {
        for frame in self.windows.refresh_due(&self.st, self.demo_mode, &self.principal, Instant::now()).await {
            send(&mut self.socket, frame).await?;
        }
        Ok(())
    }
}
