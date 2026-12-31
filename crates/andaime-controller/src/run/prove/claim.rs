//! A builder who hands its work back because the outcome's test is wrong is answered at once.
//!
//! Seen on one day: 144 pieces of work were given up for that, after some 50 steps each, a third of them after
//! one try. For one in five the test was wrong. Whoever came next began from nothing, also where the test was
//! right and little was missing. So the auditor compares the two while the builder waits, on the builder's own work.
//! Where the test is right, the builder hears what is missing and goes on with all it knows. Where it
//! is wrong, the work lands without it ([`at_finish`](super::tool::at_finish)), and a writer mends the
//! test meanwhile, as after any other second look ([`doubt`](super::doubt)).
//!
//! There is nothing to compare where the test says nothing of the work as it is, or says that all of it works.
//! Seen in one night: of 17 pieces that were handed on for a wrong test, 10 had last been tried with a test or a
//! recipe that somebody had changed since, and 5 had worked and were sent back by the gate for something else.
//! Those builders hear that, and go on too.

use super::doubt::{About, Doubt, Found, Look, blames};
use super::tool::{AROUND, How, left, outcome_of, runs_of};
use super::write::{pieces, tests_that_work};
use super::{brief, draft};
use crate::run::gate::GateExec;
use crate::run::host::WorkerLink;
use crate::run::preflight::LinkExec;
use crate::run::{Caller, RunCtx, RunEvent, repo};
use andaime_store::{Level, NewEvent, OutcomeRow, ProofResult, ProofRunRow, StoreError, TaskRow};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

/// So many times is one builder answered about its task. After that its work goes to somebody else.
const ANSWERS: usize = 2;
/// The same while the test is known to be wrong, for then the work can land as it is.
const ANSWERS_WRONG: usize = 4;

/// What an auditor is told of the work on an outcome whose test was found wrong.
pub(super) const FOUND_WRONG: &str = "\n**The test of this outcome was compared with the product and found wrong.** Somebody \
    else mends it. What it said of this work is no reason to send it back: judge what the change does, and the tests \
    it brings.\n";

/// What the builder of `task` is answered who wants to hand it back for `reason`. `None`: it is no claim about the
/// test, or nobody could say more, and the work goes to the next one.
///
/// # Errors
/// The store failed.
pub(crate) async fn answer(
    ctx: &RunCtx,
    link: &Arc<dyn WorkerLink>,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    reason: &str,
) -> Result<Option<String>, StoreError> {
    if !task.own_piece() || !blames(reason) {
        return Ok(None);
    }
    let Some((row, _)) = outcome_of(ctx, task).await? else { return Ok(None) };
    let Some(how) = How::of(ctx, &row.id).await? else { return Ok(None) };
    let runs = runs_of(ctx, &task.id).await?;
    let claim = Claim { ctx, task, reason, row, how, runs };
    let id = &claim.row.id;
    let before = Doubt::of(ctx, id).await?;
    let is_wrong = before.holds(claim.how.proof.0);
    if before.answers(&task.id) >= if is_wrong { ANSWERS_WRONG } else { ANSWERS } {
        return Ok(None);
    }
    let own = match claim.known(is_wrong) {
        Known::Told(told) => {
            before.with_answer(&task.id).keep(ctx, id).await?;
            return Ok(Some(told));
        }
        Known::Open(own) => own,
    };
    let found = claim.look(link, (caller, exec_id), own).await?;
    claim.settle(found, own).await
}

/// What a builder says of the test of its outcome, with all that it can be compared by.
struct Claim<'a> {
    ctx: &'a RunCtx,
    task: &'a TaskRow,
    reason: &'a str,
    row: OutcomeRow,
    how: How,
    /// What the test said of the work so far.
    runs: Vec<ProofRunRow>,
}

/// What can be said of a claim at once.
enum Known<'a> {
    /// All there is to say.
    Told(String),
    /// Nothing yet: the auditor compares the test with the product as it was in this run.
    Open(&'a ProofRunRow),
}

