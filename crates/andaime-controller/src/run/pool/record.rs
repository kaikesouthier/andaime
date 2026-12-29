//! The events of the pool: which agents moved, and which came and went.

use super::demand::{Move, PoolSnapshot};
use super::{PoolBalancer, ScaleOutcome};
use crate::run::Capacity;
use crate::run::scale::WorkerHeadroom;
use andaime_store::{Level, NewEvent};
use std::collections::BTreeMap;

/// The kind of the store event a rebalance records.
pub const POOL_EVENT_KIND: &str = "pool";

impl PoolBalancer {
    pub(super) async fn record(&self, moves: &[Move], snapshot: &PoolSnapshot) {
        let ctx = &self.ctx;
        let mut pairs: BTreeMap<(&str, &str), u32> = BTreeMap::new();
        for m in moves {
            *pairs.entry((m.from.as_str(), m.to.as_str())).or_default() += 1;
        }
        let counts = pairs.iter().map(|((from, to), n)| format!("{n} {from} → {to}")).collect::<Vec<_>>().join(", ");
        let title = format!("Pool rebalanced: {} idle agent(s): {counts}", moves.len());
        let moved = moves.iter().map(|m| format!("{} {}→{}", m.agent, m.from, m.to)).collect::<Vec<_>>().join(", ");
        let detail = format!(
            "Moved {moved}; {} active agents ({} configured, {} extra rows: {} active, {} retired; {} owner-created). \
             Clusters: {}",
            snapshot.active_agents(),
            snapshot.configured_total(),
            snapshot.extras.saturating_add(snapshot.retired_extras),
            snapshot.extras,
            snapshot.retired_extras,
            snapshot.owner_agents,
            snapshot
                .clusters
                .iter()
                .map(|c| format!(
                    "{} idle {}/movable {}/runnable {}/ready {}",
                    c.cluster, c.idle, c.movable, c.runnable, c.ready
                ))
                .collect::<Vec<_>>()
                .join("; ")
        );
        tracing::info!(
            moved = %moved,
            active = snapshot.active_agents(),
            configured = snapshot.configured_total(),
            extras = snapshot.extras,
            retired = snapshot.retired_extras,
            "pool rebalanced"
        );
        let event = NewEvent {
            level: Level::Info,
            kind: POOL_EVENT_KIND,
            subject: ctx.settings.project.clone(),
            title,
            detail,
            link: "agents",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "could not record the pool rebalance event");
        }
    }

    pub(super) async fn record_scale(
        &self,
        outcome: &ScaleOutcome,
        snapshot: &PoolSnapshot,
        capacity: &Capacity,
        headroom: &WorkerHeadroom,
    ) {
        let up: Vec<String> = outcome
            .reactivated
            .iter()
            .map(|r| format!("re-activated {} in {}", r.agent, r.cluster))
            .chain(outcome.created.iter().map(|c| format!("created {} in {}", c.agent, c.cluster)))
            .collect();
        let down: Vec<String> =
            outcome.retired.iter().map(|r| format!("retired {} in {}", r.agent, r.cluster)).collect();
        let decisions = outcome
            .decisions
            .iter()
            .map(|d| format!("{} {} {} ({})", d.cluster, d.direction, d.count, d.reason))
            .collect::<Vec<_>>()
            .join("; ");
        let light = self.light();
        let clusters = snapshot
            .clusters
            .iter()
            .map(|c| {
                format!(
                    "{} agents {}/active {} (configured {}, extras {} active, {} retired) idle {}/runnable {}/ready {} \
                     headroom {}",
                    c.cluster,
                    c.agents,
                    c.agents.saturating_sub(c.retired),
                    c.configured,
                    c.extras,
                    c.retired,
                    c.idle,
                    c.runnable,
                    c.ready,
                    headroom.room_for(&c.cluster, light.contains(&c.cluster)),
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let base = format!(
            "{} active agents ({} configured, {} extra rows: {} active, {} retired; {} owner-created). \
             Provider: streams {}/{} in use, {} waiting, longest wait {} ms. Clusters: {clusters}. Decisions: {decisions}",
            snapshot.active_agents(),
            snapshot.configured_total(),
            snapshot.extras.saturating_add(snapshot.retired_extras),
            snapshot.extras,
            snapshot.retired_extras,
            snapshot.owner_agents,
            capacity.in_use,
            capacity.streams,
            capacity.waiting,
            capacity.longest_wait_ms,
        );
        if !up.is_empty() {
            let title = format!("Pool scaled up: {} agent(s): {}", up.len(), up.join(", "));
            tracing::info!(agents = %up.join(", "), "pool scaled up");
            self.record_pool_event(title, format!("{}. {base}", up.join(", "))).await;
        }
        if !down.is_empty() {
            let title = format!("Pool scaled down: {} agent(s) retired", down.len());
            tracing::info!(agents = %down.join(", "), "pool scaled down");
            self.record_pool_event(title, format!("{}. {base}", down.join(", "))).await;
        }
    }

    async fn record_pool_event(&self, title: String, detail: String) {
        let ctx = &self.ctx;
        let event = NewEvent {
            level: Level::Info,
            kind: POOL_EVENT_KIND,
            subject: ctx.settings.project.clone(),
            title,
            detail,
            link: "agents",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "could not record a pool event");
        }
    }
}
