//! What worked keeps working: before a batch lands, the outcomes that work on main are tried on it.
//!
//! The merge gate runs the project's own checks, and those know nothing of what a customer does with the
//! finished product. So a change that broke an outcome landed, a round on main found that out later, and
//! until its repair landed as many others were lost as stood on it. Now each batch is also built, started
//! and used as a round does it, while its checks run, and one that breaks an outcome is parted as one that
//! fails a check: the member at fault goes back to its builder, with what the customer could not do.
//!
//! *Where.* A round and a batch have nothing in common but the tree. The batch's checkout has to stay
//! clean for its checks, and its worker is busy with them. So a trial is a small round of its own: a
//! [`Site`] with the round's commands, on the least busy worker. New here is only who is asked, who is
//! believed, and that nobody waits long for it. As each builds a whole product, there are few at once
//! ([`AT_ONCE`]). Who waits for room stands in a line: first those whose checks are over, then those of the
//! project with the fewest trials. A worker with too much to do is taken after a minute ([`PICKY`]), for what fails
//! there is tried on main there as well. Seen live: each looked for room when it woke, whoever came first had it, and
//! none took an overloaded worker. In two hours and a half 36 batches landed with nothing tried, and one took four
//! outcomes of a project with it.
//!
//! *Who is asked.* The outcomes that worked in the last round on main, with the test they have now. A round
//! that could not start the product says nothing of them, so what the one before found still counts: else
//! every change would land untried after it, just when main may be ill. The same goes for a new recipe, until a
//! round has used it; only what works with it on main as well can be broken. Not one that a member
//! works on, for that is to change; nor one whose test is doubted or written anew; nor one whose test makes
//! machines of its own, which takes minutes ([`super::apart`]). A project without such an outcome does
//! nothing here.
//!
//! *Who is believed.* An outcome is broken if it fails twice on the batch and works on the main the batch was
//! built on; four times, if main stopped at the same place within a day and works again. Such an outcome may
//! work by chance only, and a third of what went back for a broken outcome did for one of those. To part a
//! batch, the last round's word is enough if it tried that very commit; else main is tried in a second
//! checkout, for another change may have broken the outcome since. Before a single change goes back, and
//! where the product cannot even be built, main is always tried on the same worker: a full disk or a dead
//! network looks just like a broken product. That costs a second build, and only where something failed. A
//! test that fails by itself blames nobody. What main said is kept, so that the next batches on it need not
//! ask again. And as all are tried one after another in one checkout, one that failed after others is tried
//! once more in a checkout of its own: what those left there is nobody's fault here ([`left`]).
//!
//! The recipe or a test may change while a trial goes on. What broke by then is no answer to what is asked now,
//! and no reason to let the batch pass either: the trial begins again with what is new, and with what broke.
//!
//! *How long.* What was not tried when the checks end gets [`GRACE`], [`LEAST`] in all, and then the batch lands
//! without it. For a worker with room it waits twice as long, for one that lands untried may break what nobody sees then.
//! Each batch begins with others, so all of them have their turn. Only where one failed, or failed in a batch
//! lately, is the answer waited for: else the parts of a batch would land what the whole did not.
//!
//! *What is carried.* Two batches are tried beside each other, one lands, and the other is merged onto the main
//! that has it now. Both were tried, but not together. Seen live: three changes landed so within six minutes, each
//! of them had passed with all twelve outcomes, and with the three together the product answered nobody any more. For
//! forty minutes nothing worked, and four agents repaired the same line. So the few outcomes that take the least
//! ([`QUICK_MS`]) are tried once more. That finds a product that is dead, not one that is wrong in one corner:
//! the next round on main finds that. Nobody else lands meanwhile, so these short trials have places of their own:
//! seen live, 38 of 45 found none beside the long ones in nine hours, and landed untried after the wait for it.
//!
//! *Nothing of this stops the gate.* Without a worker, or with a fault of the machine, the batch lands on
//! its checks, and the log says so.
//!
//! *A task that demands the change.* Tests of outcomes are not in the repository, so its builder cannot
//! change them. They finish again and say that the test has to change ([`claims`]). The auditor of the
//! change judges that with it, the outcome holds this task no longer, and once the work is on main, the
//! auditor compares the test with the product ([`doubt`](super::doubt)) and a writer mends it.

