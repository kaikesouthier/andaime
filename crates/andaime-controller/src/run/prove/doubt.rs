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
//! what worked is heard as well, once its work is on main ([`kept::claims`]).
//!
//! Auditors who send the work on a step back again and again are heard before anybody gives it up. Seen live: a test
//! asked for an address that runs commands on a customer's machine. Three builders played that for seven hours, and
//! each time an auditor rightly said that it was made up for the test. Their work goes on without the test: what they
//! made up for it goes, and the rest lands ([`claim::PROVES_NOTHING`](super::claim::PROVES_NOTHING)).

use super::brief::Voice;
use super::next::Case;
use super::round::{Prover, Site};
use super::write::tests_that_work;
use super::{Proof, Standing, brief, draft, kept, standing};
use crate::run::gate::audit::{Audit, Question, judge_and_remark};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec};
use crate::run::{RunCtx, repo};
use andaime_store::{Level, OutcomeRow, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

/// So many times is a test found wrong at one and the same step while one approach goes on. After that
/// it counts, until the approach is over.
const TIMES: u32 = 2;
/// So many times is the test of one step mended. Found wrong once more, it is written anew.
pub(super) const MENDS: u32 = 2;
/// So many builders are heard in a day who say that the test of one outcome is wrong.
const HEARD: usize = 3;
/// So often do auditors send a piece of work back before they are heard about the test.
const SENT_BACK: usize = 2;
const DAY_MS: i64 = 24 * 3_600_000;
/// The auditor has so long.
const BUDGET: Duration = Duration::from_secs(900);

/// What the last look at an outcome's test found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Doubt {
    /// The test's version, and the pieces of work that had ended.
    proof: u32,
    ended: usize,
    /// The steps that worked on main.
    green: u32,
    at: i64,
    /// Why the test is wrong. Empty: it counts.
    pub wrong: Vec<String>,
    /// How often it was found wrong with so many steps working.
    times: u32,
    /// How often it was mended with so many steps working.
    mended: u32,
    /// It is how the product is built and started that is wrong, not what the test does then.
    pub starts: bool,
    /// The builders who were heard: the commit they spoke of, or their task if that is on main, with the test's
    /// version, and when.
    heard: Vec<(String, u32, i64)>,
    /// The builders who said it while they were at work and were answered: their task, and when.
    answered: Vec<(String, i64)>,
}

/// What one look at a test was about.
#[derive(Clone, Copy, Debug)]
pub(super) struct About {
    /// The test's version.
    pub proof: u32,
    /// The pieces of work that had ended.
    pub ended: usize,
    /// The steps that worked, and whether the product started at all.
    pub green: u32,
    pub started: bool,
}

fn key(run_id: i64, outcome: &str) -> String {
    format!("doubt.{run_id}.{outcome}")
}

