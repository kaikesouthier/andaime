//! Room for the trials of all projects: how many go on at once, and whose turn it is.

use super::Progress;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

/// So many trials run at once, over all projects: each builds and starts a whole product.
pub(super) const AT_ONCE: usize = 8;
/// So many of them on one worker.
const ON_ONE: usize = 2;
/// And so many short ones of what is carried, beside those, each on another worker.
pub(super) const SHORT_AT_ONCE: usize = 6;
/// So many places on other workers help those that take long, each on another one.
const BESIDE_AT_ONCE: usize = 6;
/// So many places are there beside the exams of new tests, each on another worker.
const EXAMS_AT_ONCE: usize = 6;

/// What somebody wants room for. Each sort has room of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::run::prove) enum Sort {
    /// The trial of a batch.
    Batch,
    /// The short trial of what is carried.
    Carried,
    /// A place that helps with the trial of a batch.
    Beside,
    /// A place beside an exam.
    Exam,
}

impl Sort {
    /// How many go on at once, over all projects, and how many of them on one worker.
    fn most(self) -> (usize, usize) {
        match self {
            Self::Batch => (AT_ONCE, ON_ONE),
            Self::Carried => (SHORT_AT_ONCE, 1),
            Self::Beside => (BESIDE_AT_ONCE, 1),
            Self::Exam => (EXAMS_AT_ONCE, 1),
        }
    }
}

/// Where a trial goes on.
pub(super) struct Seat {
    pub(super) id: u64,
    pub(super) run: i64,
    pub(super) worker: String,
    sort: Sort,
}

/// A trial that waits for room.
pub(super) struct Waiter {
    pub(super) id: u64,
    pub(super) run: i64,
    sort: Sort,
    /// Whether there is a worker it would take.
    could: bool,
    pub(super) progress: Arc<Progress>,
}

/// The trials of all projects: those that go on, and those that wait for it.
pub(super) struct Places {
    seats: Vec<Seat>,
    pub(super) line: Vec<Waiter>,
    next: u64,
}

static PLACES: std::sync::Mutex<Places> =
    std::sync::Mutex::new(Places { seats: Vec::new(), line: Vec::new(), next: 0 });

pub(super) fn places() -> std::sync::MutexGuard<'static, Places> {
    PLACES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a trial that begins now would find room.
pub(in crate::run) fn has_room() -> bool {
    places().count(|seat| seat.sort == Sort::Batch) < AT_ONCE
}

impl Places {
    pub(super) fn count(&self, of: impl Fn(&Seat) -> bool) -> usize {
        self.seats.iter().filter(|seat| of(seat)).count()
    }

    fn on(&self, worker: &str, sort: Sort) -> usize {
        self.count(|seat| seat.sort == sort && seat.worker == worker)
    }

    fn id(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    fn sit(&mut self, run: i64, worker: &str, sort: Sort) -> Option<Room> {
        let (most, on_one) = sort.most();
        if self.on(worker, sort) >= on_one || self.count(|seat| seat.sort == sort) >= most {
            return None;
        }
        let id = self.id();
        self.seats.push(Seat { id, run, worker: worker.to_owned(), sort });
        Some(Room(id))
    }

    /// Whose turn it is among those that could go on: whose checks are over, then who has the fewest trials, then
    /// who waits longest.
    fn turn(&self, sort: Sort) -> Option<u64> {
        let waits = self.line.iter().filter(|w| w.sort == sort && w.could);
        let has = |run: i64| self.count(|seat| seat.sort == sort && seat.run == run);
        waits.min_by_key(|w| (!w.progress.awaited.load(Ordering::Relaxed), has(w.run), w.id)).map(|w| w.id)
    }
}

/// Room for one trial on a worker, until this is dropped.
pub(in crate::run::prove) struct Room(u64);

impl Room {
    pub(in crate::run::prove) fn on(run: i64, worker: &str, sort: Sort) -> Option<Self> {
        places().sit(run, worker, sort)
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        places().seats.retain(|seat| seat.id != self.0);
    }
}

/// A place in the line of those that wait for room, until this is dropped.
pub(super) struct InLine(pub(super) u64);

impl InLine {
    pub(super) fn new(run: i64, sort: Sort, progress: &Arc<Progress>) -> Self {
        let mut places = places();
        let id = places.id();
        places.line.push(Waiter { id, run, sort, could: false, progress: Arc::clone(progress) });
        Self(id)
    }

    /// Room on one of `workers`, the least liked of which are marked, if it is this one's turn: where the fewest
    /// trials are, and else on the first.
    pub(super) fn take(&self, workers: Vec<(bool, String)>) -> Option<(String, Room)> {
        let mut places = places();
        let me = places.line.iter_mut().find(|w| w.id == self.0)?;
        me.could = !workers.is_empty();
        let (run, sort) = (me.run, me.sort);
        if places.turn(sort) != Some(self.0) {
            return None;
        }
        let (_, worker) = workers.into_iter().min_by_key(|(last, w)| (*last, places.on(w, sort)))?;
        let room = places.sit(run, &worker, sort)?;
        Some((worker, room))
    }
}

impl Drop for InLine {
    fn drop(&mut self) {
        places().line.retain(|w| w.id != self.0);
    }
}
