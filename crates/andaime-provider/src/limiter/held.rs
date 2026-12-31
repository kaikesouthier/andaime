//! How long the requests of each project hold their place.
//!
//! Where an account allows so many requests at once, what the projects share is the time of its places. A turn is
//! therefore worth as much as the requests of its project usually take, or the one with the longest answers has most of
//! the places. Seen live: two projects of the same weight started as many requests an hour. The answers of one took a
//! minute, those of the other twelve seconds: the one held 22 of 28 places, the other 4, and four more projects had 2.

use super::Lane;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// How much the newest request counts in what a project's requests usually take.
const NEWEST: f64 = 0.1;
/// The least a turn is worth, in seconds, and what it is worth as long as nothing is known of anyone.
const LEAST_SECS: f64 = 1.0;

/// The usual time in seconds, for each project in each lane.
#[derive(Debug, Default)]
pub(super) struct Held(BTreeMap<Lane, BTreeMap<Arc<str>, f64>>);

impl Held {
    /// A request of `project` held its place for so long.
    pub(super) fn note(&mut self, lane: Lane, project: &Arc<str>, held: Duration) {
        let secs = held.as_secs_f64().max(LEAST_SECS);
        let usual = self.0.entry(lane).or_default().entry(Arc::clone(project)).or_insert(secs);
        *usual += (secs - *usual) * NEWEST;
    }

    /// What a turn of `project` is worth: what its requests usually take, or for a new one what those of the others do.
    pub(super) fn worth(&self, lane: Lane, project: &str) -> f64 {
        let Some(known) = self.0.get(&lane).filter(|known| !known.is_empty()) else { return LEAST_SECS };
        known.get(project).copied().unwrap_or_else(|| known.values().sum::<f64>() / known.len() as f64)
    }
}

#[cfg(test)]
#[path = "held_tests.rs"]
mod tests;
