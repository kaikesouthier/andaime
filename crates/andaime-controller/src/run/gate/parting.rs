//! What the landing lane knows of changes whose batch ended without landing: who is carried, who is
//! checked by itself, and who waits for whom.
//!
//! Batches that are checked side by side do not know of one another. A batch that failed is parted, and
//! each part may well pass: then it is what they do together that fails. Landing them one after the
//! other with the short checks alone would bring just that to main, so the part that passes last waits
//! until the others are there, and is checked in full on that main.
//!
//! Changes are named by their attempt. All of this is forgotten when the controller stops: then nothing
//! is carried, and everything is checked in full.

use super::parts::Before;
use std::collections::{HashMap, HashSet};

/// See the module's notes.
#[derive(Debug, Default)]
pub(super) struct Parting {
    /// The members of batches that passed and lost main to a landing of this run.
    carried: HashSet<i64>,
    /// What failed batches were parted into: each is checked by itself.
    parts: Vec<Vec<i64>>,
    /// What the members of these passed of the long checks with the batch that failed ([`super::parts`]).
    before: HashMap<i64, Before>,
    failed: Vec<Failed>,
}

/// A batch that failed, until it is known who is at fault, or that nobody is.
#[derive(Debug)]
struct Failed {
    /// Its members, as long as they are not on main.
    all: HashSet<i64>,
    /// Those of them that did not pass in a smaller batch since.
    left: HashSet<i64>,
    /// Those that passed last, once all did. They are checked in full on a main that has the others.
    last: HashSet<i64>,
}

impl Failed {
    fn retain(&mut self, keep: impl Fn(i64) -> bool) {
        for ids in [&mut self.all, &mut self.left, &mut self.last] {
            ids.retain(|id| keep(*id));
        }
    }

    fn open(&self) -> bool {
        !self.left.is_empty() || !self.last.is_empty()
    }
}

impl Parting {
    /// Forgets those that are not `there` any more.
    pub(super) fn keep(&mut self, there: impl Fn(i64) -> bool) {
        self.carried.retain(|id| there(*id));
        self.before.retain(|id, _| there(*id));
        self.parts.iter_mut().for_each(|part| part.retain(|id| there(*id)));
        self.failed.iter_mut().for_each(|failed| failed.retain(&there));
        self.tidy();
    }

    fn tidy(&mut self) {
        self.parts.retain(|part| !part.is_empty());
        self.failed.retain(Failed::open);
    }

    /// The batch of all `parts` failed: each part is checked by itself, before anything new. `before`: what they
    /// passed all together.
    pub(super) fn part(&mut self, parts: [Vec<i64>; 2], before: &Before) {
        let all: HashSet<i64> = parts.iter().flatten().copied().collect();
        self.before.retain(|id, _| !all.contains(id));
        if *before != Before::Nothing {
            self.before.extend(all.iter().map(|id| (*id, before.clone())));
        }
        self.carried.retain(|id| !all.contains(id));
        self.out_of_parts(&all);
        self.failed.push(Failed { left: all.clone(), all, last: HashSet::new() });
        self.parts.splice(..0, parts);
        self.tidy();
    }

    /// `id` failed alone. Whoever failed together with it did because of it.
    pub(super) fn at_fault(&mut self, id: i64) {
        self.carried.remove(&id);
        self.before.remove(&id);
        self.out_of_parts(&HashSet::from([id]));
        self.failed.retain(|failed| !failed.left.contains(&id) && !failed.last.contains(&id));
        self.tidy();
    }

    /// Git cannot merge `id` with others that landed or will: what it passed with is not what it lands with.
    pub(super) fn clashed(&mut self, id: i64) {
        self.carried.remove(&id);
        self.before.remove(&id);
    }

    /// Nothing is checked after what is carried or a part: it is checked in full itself.
    pub(super) fn trust_nobody(&mut self) {
        self.carried.clear();
        self.before.clear();
    }

