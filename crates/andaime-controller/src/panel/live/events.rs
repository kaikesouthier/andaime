//! What the events of the hub, of the runs and of the projects' lifecycle mean for a live socket.

use super::{Gone, Live};
use crate::hub::HubEvent;
use crate::run::RunEvent;
use tokio::sync::broadcast::error::RecvError as Missed;
use tokio::sync::watch::error::RecvError as SenderGone;
use tokio::time::Instant;

impl Live {
    pub(super) fn projects_changed(&mut self, changed: Result<(), SenderGone>) -> Result<(), Gone> {
        changed.map_err(|_| Gone)?;
        self.lists.projects = true;
        self.lists.next = Instant::now();
        self.pages.set_project(&self.selected);
        self.overview.urgent(Instant::now());
        if self.global.is_none() {
            self.run_page.changed();
        }
        Ok(())
    }

    pub(super) fn hub_event(&mut self, event: &Result<HubEvent, Missed>) -> Result<(), Gone> {
        match event {
            // A command's output has no reader in the panel.
            Ok(HubEvent::ExecOutput { .. }) => {}
            Ok(HubEvent::ExecDone { .. } | HubEvent::Workers | HubEvent::Event) | Err(Missed::Lagged(_)) => {
                self.overview.change(Instant::now());
                self.windows.workers_changed();
            }
            Err(Missed::Closed) => return Err(Gone),
        }
        Ok(())
    }

    pub(super) fn run_event(&mut self, event: Result<(String, RunEvent), Missed>) {
        match event {
            Ok((project, event)) => {
                if project == self.selected {
                    self.own_run_event(&event);
                }
                self.windows.on_run_event(&project, &event);
            }
            Err(Missed::Lagged(_)) => {
                self.run_page.changed();
                self.overview.urgent(Instant::now());
                self.windows.mark_all_dirty();
            }
            Err(Missed::Closed) => self.feeds.run = None,
        }
    }

    /// An event of the project that the socket follows.
    fn own_run_event(&mut self, event: &RunEvent) {
        self.run_page.changed();
        match event {
            RunEvent::Desk | RunEvent::Run => self.overview.urgent(Instant::now()),
            // The Overview's mesh shows every agent's state.
            RunEvent::Agent { .. } => self.overview.change(Instant::now()),
            _ => {}
        }
    }
}
