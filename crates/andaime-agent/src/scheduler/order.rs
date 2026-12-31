//! Who goes next: the order of the waiting turns, between projects and within one.

use super::Priority;
use andaime_provider::{Share, Turns};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// So many times `age` a turn waits before it counts like one of [`Priority::Control`].
const FIRST_AFTER: u32 = 5;

/// One project's streams and line.
#[derive(Clone, Debug)]
pub(super) struct Project {
    pub(super) weight: f64,
    pub(super) in_use: u32,
    pub(super) waiting: u32,
    /// When a turn of each priority last got a stream.
    moved: BTreeMap<Priority, Instant>,
}

/// What decides between projects. A project is in it while it holds a stream or waits for one.
#[derive(Clone, Debug, Default)]
pub(super) struct Standing {
    pub(super) projects: BTreeMap<Arc<str>, Project>,
    turns: Turns,
}

impl Standing {
    fn project(&mut self, share: &Share) -> &mut Project {
        let project = self.projects.entry(Arc::clone(share.name())).or_insert_with(|| Project {
            weight: share.weight(),
            in_use: 0,
            waiting: 0,
            moved: BTreeMap::new(),
        });
        // A project's weight is the one it asks with now.
        project.weight = share.weight();
        project
    }

    /// A turn of `share` waits.
    pub(super) fn join(&mut self, share: &Share) {
        self.project(share).waiting += 1;
    }

    /// A turn of the project waits no longer.
    pub(super) fn leave(&mut self, project: &str) {
        if let Some(p) = self.projects.get_mut(project) {
            p.waiting = p.waiting.saturating_sub(1);
        }
        self.tidy(project);
    }

    /// A turn of `share` got a stream.
    pub(super) fn give(&mut self, share: &Share, priority: Priority, now: Instant) {
        self.turns.take(share);
        let project = self.project(share);
        project.in_use += 1;
        project.moved.insert(priority, now);
    }

    /// A stream of the project came back.
    pub(super) fn back(&mut self, project: &str) {
        if let Some(p) = self.projects.get_mut(project) {
            p.in_use = p.in_use.saturating_sub(1);
        }
        self.tidy(project);
    }

    /// Forgets a project that neither holds nor wants a stream, and whose turn it is once no
    /// project does.
    fn tidy(&mut self, project: &str) {
        if self.projects.get(project).is_some_and(|p| p.in_use == 0 && p.waiting == 0) {
            self.projects.remove(project);
        }
        if self.projects.is_empty() {
            self.turns.clear();
        }
    }

    /// Whether more than one project waits.
    pub(super) fn contested(&self) -> bool {
        self.projects.values().filter(|p| p.waiting > 0).nth(1).is_some()
    }

    /// The turn of `line` that goes next, and its rank.
    pub(super) fn next<'a>(
        &self,
        line: impl Iterator<Item = &'a Turn>,
        total: u32,
        now: Instant,
        age: Duration,
    ) -> Option<(usize, u32)> {
        let contested = self.contested();
        let weights: f64 = self.projects.values().map(|p| p.weight).sum();
        let claims: BTreeMap<&str, Claim<'_>> = self
            .projects
            .iter()
            .map(|(name, p)| {
                // One stream more, and it still has no more than its part.
                let short = f64::from(p.in_use.saturating_add(1)) * weights <= f64::from(total) * p.weight + 1e-9;
                let lines = (contested && !short).then_some(&p.moved);
                (&**name, Claim { load: f64::from(p.in_use) / p.weight, turn: self.turns.at(name), lines })
            })
            .collect();
        let places = line.enumerate().filter_map(|(i, turn)| {
            let claim = claims.get(&**turn.share.name())?;
            let rank = match claim.lines {
                Some(moved) => turn.rank_after(turn.waited(now).min(since(moved.get(&turn.priority), now)), age),
                None => turn.aged(now, age),
            };
            Some((
                i,
                Place { rank, load: claim.load, turn: claim.turn, own: (turn.aged(now, age), turn.since, turn.id) },
            ))
        });
        places.min_by(|(_, a), (_, b)| a.cmp(b)).map(|(i, place)| (i, place.rank))
    }
}

/// The time since `moved`; without one, longer than anyone waited.
fn since(moved: Option<&Instant>, now: Instant) -> Duration {
    moved.map_or(Duration::MAX, |at| now.saturating_duration_since(*at))
}

/// What a project brings to each of its turns.
struct Claim<'a> {
    /// Its streams per weight.
    load: f64,
    /// Where its next turn stands ([`Turns::at`]).
    turn: f64,
    /// When its lines last moved, if that is what ages them.
    lines: Option<&'a BTreeMap<Priority, Instant>>,
}

/// A turn's place in line; the smallest goes first.
struct Place {
    rank: u32,
    load: f64,
    turn: f64,
    /// Its place among the turns of its own project.
    own: (u32, Instant, u64),
}

impl Place {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank
            .cmp(&other.rank)
            .then(self.load.total_cmp(&other.load))
            .then(self.turn.total_cmp(&other.turn))
            .then(self.own.cmp(&other.own))
    }
}

/// One turn that waits, as the order sees it.
#[derive(Clone, Debug)]
pub(super) struct Turn {
    pub(super) id: u64,
    pub(super) share: Share,
    pub(super) priority: Priority,
    pub(super) since: Instant,
}

impl Turn {
    pub(super) fn waited(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.since)
    }

    /// The rank after `waited`: one level better for every `age` up to [`Priority::Path`], and the first only after
    /// [`FIRST_AFTER`] of them.
    fn rank_after(&self, waited: Duration, age: Duration) -> u32 {
        let own = self.priority.rank();
        let levels = waited.as_millis().checked_div(age.as_millis()).unwrap_or(0);
        let rank = own.saturating_sub(u32::try_from(levels).unwrap_or(u32::MAX));
        if waited < age.saturating_mul(FIRST_AFTER) { rank.max(own.min(Priority::Path.rank())) } else { rank }
    }

    /// The rank with all of its wait counted.
    pub(super) fn aged(&self, now: Instant, age: Duration) -> u32 {
        self.rank_after(self.waited(now), age)
    }
}
