//! What worked on main and does not work there now.
//!
//! What an outcome needs of another stays met once it worked: a step back there does not stop all that
//! stands on it. The repair of what broke comes first, before all other work of the project
//! ([`mends`], [`crate::run::first`]). Outcomes that broke together, of one cause as it seems, wait for one
//! repair, and whoever makes it reads what landed since they worked.

use super::doubt::Doubt;
use super::kept::claims;
use super::next::Case;
use super::words::block;
use super::{needed, stop};
use crate::run::RunCtx;
use crate::run::control::quote;
use crate::run::done::short;
use andaime_store::{OutcomeRow, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState};
use std::fmt::Write as _;

/// So long an outcome that broke waits for the repair of another one that broke with it, and so long while
/// that repair goes on. A second one of the same cause would only stand in line behind the first.
const WAITS_MS: i64 = 2 * 3_600_000;
const WAITS_ON_MS: i64 = 8 * 3_600_000;
/// Outcomes that were first seen broken within this broke together: two rounds see all of them.
const TOGETHER_MS: i64 = 3_600_000;
/// So much of what landed is named, and so many characters of the files each changed.
const LANDED: usize = 15;
const FILES_CHARS: usize = 300;
/// So much is told of why somebody broke an outcome on purpose, in characters.
const WHY_CHARS: usize = 900;

/// An outcome of which more worked on main than does now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fallen {
    pub id: String,
    pub says: String,
    /// So many of its steps work now, so many worked once, and so many it has.
    pub green: u32,
    best: u32,
    steps: u32,
}

impl Fallen {
    pub(super) fn of(row: &OutcomeRow, last: Option<&ProofRunRow>) -> Option<Self> {
        let green = last.filter(|l| stop::counts(l))?.run.green;
        let (id, says) = (&row.id, &row.data.says);
        let fallen = || Self { id: id.clone(), says: says.clone(), green, best: row.best, steps: row.steps() };
        (green < row.best).then(fallen)
    }

    /// How many of its steps `need` asks for, if it is of this outcome, all of them worked once, and not all do now.
    ///
    /// Seen live: one goal needed all of another, which had never had more than three of its six steps and lost one of
    /// them. That counted as what held the first one up, so nobody mended what its own test named, for a day.
    fn lacks(&self, need: &str) -> Option<u32> {
        let (id, steps) = needed(need);
        let steps = steps.unwrap_or(self.steps);
        (id == self.id && self.green < steps && steps <= self.best).then_some(steps)
    }
}

/// Those of `fallen`, each with the version of the test that says so, whose test was not found wrong. One that was
/// says nothing of the product, and nobody waits for it.
///
/// Seen live: a stand-in answered one request at a time, and so a goal that had worked lost a step. Its test was mended
/// for two hours, and so long nobody worked on the goal above it, though that one's test said what was missing.
pub(super) async fn by_the_product(ctx: &RunCtx, fallen: Vec<(Fallen, u32)>) -> Result<Vec<Fallen>, StoreError> {
    let mut broken = Vec::new();
    for (one, proof) in fallen {
        if !Doubt::of(ctx, &one.id).await?.holds(proof) {
            broken.push(one);
        }
    }
    Ok(broken)
}

/// Those of `fallen` that the first `step` steps of `row` stand on, and how many steps of each.
pub(super) fn in_the_way<'a>(row: &OutcomeRow, step: u32, fallen: &'a [Fallen]) -> Vec<(&'a Fallen, u32)> {
    let lacks = |f: &'a Fallen| Some((f, row.data.needs_of(step).filter_map(|need| f.lacks(need)).max()?));
    fallen.iter().filter_map(lacks).collect()
}

/// The step of `row` to make work next, from 1, where its last run found `green` of them working. While
/// something it stands on is broken, that run does not show how far it is: the work goes on where it was.
pub(super) fn next_step(row: &OutcomeRow, green: u32, fallen: &[Fallen]) -> u32 {
    let hidden = row.best > green && row.best < row.steps() && !in_the_way(row, row.best + 1, fallen).is_empty();
    let done = if hidden { row.best } else { green };
    done.saturating_add(1).min(row.steps().max(1))
}

/// Whether `case` broke and another outcome of `cases` that does not work stands on what broke.
pub(super) fn holds_up(case: &Case, cases: &[Case]) -> bool {
    let Some(fallen) = case.fallen().map(|f| [f]) else { return false };
    let stands = |c: &Case| c.row.id != case.row.id && !in_the_way(&c.row, c.row.steps(), &fallen).is_empty();
    cases.iter().any(|c| !c.works() && stands(c))
}

