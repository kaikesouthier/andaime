//! A second look at a test: before the first work with it, and when work on an outcome brought it no
//! further, the auditor compares the outcome's test with the product before anybody builds.
//!
//! Tests are written before the product has what they use, so many stop on the way to their own step:
//! where they sign up, pay or make a server. The tests that work today do all that on this very product,
//! so the auditor gets them too.
//!
//! A test that asks for what no honest product does is pleased by nobody, and each piece of work
//! on the product would be lost. One that is found wrong is mended by a writer ([`write`](super::write)),
//! and its outcome waits so long. The look never holds work up: where nobody could say, the test
//! counts.
//!
//! A builder who hands its work back because of the test is heard: the look comes before anybody else
//! builds, with what the builder says. That goes for how the product is built and started too: the recipe is
//! the tests', so no builder can change it, and one by which nothing starts stops every outcome. A step whose test was mended twice and is wrong again is not
//! mended a third time: it is written anew from its words. A builder whose task demanded another way through
//! what worked is heard as well, once its work is on main ([`kept::claims`]), and so is the writer who was to mend a
//! test and gave that back.
//!
//! Auditors who send the work on a step back again and again are heard before anybody gives it up. Seen live: a test
//! asked for an address that runs commands on a customer's machine. Three builders played that for seven hours, and
//! each time an auditor rightly said that it was made up for the test. Their work goes on without the test: what they
//! made up for it goes, and the rest lands ([`claim::PROVES_NOTHING`](super::claim::PROVES_NOTHING)).
//!
//! After three pieces of work without a new step it is more than a look: somebody runs the product and the test and
//! finds the cause ([`cause`](super::cause)), and what the next task is follows from that.

mod look;
mod open;
mod record;

pub(super) use look::{Found, Look};
pub(in crate::run) use open::{is_wrong, owner_decided, waiting_mend, wrong_tests};
pub(super) use record::{About, Doubt, MENDS};

use super::brief::Voice;
use super::cause::{Answer, Mend, Search};
use super::next::{Case, TRIES};
use super::round::Prover;
use super::write::{tests_that_work, wanted};
use super::{Proof, brief, draft, kept};
use andaime_store::{Level, OutcomeRow, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState, now_ms};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// So many times is a test found wrong at one and the same step while one approach goes on. After that
/// it counts, until the approach is over.
const TIMES: u32 = 2;
/// So often do auditors send a piece of work back before they are heard about the test.
const SENT_BACK: usize = 2;

/// What the builder of `task` says who handed it back because of the outcome's test.
fn blames_test(task: &TaskRow) -> Option<&str> {
    let back = task.data.last_failure.as_ref().filter(|f| f.cause == "blocked")?;
    blames(&back.reason).then_some(back.reason.as_str())
}

/// Whether the reason speaks of the test, of `prove`, which runs it, or of the recipe.
pub(super) fn blames(reason: &str) -> bool {
    let names =
        |word: &str| ["test", "proof", "prove", "recipe", "harness"].iter().any(|name| word.eq_ignore_ascii_case(name));
    reason.split(|c: char| !c.is_alphanumeric()).any(names)
}

/// Who says that an outcome's test is wrong, and in which words.
#[derive(Clone, Copy)]
struct Blames<'a> {
    task: &'a str,
    says: &'a str,
    voice: Voice,
}

/// A look that goes on, and what it is about.
pub(super) struct Looking {
    about: (u32, usize),
    /// The cause is looked for, and not only who is wrong.
    cause: bool,
    /// The product does not start.
    starts: bool,
    answer: JoinHandle<Answer>,
}

/// What is asked about a test.
struct Ask<'a> {
    /// The pieces of work that ended, and the one on whose account the auditor reads.
    ended: &'a [&'a TaskRow],
    piece: &'a str,
    blamed: Option<Blames<'a>>,
    works: &'a [(OutcomeRow, Proof)],
    /// The cause is looked for, and not only who is wrong.
    cause: bool,
}

impl Looking {
    pub(super) fn answered(&self) -> bool {
        self.answer.is_finished()
    }
}

/// What a second look leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// It goes on.
    Open,
    /// The test is to be mended.
    Test,
    /// The product is to be worked on.
    Product,
}

