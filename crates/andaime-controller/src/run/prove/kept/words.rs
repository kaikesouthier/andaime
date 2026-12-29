//! What the members of a batch are told that broke something.

use super::FOUND_CHARS;
use super::book::At;
use super::runner::Runner;
use super::works::Kept;
use crate::run::prove::Recipe;
use crate::run::prove::script::Seen;
use crate::run::prove::words::{Place, Told, block};
use andaime_store::{NewProofRun, ProofRunRow};
use std::fmt::Write as _;

/// So much is told of what was seen where an outcome stopped besides, in characters.
const ALSO_CHARS: usize = 300;

impl Runner {
    fn who(&self) -> String {
        if self.tasks.len() == 1 { "your branch".to_owned() } else { self.tasks.join(", ") }
    }

    /// The words for a batch with which the product cannot be built.
    pub(super) fn unbuilt(&self, recipe: &Recipe, seen: &Seen) -> String {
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

    /// The words for a batch that `broke` something, and stopped `also` those when they were tried once. A single
    /// member is told what to do.
    pub(super) fn told(&self, broke: (&Kept, &Seen), also: &[(&Kept, Seen)], at: &At, recipe: &Recipe) -> String {
        let (k, seen) = broke;
        let id = k.row.id.as_str();
        let mut s = format!(
            "{id} worked on main and does not work with {} merged into it. The machine built the finished product from \
             the two, started it and used it as a customer does. It failed twice, and on main alone it works.\n\n",
            self.who()
        );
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
        s.push_str(&others(also));
        if self.tasks.len() == 1 {
            s.push_str(Place { recipe: Some(recipe.clone()), ..Place::default() }.start().trim_start());
            let _ = write!(
                s,
                "\n### What to do\n\nWhat works for a customer has to go on working, whatever your task is. Merge main into \
                 your branch, build and start the product, do what the step says, and find what of your change stops it. \
                 Repair that and finish again. How it is done may change, as long as a customer still gets there.\n\nThe \
                 tests of outcomes are not in the repository, so you cannot change them. If your task itself demands that \
                 this goes another way from now on, so that the test has to do something else, leave your change as it is \
                 and finish again. In `done`, write one such sentence for each outcome named above: \"The test of {id} has \
                 to change: \", and after it what your task says about this, what the product does now, and what the test \
                 has to do instead. The auditor reads that and decides whether your task demands it. If it does, your work \
                 lands, and the test is changed after it.",
            );
        }
        s
    }
}

/// What stopped besides, each with the step and what was seen there.
fn others(also: &[(&Kept, Seen)]) -> String {
    if also.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "### What else stopped\n\nThese worked on main too. With the same work each of them was tried once and stopped, \
         mostly for the same reason. Look at all of them before you finish, or you come back for the next one:\n\n",
    );
    for (k, seen) in also {
        let step = k.row.data.steps.get(seen.green as usize).map_or("", |step| step.says.trim());
        let _ = writeln!(s, "- **{}**, step {}: {step}", k.row.id, seen.green + 1);
        let begins: String = seen.detail.trim().chars().take(ALSO_CHARS).collect();
        s.push_str(&block(&begins, ALSO_CHARS));
    }
    s.push('\n');
    s
}