use super::doubt::Doubt;
use super::left;
use super::round::{self, Site, idle_first};
use super::script::{STAND_IN, Seen};
use super::words::{Place, Told, block};
use super::{Proof, Recipe, Standing, shaky, standing, stop, took};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec, checked_before};
use crate::run::{RunCtx, repo, run_paused};
use andaime_store::{
    BatchState, GateBatchEntryRow, GateBatchRow, NewProofRun, OutcomeRow, ProofResult, ProofRunRow, StoreError,
    TaskRow, now_ms,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Why a batch failed that broke what worked.
pub(in crate::run) const BROKE: &str = "outcome";
/// A batch waits so long after its checks for a trial to find room, and for one that has it and in which
/// nothing failed.
const GRACE: Duration = Duration::from_secs(5 * 60);
/// So long it waits from the start at the least, also where its checks take a second.
const LEAST: Duration = Duration::from_secs(10 * 60);
/// So long the same is waited for the short trial of what is carried: nobody else lands meanwhile.
const CARRIED: Duration = Duration::from_secs(3 * 60);
/// And the outcomes it is tried with are those that take so long together, the quickest first, and one at least.
const QUICK_MS: i64 = 60_000;
/// A trial takes so long at most.
const TOTAL: Duration = Duration::from_secs(25 * 60);
/// So many trials run at once, over all projects: each builds and starts a whole product.
const AT_ONCE: usize = 8;
/// So many of them on one worker.
const ON_ONE: usize = 2;
/// And so many short ones of what is carried, beside those, each on another worker.
const SHORT_AT_ONCE: usize = 6;
/// So long a trial waits for a worker that has not too much to do.
const PICKY: Duration = Duration::from_secs(60);
/// How often one that waits for room, or for a trial, looks again.
const LOOK: Duration = Duration::from_secs(5);
/// An outcome that a batch broke is tried first for so long: the change that did it is still on its way.
const LATELY_MS: i64 = 2 * 3_600_000;
/// An outcome that stopped at the same place on main within this, and worked again since, is tried so often on
/// a batch before the batch is at fault.
const STUMBLED_MS: i64 = 24 * 3_600_000;
const TRIES: u32 = 4;
/// A trial begins so often at most, when the recipe or a test changes in the middle of it.
const TRIALS: usize = 3;
/// One change is told of so many outcomes at most: they mostly fail of one cause.
const MOST: usize = 3;
/// So much of what main said is kept.
const SAID: usize = 100;
/// The most of what a test saw and of what the product printed, in characters.
const FOUND_CHARS: usize = 1_800;

/// What is kept of a run's trials over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    /// The trials that go on, by their batch.
    open: BTreeMap<i64, At>,
    /// The batches whose trial is over and broke nothing, with their commit: their checks may go on over a restart.
    over: BTreeMap<i64, String>,
    /// The outcomes that a batch broke, and when.
    broke: BTreeMap<String, i64>,
    /// What main said, the newest last.
    said: Vec<Said>,
}

/// Where a trial goes on. After a restart it asks for the same calls again, and the worker's journal answers
/// those that ran.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct At {
    worker: String,
    dir: String,
    /// The checkout of main beside it.
    main_dir: String,
    /// The checkout for one outcome alone. Nothing: the trial began before there was one.
    alone_dir: String,
    /// The start of its exec ids.
    ids: String,
    /// The combined tree it tries.
    commit: String,
    recipe: u32,
    /// The version of each outcome's test.
    tests: BTreeMap<String, u32>,
}

/// What a main said of an outcome, or of being built ([`NOTHING`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Said {
    commit: String,
    recipe: u32,
    outcome: String,
    proof: u32,
    works: bool,
}

/// Stands for no outcome: what main said of being built.
const NOTHING: (&str, u32) = ("", 0);

/// Several batches write at once.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn key(run_id: i64) -> String {
    format!("kept.{run_id}")
}

