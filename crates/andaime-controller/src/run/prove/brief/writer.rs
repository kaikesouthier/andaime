//! What the writer of a test is told.

mod rules;

use super::{RECIPE, head, outcome, programs};
use crate::run::prove::doubt::MENDS;
use crate::run::prove::draft::{folder, only_run};
use crate::run::prove::ready;
use crate::run::prove::words::Place;
use andaime_store::OutcomeRow;
use std::fmt::Write as _;

/// The most of the project's goal shown to a writer, in characters. All of it lies in its folder.
pub(super) const GOAL_CHARS: usize = 1_500;

/// The file with the whole goal, below a writer's folder.
pub(in crate::run::prove) const GOAL_FILE: &str = "given/goal.md";

/// Whether a writer is shown only the start of `goal`.
pub(in crate::run::prove) fn shortened(goal: &str) -> bool {
    goal.trim().chars().count() > GOAL_CHARS
}

/// What a recipe can do and what it cannot, where it does not start the product.
pub(super) const STARTS: &str = "- They run in a clean checkout, and only there, in `$RUN` and in `/tmp` can something be written: nothing \
     can be installed into `/usr`, `/etc` or a home folder. `$RUN` and `$PROOF` are not there yet for `build`.\n\
     - They call what the project has. What it does not have yet is a script at its root, such as `sh ./build.sh` and \
     `exec sh ./start.sh`: whoever builds reads the commands and writes it.\n\
     - `start` runs the product itself, never a pretend product and nothing below `$PROOF`, and stays in the \
     foreground. For a program that is only run, it puts that where the settings say and ends.\n\
     - `ready` sees what `start` itself makes: an address that answers, or a file that is there then.";

/// Why a test that is there already is written again.
pub(in crate::run::prove) struct Mend<'a> {
    /// What it said the last time it ran on the product.
    pub said: &'a str,
    /// Why the auditor thinks that it is wrong, and not the product. Empty: it failed by itself.
    pub wrong: &'a [String],
    /// That is about how the product is built and started, which the recipe says.
    pub starts: bool,
    /// The step that is written anew, for mending it did not help.
    pub anew: Option<u32>,
}

impl Mend<'_> {
    pub(super) fn told(&self) -> String {
        let said = self.said.trim().replace('\n', "\n    | ");
        if self.wrong.is_empty() {
            return format!(
                "\n**It has a test already, and that test fails by itself.** It lies in your folder: mend it and keep \
                 what is right. The last time it said:\n\n    | {said}\n"
            );
        }
        let wrong: String = self.wrong.iter().map(|w| format!("- {}\n", w.trim().replace('\n', "\n  "))).collect();
        if self.starts {
            return format!(
                "\n**It has a test already, and how the recipe builds and starts the product seems to be wrong, not the \
                 product.** Both lie in your folder. When the product was started, this came:\n\n    | {said}\n\nWork on the \
                 product did not change that, and another agent who looked into it found:\n\n{wrong}\nLook for yourself \
                 first. Then mend it in your `recipe.json`, for no builder can: `build` takes the place of the old one, and \
                 an entry in `start` with the name of an old one takes that one's place, with `start` and `ready`.\n\n\
                 {STARTS}\n\nEvery other test starts the product by it too, so say only what holds for all of them. \
                 Your pretend product does not show whether it is right: run the commands in a clean copy of the project. \
                 Leave the test itself as it is unless it \
                 is wrong as well. If the recipe is right after all, change nothing and call `finish` with `blocked` and a \
                 reason that begins \"The recipe is right:\". Then the product is worked on again.\n"
            );
        }
        if let Some(step) = self.anew {
            return format!(
                "\n**It has a test already. What that does for step {step} was mended {MENDS} times and is found wrong again.** \
                 It lies in your folder. On the product it said:\n\n    | {said}\n\nAnother agent who compared it with the \
                 product found:\n\n{wrong}\nDo not mend step {step} once more. Put aside what the test does there, and write \
                 that step anew from its words above and from the way the product's source goes: the page, what it sends, \
                 what answers. Keep the steps before it, and read those after it with the same eyes. If the test is right \
                 after all, change nothing and call `finish` with `blocked` and a reason that begins \"The test is \
                 right:\". Then the product is worked on again.\n"
            );
        }
        format!(
            "\n**It has a test already, and that test seems to be wrong, not the product.** It lies in your folder. On \
             the product it said:\n\n    | {said}\n\nWork on the product did not change that, and another agent who \
             compared the two found:\n\n{wrong}\nLook for yourself first, in the product's source and in the test. Where \
             the test asks for what an honest product does not do, mend it there and keep the rest: the steps count, \
             not what the product does today, nor what it does not have yet. Then read the steps after it with the same \
             eyes. If the test is right after all, change nothing and call `finish` with `blocked` and a reason that begins \
             \"The test is right:\". Then the product is worked on again.\n"
        )
    }
}

