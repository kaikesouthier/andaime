//! What the feeder remembers of each cluster from look to look: since when it is hungry, what it was asked, and what
//! was told of it.

use crate::run::flow::{ClusterFlow, FlowLimits};
use std::collections::{BTreeMap, HashMap};

/// How long a cluster stays hungry before the feeder asks.
const HUNGRY_FOR_MS: i64 = 30_000;
/// The rolling window of a cluster's Fill request budget: one hour.
pub(super) const HOUR_MS: i64 = 3_600_000;

/// The run's cluster-local progress, used to tell a productive ask from a no-op one and to reset
/// the no-op backoff when the cluster actually makes progress. New tasks added to the cluster do
/// not change it until they start, enter the gate, merge or the holder leases change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DemandKey {
    merged: usize,
    in_flight: usize,
    lease_rev: u64,
}

impl DemandKey {
    pub(super) fn of(c: &ClusterFlow) -> Self {
        Self {
            merged: usize::try_from(c.merged).unwrap_or(usize::MAX),
            in_flight: usize::try_from(c.running.saturating_add(c.gate).saturating_add(c.sent_back))
                .unwrap_or(usize::MAX),
            lease_rev: c.actionable_holders.iter().map(|h| h.lease_rev).sum(),
        }
    }
}

/// The time between two requests for a cluster, when the last one did something.
fn shortest_cooldown(limits: &FlowLimits) -> i64 {
    limits.plan_fill_cooldown_ms.max(1)
}

/// What the feeder remembers about one cluster. `last_action_key` is the cluster's own progress
/// when it was last asked; if it is unchanged when the cooldown ends, the last request produced
/// nothing and the cooldown doubles. `episode` deduplicates throttle and escalation events so
/// one state change emits one note/warn, not one per poll.
#[derive(Clone, Debug)]
pub(super) struct ClusterMemory {
    pub(super) hungry_since: Option<i64>,
    pub(super) last_action_at: Option<i64>,
    pub(super) cooldown_ms: i64,
    pub(super) last_action_key: Option<DemandKey>,
    pub(super) episode: Option<String>,
    /// When its Fill requests of the last rolling hour were sent. Each cluster has its own budget:
    /// a hungry research cluster must not leave the builders without work.
    pub(super) fills: Vec<i64>,
}

impl ClusterMemory {
    fn new(limits: &FlowLimits) -> Self {
        Self {
            hungry_since: None,
            last_action_at: None,
            cooldown_ms: shortest_cooldown(limits),
            last_action_key: None,
            episode: None,
            fills: Vec::new(),
        }
    }

    /// Lets go of what no longer counts at `now`: the requests of more than an hour ago, and the
    /// backoff of a cluster that got on.
    pub(super) fn bring_up_to_date(&mut self, key: DemandKey, limits: &FlowLimits, now: i64) {
        self.fills.retain(|at| now.saturating_sub(*at) < HOUR_MS);
        // Cluster-local progress resets the no-op backoff; global task additions never do.
        if self.last_action_key.is_some_and(|k| k != key) {
            self.cooldown_ms = shortest_cooldown(limits);
        }
    }

    /// Whether `episode` begins now, so that it is told once and not at every look.
    pub(super) fn begins(&mut self, episode: &str) -> bool {
        if self.episode.as_deref() == Some(episode) {
            return false;
        }
        self.episode = Some(episode.to_owned());
        true
    }

    /// Whether the hungry cluster may be asked for at `now`: it is hungry for long enough, and the
    /// last request had its time. One that changed nothing doubles the wait instead.
    pub(super) fn may_ask(&mut self, key: DemandKey, limits: &FlowLimits, now: i64) -> bool {
        let since = *self.hungry_since.get_or_insert(now);
        if now.saturating_sub(since) < HUNGRY_FOR_MS {
            return false;
        }
        let cooled = self.last_action_at.is_none_or(|at| now.saturating_sub(at) >= self.cooldown_ms);
        if !cooled {
            return false;
        }
        if let Some(last) = self.last_action_key {
            let shortest = shortest_cooldown(limits);
            if last == key {
                let longest = limits.plan_fill_max_cooldown_ms.max(shortest);
                self.cooldown_ms = self.cooldown_ms.saturating_mul(2).min(longest);
                self.last_action_at = Some(now);
                return false;
            }
            self.cooldown_ms = shortest;
        }
        true
    }

    /// Notes what is asked for at `now`.
    pub(super) fn asks(&mut self, key: DemandKey, fill: bool, now: i64) {
        self.last_action_at = Some(now);
        self.last_action_key = Some(key);
        if fill {
            self.fills.push(now);
        }
    }
}

/// Feeder memory, bounded to the clusters that still exist in the run.
#[derive(Clone, Debug, Default)]
pub(in crate::run::feed) struct Memory {
    pub(super) clusters: HashMap<String, ClusterMemory>,
}

impl Memory {
    /// Forgets the clusters that are not in `there`.
    pub(super) fn keep_only(&mut self, there: &BTreeMap<String, ClusterFlow>) {
        self.clusters.retain(|name, _| there.contains_key(name));
    }

    /// What it remembers of the cluster `name`, nothing yet at the first look.
    pub(super) fn of(&mut self, name: &str, limits: &FlowLimits) -> &mut ClusterMemory {
        self.clusters.entry(name.to_owned()).or_insert_with(|| ClusterMemory::new(limits))
    }

    /// Undoes the ask marks of one cluster, so a request not queued is retried next round.
    pub(in crate::run::feed) fn forget_action(&mut self, name: &str, fill: bool) {
        if let Some(m) = self.clusters.get_mut(name) {
            m.last_action_at = None;
            m.last_action_key = None;
            if fill {
                m.fills.pop();
            }
        }
    }
}