impl Prover {
    /// Who is wrong where `case` stops: its test, or the product. It is asked after each of the `tries`
    /// that brought no new step, and once before any work with a test that never came past its first
    /// step, if another one works to compare it with. Work that starts over at the same step begins with
    /// it too, unless it was asked since the last piece. `tasks`: the pieces of work on it. `over`: the
    /// approach is, so what follows is another one or the end, and neither comes before a look. A builder
    /// who says that the test is wrong is heard however often it was found wrong before. At the third try, and
    /// where an approach is over, the cause is looked for, also of a product that does not start.
    pub(super) async fn second_look(
        &mut self,
        case: &Case,
        last: &ProofRunRow,
        tasks: &[TaskRow],
        (tries, over): (usize, bool),
    ) -> Result<Verdict, StoreError> {
        let id = &case.row.id;
        let before = Doubt::of(&self.ctx, id).await?;
        if before.holds(case.version) {
            return Ok(Verdict::Test);
        }
        let ended: Vec<&TaskRow> = tasks.iter().filter(|t| !t.state.is_open()).collect();
        let about = (case.version, ended.len());
        let same_step = before.at > 0 && before.green == last.run.green;
        let times = if same_step && before.at >= case.row.mark_at && !over { before.times } else { 0 };
        // Once a step worked, the test found its way to it, and only work without a new step is a reason.
        // When the count starts over at the same step, there was such work.
        let blamed = ended.last().and_then(|t| Some((*t, blames_test(t)?)));
        let blamed = blamed.filter(|_| before.hears(&last.run.commit, case.version, now_ms()));
        // Who built in advance is no try, and is heard all the same.
        let ahead = blamed.is_some_and(|(task, _)| task.data.in_advance) && ended.len() > before.ended;
        let blamed = blamed.map(|(task, says)| Blames { task: &task.id, says, voice: Voice::GaveUp });
        let known = match tries {
            0 if ahead => false,
            0 if same_step => ended.len() <= before.ended,
            0 => last.run.green > 0 || before.proof == case.version,
            _ => (before.proof, before.ended) == about,
        };
        let landed = self.unheard(case, &before).await?;
        let landed = landed.as_ref().map(|(task, says)| Blames { task: &task.id, says, voice: Voice::Landed });
        let back = before.given_back(case.version, now_ms());
        let back = back.map(|back| Blames { task: &back.task, says: &back.says, voice: Voice::Writer });
        // Whoever else says it is heard whatever is known.
        let others = landed.or(back);
        let blamed = others.or(blamed);
        // Where the product does not start, no test said anything yet: it is not there, or it breaks. Only a
        // builder who cannot start it as the recipe says is a reason to look.
        let starts = last.run.result == ProofResult::NotStarted;
        let says = matches!(last.run.result, ProofResult::Wrong | ProofResult::CouldNotAct);
        let says = says || starts && blamed.is_some();
        // What never starts keeps all outcomes from being tried, for one reason: one who looks for it is enough.
        let looked_for = starts && self.looking.iter().any(|(of, looking)| of != id && looking.cause && looking.starts);
        let settings = &self.ctx.settings;
        let cause = settings.flow.second_opinion
            && !settings.only_reads()
            && (tries == TRIES || over && tries > TRIES)
            && !looked_for;
        if (known && others.is_none()) || (times >= TIMES && blamed.is_none() && !cause) || !(says || cause) {
            return Ok(Verdict::Product);
        }
        let works = tests_that_work(&self.ctx, id).await?;
        if tries == 0 && !same_step && !ahead && works.is_empty() && others.is_none() {
            return Ok(Verdict::Product);
        }
        // Before the first piece of work, whoever wrote the test answers for the look.
        let all = self.ctx.store.outcome_tasks(self.ctx.run_id, id).await?;
        let piece = all.iter().rfind(|t| !t.state.is_open()).map(|t| t.id.as_str()).or(landed.map(|by| by.task));
        let Some(piece) = piece else { return Ok(Verdict::Product) };
        let ask = Ask { ended: &ended, piece, blamed, works: &works, cause };
        let Some(Answer { wrong, cause }) = self.looked(case, last, about, ask).await? else {
            return Ok(Verdict::Open);
        };
        let mut heard = before.heard.clone();
        if let Some(Blames { task, voice, .. }) = blamed {
            let on = if voice == Voice::GaveUp { &last.run.commit } else { task };
            heard = before.with_heard(on, case.version, now_ms());
        }
        let times = times + u32::from(!wrong.is_empty() && blamed.is_none());
        let looked_at = About { proof: case.version, ended: ended.len(), green: last.run.green, started: !starts };
        let now = Doubt { times, cause, heard, ..before.after(looked_at, wrong) };
        now.keep(&self.ctx, id).await?;
        if now.wrong.is_empty() {
            tracing::info!(outcome = %id, "its test counts, so the product is worked on");
            if let Some(cause) = &now.cause {
                let level = if cause.mend == Mend::Machine { Level::Warn } else { Level::Info };
                self.tell(level, id, cause.news(id, last.run.green + 1), cause.cause.clone()).await;
            }
            return Ok(Verdict::Product);
        }
        self.tell(Level::Info, id, now.news(id), now.wrong.join("\n")).await;
        Ok(Verdict::Test)
    }

