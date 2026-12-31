//! What works today has to go on working when a test changes how the product starts.
//!
//! One after another these outcomes take as long as a whole round on main. So several checkouts share them, each on
//! a worker of its own: it takes the next one as soon as it is through with the last. What another place could not
//! try is tried in the exam's own checkout.
//!
//! Seen live: of 23 such exams of one project in a day half took longer than 33 minutes and the longest 68, while
//! the workers had most of their processors free. One of them was moved away in the middle twice, and began again.

use super::{Exam, how};
use crate::run::gate::{GateError, GateExec, Helps};
use crate::run::prove::kept::Room;
use crate::run::prove::round::Site;
use crate::run::prove::script::Seen;
use crate::run::prove::{Proof, Recipe};
use crate::run::repo;
use andaime_store::OutcomeRow;
use futures::future::{BoxFuture, join_all};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use tokio_util::sync::CancellationToken;

/// One more place is worth its checkout and its build for so much work.
const WORTH_MS: i64 = 4 * 60_000;
/// So many places at most, besides the exam's own.
const MOST: usize = 4;

/// Another outcome, whose steps that work today must go on working.
#[derive(Clone)]
pub(in crate::run::prove) struct Other {
    pub row: OutcomeRow,
    pub proof: Proof,
    /// So many of its steps worked on main the last time.
    pub green: u32,
    /// So long it took then, in milliseconds.
    pub ms: i64,
}

impl Other {
    /// Stands for this outcome's test, what is asked of it and the recipe it is tried with.
    fn mark(&self, recipe: &Recipe) -> String {
        let all = serde_json::to_string(&(recipe, &self.proof, self.green)).unwrap_or_default();
        repo::fingerprint(&all)
    }
}

/// What earlier exams of the same writer found out about another outcome. A writer tries a test again after each
/// repair of it, and most of these leave the recipe as it is: what went on with it is not asked again.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::run::prove) struct Past {
    /// The [`Other::mark`] it went on with.
    went_on: String,
    /// The mark with the recipe that holds, and how far it came with that one, where it was asked.
    without: Option<(String, u32)>,
}

/// A place on another worker, where some of them are tried meanwhile.
pub(in crate::run::prove) struct Place {
    pub exec: Box<dyn GateExec>,
    pub worker: String,
    pub dir: String,
    pub ids: String,
    /// Its seat on that worker, until nothing is tried there any more.
    pub room: Option<Room>,
}

/// Where else outcomes can be tried.
pub(in crate::run::prove) struct Elsewhere<'a> {
    pub project: &'a str,
    /// The commit that is tried.
    pub commit: &'a str,
    /// Gives so many places, or fewer.
    pub places: &'a (dyn Fn(usize) -> Vec<Place> + Send + Sync),
    /// Keeps what came of one of them. An exam can take an hour, and begins again where its worker has to be left:
    /// seen live, one did so twice within three minutes, for two workers got a new version.
    pub keeps: &'a (dyn Fn(BTreeMap<String, Past>) -> BoxFuture<'static, ()> + Send + Sync),
}

#[cfg(test)]
impl Elsewhere<'_> {
    /// There is only the exam's own checkout.
    pub(in crate::run::prove) fn nowhere() -> Self {
        Self { project: "", commit: "", places: &|_| Vec::new(), keeps: &|_| Box::pin(async {}) }
    }
}

/// The recipe with the changes and, where it builds the same, the one without them.
#[derive(Clone, Copy)]
pub(super) struct Recipes<'a> {
    pub(super) new: &'a Recipe,
    pub(super) before: Option<&'a Recipe>,
}

/// How many more places are worth it for `others`.
fn worth(others: &[&Other]) -> usize {
    let ms: i64 = others.iter().map(|other| other.ms.max(0)).sum();
    usize::try_from(ms / WORTH_MS).unwrap_or(0).min(MOST).min(others.len().saturating_sub(1))
}

/// Those that wait for a try, the one that takes longest last, and what came of the others.
struct Line<'a> {
    keeps: &'a (dyn Fn(BTreeMap<String, Past>) -> BoxFuture<'static, ()> + Send + Sync),
    waits: Mutex<Vec<&'a Other>>,
    done: Mutex<BTreeMap<&'a str, Exam>>,
}

impl<'a> Line<'a> {
    fn new(mut others: Vec<&'a Other>, elsewhere: &Elsewhere<'a>) -> Self {
        others.sort_by_key(|other| (other.ms, Reverse(other.row.rank)));
        Self { keeps: elsewhere.keeps, waits: Mutex::new(others), done: Mutex::default() }
    }

