//! The controller's upkeep while it runs: connections and execs that went stale, and old history.

use crate::config::{Config, ControllerSection};
use crate::hub::Hub;
use crate::pictures::Pictures;
use andaime_store::{Store, now_ms};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How often stale worker connections are dropped.
const REAP_EVERY: Duration = Duration::from_secs(5);
/// A sent exec gets this long past its own timeout before it is failed: the worker enforces
/// the timeout, so a connected worker answers well within it.
const EXEC_GRACE: Duration = Duration::from_secs(120);
/// An exec waiting for a worker that stays away this long is failed, not run.
const EXEC_OFFLINE_DEADLINE: Duration = Duration::from_secs(6 * 3600);
/// No exec is judged offline this soon after the controller starts.
const EXEC_OFFLINE_DEADLINE_AFTER_START: Duration = Duration::from_secs(600);
/// How often old history is pruned.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// How often the owner's desk is swept for cards of runs that are no longer active.
const DESK_TIDY_EVERY: Duration = Duration::from_secs(60);
/// How often the store's statistics are looked at again. They are also taken at each start.
const OPTIMIZE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// The most gate cache entries one project keeps between prunes.
const GATE_CACHE_MAX_ENTRIES: usize = 4096;

pub(super) fn offline_after(config: &Config) -> Duration {
    Duration::from_secs(u64::from(config.controller.offline_after_secs))
}

pub(super) async fn reap_loop(hub: Arc<Hub>, offline_after: Duration, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(REAP_EVERY);
    let started = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                hub.reap(offline_after);
                // Right after a start no worker is back yet: give them time before judging the
                // ones that are away.
                let offline = if started.elapsed() < EXEC_OFFLINE_DEADLINE_AFTER_START {
                    Duration::MAX
                } else {
                    EXEC_OFFLINE_DEADLINE
                };
                if let Err(e) = hub.expire_execs(EXEC_GRACE, offline).await {
                    tracing::warn!(error = %e, "could not expire stale execs");
                }
            }
            () = shutdown.cancelled() => return,
        }
    }
}

/// For how many days the store keeps what: see the settings of these names.
#[derive(Clone, Copy)]
pub(super) struct Keep {
    pub(super) history: u32,
    pub(super) output: Option<u32>,
    pub(super) messages: Option<u32>,
}

impl Keep {
    pub(super) fn of(c: &ControllerSection) -> Self {
        Self { history: c.keep_history_days, output: c.keep_output_days, messages: c.keep_messages_days }
    }
}

/// Takes the cards of runs that are no longer active off the owner's desk, until `shutdown`.
pub(super) async fn desk_tidy_loop(store: Store, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(DESK_TIDY_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => match crate::run::desk::close_stale_cards(&store).await {
                Ok(0) => {}
                Ok(cards) => tracing::info!(%cards, "took stale cards off the owner's desk"),
                Err(e) => tracing::warn!(error = %e, "could not take stale cards off the owner's desk"),
            },
            () = shutdown.cancelled() => return,
        }
    }
}

/// The store's upkeep, until `shutdown`. It works in small batches, so stopping between two of them
/// loses nothing: the next start goes on.
pub(super) async fn prune_loop(store: Store, pictures: Pictures, keep: Keep, shutdown: CancellationToken) {
    let upkeep = async {
        let mut tick = tokio::time::interval(PRUNE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut optimized = tokio::time::Instant::now();
        loop {
            tick.tick().await;
            prune_once(&store, keep).await;
            pictures.sweep().await;
            if optimized.elapsed() >= OPTIMIZE_EVERY {
                optimized = tokio::time::Instant::now();
                if let Err(e) = store.optimize().await {
                    tracing::warn!(error = %e, "could not take the store's statistics");
                }
            }
        }
    };
    tokio::select! {
        () = upkeep => {}
        () = shutdown.cancelled() => {}
    }
}

pub(super) async fn prune_once(store: &Store, keep: Keep) {
    let days_ago = |days: u32| now_ms() - i64::from(days) * 24 * 3_600_000;
    match store.prune(days_ago(keep.history)).await {
        Ok(p) => tracing::debug!(
            events = p.events,
            execs = p.execs,
            sessions = p.sessions,
            blocked = p.blocked,
            cards = p.cards,
            "pruned history"
        ),
        Err(e) => tracing::warn!(error = %e, "could not prune history"),
    }
    if let Some(days) = keep.output {
        match store.drop_outputs(days_ago(days)).await {
            Ok(outputs) if outputs > 0 => tracing::info!(outputs, days, "dropped old outputs"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not drop old outputs"),
        }
    }
    if let Some(days) = keep.messages {
        match store.drop_messages(days_ago(days)).await {
            Ok(messages) if messages > 0 => tracing::info!(messages, days, "dropped old messages"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not drop old messages"),
        }
    }
    match store.gate_cache_prune(now_ms(), GATE_CACHE_MAX_ENTRIES).await {
        Ok(entries) => tracing::debug!(entries, "pruned the gate cache"),
        Err(e) => tracing::warn!(error = %e, "could not prune the gate cache"),
    }
}