    /// Whether somebody looks for the cause why the outcome `id` fails.
    pub(super) fn is_looked_into(&self, id: &str) -> bool {
        self.looking.get(id).is_some_and(|looking| looking.cause)
    }

    /// Hears the auditors who sent the open piece of work on `case`, one of `tasks`, back again and again: where its
    /// test is wrong, that is mended, and the work goes on without it. Returns whether it is.
    pub(super) async fn auditors_heard(
        &mut self,
        case: &Case,
        last: &ProofRunRow,
        tasks: &[TaskRow],
    ) -> Result<bool, StoreError> {
        let id = &case.row.id;
        let Some(piece) = tasks.iter().find(|t| t.state.is_open() && t.own_piece()) else { return Ok(false) };
        let before = Doubt::of(&self.ctx, id).await?;
        if before.holds(case.version) || !before.hears(&piece.id, case.version, now_ms()) {
            return Ok(false);
        }
        let mut said = self.ctx.store.sent_back_by_auditors(self.ctx.run_id, &piece.id).await?;
        let Some(says) = said.pop().filter(|_| said.len() + 1 >= SENT_BACK) else { return Ok(false) };
        let ended: Vec<&TaskRow> = tasks.iter().filter(|t| !t.state.is_open()).collect();
        let works = tests_that_work(&self.ctx, id).await?;
        let blamed = Some(Blames { task: &piece.id, says: &says, voice: Voice::Auditors });
        let about = (case.version, ended.len());
        let ask = Ask { ended: &ended, piece: &piece.id, blamed, works: &works, cause: false };
        let Some(Answer { wrong, .. }) = self.looked(case, last, about, ask).await? else {
            return Ok(false);
        };
        let heard = before.with_heard(&piece.id, case.version, now_ms());
        if wrong.is_empty() {
            tracing::info!(outcome = %id, task = %piece.id, "auditors sent it back again and again, and its test counts");
            Doubt { heard, ..before }.keep(&self.ctx, id).await?;
            return Ok(false);
        }
        // As with a builder's claim: that work has ended too by the time anybody looks at the test again.
        let about = About { proof: case.version, ended: ended.len() + 1, green: last.run.green, started: true };
        let now = Doubt { heard, ..before.after(about, wrong) };
        now.keep(&self.ctx, id).await?;
        self.tell(Level::Info, id, now.news(id), now.wrong.join("\n")).await;
        Ok(true)
    }

    /// Who is wrong where `case` stops, and why. `None`: the look has only begun, or goes on. `about`:
    /// what it is about, for an answer about an older test or an older try says nothing now.
    async fn looked(
        &mut self,
        case: &Case,
        last: &ProofRunRow,
        about: (u32, usize),
        ask: Ask<'_>,
    ) -> Result<Option<Answer>, StoreError> {
        let id = &case.row.id;
        let Some(looking) = self.looking.remove(id).filter(|l| l.about == about) else {
            let (cause, starts) = (ask.cause, last.run.result == ProofResult::NotStarted);
            let answer = self.ask_who_is_wrong(case, last, ask).await?;
            self.looking.insert(id.clone(), Looking { about, cause, starts, answer });
            return Ok(None);
        };
        if !looking.answered() || self.ctx.shutdown.is_cancelled() {
            self.looking.insert(id.clone(), looking);
            return Ok(None);
        }
        Ok(Some(looking.answer.await.unwrap_or_else(|error| {
            tracing::warn!(outcome = %id, %error, "a second look at a test broke off");
            Answer::default()
        })))
    }