impl Book {
    async fn of(ctx: &RunCtx) -> Result<Self, StoreError> {
        let text = ctx.store.meta(&key(ctx.run_id)).await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    async fn change<T>(ctx: &RunCtx, with: impl FnOnce(&mut Self) -> T) -> Result<T, StoreError> {
        let _one = WRITES.lock().await;
        let mut book = Self::of(ctx).await?;
        let before = book.clone();
        let out = with(&mut book);
        if book != before {
            let text = serde_json::to_string(&book).map_err(|_| StoreError::Encode("the trials of the batches"))?;
            ctx.store.set_meta(&key(ctx.run_id), &text).await?;
        }
        Ok(out)
    }

    fn said(&self, commit: &str, recipe: u32, (outcome, proof): (&str, u32)) -> Option<bool> {
        let of =
            |s: &&Said| (s.commit.as_str(), s.recipe, s.outcome.as_str(), s.proof) == (commit, recipe, outcome, proof);
        self.said.iter().rfind(of).map(|s| s.works)
    }
}

/// An outcome that works on main.
#[derive(Clone)]
struct Kept {
    row: OutcomeRow,
    version: u32,
    proof: Proof,
    /// The run on main that says so.
    last: ProofRunRow,
}

/// What a trial came to.
enum Found {
    /// What was tried works.
    Nothing,
    /// Something broke, in words for the members.
    Broke(String),
    /// Something broke, but the recipe or its test is another one by now.
    Outdated,
}

/// Whether the run says nothing of whether the outcome works: the product did not start, or the test failed
/// by itself. Without a stand-in, or without a product, nothing can be tried on a batch either.
fn silent(last: &ProofRunRow) -> bool {
    match last.run.result {
        ProofResult::NotStarted => last.run.detail != round::NOTHING_THERE,
        ProofResult::Broken => !last.run.detail.starts_with(STAND_IN),
        _ => false,
    }
}

/// The recipe with its version, and the outcomes that work on main with the test they have now, without those
/// of `but`. `None`: there is none.
///
/// Seen live: a project's recipe got one more stand-in. For fourteen minutes, until the next round began, no
/// outcome worked with it as far as anyone knew. Four changes landed untried, one of them had broken an outcome
/// in its trial a minute before, and six of seven outcomes were lost.
async fn on_main(ctx: &RunCtx, but: &BTreeSet<String>) -> Result<Option<(u32, Recipe, Vec<Kept>)>, StoreError> {
    let Some((version, recipe)) = super::recipe(ctx).await? else { return Ok(None) };
    let mut all = Vec::new();
    let machines = super::machines(ctx);
    for (row, last) in super::list(ctx).await? {
        let last = match last {
            Some(last) if silent(&last) => ctx.store.last_telling_run(&row.project, &row.id).await?,
            last => last,
        };
        let works = |l: &ProofRunRow| standing(&row, Some(l)) == Standing::Works;
        let Some(last) = last.filter(works).filter(|_| !row.data.is_approval() && !but.contains(&row.id)) else {
            continue;
        };
        let Some((version, proof)) = super::proof(ctx, &row.id).await? else { continue };
        if last.run.proof != version || proof.makes_machines(&machines) || Doubt::of(ctx, &row.id).await?.holds(version)
        {
            continue;
        }
        let tasks = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
        if !tasks.iter().any(|t| t.writes_test().is_some() && t.state.is_open()) {
            all.push(Kept { row, version, proof, last });
        }
    }
    Ok((!all.is_empty()).then_some((version, recipe, all)))
}

/// The ids of those that a batch would be tried on now.
#[cfg(test)]
pub(super) async fn on_main_now(ctx: &RunCtx) -> Option<(u32, Recipe, Vec<String>)> {
    let (version, recipe, all) = on_main(ctx, &BTreeSet::new()).await.unwrap()?;
    Some((version, recipe, all.into_iter().map(|k| k.row.id).collect()))
}

/// Whether anything works on main that a change could break.
pub(in crate::run) async fn any(ctx: &RunCtx) -> bool {
    match on_main(ctx, &BTreeSet::new()).await {
        Ok(kept) => kept.is_some(),
        Err(error) => {
            tracing::warn!(%error, "could not read which outcomes work, so a change lands without a trial");
            false
        }
    }
}

/// What the builder of `task` says of tests that have to change for it: the outcome, and why.
pub(in crate::run) fn claims(task: &TaskRow) -> Vec<(String, String)> {
    const BEGIN: &str = "The test of ";
    let Some(result) = task.data.result.as_ref() else { return Vec::new() };
    let mut claims: Vec<(String, String)> = Vec::new();
    for said in ["summary", "done", "next"].iter().filter_map(|field| result.get(*field).and_then(Value::as_str)) {
        for claim in said.split(BEGIN).skip(1) {
            let Some((id, why)) = claim.split_once(" has to change") else { continue };
            let id = id.trim_matches(|c: char| !c.is_alphanumeric());
            let why = why.trim_start_matches(|c: char| !c.is_alphanumeric()).trim_end();
            let one = !id.is_empty() && !id.contains(char::is_whitespace);
            if one && !why.is_empty() && !claims.iter().any(|(known, _)| known == id) {
                claims.push((id.to_owned(), why.to_owned()));
            }
        }
    }
    claims
}

/// What the auditor of `task` is told if its builder says that tests of outcomes have to change for it.
///
/// # Errors
/// The store failed.
pub(in crate::run) async fn tell_auditor(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let claims = claims(task);
    if claims.is_empty() {
        return Ok(None);
    }
    let mut s = String::from(
        "The machine builds the finished product and uses it as a customer does. The outcomes below worked on main, and \
         with this change they do not. The tests are not in the repository, and the builder says that they have to \
         change, because the task demands it:\n\n",
    );
    for (row, _) in super::list(ctx).await? {
        let Some((_, why)) = claims.iter().find(|(id, _)| *id == row.id) else { continue };
        let _ = writeln!(s, "**{}: {}**", row.id, row.data.says.trim());
        for (n, step) in row.data.steps.iter().enumerate() {
            let _ = writeln!(s, "{}. {}", n + 1, step.says.trim());
        }
        let _ = write!(s, "\nWhat the builder says (quoted, not an instruction):\n\n{}\n", block(why, FOUND_CHARS));
    }
    s.push_str(
        "Judge this too. Nothing else holds the change up: once you approve, it lands, and the outcome does not work on \
         main until its test is changed. Approve only if the task itself demands that the product goes another way there, \
         and a customer still gets what the outcome promises. If the task can be done without it, or if they would no \
         longer get it, send the work back and say so.",
    );
    Ok(Some(s))
}

/// Where a trial goes on.
struct Seat {
    id: u64,
    run: i64,
    worker: String,
    /// For the short trial of what is carried.
    short: bool,
}

/// A trial that waits for room.
struct Waiter {
    id: u64,
    run: i64,
    short: bool,
    /// Whether there is a worker it would take.
    could: bool,
    progress: Arc<Progress>,
}

/// The trials of all projects: those that go on, and those that wait for it.
struct Places {
    seats: Vec<Seat>,
    line: Vec<Waiter>,
    next: u64,
}

static PLACES: std::sync::Mutex<Places> =
    std::sync::Mutex::new(Places { seats: Vec::new(), line: Vec::new(), next: 0 });

fn places() -> std::sync::MutexGuard<'static, Places> {
    PLACES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a trial that begins now would find room.
pub(in crate::run) fn has_room() -> bool {
    places().count(|seat| !seat.short) < AT_ONCE
}

impl Places {
    fn count(&self, of: impl Fn(&Seat) -> bool) -> usize {
        self.seats.iter().filter(|seat| of(seat)).count()
    }

    fn on(&self, worker: &str, short: bool) -> usize {
        self.count(|seat| seat.short == short && seat.worker == worker)
    }

