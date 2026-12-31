//! Whether a new proof can be trusted.
//!
//! A proof that never fails proves nothing, and one that never passes keeps the machine busy for
//! ever. So before one counts it is tried: on a small pretend product that does what the outcome
//! says, where every step must work; on that product with each of its faults, where the step that
//! is about it must say so; without the stand-ins it must go through; and on the product as it is
//! on main, where it must say something, whatever that is.

mod others;
mod twins;

pub(super) use self::others::{Elsewhere, Other, Past, Place};

use self::others::Recipes;
use super::round::Site;
use super::script::Seen;
use super::{Fault, Pretend, Proof, Recipe, recipe::MAX_BUILD_SECS};
use crate::run::gate::GateError;
use andaime_store::{OutcomeRow, ProofResult};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// The names of the two products that have no fault.
pub(super) const GOOD: &str = "good";
pub(super) const MAIN: &str = "main";
/// The most of one program's output shown, in characters.
const SHOWN: usize = 2_500;

/// What is examined.
pub(super) struct Paper<'a> {
    pub row: &'a OutcomeRow,
    pub proof: &'a Proof,
    /// The recipe with what the proof adds to it.
    pub recipe: &'a Recipe,
    /// The recipe without that.
    pub before: Option<&'a Recipe>,
    /// The outcomes that work today, whole or in part, and whose recipe this one changes.
    pub others: &'a [Other],
    /// What is known of them, by their id.
    pub past: BTreeMap<String, Past>,
    /// Where they are tried as well, so that it takes less long.
    pub elsewhere: Elsewhere<'a>,
    /// Only this one of the products.
    pub only: Option<&'a str>,
}

/// What came of it.
#[derive(Debug, Default)]
pub(super) struct Exam {
    /// A line for each run, for the writer and the auditor.
    pub report: String,
    /// The runs that did not end as they must.
    pub bad: usize,
    /// What is known now of the other outcomes.
    pub past: BTreeMap<String, Past>,
}

/// How a run ended, in a line.
pub(super) fn how(seen: &Seen) -> String {
    let at = seen.green + 1;
    match seen.result {
        ProofResult::Green => "every step works".to_owned(),
        ProofResult::NotStarted => format!("it did not start. {}", seen.detail),
        ProofResult::Wrong => format!("step {at} says wrong: {}", seen.detail),
        ProofResult::CouldNotAct => format!("step {at} says stuck: {}", seen.detail),
        ProofResult::Broken => format!("the test itself failed. {}", seen.detail),
        ProofResult::TimedOut => format!(
            "the build did not end in time: {}. Raise `build_secs` in the recipe (at most {MAX_BUILD_SECS} s), or \
             make the build faster.",
            seen.detail
        ),
    }
}

fn tail(text: &str) -> String {
    let skip = text.chars().count().saturating_sub(SHOWN);
    text.chars().skip(skip).collect::<String>().lines().map(|l| format!("    | {l}\n")).collect()
}

impl Exam {
    fn note(&mut self, good: bool, what: &str, seen: &str) {
        let mark = if good { "ok" } else { "NOT RIGHT" };
        let _ = writeln!(self.report, "- [{mark}] {what}: {seen}");
        self.bad += usize::from(!good);
    }

    /// Notes a run that must have ended well, with what was printed when it did not.
    fn must_work(&mut self, what: &str, seen: &Seen) {
        let good = seen.result == ProofResult::Green;
        self.note(good, what, &how(seen));
        if !good {
            self.printed(seen);
        }
    }

    fn printed(&mut self, seen: &Seen) {
        for text in [&seen.log, &seen.aside] {
            self.report.push_str(&tail(text));
        }
    }
}

/// How the proof took a fault: whether the right step noticed it. That an earlier one did too says
/// nothing against either: the robot goes on up to the one that has to.
fn noticed(fault: &Fault, seen: &Seen) -> bool {
    seen.green + 1 == fault.step && matches!(seen.result, ProofResult::Wrong | ProofResult::CouldNotAct)
}