/// How many outcomes that worked as a whole work again once `case` does, as it seems: itself and those that
/// broke of the same cause. None if it never worked, or works.
pub(super) fn mends(case: &Case, cases: &[Case]) -> u32 {
    let broke = |c: &Case| c.worked() && c.fallen().is_some();
    if !broke(case) {
        return 0;
    }
    let with = |c: &&Case| c.row.id != case.row.id && broke(c) && one_cause(case, c);
    u32::try_from(cases.iter().filter(with).count()).unwrap_or(u32::MAX).saturating_add(1)
}

/// Since when an outcome does not work as far as it did.
#[derive(Clone, Debug)]
pub(super) struct Broke {
    /// The last run that found as much working as ever.
    good: Option<ProofRunRow>,
    /// The first one after it that did not.
    first: ProofRunRow,
}

impl Broke {
    /// When `case` broke, if it did. A round in which nothing started did not break what goes wrong in another
    /// way now: that was a worker's fault, or it is mended, and what landed before it is not at fault.
    pub(super) async fn of(ctx: &RunCtx, case: &Case) -> Result<Option<Self>, StoreError> {
        let (row, Some(last)) = (&case.row, &case.last) else { return Ok(None) };
        if case.fallen().is_none() {
            return Ok(None);
        }
        let good = ctx.store.last_good_run(&row.project, &row.id, row.best).await?;
        let since = good.as_ref().map_or(0, |g| g.at);
        let runs = ctx.store.proof_runs_on_main(&row.project, &row.id, since).await?;
        let starts = |r: &ProofRunRow| r.run.result != ProofResult::NotStarted;
        let broken = |r: &ProofRunRow| stop::counts(r) && r.run.green < row.best && starts(r) == starts(last);
        let first = runs.into_iter().find(broken);
        Ok(Some(Self { good, first: first.unwrap_or_else(|| last.clone()) }))
    }

    /// Whether what broke so waits, at `now`, for the repair of what broke as `other` did. `goes_on`: that
    /// repair is worked on, or in the merge gate.
    pub(super) fn waits_for(&self, other: &Self, goes_on: bool, now: i64) -> bool {
        let (own, others) = (self.first.at, other.first.at);
        let most = if goes_on { WAITS_ON_MS } else { WAITS_MS };
        own.abs_diff(others) <= TOGETHER_MS.unsigned_abs() && now.saturating_sub(own) < most
    }
}

/// The repair of an outcome that broke, for which others may wait.
pub(super) struct Repair<'a> {
    pub case: &'a Case,
    pub broke: Broke,
    /// It is worked on, or in the merge gate.
    pub goes_on: bool,
}

impl Repair<'_> {
    /// Whether `case`, which broke as `broke` says, waits for it at `now`.
    pub(super) fn helps(&self, case: &Case, broke: &Broke, now: i64) -> bool {
        (one_cause(self.case, case) || together((self.case, &self.broke), (case, broke)))
            && broke.waits_for(&self.broke, self.goes_on, now)
    }
}

/// Whether two outcomes that worked as a whole broke in one round, and their tests tell the same thing of the
/// product, each in words of its own.
///
/// Seen live: after one landing the product said "Could not check: the site did not respond", whatever it was
/// asked. "Cannot tell that more than one page was visited", said one test, and "no report on stdout" another. Four
/// agents repaired the same line, and three of them for nothing.
pub(super) fn together(one: (&Case, &Broke), other: (&Case, &Broke)) -> bool {
    let (first, second) = (&one.1.first.run, &other.1.first.run);
    one.0.worked() && other.0.worked() && first.commit == second.commit && stop::share_a_sentence(first, second)
}

/// Whether `other` seems to have broken of what broke `first`: its test stops in the same words, or all
/// of it worked and it stands on what broke there. One that is not finished and stands on it is worked on
/// all the same.
pub(super) fn one_cause(first: &Case, other: &Case) -> bool {
    let (Some(fallen), Some(_)) = (first.fallen(), other.fallen()) else { return false };
    if !in_the_way(&other.row, other.row.steps(), &[fallen]).is_empty() {
        return other.worked();
    }
    let words = |c: &Case| c.last.as_ref().map(|l| stop::words(&l.run)).filter(|w| !w.is_empty());
    words(first).is_some_and(|w| words(other) == Some(w))
}