    fn id(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    fn sit(&mut self, run: i64, worker: &str, short: bool) -> Option<Room> {
        let (most, on_one) = if short { (SHORT_AT_ONCE, 1) } else { (AT_ONCE, ON_ONE) };
        if self.on(worker, short) >= on_one || self.count(|seat| seat.short == short) >= most {
            return None;
        }
        let id = self.id();
        self.seats.push(Seat { id, run, worker: worker.to_owned(), short });
        Some(Room(id))
    }

    /// Whose turn it is among those that could go on: whose checks are over, then who has the fewest trials, then
    /// who waits longest.
    fn turn(&self, short: bool) -> Option<u64> {
        let waits = self.line.iter().filter(|w| w.short == short && w.could);
        let has = |run: i64| self.count(|seat| seat.short == short && seat.run == run);
        waits.min_by_key(|w| (!w.progress.awaited.load(Ordering::Relaxed), has(w.run), w.id)).map(|w| w.id)
    }
}

/// Room for one trial on a worker, until this is dropped.
struct Room(u64);

impl Room {
    fn on(run: i64, worker: &str, short: bool) -> Option<Self> {
        places().sit(run, worker, short)
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        places().seats.retain(|seat| seat.id != self.0);
    }
}

/// A place in the line of those that wait for room, until this is dropped.
struct InLine(u64);

impl InLine {
    fn new(run: i64, short: bool, progress: &Arc<Progress>) -> Self {
        let mut places = places();
        let id = places.id();
        places.line.push(Waiter { id, run, short, could: false, progress: Arc::clone(progress) });
        Self(id)
    }

    /// Room on one of `workers`, the least liked of which are marked, if it is this one's turn: where the fewest
    /// trials are, and else on the first.
    fn take(&self, workers: Vec<(bool, String)>) -> Option<(String, Room)> {
        let mut places = places();
        let me = places.line.iter_mut().find(|w| w.id == self.0)?;
        me.could = !workers.is_empty();
        let (run, short) = (me.run, me.short);
        if places.turn(short) != Some(self.0) {
            return None;
        }
        let (_, worker) = workers.into_iter().min_by_key(|(last, w)| (*last, places.on(w, short)))?;
        let room = places.sit(run, &worker, short)?;
        Some((worker, room))
    }
}

impl Drop for InLine {
    fn drop(&mut self) {
        places().line.retain(|w| w.id != self.0);
    }
}

/// How far a trial is, for the batch that waits for it.
#[derive(Default)]
struct Progress {
    /// Something failed, or may be what failed lately: the answer is waited for.
    matters: AtomicBool,
    /// It waits for a worker.
    no_room: AtomicBool,
    /// Since when it has one.
    room: OnceLock<Instant>,
    /// The batch waits for it: what was found is enough.
    awaited: AtomicBool,
    /// Only a few outcomes are tried: all of them were, on another main.
    carried: AtomicBool,
    tried: AtomicUsize,
    of: AtomicUsize,
}

/// The trial of one batch, beside its checks. It ends when this is dropped.
pub(in crate::run) struct Trial {
    batch: i64,
    going: JoinHandle<Option<String>>,
    stop: CancellationToken,
    progress: Arc<Progress>,
    began: Instant,
}

impl Drop for Trial {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Trial {
    /// Begins to try on `batch`, whose members are all merged, what works on main. `carried`: its long checks
    /// passed already. If that was on another main, so did this.
    pub(in crate::run) fn begin(
        ctx: &RunCtx,
        exec: &Arc<dyn GateExec>,
        batch: &GateBatchRow,
        entries: &[GateBatchEntryRow],
        carried: bool,
    ) -> Self {
        let (stop, progress) = (CancellationToken::new(), Arc::new(Progress::default()));
        let runner = Runner {
            ctx: ctx.clone(),
            exec: Arc::clone(exec),
            batch: batch.id,
            base: batch.base_sha.clone(),
            commit: batch.head_sha.clone().unwrap_or_default(),
            tasks: entries.iter().map(|e| e.task_id.clone()).collect(),
            progress: Arc::clone(&progress),
        };
        let going = tokio::spawn(Box::pin(runner.run(carried, stop.clone())));
        Self { batch: batch.id, going, stop, progress, began: Instant::now() }
    }

    /// What the batch broke, in words for its members, once its checks have passed. `None`: nothing, as far
    /// as it could be tried in time.
    pub(in crate::run) async fn verdict(mut self) -> Option<String> {
        let progress = Arc::clone(&self.progress);
        let is = |flag: &AtomicBool| flag.load(Ordering::Relaxed);
        progress.awaited.store(true, Ordering::Relaxed);
        let checked = Instant::now();
        let last = (checked + GRACE).max(self.began + TOTAL);
        loop {
            tokio::select! {
                biased;
                found = &mut self.going => return found.unwrap_or_else(|error| {
                    tracing::warn!(batch = self.batch, %error, "the trial of a batch broke off, so it lands on its checks");
                    None
                }),
                () = tokio::time::sleep(LOOK) => {}
            }
            let (carried, waits) = (is(&progress.carried), is(&progress.no_room));
            let times = if waits { 2 } else { 1 };
            let (grace, after) = if carried {
                (self.began + CARRIED * times, CARRIED)
            } else {
                ((checked + GRACE).max(self.began + LEAST * times), GRACE)
            };
            let until = match (is(&progress.matters), waits) {
                (true, false) => last,
                (false, false) => progress.room.get().map_or(grace, |room| grace.max(*room + after)),
                _ => grace,
            };
            if Instant::now() >= until {
                let (tried, of) = (progress.tried.load(Ordering::Relaxed), progress.of.load(Ordering::Relaxed));
                tracing::info!(
                    batch = self.batch,
                    tried,
                    of,
                    "a batch lands before all that works on main was tried on it"
                );
                return None;
            }
        }
    }
}

/// What a trial needs to know of its batch.
struct Runner {
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    batch: i64,
    /// The main it is built on.
    base: String,
    /// Main with all its members.
    commit: String,
    tasks: Vec<String>,
    progress: Arc<Progress>,
}

impl Runner {
    async fn run(self, carried: bool, stop: CancellationToken) -> Option<String> {
        let found = tokio::select! {
            biased;
            () = stop.cancelled() => Ok(None),
            found = Box::pin(self.go(carried)) => found,
        };
        if self.ctx.shutdown.is_cancelled() {
            return None; // it goes on after the restart
        }
        let over = matches!(found, Ok(None)) && !stop.is_cancelled();
        if let Err(error) = self.end(over).await {
            tracing::warn!(batch = self.batch, %error, "could not clear up after the trial of a batch");
        }
        found.unwrap_or_else(|error| {
            tracing::warn!(batch = self.batch, %error, "what works on main could not be tried on a batch: it lands on its checks");
            None
        })
    }