    fn next(&self) -> Option<&'a Other> {
        self.waits.lock().unwrap_or_else(PoisonError::into_inner).pop()
    }

    fn back(&self, other: &'a Other) {
        self.waits.lock().unwrap_or_else(PoisonError::into_inner).push(other);
    }

    async fn done(&self, other: &'a Other, exam: Exam) {
        if !exam.past.is_empty() {
            (self.keeps)(exam.past.clone()).await;
        }
        self.done.lock().unwrap_or_else(PoisonError::into_inner).insert(&other.row.id, exam);
    }

    /// Tries one after another in the exam's own checkout. What could not be tried there says nothing.
    async fn here(
        &self,
        site: &Site<'_>,
        recipes: Recipes<'_>,
        past: &BTreeMap<String, Past>,
    ) -> Result<(), GateError> {
        while let Some(other) = self.next() {
            match goes_on(site, other, recipes, past).await {
                Err(error) if !site.cancel.is_cancelled() => {
                    let mut exam = Exam::default();
                    let what = format!("{} could not be tried with your changes to the recipe", other.row.id);
                    exam.note(true, &what, &format!("that says nothing about them ({error})"));
                    self.done(other, exam).await;
                }
                done => self.done(other, done?).await,
            }
        }
        Ok(())
    }

    /// The same at `place`, for as long as all goes well there: what did not is left to the others.
    async fn there(
        &self,
        place: Place,
        (project, commit): (&str, &str),
        cancel: &CancellationToken,
        recipes: Recipes<'_>,
        past: &BTreeMap<String, Past>,
    ) {
        let Place { exec, worker, dir, ids, room: _seat } = place;
        let exec = &Helps(exec.as_ref());
        let site = Site { exec, cancel, worker: &worker, dir: &dir, ids: &ids };
        let ready = async {
            site.checkout(project, commit).await?;
            site.build(recipes.new).await
        };
        if !matches!(ready.await, Ok(None)) {
            tracing::info!(%worker, "a place beside an exam did not get ready");
            return;
        }
        while let Some(other) = self.next() {
            match goes_on(&site, other, recipes, past).await {
                Ok(exam) => self.done(other, exam).await,
                Err(error) => {
                    tracing::info!(%worker, outcome = %other.row.id, %error, "an outcome is tried at another place");
                    self.back(other);
                    return;
                }
            }
        }
    }
}

/// Tries how far `other` comes with the changed recipe. Where that is less far than on main, it is tried again and
/// then with the recipe as it was: main moves, and what stops there without the change too says nothing about it.
/// No answer says nothing about it either.
async fn goes_on(
    site: &Site<'_>,
    other: &Other,
    recipes: Recipes<'_>,
    past: &BTreeMap<String, Past>,
) -> Result<Exam, GateError> {
    let (id, steps, mut exam) = (other.row.id.as_str(), other.row.steps(), Exam::default());
    let works = if other.green >= steps {
        "which works today".to_owned()
    } else {
        format!("which works today up to step {}", other.green)
    };
    let what = format!("{id} (\"{}\"), {works}, with your changes to the recipe", other.row.data.says);
    let before = recipes.before.map(|b| (b, other.mark(b)));
    let mut past = past.get(id).cloned().unwrap_or_default();
    let known = past.without.clone().filter(|(mark, _)| before.as_ref().is_some_and(|(_, now)| now == mark));
    let the_same = |seen: &Seen| format!("{} It is the same without them", how(seen));
    let mut seen = site.prove(recipes.new, (id, &other.proof, steps), 1).await?;
    let mut same = known.is_some_and(|(_, was)| was <= seen.green);
    if seen.green < other.green && !same {
        seen = site.prove(recipes.new, (id, &other.proof, steps), 2).await?;
    }
    if seen.green < other.green
        && !same
        && let Some((before, mark)) = before
    {
        let was = site.prove(before, (id, &other.proof, steps), 3).await?;
        same = was.green <= seen.green;
        past.without = Some((mark, was.green));
    }
    if seen.green >= other.green || same {
        let said = if seen.green >= other.green { how(&seen) } else { the_same(&seen) };
        exam.note(true, &what, &said);
        past.went_on = other.mark(recipes.new);
    } else {
        exam.note(false, &what, &format!("{} Without them it goes further", how(&seen)));
        exam.printed(&seen);
    }
    exam.past.insert(id.to_owned(), past);
    Ok(exam)
}

impl Exam {
    /// Tries `others` with the changed recipe, but for those that went on with this very one before.
    pub(super) async fn all_go_on(
        &mut self,
        site: &Site<'_>,
        others: &[Other],
        recipes: Recipes<'_>,
        elsewhere: &Elsewhere<'_>,
    ) -> Result<(), GateError> {
        let before = recipes.before.filter(|b| b.build == recipes.new.build);
        let (past, recipes) = (self.past.clone(), Recipes { before, ..recipes });
        let went_on = |other: &Other| past.get(&other.row.id).is_some_and(|p| p.went_on == other.mark(recipes.new));
        let (known, new): (Vec<_>, Vec<_>) = others.iter().partition(|other| went_on(other));
        let places = (elsewhere.places)(worth(&new));
        let (line, of) = (Line::new(new, elsewhere), (elsewhere.project, elsewhere.commit));
        let there = places.into_iter().map(|place| line.there(place, of, site.cancel, recipes, &past));
        let (here, _) = tokio::join!(line.here(site, recipes, &past), join_all(there));
        here?;
        line.here(site, recipes, &past).await?; // what another place could not try at the end
        let mut done = line.done.into_inner().unwrap_or_else(PoisonError::into_inner);
        for one in others.iter().filter_map(|other| done.remove(other.row.id.as_str())) {
            self.report.push_str(&one.report);
            self.bad += one.bad;
            self.past.extend(one.past);
        }
        if !known.is_empty() {
            let ids: Vec<&str> = known.iter().map(|other| other.row.id.as_str()).collect();
            self.note(true, &ids.join(", "), "tried with this same recipe in an earlier exam, and went on");
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "others_tests.rs"]
mod tests;
