//! An outcome that works, read with one question in mind that its test does not ask.
//!
//! The questions hold for any product, whatever it is made of. They are asked one after the other
//! about all outcomes, the one that hurts most when nobody asks it first.

use super::{NAMED, numbered};
use std::fmt::Write as _;

/// The most faults named in one part: more would be too much for one task.
const AT_MOST: usize = 4;
const _: () = assert!(AT_MOST <= NAMED);

/// One question.
#[derive(Debug)]
struct Lens {
    key: &'static str,
    /// What is true when nothing is found, in words that go after "A7: ".
    good: &'static str,
    asks: &'static str,
    /// How the builder shows a fault before mending it.
    show: &'static str,
    /// It is asked only where the product has pages.
    pages: bool,
}

const FAILS_FIRST: &str = "write a test into the repository, in the way the project's tests are written, that fails \
                           because of it, and see it fail";

const LENSES: [Lens; 5] = [
    Lens {
        key: "safe",
        good: "nobody gets at what is not theirs",
        asks: "Can somebody do or see here what is not theirs to do or see? Go through every way in: the pages, the \
               calls and commands behind them, the jobs. For each: who may do this, and where is that checked? Does one \
               person reach what belongs to another by changing a number or a name? What does somebody get who is signed \
               out, blocked, or has fewer rights? Does text that somebody typed end up in a page, a query, a command, a \
               file name or an address? Does a secret get into an answer, a log, an address or the repository? How often \
               may somebody try a password or a code?",
        show: FAILS_FIRST,
        pages: false,
    },
    Lens {
        key: "wrong",
        good: "what goes wrong does no harm",
        asks: "What happens when it does not go as planned? Input that is empty, malformed, huge, negative or out of \
               date. The same request twice, or two in the same moment. A service or a file it needs that is missing, \
               slow or says no. The program stopped in the middle of it. Begin with what costs money or cannot be taken \
               back. Look for what is lost, done or charged twice, left half done, or reported as done although it is \
               not.",
        show: FAILS_FIRST,
        pages: false,
    },
    Lens {
        key: "easy",
        good: "a newcomer gets through alone",
        asks: "Does somebody who sees this for the first time get through it without help? After each thing they do: do \
               they see that it worked, and what comes next? Does each error say what to do about it, in their words? \
               What do they see while it takes time, and where nothing is there yet? Is there a way back? Does it work \
               with the keyboard alone and with a screen reader? Is every text there in every language the product has, \
               and none of it wrong, internal or unfinished?",
        show: "do it as that person would, with `look` where it is a page, and note what you saw; where a test can say \
               it, write one that fails because of it",
        pages: true,
    },
    Lens {
        key: "tests",
        good: "a break in it is noticed",
        asks: "If somebody breaks this next week, does a check of the repository say so? Take its most important rules \
               one by one: who may do it, what it costs, what is refused, what is stored. For each, find the test that \
               would fail if the rule were gone. Name the rules without one, and the tests that pass whatever the \
               program does. A rule that several tests already hold is no fault.",
        show: "take the rule out of the program and see that no test complains; then write the test, see it fail, and put \
               the rule back",
        pages: false,
    },
    Lens {
        key: "quick",
        good: "it stays quick with many",
        asks: "Is it still quick with a hundred times the data, and with many people at once? Look for a query or a call \
               inside a loop, a list without pages, a search without an index, the same thing fetched again and again, \
               work that keeps somebody waiting and could be done after the answer, a page that loads what it does not \
               show, and something that waits without a limit. Say for each how many calls, rows or bytes it takes, and \
               for how much data.",
        show: "measure it with that much data, and write the numbers from before and after into your report; where a test \
               can hold it, such as one that counts the calls, write it",
        pages: false,
    },
];

/// The question about the whole, once the others are asked.
const WHOLE: Lens = Lens {
    key: "clear",
    good: "whoever works on it next finds their way",
    asks: "What will slow down everybody who works on this project next? Look at how it is laid out: a file that nearly \
           every change has to touch and that is really several, the same thing done twice in two ways, code that \
           nothing calls any more, a step of installing, starting or testing it that is not written down or not true. \
           Name what costs the most, not what you would have done differently.",
    show: "look at the last twenty changes on main (`git log --stat`) and see that it did cost them something",
    pages: false,
};

#[derive(Clone, Debug)]
pub(super) struct Part {
    /// The outcome and what it says; none for the whole.
    of: Option<(String, String)>,
    lens: &'static Lens,
}

