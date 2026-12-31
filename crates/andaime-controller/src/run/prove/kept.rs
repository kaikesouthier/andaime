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
//! *Who is believed.* An outcome is broken if it fails twice on the batch and works on the main the batch was built
//! on; four times, if main stopped at the same place within a day and works again. Such an outcome may work by
//! chance only, and a third of what went back for a broken outcome did for one of those. To part a batch, the last
//! round's word is enough if it tried that very commit; else main is tried in a second checkout, for another change
//! may have broken the outcome since. Before a single change goes back, and where the product cannot even be built,
//! main is always tried on the same worker: a full disk or a dead network looks just like a broken product. That
//! costs a second build, and only where something failed. A test that fails by itself blames nobody. What main said
//! is kept, so that the next batches on it need not ask again, and that outcome is tried there again at once, beside
//! the rounds. And as all are tried one after another in one checkout, one that failed after others is tried once
//! more in a checkout of its own: what those left there is nobody's fault here ([`left`]).
//!
//! *What it hears.* All that it stops, as far as the time goes ([`MORE`]): the first in full, the others tried
//! once each. A change to a form that every customer meets first stops most outcomes, and each time that it
//! came back for one more cost an hour.
//!
//! The recipe or a test may change while a trial goes on. What broke by then is no answer to what is asked now,
//! and no reason to let the batch pass either: the trial begins again with what is new, and with what broke.
//!
//! *How long.* What was not tried when the checks end gets [`GRACE`], [`LEAST`] in all, and then the batch lands
//! without it. For a worker with room it waits twice as long, for one that lands untried may break what nobody sees then.
//! Each batch begins with others, so all of them have their turn, and those that take long come last: seen live, one
//! test of the product's speed had six of the ten minutes, and the two outcomes that the change broke would have
//! taken nine seconds and thirty-five. Only where one failed, or failed in a batch
//! lately, is the answer waited for: else the parts of a batch would land what the whole did not.
//!
//! *Who helps.* Where all of it takes many minutes, other workers try what is at the end of the line ([`beside`]).
//!
//! *What is carried.* Two batches are tried beside each other, one lands, and the other is merged onto the main
//! that has it now. Both were tried, but not together. Seen live: three changes landed so within six minutes, each
//! of them had passed with all twelve outcomes, and with the three together the product answered nobody any more. For
//! forty minutes nothing worked, and four agents repaired the same line. So the few outcomes that take the least
//! (`QUICK_MS`) are tried once more. That finds a product that is dead, not one that is wrong in one corner:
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
//!
//! [`Site`]: super::round::Site
//! [`AT_ONCE`]: room::AT_ONCE
//! [`PICKY`]: place::PICKY
//! [`claims`]: claims()
//! [`left`]: super::left

mod base;
mod beside;
mod book;
mod claims;
mod place;
mod room;
mod runner;
mod words;
mod works;

pub(in crate::run::prove) use self::book::doubted;
pub(in crate::run) use self::claims::{claims, tell_auditor};
pub(in crate::run) use self::room::has_room;
pub(in crate::run::prove) use self::room::{Room, Sort};
use self::runner::Runner;
pub(in crate::run) use self::works::any;
#[cfg(test)]
pub(super) use self::works::on_main_now;
use crate::run::RunCtx;
use crate::run::gate::GateExec;
use andaime_store::{GateBatchEntryRow, GateBatchRow};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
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
/// A trial takes so long at most.
const TOTAL: Duration = Duration::from_secs(25 * 60);
/// So long it goes on for what else a change stops that surely broke something: it hears of all at once.
const MORE: Duration = Duration::from_secs(8 * 60);
/// How often one that waits for room, or for a trial, looks again.
const LOOK: Duration = Duration::from_secs(5);
/// The most of what a test saw and of what the product printed, in characters.
const FOUND_CHARS: usize = 1_800;

/// How far a trial is, for the batch that waits for it.
#[derive(Default)]
struct Progress {
    /// Something failed, or may be what failed lately: the answer is waited for.
    matters: AtomicBool,
    /// It waits for a worker.
    no_room: AtomicBool,
    /// Since when it has one.
    room: OnceLock<Instant>,
    /// The batch waits for it, so it finds room before those whose checks still run.
    awaited: AtomicBool,
    /// Something surely broke. The batch goes back, and does not land because its time is over.
    broke: AtomicBool,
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
                (true, false) if is(&progress.broke) => last + MORE + GRACE,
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

#[cfg(test)]
#[path = "kept_tests.rs"]
mod tests;