impl Claim<'_> {
    /// `is_wrong`: the test was found wrong already.
    fn known(&self, is_wrong: bool) -> Known<'_> {
        let own = self.runs.iter().rfind(|r| self.how.compares(&r.run));
        if is_wrong {
            return Known::Told(wrong(own.map_or(self.task.data.step, |own| Some(own.run.green + 1))));
        }
        let Some(own) = own else { return Known::Told(not_tried(left(&self.runs))) };
        match own.run.result {
            ProofResult::Green => Known::Told(WORKS.to_owned()),
            ProofResult::Broken => Known::Told(BROKEN.to_owned()),
            ProofResult::TimedOut => Known::Told(not_tried(left(&self.runs))),
            ProofResult::Wrong | ProofResult::CouldNotAct | ProofResult::NotStarted => Known::Open(own),
        }
    }

    /// Has the auditor compare the test with the work as it was in the run `own`.
    async fn look(
        &self,
        link: &Arc<dyn WorkerLink>,
        (caller, exec_id): (&Caller, &str),
        own: &ProofRunRow,
    ) -> Result<(Found, About), StoreError> {
        let (ctx, task, id) = (self.ctx, self.task, &self.row.id);
        let works = tests_that_work(ctx, id).await?;
        let mut ended = pieces(ctx.store.outcome_tasks(ctx.run_id, id).await?);
        ended.retain(|t| !t.state.is_open());
        let (recipe, proof) = (&self.how.recipe.1, &self.how.proof.1);
        let heard = brief::Heard { task: &task.id, voice: brief::Voice::Waits, says: self.reason, own: None };
        let until = Instant::now() + Look::BUDGET + AROUND;
        let (commit, worker) = (own.run.commit.clone(), own.run.worker.clone());
        let call = repo::fingerprint(&format!("{exec_id} claim"));
        let folder = repo::preflight_dir(&ctx.settings.project, &task.id, &commit, &call);
        let exec: Arc<dyn GateExec> = Arc::new(LinkExec::new(ctx, link, caller, &worker, until));
        let look = Look {
            ctx: ctx.clone(),
            exec,
            asked: brief::for_second_look((&self.row, proof, recipe), own, &ended, (&works, Some(heard))),
            files: draft::given(Some(recipe), &works, Some((&self.row, proof))),
            outcome: id.clone(),
            task: task.id.clone(),
            commit,
            place: Some((worker, folder)),
        };
        tracing::info!(task = %task.id, outcome = %id, "a builder says that the test is wrong, and is answered");
        let found = Box::pin(look.go()).await.unwrap_or_else(|error| {
            tracing::warn!(task = %task.id, %error, "nobody could compare a test with a builder's work");
            Found::Nothing
        });
        // The work on it has ended once more by the time anybody looks at the test again.
        let about = About {
            proof: self.how.proof.0,
            ended: ended.len() + 1,
            green: own.run.green,
            started: !matches!(own.run.result, ProofResult::NotStarted | ProofResult::TimedOut),
        };
        Ok((found, about))
    }

    /// Keeps what was `found`, and gives back what the builder is told of it.
    async fn settle(&self, (found, about): (Found, About), own: &ProofRunRow) -> Result<Option<String>, StoreError> {
        let (ctx, id) = (self.ctx, &self.row.id);
        // Others may have been answered meanwhile.
        let before = Doubt::of(ctx, id).await?.with_answer(&self.task.id);
        match found {
            Found::Nothing => {
                before.keep(ctx, id).await?;
                Ok(None)
            }
            Found::Right(lacks) => {
                before.after(about, Vec::new()).keep(ctx, id).await?;
                Ok(Some(right(own, &lacks, left(&self.runs))))
            }
            Found::Wrong(reasons) => {
                let now = before.after(about, reasons);
                now.keep(ctx, id).await?;
                let news = NewEvent {
                    level: Level::Info,
                    kind: "outcome",
                    subject: id.clone(),
                    title: now.news(id),
                    detail: now.wrong.join("\n"),
                    link: "overview",
                };
                if let Err(error) = ctx.store.add_event(news).await {
                    tracing::warn!(%error, "could not record an outcome's news");
                }
                ctx.emit(RunEvent::Run);
                Ok(Some(wrong(Some(own.run.green + 1))))
            }
        }
    }
}

/// What a builder hears of a test that was found wrong, with what it says of the work.
pub(super) const PROVES_NOTHING: &str = "\n**Another agent compared this test with the product and found the test wrong.** \
    Somebody else mends it, and what it says is not held against your work. Take out what you built only to please it, \
    see with tests of your own that your step does what it says, then call `finish` with `done`.\n";

/// What a builder is told whose test broke by itself.
const BROKEN: &str = "The last run of `prove` says nothing about your work: the test broke by itself, and somebody else \
    mends that. Do not hand your work back for it. When your own tests show that the step works, call `finish` with \
    `done`: this test is not held against your work.";

/// What a builder is told whose work did all that the outcome says when it was tried last.
const WORKS: &str = "Your work is not handed back yet: `prove` saw every step work on it, so the test of this outcome is not \
    what stops it. What came back from the merge gate or its auditor is about your branch, and nobody knows that better \
    than you. Mend what they named, then call `finish` with `done`. Where a test in the repository asks for something \
    that is wrong now, change that test in your branch and say in `done` why.";

/// What a builder is told whose work no run of the test as it is now speaks of, with `left` runs of `prove` to go.
fn not_tried(left: usize) -> String {
    let next = match left {
        0 => "Call `finish` with `done`: it tries the outcome on your work once more.",
        _ => "Call `prove`, and go on with what it says.",
    };
    format!(
        "Your work is not handed back yet. `prove` did not try it as it is now, or the test or what it is started with \
         was changed since: what it said before may hold no longer. {next} If it still looks as if the test were wrong, \
         say so again, with what you see then."
    )
}

/// What a builder is told who is right. How the test was wrong is not said: nobody who builds knows the test.
fn wrong(step: Option<u32>) -> String {
    let step = step.map_or_else(|| "your step".to_owned(), |step| format!("step {step}"));
    format!(
        "You are right: another agent compared the test with your work, and the test is wrong. Somebody else mends it, \
         and your work does not wait for that. See with tests of your own that {step} does what it says, then call \
         `finish` with `done`: this test is not held against your work."
    )
}

/// What a builder is told whose product `lacks` something, with `left` runs of `prove` to go.
fn right(own: &ProofRunRow, lacks: &[String], left: usize) -> String {
    let mut s = format!(
        "Your work is not handed back yet. Another agent compared the test with the product as you have it, and the test \
         is right: a customer does not get yet what step {} says.\n",
        own.run.green + 1
    );
    for lack in lacks {
        let _ = writeln!(s, "- {}", lack.trim().replace('\n', "\n  "));
    }
    let _ = match left {
        0 => write!(
            s,
            "\nNobody knows this work better than you, so go on with it. Mend that and try it by hand as a customer \
             would, then call `finish` with `done`: it tries the outcome once more."
        ),
        left => write!(
            s,
            "\nNobody knows this work better than you, so go on with it. Mend that and try it by hand as a customer \
             would, then call `prove` again: you have {left} runs left."
        ),
    };
    s
}

#[cfg(test)]
#[path = "claim_tests.rs"]
mod tests;