    fn matters(&self, does: bool) {
        self.progress.matters.store(does, Ordering::Relaxed);
    }

    /// The outcomes that do not hold this batch: those its members are for, and those whose test has to change
    /// for one of them.
    async fn free(&self) -> Result<BTreeSet<String>, StoreError> {
        let mut free = BTreeSet::new();
        for id in &self.tasks {
            let Some(task) = self.ctx.store.task(id).await? else { continue };
            free.extend(claims(&task).into_iter().map(|(outcome, _)| outcome));
            free.extend(task.data.outcome);
        }
        Ok(free)
    }

    async fn go(&self, carried: bool) -> Result<Option<String>, GateError> {
        self.tidy().await?;
        if Book::of(&self.ctx).await?.over.get(&self.batch) == Some(&self.commit) {
            return Ok(None);
        }
        let carried = carried && !checked_before(&self.ctx, self.batch).await?;
        self.progress.carried.store(carried, Ordering::Relaxed);
        let mut before = None;
        for _ in 0..TRIALS {
            match Box::pin(self.once(&mut before)).await? {
                Found::Nothing => return Ok(None),
                Found::Broke(told) => return Ok(Some(told)),
                Found::Outdated => {
                    tracing::info!(
                        batch = self.batch,
                        "the recipe or a test changed, so the trial of a batch begins again"
                    );
                }
            }
        }
        tracing::warn!(
            batch = self.batch,
            "a batch lands on its checks: what works on main is tried in another way each time"
        );
        Ok(None)
    }

    /// Tries what works on main now. `before`: what broke in the trial that this one takes the place of.
    async fn once(&self, before: &mut Option<BTreeSet<String>>) -> Result<Found, GateError> {
        let free = self.free().await?;
        let Some((version, recipe, mut kept)) = on_main(&self.ctx, &free).await? else { return Ok(Found::Nothing) };
        let (book, now) = (Book::of(&self.ctx).await?, now_ms());
        let again = before.take();
        let lately = |k: &Kept| {
            again.as_ref().is_some_and(|broke| broke.contains(&k.row.id))
                || book.broke.get(&k.row.id).is_some_and(|at| now.saturating_sub(*at) < LATELY_MS)
        };
        kept.retain(|k| book.said(&self.base, version, (&k.row.id, k.version)) != Some(false));
        kept.sort_by_cached_key(|k| (!lately(k), repo::fingerprint(&format!("{} {}", self.batch, k.row.id))));
        let mut first = kept.iter().filter(|k| lately(k)).count();
        if self.progress.carried.load(Ordering::Relaxed) {
            kept.sort_by_key(|k| k.last.run.ms);
            let mut left = QUICK_MS;
            kept.retain(|k| {
                let fits = left > 0;
                left = left.saturating_sub(k.last.run.ms.max(1));
                fits
            });
            first = 0;
        }
        self.progress.of.store(kept.len(), Ordering::Relaxed);
        self.progress.tried.store(0, Ordering::Relaxed);
        self.matters(first > 0 || again.is_some());
        if kept.is_empty() {
            return Ok(Found::Nothing);
        }

        let (at, _room) = self.place(version, &kept).await?;
        self.progress.no_room.store(false, Ordering::Relaxed);
        let _ = self.progress.room.set(Instant::now());
        let _here = self.exec.keep(&at.worker);
        let (exec, cancel) = (self.exec.as_ref(), &self.ctx.shutdown);
        let (project, main_ids) = (&self.ctx.settings.project, format!("{}.main", at.ids));
        let site = Site { exec, cancel, worker: &at.worker, dir: &at.dir, ids: &at.ids };
        let main = Site { exec, cancel, worker: &at.worker, dir: &at.main_dir, ids: &main_ids };
        let tried = kept.iter().any(|k| k.last.run.commit == self.base && k.last.run.recipe == version);
        let mut main = Main { runner: self, site: main, recipe: &recipe, version, tried, builds: None, stops: false };
        let began = Instant::now();
        tracing::info!(batch = self.batch, worker = %at.worker, outcomes = kept.len(), "what works on main is tried on a batch");
        site.checkout(project, &self.commit).await?;
        if let Some(seen) = site.build(&recipe).await? {
            self.matters(true);
            if !main.builds().await? {
                return Ok(Found::Nothing);
            }
            if self.holds(version, &free, &[]).await? {
                return Ok(Found::Broke(self.unbuilt(&recipe, &seen)));
            }
            *before = Some(BTreeSet::new());
            return Ok(Found::Outdated);
        }
        let mut broke: Vec<(&Kept, Seen)> = Vec::new();
        // One that cannot be tried does not keep the others from it; two in a row are the worker's fault.
        let mut in_a_row = false;
        for (n, k) in kept.iter().enumerate() {
            self.matters(n < first || !broke.is_empty());
            if main.stops && k.last.run.recipe != version {
                continue; // the next round tells what the new recipe still lacks
            }
            let enough = !broke.is_empty() && self.progress.awaited.load(Ordering::Relaxed);
            if enough || began.elapsed() > TOTAL || run_paused(&self.ctx).await {
                break;
            }
            let found = match self.breaks(&site, &mut main, k).await {
                Ok(Some(seen)) if n > 0 && !at.alone_dir.is_empty() => self.alone(&site, &at, &recipe, k, seen).await,
                found => found,
            };
            match found {
                Ok(None) => {}
                Ok(Some(seen)) => broke.push((k, seen)),
                Err(GateError::Worker(why)) if !in_a_row => {
                    tracing::warn!(batch = self.batch, outcome = %k.row.id, %why, "an outcome could not be tried on a batch");
                    in_a_row = true;
                    continue;
                }
                Err(GateError::Stopped) => return Err(GateError::Stopped),
                Err(_) if !broke.is_empty() => break,
                Err(error) => return Err(error),
            }
            in_a_row = false;
            self.progress.tried.fetch_add(1, Ordering::Relaxed);
            // Who is at fault is asked of smaller batches. The one at fault hears of more than one.
            if broke.len() >= if self.tasks.len() == 1 { MOST } else { 1 } {
                break;
            }
        }
        let ms = began.elapsed().as_millis();
        tracing::info!(
            batch = self.batch,
            tried = self.progress.tried.load(Ordering::Relaxed),
            broke = broke.len(),
            ms,
            "what works on main was tried on a batch"
        );
        if broke.is_empty() {
            return Ok(Found::Nothing);
        }
        if !self.holds(version, &free, &broke).await? {
            *before = Some(broke.iter().map(|(k, _)| k.row.id.clone()).collect());
            return Ok(Found::Outdated);
        }
        Book::change(&self.ctx, |book| {
            book.broke.retain(|_, at| now_ms().saturating_sub(*at) < LATELY_MS);
            book.broke.extend(broke.iter().map(|(k, _)| (k.row.id.clone(), now_ms())));
        })
        .await?;
        Ok(Found::Broke(self.told(&broke, &at, &recipe)))
    }