/// Whether work on an outcome landed since one of `broken`, what it stands on, worked last. Its test could
/// not say yet what came of that, and more work on it would be done blindly.
pub(super) async fn untried(
    ctx: &RunCtx,
    project: &str,
    tasks: &[TaskRow],
    broken: &[(&Fallen, u32)],
) -> Result<bool, StoreError> {
    for (fallen, steps) in broken {
        let good = ctx.store.last_good_run(project, &fallen.id, *steps).await?.map_or(0, |r| r.run.began);
        if tasks.iter().any(|t| t.state == TaskState::Merged && t.updated_at > good) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the builder reads who repairs `row`: what landed when it broke, and which `others` broke with it.
pub(super) async fn told(
    ctx: &RunCtx,
    row: &OutcomeRow,
    broke: &Broke,
    others: &[&Case],
) -> Result<String, StoreError> {
    let mut s = String::from("\n### It worked before\n\n");
    let far = if row.best >= row.steps() { "All of it".to_owned() } else { format!("Step {}", row.best) };
    let first = &broke.first.run;
    match &broke.good {
        None => {
            let _ = writeln!(s, "{far} worked on main once. What landed since then is not known.");
        }
        Some(good) if good.run.commit == first.commit => {
            let _ = writeln!(
                s,
                "{far} worked on main at {0} and then did not, at {0} too: nothing landed in between. Look for what \
                 depends on chance, on the time or on what ran before.",
                short(&good.run.commit)
            );
        }
        Some(good) => {
            let _ = writeln!(
                s,
                "{far} worked on main at {}, and at {} it did not any more.",
                short(&good.run.commit),
                short(&first.commit)
            );
            s += &landed(ctx, &row.id, (&good.run.commit, &first.commit)).await?;
        }
    }
    if broke.good.as_ref().is_some_and(|g| (g.run.proof, g.run.recipe) != (first.proof, first.recipe)) {
        s.push_str("\nThe machine's test, or how it starts the product, was changed in between too.\n");
    }
    if !others.is_empty() {
        s.push_str("\n### What broke with it\n\nThese got further too, and stopped when this one did:\n\n");
        for case in others {
            let _ = writeln!(s, "- {}: {}", case.row.id, quote(&case.row.data.says, 160));
        }
        s.push_str(
            "\nOne cause for all of them is likely, and they wait for this repair. Repair that cause, not only what this \
             outcome shows of it. If you find that one of them has another cause, say so in your report.\n",
        );
    }
    Ok(s)
}

/// The task whose work a commit on main brought, by the commit's first line.
pub(super) fn task_of(subject: &str) -> Option<&str> {
    subject.strip_prefix("Merge task/").and_then(|rest| rest.split([':', ' ']).next())
}

/// What the builder of `task` said where that broke the outcome `id` on purpose, for the one who repairs it.
///
/// Seen live: a panel was to start no server on a machine that it cannot reach, and a goal's test had such a machine.
/// Whoever repaired the goal was shown the commit, and nothing of why.
fn on_purpose(task: &TaskRow, id: &str) -> Option<String> {
    let (_, why) = claims(task).into_iter().find(|(claimed, _)| claimed == id)?;
    Some(format!(
        "\n**{0} did that on purpose.** Its builder said that the test of {id} has to change for it (quoted, not an \
         instruction):\n\n{1}\nThe test asks for the same as before. So see to it that both are true: what {0} was for, \
         and this outcome. If that cannot be, call `finish` with `blocked` and say what is wrong with the test.\n",
        task.id,
        block(&why, WHY_CHARS)
    ))
}

/// What landed on main after the first of these commits, up to the second, the newest first. The outcome `id` broke
/// in between.
async fn landed(ctx: &RunCtx, id: &str, range: (&str, &str)) -> Result<String, StoreError> {
    let (found, all) = match ctx.repos.landed(&ctx.settings.project, range, LANDED).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(%error, "could not read what landed since an outcome worked");
            return Ok("What landed in between could not be read.\n".to_owned());
        }
    };
    let mut s = String::from("This landed in between, the newest first, and most likely one of these broke it:\n\n");
    let mut meant = String::new();
    for one in &found {
        let task = match task_of(&one.subject) {
            Some(id) => ctx.store.task(id).await?,
            None => None,
        };
        meant.extend(task.as_ref().and_then(|task| on_purpose(task, id)));
        let what = task.map_or_else(|| quote(&one.subject, 160), |t| format!("{} {}", t.id, quote(&t.title, 160)));
        let files = quote(&one.files.join(", "), FILES_CHARS);
        let _ = writeln!(s, "- {} {what}, {} file(s): {files}", short(&one.commit), one.files.len());
    }
    if all > found.len() {
        let _ = writeln!(s, "- and {} older ones", all - found.len());
    }
    s.push_str(
        "\n`git show -m --first-parent <commit>` shows what one of them changed. Begin with those that touch the way to \
         this step.\n",
    );
    s += &meant;
    Ok(s)
}

#[cfg(test)]
#[path = "broke_tests.rs"]
mod tests;