    /// `ids` are on main. Where they were the last of a batch that failed to pass, the others of it are
    /// not carried any more: they are checked in full with these.
    pub(super) fn landed(&mut self, ids: &[i64]) {
        self.passed(ids);
        self.carried.retain(|id| !ids.contains(id));
        self.before.retain(|id, _| !ids.contains(id));
        self.parts.iter_mut().for_each(|part| part.retain(|id| !ids.contains(id)));
        let mut parts = Vec::new();
        for failed in &mut self.failed {
            failed.retain(|id| !ids.contains(&id));
            if !failed.open() {
                failed.last.clone_from(&failed.all);
                parts.push(failed.last.clone());
            }
        }
        for part in parts {
            self.carried.retain(|id| !part.contains(id));
            self.by_itself(part);
        }
        self.tidy();
    }

    /// The batch of `ids` passed, but not on main as it is now: the run landed something else meanwhile.
    /// They need no more than the short checks to land on that. Not those who were the last of a batch
    /// that failed to pass: they stay a part.
    pub(super) fn lost_main(&mut self, ids: &[i64]) {
        self.passed(ids);
        let last = |id: &i64| self.failed.iter().any(|failed| failed.last.contains(id));
        let carried: HashSet<i64> = ids.iter().copied().filter(|id| !last(id)).collect();
        self.out_of_parts(&carried);
        self.carried.retain(|id| !ids.contains(id));
        self.before.retain(|id, _| !ids.contains(id));
        self.carried.extend(carried);
        self.tidy();
    }

    /// Takes `ids` from under suspicion.
    fn passed(&mut self, ids: &[i64]) {
        let mut parts = Vec::new();
        for failed in self.failed.iter_mut().filter(|failed| !failed.left.is_empty()) {
            failed.left.retain(|id| !ids.contains(id));
            if failed.left.is_empty() {
                failed.last = failed.all.iter().copied().filter(|id| ids.contains(id)).collect();
                parts.push(failed.last.clone());
            }
        }
        parts.into_iter().for_each(|part| self.by_itself(part));
    }

    /// `ids` are checked in full from here on. Where all others of a batch that failed are on main, that
    /// answers what they do together.
    pub(super) fn checked_in_full(&mut self, ids: &[i64]) {
        for failed in &mut self.failed {
            if failed.all.iter().all(|id| ids.contains(id) || failed.last.contains(id)) {
                failed.left.clear();
                failed.last.retain(|id| !ids.contains(id));
            }
        }
        self.tidy();
    }

    /// `ids` are a part that is checked in full: what they do together with the others is the question.
    fn by_itself(&mut self, ids: HashSet<i64>) {
        self.before.retain(|id, _| !ids.contains(id));
        self.out_of_parts(&ids);
        self.parts.push(ids.into_iter().collect());
    }

    fn out_of_parts(&mut self, ids: &HashSet<i64>) {
        self.parts.iter_mut().for_each(|part| part.retain(|id| !ids.contains(id)));
    }

    pub(super) fn carries_any(&self) -> bool {
        !self.carried.is_empty()
    }

    pub(super) fn carries(&self, id: i64) -> bool {
        self.carried.contains(&id)
    }

    /// What `ids` passed of the long checks together already.
    pub(super) fn before(&self, ids: &[i64]) -> Before {
        if ids.iter().all(|id| self.carries(*id)) {
            return Before::All;
        }
        let mut each = ids.iter().map(|id| self.before.get(id));
        let first = each.next().flatten();
        first.filter(|first| each.all(|of| of == Some(*first))).cloned().unwrap_or_default()
    }

    /// Whether anybody lands without all of the long checks, and whether `id` does.
    pub(super) fn trusts_any(&self) -> bool {
        self.carries_any() || !self.before.is_empty()
    }

    pub(super) fn trusts(&self, id: i64) -> bool {
        self.carries(id) || self.before.contains_key(&id)
    }