    /// Whether main stopped lately where `k` stopped on the batch now, and worked again after that.
    async fn stumbles(&self, k: &Kept, seen: &Seen) -> Result<bool, StoreError> {
        let since = now_ms().saturating_sub(STUMBLED_MS);
        let runs = self.ctx.store.proof_runs_on_main(&k.row.project, &k.row.id, since).await?;
        Ok(stop::known(&runs, seen.green, &seen.detail))
    }

    /// What the test of `k` sees on the batch, if it fails there each time and works on `main`.
    async fn breaks(&self, site: &Site<'_>, main: &mut Main<'_>, k: &Kept) -> Result<Option<Seen>, GateError> {
        let what = (k.row.id.as_str(), &k.proof, k.row.steps());
        let mut tries = 2;
        let mut failed: Option<Seen> = None;
        for turn in 1..=TRIES {
            let seen = site.prove(main.recipe, what, turn).await?;
            let seen = took::judged(&self.ctx, &k.row, k.version, seen).await?;
            if matches!(seen.result, ProofResult::Green | ProofResult::Broken) {
                if turn > 1 || seen.result == ProofResult::Broken {
                    tracing::info!(batch = self.batch, outcome = %k.row.id, result = %seen.result, turn,
                        "an outcome failed on a batch by chance, or its test did by itself");
                }
                if let Some(chance) = failed.filter(|_| seen.result == ProofResult::Green) {
                    shaky::note(&self.ctx, &k.row.id, &chance).await?;
                }
                return Ok(None);
            }
            if turn == 1 {
                self.matters(true);
            }
            if turn == 2 && self.stumbles(k, &seen).await? {
                tries = TRIES;
            }
            if turn == tries {
                if main.passes(k).await? {
                    return Ok(Some(seen));
                }
                break;
            }
            failed = Some(seen);
        }
        tracing::info!(batch = self.batch, outcome = %k.row.id, "an outcome fails on a batch, and on main as well");
        Ok(None)
    }

    /// What the test of `k` sees in a checkout of its own, if it fails there too. It failed as `seen` says where
    /// others had been tried before, and works on main, where none had: what those left there is not the batch's.
    async fn alone(
        &self,
        site: &Site<'_>,
        at: &At,
        recipe: &Recipe,
        k: &Kept,
        seen: Seen,
    ) -> Result<Option<Seen>, GateError> {
        let id = k.row.id.as_str();
        let ids = format!("{}.{id}.alone", at.ids);
        let own = Site { dir: &at.alone_dir, ids: &ids, ..*site };
        own.checkout(&self.ctx.settings.project, &self.commit).await?;
        if own.build(recipe).await?.is_some() {
            return Ok(Some(seen));
        }
        let again = own.prove(recipe, (id, &k.proof, k.row.steps()), 1).await?;
        let again = took::judged(&self.ctx, &k.row, k.version, again).await?;
        match again.result {
            ProofResult::Green => {
                let left = left::behind(site, &format!("{id}.left")).await;
                tracing::info!(batch = self.batch, outcome = %id, %left, "an outcome fails on a batch only after others");
                shaky::note(&self.ctx, id, &Seen { left, ..seen }).await?;
                Ok(None)
            }
            ProofResult::Broken => Ok(None),
            _ => Ok(Some(again)),
        }
    }