impl Doubt {
    pub(super) async fn of(ctx: &RunCtx, outcome: &str) -> Result<Self, StoreError> {
        let text = ctx.store.meta(&key(ctx.run_id, outcome)).await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    pub(super) async fn keep(&self, ctx: &RunCtx, outcome: &str) -> Result<(), StoreError> {
        let text = serde_json::to_string(self).map_err(|_| StoreError::Encode("what was found about a test"))?;
        ctx.store.set_meta(&key(ctx.run_id, outcome), &text).await
    }

    /// Whether the test's version `proof` is the one that was found wrong.
    pub(super) fn holds(&self, proof: u32) -> bool {
        self.proof == proof && !self.wrong.is_empty()
    }

    /// The step whose test is to be written anew instead of mended, from 1.
    pub(super) fn anew(&self) -> Option<u32> {
        (self.mended >= MENDS && !self.wrong.is_empty()).then_some(self.green + 1)
    }

    /// How often the builder of `task` was answered.
    pub(super) fn answers(&self, task: &str) -> usize {
        self.answered.iter().filter(|(t, _)| t == task).count()
    }

    /// The same after the builder of `task` was answered.
    pub(super) fn with_answer(mut self, task: &str) -> Self {
        self.answered.retain(|(_, at)| now_ms().saturating_sub(*at) < DAY_MS);
        self.answered.push((task.to_owned(), now_ms()));
        self
    }

    /// What is known after a look at `about` that found the test `wrong` for these reasons, or right.
    pub(super) fn after(self, about: About, wrong: Vec<String>) -> Self {
        let same_step = self.at > 0 && self.green == about.green;
        // Another version than the one that was found wrong is what a writer made of it.
        let mended = match (same_step, self.wrong.is_empty()) {
            (false, _) => 0,
            (true, true) => self.mended,
            (true, false) if self.anew().is_some() => 0,
            (true, false) => self.mended + 1,
        };
        Self {
            proof: about.proof,
            ended: about.ended,
            green: about.green,
            at: now_ms(),
            starts: !about.started && !wrong.is_empty(),
            wrong,
            mended,
            ..self
        }
    }

    /// The news of a test that was found wrong at its step.
    pub(super) fn news(&self, id: &str) -> String {
        if self.starts {
            return format!("{id}: the product cannot start the way the recipe says. That is mended");
        }
        let then = if self.anew().is_some() { "It is written anew" } else { "It is mended" };
        format!("{id}: its test is wrong at step {}, not the product. {then}", self.green + 1)
    }

    /// Whether a builder is heard at `now` who says that the test's version `proof` is wrong on `commit`, or for
    /// the task of that name: once for the two, and not all day.
    fn hears(&self, commit: &str, proof: u32, now: i64) -> bool {
        let today = self.heard.iter().filter(|(_, _, at)| now.saturating_sub(*at) < DAY_MS);
        today.count() < HEARD && !self.heard.iter().any(|(c, p, _)| c == commit && *p == proof)
    }

    /// Who was heard, with one more at `now`.
    fn with_heard(&self, on: &str, proof: u32, now: i64) -> Vec<(String, u32, i64)> {
        let mut heard = self.heard.clone();
        heard.retain(|(_, _, at)| now.saturating_sub(*at) < DAY_MS);
        heard.push((on.to_owned(), proof, now));
        heard
    }
}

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
    task: &'a TaskRow,
    says: &'a str,
    voice: Voice,
}