/// What the writer of the test for `row` is told. `others`: the outcomes whose tests it finds in
/// its folder. `goal`: what the owner wants. `begun`: the task that left a draft that was nearly good,
/// and why it was not kept.
pub(in crate::run::prove) fn for_writer(
    row: &OutcomeRow,
    place: &Place,
    others: &[String],
    goal: &str,
    (mend, begun): (Option<Mend<'_>>, Option<(&str, &str)>),
) -> String {
    let mut s = String::from(
        "You write a **test**, not the product: a program that uses the finished product from outside and says \
         which steps of the outcome below are true. The machine runs it on the real product again and again, and \
         builders, who never see it, work until it passes. So nothing may please it without doing what the outcome \
         says, and an honest product made by somebody who read only the steps and your names must pass.\n\n",
    );
    s.push_str(&outcome(row));
    if let Some(mend) = &mend {
        s.push_str(&mend.told());
    }
    if let Some((task, why)) = begun {
        s.push_str(&nearly_written(task, why, mend.is_some()));
    }
    s.push_str(&folder_told(row, place, others, goal));
    s.push_str(&rules::told(&row.id, place.machines.first().map(String::as_str)));
    if !goal.trim().is_empty() {
        let _ = write!(s, "\n### The project's goal\n\n{}\n", head(goal.trim(), GOAL_CHARS));
    }
    s
}

/// What is said of the draft that `task` left, which was not kept for the reason `why`. `mends`: it was to take the
/// place of a test that is there.
fn nearly_written(task: &str, why: &str, mends: bool) -> String {
    let what = if mends {
        format!(
            "**{task} has mended it before you, and that was not kept.** What {task} made lies in your folder in place of \
             the old test: it noticed every wrong product."
        )
    } else {
        format!(
            "**Its test is nearly written.** What {task} made lies in your folder: it noticed every wrong product, and was \
             not kept."
        )
    };
    format!(
        "\n{what} The reason:\n\n    | {}\n\nGo on from there. Mend that, keep what is right, and do not begin anew. \
         That the product does not have something yet is no fault of a test. Where the steps above say something else \
         than it does, the steps count.\n",
        why.trim().replace('\n', "\n    | ")
    )
}

/// The folder of whoever writes the test for `row`, and what lies in it to begin with.
fn folder_told(row: &OutcomeRow, place: &Place, others: &[String], goal: &str) -> String {
    let mut s = format!(
        "\n### Your folder: `{}/`\n\nWrite only there. Nothing in it gets into the product.\n\n\
         - `given/robot.py`: what the machine puts beside every test. Read it first and import it: it makes the values \
         of a run, restarts the product, prints the answers, and uses pages as a customer does.\n",
        folder(&row.id)
    );
    s.push_str(&ready::told(row));
    s.push_str(&recipe_told(place));
    if only_run(place.recipe.as_ref()) {
        s.push_str(
            "- `given/example/`: a whole test of a small library as the machine takes one, with its pretend library and a \
             recipe without `start`. If this product is a library, a command or a file that is made, begin with a copy.\n",
        );
    }
    for name in &place.machines {
        let _ = writeln!(s, "- Real machines, at the address in `${name}`: see \"A whole machine\" below.");
    }
    if !others.is_empty() {
        let _ = writeln!(
            s,
            "- `given/<outcome>/`: the tests of {}, which hold already. Do again what this one needs of them, such as \
             signing up, in the same way, and keep to their names.",
            others.join(", ")
        );
    }
    if place.brief {
        s.push_str("- `BRIEF.md`, at the root of the repository: what the owner wants, whole.\n");
    } else if shortened(goal) {
        let _ = writeln!(s, "- `{GOAL_FILE}`: the project's goal, whole.");
    }
    s
}

/// The recipe that is there, or how the first one is written.
fn recipe_told(place: &Place) -> String {
    if let Some(recipe) = &place.recipe {
        return format!(
            "- `given/recipe.json`: how the whole product is built and started today ({}). The programs of the \
             stand-ins are in `given/stand-ins/`.\n",
            programs(recipe)
        );
    }
    let first = if place.bare {
        "- There is no recipe yet, and the repository is empty: you decide how this product will be built and \
         started, and whoever builds it makes that true. Write the whole of it in `recipe.json`. Keep it open to \
         any language: its commands call scripts of the repository. Put its settings into `names` too, for \
         builders have to make the product read them:\n"
    } else {
        "- There is no recipe yet: find out from the repository how this product is built and started, and write \
         the whole of it in `recipe.json`:\n"
    };
    format!("{first}{RECIPE}")
}
