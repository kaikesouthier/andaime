//! The checkouts of main that the critic's looks are in: made for them, shared, and cleaned after them.

use super::look::Look;
use super::{Critic, lens};
use crate::run::gate::GateError;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::repo;
use andaime_store::AgentState;
use std::sync::Arc;
use tokio::sync::OnceCell;

/// A checkout of main, for all looks on its worker that only read. One at a page builds the product and
/// leaves its data behind, so it gets a checkout of its own.
pub(super) struct Place {
    pub(super) worker: String,
    pub(super) dir: String,
    pub(super) main: String,
    pub(super) shared: bool,
    /// It is there. The first look makes it, and the others wait for that.
    pub(super) made: Arc<OnceCell<()>>,
}

impl Critic {
    /// The checkouts that were in use when the controller stopped.
    pub(super) async fn clean_up(&mut self) -> Result<(), GateError> {
        if self.clean {
            return Ok(());
        }
        let mut memory = self.memory().await?;
        memory.going = 0;
        for (worker, dir) in std::mem::take(&mut memory.places) {
            enqueue_dir_clean(&self.ctx, &worker, &dir).await?;
        }
        self.keep(&memory).await?;
        // Whoever used the product then does so no longer.
        for lens in lens::TYPES.iter().filter(|lens| lens.hands.is_some()) {
            self.ctx.store.set_agent_activity(&self.ctx.names.of(lens.key), AgentState::Idle, "").await?;
        }
        self.clean = true;
        Ok(())
    }

    /// Cleans the checkouts nobody looks at any more. One that is shared stays while `main` is what it
    /// holds, for the next look.
    pub(super) async fn leave(&mut self, main: Option<&String>) -> Result<(), GateError> {
        let used = |p: &Place| self.looks.values().any(|l| l.dir == p.dir || l.court == p.dir);
        let stays = |p: &Place| used(p) || p.shared && p.made.initialized() && Some(&p.main) == main;
        let gone: Vec<Place> = self.places.extract_if(.., |p| !stays(p)).collect();
        if gone.is_empty() {
            return Ok(());
        }
        let mut memory = self.memory().await?;
        for place in &gone {
            enqueue_dir_clean(&self.ctx, &place.worker, &place.dir).await?;
            memory.places.retain(|(_, dir)| *dir != place.dir);
        }
        Ok(self.keep(&memory).await?)
    }

    /// A new checkout for whoever uses the product.
    pub(super) fn try_dir(&self, look: &Look) -> String {
        let who = look.of.hands().map_or("", |(key, _)| key);
        repo::preflight_dir(&self.ctx.settings.project, who, &look.main, &repo::new_ulid())
    }
}