impl Part {
    /// Every question about the outcomes `works`, the most pressing first. `pages`: the product has some.
    pub(super) fn all(works: &[(String, String)], pages: bool) -> Vec<Self> {
        let lenses = LENSES.iter().filter(|l| pages || !l.pages);
        let mut all: Vec<Self> =
            lenses.flat_map(|lens| works.iter().map(move |of| Self { of: Some(of.clone()), lens })).collect();
        if !works.is_empty() {
            all.push(Self { of: None, lens: &WHOLE });
        }
        all
    }

    fn whose(&self) -> &str {
        self.of.as_ref().map_or("The project", |(id, _)| id)
    }

    pub(super) fn name(&self) -> String {
        format!("{} {}", self.whose(), self.lens.key)
    }

    pub(super) fn title(&self) -> String {
        format!("{}: see to it that {}", self.whose(), self.lens.good)
    }

    pub(super) fn good(&self) -> (String, String) {
        (format!("{}: {}", self.whose(), self.lens.good), "The critic read it for that and found nothing.".into())
    }

    /// What it is about, for a sentence that begins with it.
    fn about(&self) -> String {
        match &self.of {
            Some((id, says)) => format!("Outcome {id} of this product works: \"{}\"", says.trim()),
            None => "The outcomes of this product work.".into(),
        }
    }

    /// What the critic is asked.
    pub(super) fn asked(&self) -> String {
        format!(
            "# One question about something that works\n\nThis is no change to merge. {} A test of the machine's own has \
             seen that on the finished product. Your workspace is the project as it is now. Find the code behind it and \
             read it with this one question in mind:\n\n> {}\n\nOpen what you need to be sure: the place where it \
             happens, who calls it, and what is checked before it gets there. What the owner decided is no fault, even \
             where others would decide otherwise: the brief and the standards hold. What another file already prevents is \
             none either, so look before you name something.\n\nCall `verdict` with `send_back` and at most {AT_MOST} \
             reasons, the worst first. Each names one fault: where it is (file and line), what somebody does or what \
             happens, step by step, what comes of it, and what should come of it instead. Name only what would hurt a \
             person who uses, runs or maintains this, and what you have followed through the code to the end. A colleague \
             will try each one, and those that cannot be shown count against you. Call it with `approve` when you find \
             nothing of that kind: that is a good answer.\n",
            self.about(),
            self.lens.asks
        )
    }

    /// What the builder is told.
    pub(super) fn told(&self, says: &[String]) -> String {
        let says = says.get(..AT_MOST).unwrap_or(says);
        let mut s = format!(
            "{} Somebody read the code behind it with one question in mind, and ran nothing:\n\n> {}\n\nSo each of these \
             is a claim:\n{}",
            self.about(),
            self.lens.asks,
            numbered(says)
        );
        let _ = write!(
            s,
            "\nTake them one after the other. First show it: {}. Then mend the cause, also where the same is done \
             elsewhere, and show that it is gone. What you cannot show is no fault: change nothing for it, and say in \
             your report what you tried. If you can show none of them, call `finish` with `outcome` = \
             `already_satisfied` and that as the `reason`.\n\nWhat works today works afterwards too, and no feature is \
             added. What the brief or the standards decide stays as it is.",
            self.lens.show
        );
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worst_question_is_asked_first_and_the_whole_last() {
        let works = [("A1".to_owned(), "People sign up.".to_owned()), ("A2".to_owned(), "They pay.".to_owned())];
        let names = |pages| Part::all(&works, pages).iter().map(Part::name).collect::<Vec<_>>();
        assert_eq!(names(true).len(), 2 * LENSES.len() + 1);
        assert_eq!(names(false)[..3], ["A1 safe", "A2 safe", "A1 wrong"]);
        assert!(!names(false).contains(&"A1 easy".to_owned()), "a product without pages");
        assert_eq!(names(true).last().unwrap(), "The project clear");
        assert!(Part::all(&[], true).is_empty(), "nothing works yet");
    }

    #[test]
    fn a_builder_shows_a_claim_before_mending_it() {
        let works = [("A1".to_owned(), "People sign up.".to_owned())];
        let part = &Part::all(&works, false)[0];
        assert_eq!(part.title(), "A1: see to it that nobody gets at what is not theirs");
        assert!(part.asked().contains("works: \"People sign up.\"") && part.asked().contains("Can somebody do or see"));
        let says: Vec<String> = (1..=6).map(|n| format!("Fault {n}")).collect();
        let told = part.told(&says);
        assert!(told.contains("\n1. Fault 1\n") && told.contains("4. Fault 4") && !told.contains("Fault 5"), "{told}");
        assert!(told.contains("First show it: write a test") && told.contains("`already_satisfied`"), "{told}");
    }
}