    /// Whether it is open if the test of `case` is wrong: somebody looks at it, or a change on main says so or its mend
    /// was given back, and that was not heard yet. No repair of what broke with it answers that.
    pub(super) async fn is_in_question(&self, case: &Case) -> Result<bool, StoreError> {
        if self.looking.contains_key(&case.row.id) {
            return Ok(true);
        }
        let before = Doubt::of(&self.ctx, &case.row.id).await?;
        Ok(before.given_back(case.version, now_ms()).is_some() || self.unheard(case, &before).await?.is_some())
    }

    /// What [`Prover::demanded`] finds, unless it was heard: `before` is what is known of the test.
    async fn unheard(&self, case: &Case, before: &Doubt) -> Result<Option<(TaskRow, String)>, StoreError> {
        Ok(self.demanded(case).await?.filter(|(task, _)| before.hears(&task.id, case.version, now_ms())))
    }

    /// The last change on main since `case` worked whose builder said that its test has to change, and why.
    async fn demanded(&self, case: &Case) -> Result<Option<(TaskRow, String)>, StoreError> {
        let row = &case.row;
        let Some(good) = self.ctx.store.last_good_run(&row.project, &row.id, row.steps()).await? else {
            return Ok(None);
        };
        let mut tasks = self.ctx.store.tasks(self.ctx.run_id).await?;
        tasks.retain(|t| t.state == TaskState::Merged && t.updated_at >= good.run.began);
        tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        Ok(tasks.into_iter().find_map(|task| {
            let (_, why) = kept::claims(&task).into_iter().find(|(outcome, _)| *outcome == row.id)?;
            Some((task, why))
        }))
    }

    /// Asks in the background.
    async fn ask_who_is_wrong(
        &self,
        case: &Case,
        last: &ProofRunRow,
        Ask { ended, piece, blamed, works, cause }: Ask<'_>,
    ) -> Result<JoinHandle<Answer>, StoreError> {
        let recipe = super::recipe(&self.ctx).await?.map(|(_, recipe)| recipe).unwrap_or_default();
        let earlier: Vec<TaskRow> = ended.iter().map(|t| (*t).clone()).collect();
        let own = match blamed {
            Some(Blames { task, voice: Voice::GaveUp, .. }) => self.ctx.store.proof_runs_of_task(task).await?.pop(),
            _ => None,
        };
        let heard = blamed.map(|b| brief::Heard { task: b.task, voice: b.voice, says: b.says, own: own.as_ref() });
        let told = heard.as_ref().map_or_else(String::new, brief::Heard::told);
        let look = Look {
            ctx: self.ctx.clone(),
            exec: Arc::clone(&self.exec),
            asked: brief::for_second_look((&case.row, &case.proof, &recipe), last, &earlier, (works, heard)),
            files: draft::given(Some(&recipe), works, Some((&case.row, &case.proof))),
            outcome: case.row.id.clone(),
            task: piece.to_owned(),
            commit: last.run.commit.clone(),
            place: None,
        };
        tracing::info!(outcome = %case.row.id, step = last.run.green + 1, "who is wrong, its test or the product?");
        if !cause {
            return Ok(tokio::spawn(look.answer()));
        }
        // A test that never ran is right or wrong for all that anybody knows, unless a builder names a reason.
        let ran = last.run.result != ProofResult::NotStarted || blamed.is_some();
        let search = Search {
            ctx: self.ctx.clone(),
            exec: Arc::clone(&self.exec),
            row: case.row.clone(),
            proof: case.proof.clone(),
            recipe,
            last: last.clone(),
            tasks: earlier,
            works: works.to_vec(),
            heard: told,
            goal: wanted(&self.ctx).await?,
            look: ran.then_some(look),
        };
        Ok(tokio::spawn(search.go()))
    }
}

#[cfg(test)]
#[path = "doubt_tests.rs"]
mod tests;