/// Tries a proof on everything it must be tried on. Ends early where the rest would say nothing.
///
/// # Errors
/// The worker could not run it, which says nothing about the proof.
pub(super) async fn examine(site: &Site<'_>, paper: &Paper<'_>, pretend: &Pretend) -> Result<Exam, GateError> {
    let (proof, recipe, id, steps) = (paper.proof, paper.recipe, paper.row.id.as_str(), paper.row.steps());
    let wanted = |name: &str| paper.only.is_none_or(|only| only == name);
    let mut exam = Exam { past: paper.past.clone(), ..Exam::default() };
    let mut turn = 0;
    let mut run = async |recipe: &Recipe| {
        turn += 1;
        match turn {
            1 => site.prove_first(recipe, (id, proof, steps)).await,
            _ => site.prove(recipe, (id, proof, steps), turn).await,
        }
    };
    let good = recipe.pretending(pretend, None);
    if wanted(GOOD) {
        exam.must_work("the good pretend product", &run(&good).await?);
        if exam.bad > 0 {
            return Ok(exam);
        }
    }
    let mut noticed_so = Vec::new();
    for fault in pretend.faults.iter().filter(|f| wanted(&f.name)) {
        let seen = run(&recipe.pretending(pretend, Some(fault))).await?;
        let mut said = how(&seen);
        let right = noticed(fault, &seen);
        if !right {
            let _ = write!(said, " (step {} must say wrong or stuck; an earlier one may say wrong too)", fault.step);
        }
        exam.note(right, &format!("the fault `{}` ({})", fault.name, fault.says), &said);
        if !right && matches!(seen.result, ProofResult::NotStarted | ProofResult::TimedOut) {
            exam.report.push_str(&tail(&seen.log));
        }
        if right {
            noticed_so.push((fault, seen.detail));
        }
    }
    exam.report.push_str(&twins::told(&noticed_so));
    if paper.only.is_none() {
        for stand_in in recipe.stand_ins.iter().filter(|s| proof.through.contains(&s.name)) {
            let seen = run(&good.without(&stand_in.name)).await?;
            let what = format!("the good pretend product with `{}` switched off", stand_in.name);
            exam.note(seen.result != ProofResult::Green, &what, &how(&seen));
        }
        exam.must_work("the good pretend product again, with other names and values", &run(&good).await?);
    }
    if !wanted(MAIN) || exam.bad > 0 {
        return Ok(exam);
    }
    let unbuilt = site.build(recipe).await?;
    // A build that did not end in time says nothing of the proof: the writer must give the build more time.
    if let Some(seen) = unbuilt.as_ref().filter(|seen| seen.result == ProofResult::TimedOut) {
        exam.note(false, "the product as it is on main today", &how(seen));
        exam.printed(seen);
        return Ok(exam);
    }
    // Main can be broken by itself: then the outcomes that work say nothing about this recipe.
    let mut others = paper.others;
    if unbuilt.is_some()
        && !others.is_empty()
        && let Some(before) = paper.before
        && let Some(seen) = site.build(before).await?.filter(|seen| seen.result != ProofResult::TimedOut)
    {
        exam.note(
            true,
            "what works today was not tried, for main does not build with the old recipe either",
            &how(&seen),
        );
        others = &[];
    }
    match &unbuilt {
        Some(unbuilt) if !others.is_empty() => {
            exam.must_work("the product as it is on main, with your changes to the recipe", unbuilt);
        }
        _ => {
            let recipes = Recipes { new: recipe, before: paper.before };
            exam.all_go_on(site, others, recipes, &paper.elsewhere).await?;
        }
    }
    if exam.bad > 0 {
        return Ok(exam);
    }
    let seen = match unbuilt {
        Some(unbuilt) => unbuilt,
        None => run(recipe).await?,
    };
    let bad = matches!(seen.result, ProofResult::Broken | ProofResult::TimedOut);
    exam.note(!bad, "the product as it is on main today", &how(&seen));
    if bad {
        exam.printed(&seen);
    }
    if seen.result == ProofResult::Green {
        for own in recipe.start.iter().filter(|s| proof.through.contains(&s.name)) {
            let seen = run(&recipe.without(&own.name)).await?;
            let what = format!("the product as it is on main with `{}` switched off", own.name);
            exam.note(seen.result != ProofResult::Green, &what, &how(&seen));
        }
    }
    Ok(exam)
}

#[cfg(test)]
#[cfg(target_os = "linux")]
#[path = "exam_tests.rs"]
pub(super) mod tests;

#[cfg(test)]
mod timeout_tests;
