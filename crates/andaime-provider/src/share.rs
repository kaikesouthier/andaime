//! Whose request it is, where several projects use one account, and whose turn it is.
//!
//! An account's limits hold for everything that uses it, so its queues are shared too. A
//! [`Share`] says for which project a request waits; [`Turns`] lets the projects in a queue take
//! turns, so a project with many requests waiting does not push the few of another to the back.
//! Within a project's line, [`at_rank`] says how urgent a request is.

use std::collections::BTreeMap;
use std::sync::Arc;

/// A project's part of the accounts it shares with others: its name and its weight.
#[derive(Clone, Debug, PartialEq)]
pub struct Share {
    name: Arc<str>,
    weight: f64,
}

impl Share {
    /// The weight of a project that sets none.
    pub const DEFAULT_WEIGHT: f64 = 1.0;
    /// The smallest weight: a project is never pushed out altogether.
    pub const MIN_WEIGHT: f64 = 0.1;
    /// The largest weight.
    pub const MAX_WEIGHT: f64 = 10.0;

    /// The share of `name`. A weight outside the bounds is brought inside them; one that is no
    /// number counts as [`DEFAULT_WEIGHT`](Self::DEFAULT_WEIGHT).
    #[must_use]
    pub fn new(name: impl Into<Arc<str>>, weight: f64) -> Self {
        let weight =
            if weight.is_nan() { Self::DEFAULT_WEIGHT } else { weight.clamp(Self::MIN_WEIGHT, Self::MAX_WEIGHT) };
        Self { name: name.into(), weight }
    }

    #[must_use]
    pub fn name(&self) -> &Arc<str> {
        &self.name
    }

    #[must_use]
    pub fn weight(&self) -> f64 {
        self.weight
    }
}

/// The share of a request that belongs to no project.
impl Default for Share {
    fn default() -> Self {
        Self::new("", Self::DEFAULT_WEIGHT)
    }
}

tokio::task_local! {
    static SHARE: Share;
}

/// Runs `f` with the requests it starts made on `share`.
pub async fn on_share<F: Future>(share: Share, f: F) -> F::Output {
    SHARE.scope(share, f).await
}

/// Runs `f`, which waits for nothing, on `share`: what it asks a limiter is asked for that share.
pub fn with_share<R>(share: Share, f: impl FnOnce() -> R) -> R {
    SHARE.sync_scope(share, f)
}

/// The share of the [`on_share`] scope this runs in; the default one outside any.
#[must_use]
pub fn current_share() -> Share {
    SHARE.try_with(Clone::clone).unwrap_or_default()
}

/// The rank of a request that is made in no [`at_rank`] scope.
const USUAL_RANK: u32 = 3;

tokio::task_local! {
    static RANK: u32;
}

/// Runs `f` with the requests it starts at `rank` in their project's line, 0 first: where starts are
/// short, one that others wait for goes before one that nobody waits for.
pub async fn at_rank<F: Future>(rank: u32, f: F) -> F::Output {
    RANK.scope(rank, f).await
}

/// Runs `f`, which waits for nothing, at `rank`.
pub fn with_rank<R>(rank: u32, f: impl FnOnce() -> R) -> R {
    RANK.sync_scope(rank, f)
}

/// The rank of the [`at_rank`] scope this runs in; the usual one outside any.
#[must_use]
pub(crate) fn current_rank() -> u32 {
    RANK.try_with(|rank| *rank).unwrap_or(USUAL_RANK)
}

/// Whose turn it is among the shares of one queue. Every turn moves its share on by
/// `cost / weight`, and the share that is furthest behind goes next.
///
/// A share that asked for nothing for a while comes back where the queue is now: it is not paid
/// back for turns it did not want, and it does not wait behind those who had them.
#[derive(Clone, Debug, Default)]
pub struct Turns {
    /// Where the turn given last stood.
    now: f64,
    /// Where the next turn of a share stands. A share that is not ahead of `now` needs no entry.
    next: BTreeMap<Arc<str>, f64>,
}

impl Turns {
    /// Where the next turn of `share` stands; the smallest goes first.
    #[must_use]
    pub fn at(&self, share: &str) -> f64 {
        self.next.get(share).map_or(self.now, |next| next.max(self.now))
    }

    /// Gives `share` its turn, where one turn is worth as much as another.
    pub fn take(&mut self, share: &Share) {
        self.take_worth(share, 1.0);
    }

    /// Gives `share` a turn that is worth `cost`.
    pub fn take_worth(&mut self, share: &Share, cost: f64) {
        self.now = self.at(&share.name);
        self.next.insert(Arc::clone(&share.name), self.now + cost / share.weight);
        let now = self.now;
        self.next.retain(|_, next| *next > now);
    }

    /// Starts over, once nobody waits: nothing that was is held for or against anyone.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next `n` turns while every one of `shares` always wants one.
    fn turns(turns: &mut Turns, shares: &[Share], n: usize) -> String {
        let mut out = String::new();
        for _ in 0..n {
            let next = shares.iter().min_by(|a, b| turns.at(a.name()).total_cmp(&turns.at(b.name()))).unwrap();
            turns.take(next);
            out.push_str(next.name());
        }
        out
    }

    #[test]
    fn shares_take_turns_by_weight() {
        let (a, b) = (Share::new("a", 1.0), Share::new("b", 1.0));
        assert_eq!(turns(&mut Turns::default(), &[a.clone(), b], 6), "ababab");
        let double = Share::new("c", 2.0);
        assert_eq!(turns(&mut Turns::default(), &[a, double], 9).matches('c').count(), 6);
    }

    #[test]
    fn a_share_that_was_away_is_neither_paid_back_nor_held_back() {
        let (a, b) = (Share::new("a", 1.0), Share::new("b", 1.0));
        let mut line = Turns::default();
        turns(&mut line, std::slice::from_ref(&a), 50);
        assert_eq!(turns(&mut line, &[a, b], 6), "bababa", "not fifty turns of b in a row");
        assert!(line.next.len() <= 2);
        line.clear();
        assert!(line.next.is_empty());
    }

    #[test]
    fn a_weight_stays_within_its_bounds() {
        let weight = |w: f64| Share::new("p", w).weight();
        assert_eq!([weight(0.0), weight(-3.0), weight(0.5), weight(1e9)], [0.1, 0.1, 0.5, 10.0]);
        assert_eq!([weight(f64::NAN), weight(f64::INFINITY)], [1.0, 10.0]);
    }

    #[tokio::test]
    async fn the_scope_names_the_share() {
        assert_eq!(current_share(), Share::default());
        let share = Share::new("shop", 2.0);
        assert_eq!(on_share(share.clone(), async { current_share() }).await, share);
        assert_eq!(with_share(share.clone(), current_share), share);
    }
}
