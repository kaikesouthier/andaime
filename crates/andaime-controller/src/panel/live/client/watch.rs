//! Which project and which page the panel shows: its `watch` message.

use crate::pages::{Page, all};
use crate::panel::frames::{page_error_frame, run_page_permission, watch_error_frame};
use crate::panel::live::run_page::RunPage;
use crate::panel::live::{Gone, Live, send};
use crate::panel::overview::OverviewPushes;
use crate::run::api::Watch;
use tokio::time::Instant;

impl Live {
    pub(super) async fn watch(
        &mut self,
        requested: Option<&str>,
        page: &str,
        detail: Option<String>,
    ) -> Result<(), Gone> {
        let on_all = page == all::PAGE;
        if on_all || self.all.is_on() {
            self.all.watch(&self.st, on_all);
            // Beside it only the frame of the panel shows some of the project's Overview.
            self.overview.set_hidden(Instant::now(), self.hidden || on_all);
        }
        let project = match self.named(requested) {
            Ok(project) => project,
            // The page of all projects needs none of them.
            Err(_) if on_all => self.selected.clone(),
            Err(e) => {
                let (status, why) = e.parts();
                let frame = watch_error_frame(requested.unwrap_or(&self.selected), &why, status.as_u16());
                return send(&mut self.socket, frame).await;
            }
        };
        if project != self.selected {
            self.select(project, on_all);
        }
        if on_all {
            self.watch_none();
            return Ok(());
        }
        self.watch_page(page, detail).await
    }

    /// Follows another project from now on.
    fn select(&mut self, project: String, on_all: bool) {
        self.selected = project;
        self.pages.set_project(&self.selected);
        self.watch_none();
        self.overview = OverviewPushes::new(Instant::now(), self.hidden || on_all);
    }

    /// Watches one of the five pages, or one of the run. One that is neither, or not this person's to see, changes
    /// nothing.
    async fn watch_page(&mut self, page: &str, detail: Option<String>) -> Result<(), Gone> {
        if let Some(global) = Page::from_name(page)
            && self.may_open(global)
        {
            self.watch_none();
            self.global = Some(global);
            self.pages.watch_page(page);
        } else if let Some(watch) = Watch::from_parts(page, detail)
            && self.may(run_page_permission(watch.page))
        {
            self.watch_none();
            self.run_page = RunPage::of(watch);
        } else if !page.is_empty() {
            // The project is theirs, only this page is not.
            let frame = page_error_frame(&self.selected, page, None, "not allowed", 403);
            return send(&mut self.socket, frame).await;
        }
        Ok(())
    }
}