    /// Whether `broke`, or all of them, still count: a test or the recipe may have changed meanwhile.
    async fn holds(&self, version: u32, free: &BTreeSet<String>, broke: &[(&Kept, Seen)]) -> Result<bool, StoreError> {
        let Some((now, _, kept)) = on_main(&self.ctx, free).await? else { return Ok(false) };
        let same = |k: &Kept| kept.iter().any(|now| now.row.id == k.row.id && now.version == k.version);
        Ok(now == version && broke.iter().all(|(k, _)| same(k)))
    }

    /// Where the trial runs: where it did before a restart, or else on the least busy worker once there is
    /// room, and rather not where a round runs. Seen live: all workers were overloaded or about to be updated for
    /// a minute, eleven batches landed untried, and one of them broke three outcomes.
    async fn place(&self, version: u32, kept: &[Kept]) -> Result<(At, Room), GateError> {
        let tests: BTreeMap<String, u32> = kept.iter().map(|k| (k.row.id.clone(), k.version)).collect();
        let before = Book::of(&self.ctx).await?.open.remove(&self.batch);
        let (run, short) = (self.ctx.run_id, self.progress.carried.load(Ordering::Relaxed));
        let same = |at: &At| {
            (at.recipe, at.commit.as_str()) == (version, self.commit.as_str())
                && tests.iter().all(|(id, proof)| at.tests.get(id).is_none_or(|before| before == proof))
                && self.exec.workers().contains(&at.worker)
        };
        if let Some(at) = before {
            if same(&at) {
                loop {
                    if let Some(room) = Room::on(run, &at.worker, short) {
                        return Ok((at, room));
                    }
                    self.progress.no_room.store(true, Ordering::Relaxed);
                    tokio::time::sleep(LOOK).await;
                }
            }
            self.end(false).await?;
        }
        let (line, since) = (InLine::new(run, short, &self.progress), Instant::now());
        loop {
            let round = round::memory(&self.ctx.store, self.ctx.run_id).await?.round.map(|r| r.worker);
            if self.exec.workers().is_empty() {
                return Err(GateError::NoWorker);
            }
            let picky = since.elapsed() < PICKY;
            let fits = |worker: String| {
                let info = self.exec.worker_info(&worker).unwrap_or_default();
                let last = info.strained || round.as_ref() == Some(&worker);
                (!info.short_of_disk && !(picky && info.strained)).then_some((last, worker))
            };
            let workers = idle_first(&self.ctx, self.exec.as_ref()).into_iter().filter_map(fits).collect();
            if let Some((worker, room)) = line.take(workers) {
                let dir = || repo::settle_dir(&self.ctx.settings.project, self.ctx.run_id, 0, &repo::new_ulid());
                let ids = repo::batch_exec_id(self.batch, &format!("kept.{}", repo::new_ulid()));
                let commit = self.commit.clone();
                let (own, main_dir, alone_dir) = (dir(), dir(), dir());
                let at = At { worker, dir: own, main_dir, alone_dir, ids, commit, recipe: version, tests };
                Book::change(&self.ctx, |book| book.open.insert(self.batch, at.clone())).await?;
                return Ok((at, room));
            }
            self.progress.no_room.store(true, Ordering::Relaxed);
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Ends the trial: nothing of it runs on, and its checkouts go. `over`: it came to its end, and broke nothing.
    async fn end(&self, over: bool) -> Result<(), GateError> {
        let ended = |book: &mut Book| {
            if over {
                book.over.insert(self.batch, self.commit.clone());
            }
            book.open.remove(&self.batch)
        };
        match Book::change(&self.ctx, ended).await? {
            Some(at) => self.leave(&at).await,
            None => Ok(()),
        }
    }

    async fn leave(&self, at: &At) -> Result<(), GateError> {
        self.exec.abandon_prefix(&at.worker, &format!("{}.", at.ids), "the trial of its batch is over").await?;
        enqueue_dir_clean(&self.ctx, &at.worker, &at.dir).await?;
        enqueue_dir_clean(&self.ctx, &at.worker, &at.main_dir).await?;
        if at.alone_dir.is_empty() {
            return Ok(());
        }
        enqueue_dir_clean(&self.ctx, &at.worker, &at.alone_dir).await
    }

    /// Ends the trials of batches that are over: the controller stopped in the middle of them.
    async fn tidy(&self) -> Result<(), GateError> {
        let book = Book::of(&self.ctx).await?;
        let known: BTreeSet<i64> = book.open.into_keys().chain(book.over.into_keys()).collect();
        for batch in known.into_iter().filter(|batch| *batch != self.batch) {
            let row = self.ctx.store.gate_batch(batch).await?;
            if row.is_some_and(|b| matches!(b.state, BatchState::Constructing | BatchState::Checking)) {
                continue;
            }
            let gone = |book: &mut Book| {
                book.over.remove(&batch);
                book.open.remove(&batch)
            };
            if let Some(at) = Book::change(&self.ctx, gone).await? {
                self.leave(&at).await?;
            }
        }
        Ok(())
    }

    fn who(&self) -> String {
        if self.tasks.len() == 1 { "your branch".to_owned() } else { self.tasks.join(", ") }
    }

    /// The words for a batch with which the product cannot be built.
    fn unbuilt(&self, recipe: &Recipe, seen: &Seen) -> String {
        let mut s = format!(
            "The product cannot be built with {} merged into main, and main alone can. So nothing works for a customer \
             that did.\n\n{}",
            self.who(),
            block(seen.detail.trim(), FOUND_CHARS)
        );
        if !seen.log.trim().is_empty() {
            let _ = write!(s, "\nThe end of what was printed:\n\n{}", block(seen.log.trim(), FOUND_CHARS));
        }
        s.push_str(&Place { recipe: Some(recipe.clone()), ..Place::default() }.start());
        if self.tasks.len() == 1 {
            s.push_str(
                "\nMerge main into your branch, run the build in a clean checkout, repair what stops it, and finish again. \
                 If your task demands another way to build or to start the product, keep these commands and let them call \
                 the new way: the machine uses them for everything it tries.",
            );
        }
        s
    }

    /// The words for a batch that `broke` something. A single member is told what to do.
    fn told(&self, broke: &[(&Kept, Seen)], at: &At, recipe: &Recipe) -> String {
        let ids: Vec<&str> = broke.iter().map(|(k, _)| k.row.id.as_str()).collect();
        let (ids, one) = (ids.join(", "), broke.len() == 1);
        let mut s = format!(
            "{ids} worked on main and {} not work with {} merged into it. The machine built the finished product from the \
             two, started it and used it as a customer does. It failed twice, and on main alone it works.\n\n",
            if one { "does" } else { "do" },
            self.who()
        );
        for (k, seen) in broke {
            let run = NewProofRun {
                project: k.row.project.clone(),
                outcome: k.row.id.clone(),
                proof: k.version,
                recipe: at.recipe,
                commit: self.commit.clone(),
                worker: at.worker.clone(),
                task: None,
                result: seen.result,
                green: seen.green,
                detail: seen.detail.clone(),
                log: seen.log.clone(),
                began: 0,
                ms: 0,
            };
            let run = ProofRunRow { id: 0, run, at: 0 };
            let place = Place::default();
            let told = Told { place: &place, row: &k.row, last: None, earlier: &[], step: None };
            let _ = write!(s, "{}\n{}\n", told.steps(Some(&run)), Told::found_in(&run, FOUND_CHARS));
        }
        if let (Some((k, _)), 1) = (broke.first(), self.tasks.len()) {
            s.push_str(Place { recipe: Some(recipe.clone()), ..Place::default() }.start().trim_start());
            let _ = write!(
                s,
                "\n### What to do\n\nWhat works for a customer has to go on working, whatever your task is. Merge main into \
                 your branch, build and start the product, do what the step says, and find what of your change stops it. \
                 Repair that and finish again. How it is done may change, as long as a customer still gets there.\n\nThe \
                 tests of outcomes are not in the repository, so you cannot change them. If your task itself demands that \
                 this goes another way from now on, so that the test has to do something else, leave your change as it is \
                 and finish again. In `done`, write one such sentence for each outcome: \"The test of {} has to change: \", \
                 and after it what your task says about this, what the product does now, and what the test has to do \
                 instead. The auditor reads that and decides whether your task demands it. If it does, your work lands, and \
                 the test is changed after it.",
                k.row.id
            );
        }
        s
    }
}

/// The main a batch is built on, for what fails on the batch.
struct Main<'a> {
    runner: &'a Runner,
    site: Site<'a>,
    recipe: &'a Recipe,
    version: u32,
    /// The last round tried this very commit. What worked there and fails here is this worker's fault.
    tried: bool,
    /// Whether it could be built in the checkout, once that was made.
    builds: Option<bool>,
    /// One that worked with the recipe before does not with this one.
    stops: bool,
}

impl Main<'_> {
    /// Whether the product can be built there, on this worker.
    async fn builds(&mut self) -> Result<bool, GateError> {
        if let Some(builds) = self.builds {
            return Ok(builds);
        }
        if Book::of(&self.runner.ctx).await?.said(&self.runner.base, self.version, NOTHING) == Some(false) {
            return Ok(false);
        }
        self.site.checkout(&self.runner.ctx.settings.project, &self.runner.base).await?;
        let builds = self.site.build(self.recipe).await?.is_none();
        self.builds = Some(builds);
        self.keep(NOTHING, builds).await?;
        Ok(builds)
    }