    /// Whether `id` belongs to a part, which is checked by itself.
    pub(super) fn is_part(&self, id: i64) -> bool {
        self.parts.iter().any(|part| part.contains(&id))
    }

    /// Whether `a` and `b` are in the same part, or both in none.
    pub(super) fn together(&self, a: i64, b: i64) -> bool {
        self.parts.iter().all(|part| part.contains(&a) == part.contains(&b))
    }

    /// Whether `id` waits until others are on main, to be checked there with them.
    pub(super) fn waits(&self, id: i64) -> bool {
        self.failed.iter().any(|failed| failed.last.contains(&id) && failed.last.len() < failed.all.len())
    }

    /// Those of `ready` that go before what is new: all that is carried, or else the first part. Nobody when
    /// all of it is new.
    pub(super) fn next(&self, ready: &[i64]) -> Vec<i64> {
        let carried: Vec<i64> = ready.iter().copied().filter(|id| self.carries(*id)).collect();
        let parts = self.parts.iter().map(|part| ready.iter().copied().filter(|id| part.contains(id)).collect());
        std::iter::once(carried).chain(parts).find(|ids| !ids.is_empty()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::parts::Rest;
    use super::*;

    fn next(p: &Parting, ready: &[i64]) -> Vec<i64> {
        let ready: Vec<i64> = ready.iter().copied().filter(|id| !p.waits(*id)).collect();
        p.next(&ready)
    }

    #[test]
    fn parts_go_first_and_what_passed_before_them() {
        let mut p = Parting::default();
        assert_eq!(p.next(&[1, 2]), Vec::<i64>::new(), "all of it is new");
        p.part([vec![1, 2], vec![3]], &Before::Nothing);
        assert_eq!((p.next(&[1, 2, 3, 4]), p.next(&[3, 4])), (vec![1, 2], vec![3]));
        p.lost_main(&[4, 5]);
        assert_eq!(p.next(&[1, 2, 3, 4, 5]), [4, 5], "all that is carried goes together");
        p.clashed(4);
        assert_eq!(p.next(&[1, 2, 3, 4, 5]), [5]);
        p.keep(|id| id == 2);
        assert_eq!((p.next(&[2]), p.carries_any(), p.failed.len()), (vec![2], false, 1));
        p.keep(|_| false);
        assert!(p.parts.is_empty() && p.failed.is_empty());
    }

    #[test]
    fn the_one_at_fault_explains_every_batch_it_was_in() {
        let mut p = Parting::default();
        p.part([vec![1, 2], vec![3, 4]], &Before::Nothing);
        p.lost_main(&[1, 2]);
        p.part([vec![3], vec![4]], &Before::Nothing);
        p.lost_main(&[3]);
        assert_eq!(p.next(&[1, 2, 3, 4]), [1, 2, 3], "neither is the last");
        p.at_fault(4);
        assert!(p.failed.is_empty() && p.parts.is_empty());
        assert!([1, 2, 3].iter().all(|id| p.carries(*id)));
    }

    /// 1 and 2 fail together and pass alone, and something else lands under both. The first is carried,
    /// and the second is checked in full once that is on main.
    #[test]
    fn the_last_part_waits_for_the_others_and_is_checked_in_full() {
        let mut p = Parting::default();
        p.part([vec![1], vec![2]], &Before::Nothing);
        p.lost_main(&[1]);
        p.lost_main(&[2]);
        assert!(p.carries(1) && !p.carries(2) && p.waits(2) && !p.waits(1));
        // The first may lose main again, and stays carried.
        p.lost_main(&[1]);
        assert!(p.carries(1) && p.waits(2));
        p.landed(&[1]);
        assert_eq!((next(&p, &[2, 3]), p.carries_any()), (vec![2], false));
        p.checked_in_full(&[2]);
        p.lost_main(&[2]);
        assert!(p.carries(2), "it was checked with the first one");
    }

    /// The last part was checked before the other one landed: that does not say how they fit.
    #[test]
    fn a_check_without_the_others_is_not_enough() {
        let mut p = Parting::default();
        p.part([vec![1], vec![2]], &Before::Nothing);
        p.checked_in_full(&[1]);
        p.checked_in_full(&[2]);
        p.lost_main(&[1]);
        p.landed(&[1]);
        p.lost_main(&[2]);
        assert!(!p.carries(2) && !p.waits(2));
        assert_eq!(p.next(&[2]), [2]);
    }

    /// The last part lands while the others are carried, alone or with somebody else: they are not
    /// carried any more, whether their batch runs already or not.
    #[test]
    fn those_that_are_carried_are_checked_in_full_if_the_last_part_lands_first() {
        let mut p = Parting::default();
        p.part([vec![1, 2], vec![3]], &Before::Nothing);
        p.lost_main(&[1, 2]);
        p.lost_main(&[5]);
        p.landed(&[3]);
        assert_eq!((p.carries(5), p.next(&[1, 2])), (true, vec![1, 2]));
        assert!(!p.carries(1) && !p.waits(1), "nobody else is missing");
        // The batch that carried them ends: it lost main to the third one.
        p.lost_main(&[1, 2, 5]);
        assert!(!p.carries(1) && !p.carries(2) && p.carries(5));
        p.checked_in_full(&[1, 2]);
        assert!(p.failed.is_empty());
    }

    #[test]
    fn a_last_part_that_clashes_in_itself_is_checked_one_after_the_other() {
        let mut p = Parting::default();
        p.part([vec![1], vec![2, 3]], &Before::Nothing);
        p.lost_main(&[1]);
        p.lost_main(&[2, 3]);
        p.landed(&[1]);
        p.checked_in_full(&[2]);
        p.lost_main(&[2]);
        assert!(p.carries(2) && p.waits(3), "3 is checked with it");
        p.landed(&[2]);
        assert_eq!(next(&p, &[3]), [3]);
    }

    /// 1 and 2 are a part of a group whose failures are known, and 3 is at fault. What they passed with it counts
    /// until they land, or until it turns out that it is what they do together.
    #[test]
    fn a_part_passed_with_its_group_all_but_what_failed() {
        let rest = Before::But(Rest { check: "ci".into(), files: vec!["a_test.py".into()] });
        let mut p = Parting::default();
        p.part([vec![1, 2], vec![3]], &rest);
        assert!(p.trusts_any() && p.trusts(3) && !p.trusts(4) && !p.carries_any());
        assert_eq!(
            (p.before(&[1, 2]), p.before(&[1, 4]), p.before(&[4])),
            (rest.clone(), Before::Nothing, Before::Nothing)
        );
        p.at_fault(3);
        assert_eq!((p.before(&[3]), p.before(&[2])), (Before::Nothing, rest.clone()));
        p.lost_main(&[1, 2]);
        assert_eq!(p.before(&[1, 2]), Before::All);
        p.trust_nobody();
        assert_eq!((p.before(&[1, 2]), p.trusts_any()), (Before::Nothing, false));

        // Both parts pass: the last one is checked in full, with the other one on main.
        let mut p = Parting::default();
        p.part([vec![1], vec![2]], &rest);
        p.landed(&[1]);
        assert_eq!(p.before(&[2]), rest, "who is at fault is not known yet");
        p.lost_main(&[2]);
        assert_eq!((p.before(&[2]), p.next(&[2])), (Before::Nothing, vec![2]));

        // A part that fails in something else says no more of what it passed with the group.
        let mut p = Parting::default();
        p.part([vec![1, 2], vec![3]], &rest);
        p.part([vec![1], vec![2]], &Before::Nothing);
        assert_eq!((p.before(&[1]), p.before(&[3])), (Before::Nothing, rest));
    }
}
