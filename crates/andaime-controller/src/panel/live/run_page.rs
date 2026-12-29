//! The page of a run that the panel watches.

use crate::run::api::{Watch, WatchPage};
use tokio::time::Instant;

/// The Agents or Tasks page, whichever the panel watches: pushed after run events (at most every
/// `WatchPage::gap`), and only the messages that differ from the last round's. The Overview has its own pushes.
pub(super) struct RunPage {
    pub(super) watch: Watch,
    /// It may have changed.
    pub(super) dirty: bool,
    /// No push before this.
    pub(super) next: Instant,
    /// The messages of the last round.
    pub(super) sent: Vec<String>,
}

impl RunPage {
    /// Neither of the two is watched.
    pub(super) fn none() -> Self {
        Self { watch: Watch::default(), dirty: false, next: Instant::now(), sent: Vec::new() }
    }

    /// The first push is due at once.
    pub(super) fn of(watch: Watch) -> Self {
        Self { watch, dirty: true, ..Self::none() }
    }

    /// Something happened that the page may show.
    pub(super) fn changed(&mut self) {
        self.dirty |= self.watch.page != WatchPage::Overview;
    }

    pub(super) fn due(&self) -> bool {
        self.dirty && Instant::now() >= self.next
    }
}