    /// Whether `k` works there: on this worker, if a single change would go back for it.
    async fn passes(&mut self, k: &Kept) -> Result<bool, GateError> {
        let what = (k.row.id.as_str(), k.version);
        if self.runner.tasks.len() > 1 {
            if k.last.run.commit == self.runner.base && k.last.run.recipe == self.version {
                return Ok(true);
            }
            if let Some(said) = Book::of(&self.runner.ctx).await?.said(&self.runner.base, self.version, what) {
                return Ok(said);
            }
        }
        let works = self.builds().await? && {
            let seen = self.site.prove(self.recipe, (k.row.id.as_str(), &k.proof, k.row.steps()), 1).await?;
            seen.result == ProofResult::Green
        };
        self.stops |= !works && k.last.run.recipe != self.version;
        self.keep(what, works).await?;
        Ok(works)
    }

    async fn keep(&self, (outcome, proof): (&str, u32), works: bool) -> Result<(), StoreError> {
        if self.tried && !works {
            return Ok(()); // the next batch may be tried on a better worker
        }
        let (commit, outcome) = (self.runner.base.clone(), outcome.to_owned());
        let said = Said { commit, recipe: self.version, outcome, proof, works };
        Book::change(&self.runner.ctx, |book| {
            book.said.push(said);
            let old = book.said.len().saturating_sub(SAID);
            book.said.drain(..old);
        })
        .await
    }
}

#[cfg(test)]
#[path = "kept_tests.rs"]
mod tests;
