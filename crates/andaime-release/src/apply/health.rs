//! Whether a version that was started runs, and for how long it is waited for.

use super::journal::Swap;
use super::{Machine, UnitState, Updater};
use crate::stage::Staged;
use std::time::Duration;

/// Crashes of the new version after which it is not given more time.
const MAX_CRASHES: u32 = 3;
/// How long the old version has to be up again.
const OLD_VERSION_TIME: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(1);

/// How long the new version is given.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// To reach the controller and be welcomed, once it is started.
    pub health: Duration,
    /// To stay up after that.
    pub settle: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { health: Duration::from_secs(180), settle: Duration::from_secs(10) }
    }
}

impl<M: Machine> Updater<'_, M> {
    /// Whether the running process is the new version and the controller has welcomed it.
    pub(super) fn is_healthy(&self, state: &UnitState, swap: &Swap) -> bool {
        let health = Staged::open(&self.paths.worker_data).ok().flatten().and_then(|staged| staged.health());
        // The invocation tells this process from one before it that left its mark and crashed.
        state.active && health.is_some_and(|h| h.build == swap.build && h.invocation == state.invocation)
    }

    pub(super) fn wait_for_health(&mut self, swap: &Swap) -> Result<(), String> {
        let started = self.machine.now();
        let crashes_before = self.machine.worker_state().map_or(0, |s| s.crashes);
        let mut healthy: Option<(Duration, String)> = None;
        loop {
            let now = self.machine.now();
            // An answer that does not come is waited for like the health mark.
            let state = self.machine.worker_state().unwrap_or_default();
            if state.failed || state.crashes.saturating_sub(crashes_before) >= MAX_CRASHES {
                return Err("the new version keeps crashing".into());
            }
            if !self.is_healthy(&state, swap) {
                healthy = None;
            } else if let Some((since, _)) = healthy.as_ref().filter(|(_, of)| *of == state.invocation) {
                if now.saturating_sub(*since) >= self.limits.settle {
                    return Ok(());
                }
            } else {
                healthy = Some((now, state.invocation));
            }
            // One that connected at the last moment still gets the time to settle.
            let limit = self.limits.health + healthy.as_ref().map_or(Duration::ZERO, |_| self.limits.settle);
            if now.saturating_sub(started) >= limit {
                let secs = self.limits.health.as_secs();
                return Err(format!("the new version did not reach the controller, and stay up, within {secs} s"));
            }
            self.machine.sleep(POLL);
        }
    }

    /// The old version may be from before health marks, so running for a while is all it has to do.
    pub(super) fn wait_for_old_version(&mut self) -> Result<(), String> {
        let started = self.machine.now();
        let mut up: Option<(Duration, String)> = None;
        loop {
            let now = self.machine.now();
            let state = self.machine.worker_state().unwrap_or_default();
            match &up {
                Some((since, invocation)) if state.active && *invocation == state.invocation => {
                    if now.saturating_sub(*since) >= self.limits.settle {
                        return Ok(());
                    }
                }
                _ if state.active => up = Some((now, state.invocation)),
                _ => up = None,
            }
            if now.saturating_sub(started) >= OLD_VERSION_TIME {
                return Err(format!("it was not up within {} s", OLD_VERSION_TIME.as_secs()));
            }
            self.machine.sleep(POLL);
        }
    }
}