/// A look that goes on, and what it is about.
pub(super) struct Looking {
    about: (u32, usize),
    answer: JoinHandle<Vec<String>>,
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
    /// who says that the test is wrong is heard however often it was found wrong before.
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
        let blamed = ended.last().and_then(|t| Some(Blames { task: t, says: blames_test(t)?, voice: Voice::GaveUp }));
        let blamed = blamed.filter(|_| before.hears(&last.run.commit, case.version, now_ms()));
        // Who built in advance is no try, and is heard all the same.
        let ahead = blamed.as_ref().is_some_and(|b| b.task.data.in_advance) && ended.len() > before.ended;
        let known = match tries {
            0 if ahead => false,
            0 if same_step => ended.len() <= before.ended,
            0 => last.run.green > 0 || before.proof == case.version,
            _ => (before.proof, before.ended) == about,
        };
        let landed = self.demanded(case).await?.filter(|(t, _)| before.hears(&t.id, case.version, now_ms()));
        let blamed = landed.as_ref().map(|(task, says)| Blames { task, says, voice: Voice::Landed }).or(blamed);
        // Where the product does not start, no test said anything yet: it is not there, or it breaks. Only a
        // builder who cannot start it as the recipe says is a reason to look.
        let starts = last.run.result == ProofResult::NotStarted;
        let says = matches!(last.run.result, ProofResult::Wrong | ProofResult::CouldNotAct);
        let says = says || starts && blamed.is_some();
        if (known && landed.is_none()) || (times >= TIMES && blamed.is_none()) || !says {
            return Ok(Verdict::Product);
        }
        let works = tests_that_work(&self.ctx, id).await?;
        if tries == 0 && !same_step && !ahead && works.is_empty() && landed.is_none() {
            return Ok(Verdict::Product);
        }
        // Before the first piece of work, whoever wrote the test answers for the look.
        let all = self.ctx.store.outcome_tasks(self.ctx.run_id, id).await?;
        let piece = all.iter().rfind(|t| !t.state.is_open()).or(landed.as_ref().map(|(task, _)| task));
        let Some(piece) = piece else { return Ok(Verdict::Product) };
        let Some(wrong) = self.looked(case, last, about, (&ended, piece, blamed), &works).await? else {
            return Ok(Verdict::Open);
        };
        let mut heard = before.heard.clone();
        if let Some(Blames { task, voice, .. }) = blamed {
            let on = if voice == Voice::Landed { &task.id } else { &last.run.commit };
            heard = before.with_heard(on, case.version, now_ms());
        }
        let times = times + u32::from(!wrong.is_empty() && blamed.is_none());
        let looked_at = About { proof: case.version, ended: ended.len(), green: last.run.green, started: !starts };
        let now = Doubt { times, heard, ..before.after(looked_at, wrong) };
        now.keep(&self.ctx, id).await?;
        if now.wrong.is_empty() {
            tracing::info!(outcome = %id, "its test counts, so the product is worked on");
            return Ok(Verdict::Product);
        }
        self.tell(Level::Info, id, now.news(id), now.wrong.join("\n")).await;
        Ok(Verdict::Test)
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
        let blamed = Some(Blames { task: piece, says: &says, voice: Voice::Auditors });
        let about = (case.version, ended.len());
        let Some(wrong) = self.looked(case, last, about, (&ended, piece, blamed), &works).await? else {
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

    /// Why the test of `case` is wrong; nothing if it is right. `None`: the look has only begun, or goes on. `about`:
    /// what it is about, for an answer about an older test or an older try says nothing now.
    async fn looked(
        &mut self,
        case: &Case,
        last: &ProofRunRow,
        about: (u32, usize),
        asked: (&[&TaskRow], &TaskRow, Option<Blames<'_>>),
        works: &[(OutcomeRow, Proof)],
    ) -> Result<Option<Vec<String>>, StoreError> {
        let id = &case.row.id;
        let Some(looking) = self.looking.remove(id).filter(|l| l.about == about) else {
            let answer = self.ask_who_is_wrong(case, last, asked, works).await?;
            self.looking.insert(id.clone(), Looking { about, answer });
            return Ok(None);
        };
        if !looking.answered() || self.ctx.shutdown.is_cancelled() {
            self.looking.insert(id.clone(), looking);
            return Ok(None);
        }
        Ok(Some(looking.answer.await.unwrap_or_else(|error| {
            tracing::warn!(outcome = %id, %error, "a second look at a test broke off");
            Vec::new()
        })))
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

    /// Asks the auditor in the background. `blamed`: the builder who says that the test is wrong.
    async fn ask_who_is_wrong(
        &self,
        case: &Case,
        last: &ProofRunRow,
        (ended, piece, blamed): (&[&TaskRow], &TaskRow, Option<Blames<'_>>),
        works: &[(OutcomeRow, Proof)],
    ) -> Result<JoinHandle<Vec<String>>, StoreError> {
        let recipe = super::recipe(&self.ctx).await?.map(|(_, recipe)| recipe).unwrap_or_default();
        let earlier: Vec<TaskRow> = ended.iter().map(|t| (*t).clone()).collect();
        let own = match blamed {
            Some(Blames { task, voice: Voice::GaveUp, .. }) => self.ctx.store.proof_runs_of_task(&task.id).await?.pop(),
            _ => None,
        };
        let heard = blamed.map(|b| brief::Heard { task: &b.task.id, voice: b.voice, says: b.says, own: own.as_ref() });
        let look = Look {
            ctx: self.ctx.clone(),
            exec: Arc::clone(&self.exec),
            asked: brief::for_second_look((&case.row, &case.proof, &recipe), last, &earlier, (works, heard)),
            files: draft::given(Some(&recipe), works, Some((&case.row, &case.proof))),
            outcome: case.row.id.clone(),
            task: piece.id.clone(),
            commit: last.run.commit.clone(),
            place: None,
        };
        tracing::info!(outcome = %case.row.id, step = last.run.green + 1, "who is wrong, its test or the product?");
        Ok(tokio::spawn(async move {
            let outcome = look.outcome.clone();
            match look.go().await {
                Ok(Found::Wrong(reasons)) => reasons,
                Ok(Found::Right(_) | Found::Nothing) => Vec::new(),
                Err(error) => {
                    tracing::warn!(%outcome, %error, "nobody could compare a test with the product");
                    Vec::new()
                }
            }
        }))
    }

    /// The outcomes whose test was found wrong and is not mended yet. A writer who left a test as it
    /// was has looked too: then it counts, and the next piece of work shows who is right. `recipe`: its
    /// version. One that somebody mended is tried before it is mended again.
    pub(super) async fn doubted(&self, cases: &[Case], recipe: u32) -> Result<HashSet<String>, StoreError> {
        let mut doubted = HashSet::new();
        for case in cases {
            let id = &case.row.id;
            let doubt = Doubt::of(&self.ctx, id).await?;
            if !doubt.holds(case.version) || standing(&case.row, case.last.as_ref()) == Standing::Works {
                continue;
            }
            let last = case.last.as_ref().map(|last| &last.run);
            if doubt.starts && last.is_some_and(|run| run.recipe != recipe) {
                continue;
            }
            let tasks = self.ctx.store.outcome_tasks(self.ctx.run_id, id).await?;
            let starts_now = doubt.starts && last.is_some_and(|run| run.result != ProofResult::NotStarted);
            let looked = |t: &TaskRow| t.writes_test().is_some() && !t.state.is_open() && t.updated_at > doubt.at;
            if starts_now || tasks.iter().any(looked) {
                Doubt { wrong: Vec::new(), starts: false, ..doubt }.keep(&self.ctx, id).await?;
            } else {
                doubted.insert(id.clone());
            }
        }
        Ok(doubted)
    }
}

/// What came of a look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Found {
    /// The test is wrong, for these reasons.
    Wrong(Vec<String>),
    /// It is right. What the product lacks, for whoever goes on.
    Right(Vec<String>),
    /// Nobody could say.
    Nothing,
}

/// One look: what the auditor is asked and shown.
pub(super) struct Look {
    pub ctx: RunCtx,
    pub exec: Arc<dyn GateExec>,
    pub asked: String,
    /// The test's folder.
    pub files: BTreeMap<String, String>,
    pub outcome: String,
    /// The last piece of work, on whose account the auditor reads.
    pub task: String,
    /// What the test was tried on.
    pub commit: String,
    /// The worker and the folder of the checkout. `None`: the least busy, and one of its own.
    pub place: Option<(String, String)>,
}

impl Look {
    /// The auditor has so long.
    pub(super) const BUDGET: Duration = BUDGET;

    pub(super) async fn go(self) -> Result<Found, GateError> {
        let (ctx, project) = (&self.ctx, &self.ctx.settings.project);
        let ulid = repo::new_ulid();
        let (worker, dir) = if let Some(place) = self.place.clone() {
            place
        } else {
            let worker = super::round::least_busy(ctx, self.exec.as_ref())?;
            (worker, repo::settle_dir(project, ctx.run_id, 0, &ulid))
        };
        let _kept = self.exec.keep(&worker);
        let ids = format!("prove.{}.{ulid}", ctx.run_id);
        let site = Site { exec: self.exec.as_ref(), cancel: &ctx.shutdown, worker: &worker, dir: &dir, ids: &ids };
        let looked = async {
            site.checkout(project, &self.commit).await?;
            site.lay(&draft::folder(&self.outcome), self.files.clone()).await?;
            let question = Question {
                what: format!("the test of {} beside the product", self.outcome),
                task: &self.task,
                asked: self.asked.clone(),
                worker: &worker,
                cwd: &dir,
                exec_prefix: ids.clone(),
                session: 1,
                pages: Vec::new(),
                can_look: false,
                must_see: false,
                web: false,
                standards: None,
                budget: BUDGET,
                asker: None,
            };
            let (audit, remarks) = judge_and_remark(ctx, &self.exec, question, &ctx.shutdown).await;
            Ok(match audit {
                Audit::SendBack(reasons) => Found::Wrong(reasons),
                Audit::Approve => Found::Right(remarks),
                Audit::Skipped(why) | Audit::Unavailable(why) | Audit::NoVerdict(why) | Audit::WorkerGone(why) => {
                    tracing::warn!(outcome = %self.outcome, %why, "nobody said who is wrong, so the test counts");
                    Found::Nothing
                }
                Audit::Stopped => Found::Nothing,
            })
        }
        .await;
        enqueue_dir_clean(ctx, &worker, &dir).await?;
        looked
    }
}

#[cfg(test)]
#[path = "doubt_tests.rs"]
mod tests;
