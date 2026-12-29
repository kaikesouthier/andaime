//! The questions about what is finished, one row each: what is asked, of what, and where it fits.
//!
//! Those without a name are the critic's own. The others are types of agents: each looks at the whole
//! product for one thing, whatever the product is made of, and can be switched off by its key
//! (`[critic] specialists`). Some read, and some use the product ([`Hands`]).

use super::super::trial::Hands;

/// One question, or one type of agent.
#[derive(Debug)]
pub(super) struct Lens {
    /// What it is called in what is remembered: one that changes is asked anew everywhere.
    pub key: &'static str,
    /// What people call who asks it; nothing for the critic itself.
    pub name: &'static str,
    /// What is true when nothing is found, in words that go after "A7: ".
    pub good: &'static str,
    pub asks: &'static str,
    /// How the builder shows a fault before mending it, where whoever asks only reads.
    pub show: &'static str,
    /// It uses the product, in a closed copy of its own.
    pub hands: Option<Hands>,
    /// Where it has something to ask.
    pub fits: fn(Product) -> bool,
    /// The most faults named at once: more would be too much for one task.
    pub most: usize,
    /// So often is it asked while something is found. What is still said then is a matter of taste.
    pub rounds: u32,
    /// So often in a row does it use the product and find nothing, and then it is done.
    pub quiet: u32,
    /// How urgent what it finds is.
    pub priority: &'static str,
    /// The skill that says what experience knows about it.
    pub skill: Option<&'static str>,
}

/// What the questions have to know of a product.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Product {
    /// It has pages.
    pub pages: bool,
    /// The machine knows how to start it, and can do so where nothing gets out.
    pub runs: bool,
    /// It has a program that stays up and answers.
    pub served: bool,
}

/// Whether `key` is a type of agent that can be switched off.
pub(crate) fn is_type(key: &str) -> bool {
    TYPES.iter().any(|lens| lens.key == key)
}

/// Their keys, for people.
pub(crate) fn types() -> String {
    TYPES.iter().map(|lens| lens.key).collect::<Vec<_>>().join(", ")
}

/// What the critic's own questions have in common.
const OWN: Lens = Lens {
    key: "",
    name: "",
    good: "",
    asks: "",
    show: "",
    hands: None,
    fits: |_| true,
    most: 4,
    rounds: 2,
    quiet: 1,
    priority: "improve",
    skill: None,
};

/// What those have in common who use the product.
const USES: Lens = Lens {
    hands: Some(Hands { tries: 14, secs: 120, reads: true, looks: false }),
    fits: |p| p.runs,
    priority: "normal",
    ..OWN
};

const FAILS_FIRST: &str = "write a test into the repository, in the way the project's tests are written, that fails \
                           because of it, and see it fail";

/// Asked about every outcome, the one that hurts most when nobody asks it first.
pub(super) const LENSES: [Lens; 5] = [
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
        ..OWN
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
        ..OWN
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
        fits: |p| p.pages,
        ..OWN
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
        ..OWN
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
        ..OWN
    },
];

/// The question about the whole, once the others are asked.
pub(super) const WHOLE: Lens = Lens {
    key: "clear",
    good: "whoever works on it next finds their way",
    asks: "What will slow down everybody who works on this project next? Look at how it is laid out: a file that nearly \
           every change has to touch and that is really several, the same thing done twice in two ways, code that \
           nothing calls any more, a step of installing, starting or testing it that is not written down or not true. \
           Name what costs the most, not what you would have done differently.",
    show: "look at the last twenty changes on main (`git log --stat`) and see that it did cost them something",
    ..OWN
};

/// The types of agents, each for the whole product, the most pressing first.
pub(super) const TYPES: [Lens; 7] = [
    Lens {
        key: "red-team",
        name: "red team",
        good: "nobody gets at it who should not",
        asks: "You are somebody who wants what is not theirs. List every way in: pages, the calls behind them, commands, \
               files it reads, jobs. Begin where money, other people's data or commands are. Make two ordinary accounts \
               and use one against the other: other numbers and names, a right that was taken away, an invitation used \
               twice, a link after signing out. Send text that could become a command, a query, a path, an address or a \
               page. Put two harmless things together.",
        rounds: 4,
        quiet: 2,
        // Whoever gets at another person's things today is stopped before anything new is built.
        priority: "path",
        skill: Some("security"),
        ..USES
    },
    Lens {
        key: "breaker",
        name: "breaker",
        good: "a bad day does it no harm",
        asks: "Give it one bad day after the other. Stop it in the middle of a write and start it again. Send the same \
               thing twice, and twice at the same moment. Switch off each program it needs, before, during and after. \
               Give it nothing, too much, the wrong kind, the wrong order, an old date. Each time ask: what did it tell \
               the person was done, and is it?",
        hands: Some(Hands { tries: 14, secs: 300, reads: true, looks: false }),
        rounds: 4,
        quiet: 2,
        ..USES
    },
    Lens {
        key: "inspector",
        name: "inspector",
        good: "what it does really happens",
        asks: "Is what runs here the real product? For each goal do what it says, then look through a second door: the \
               file, the row, the process, the bytes that must be there if it truly happened. Look for answers made up in \
               advance, a store that forgets on restart, a program that only pretends, a goal that is true only against a \
               stand-in. That a stand-in plays an outside service here is no fault; that the product would do nothing \
               with the real one is.",
        hands: Some(Hands { tries: 10, secs: 120, reads: true, looks: false }),
        ..USES
    },
    Lens {
        key: "facts",
        name: "fact checker",
        good: "what it says about itself is true",
        asks: "Is it true what this product says about itself? Go through what people read: the README, the help, prices, \
               limits, privacy, what a button or a message says was done. Lay each sentence beside the code or the data \
               that makes it true. Look for what is false, for a documented command or setting that does not exist, for a \
               promise that nothing keeps, and for two places that say different things about one thing. Quote both \
               places, each with its file and line.",
        show: "lay the two places beside each other, or run what the text promises. The brief and what the product does \
               say which one is right: what the brief promises is made true, and what nobody asked for is taken back",
        most: 6,
        rounds: 3,
        ..OWN
    },
    Lens {
        key: "words",
        name: "copy editor",
        good: "every text reads right",
        asks: "Does every text that people get to see read right, in every language the product has? Go through all of \
               them: pages, buttons, messages, mails, the help, the README. Look for what is misspelt, unfinished or \
               internal, for a text in the wrong language or missing in one, for one thing with two names, for a sentence \
               nobody would say, and for an error that does not say what to do now. Quote each with its file and line, \
               and write how it has to read.",
        show: "read it where people meet it, with `look` where that is a page",
        most: 6,
        rounds: 3,
        skill: Some("texts"),
        ..OWN
    },
    Lens {
        key: "newcomer",
        name: "newcomer",
        good: "whoever sees it first finds their way",
        asks: "You see this product for the first time, and you are in a hurry. All you know is what its owner wrote and \
               what it shows you itself: its pages, its help, its messages. Reach each goal with that alone, and do what \
               people do wrong at first: leave a field empty, take another word, call the command with nothing behind it. \
               After each step ask: did I see that it worked, and what comes next? You found something where you had to \
               guess, where an error left you standing, or where the way ends. The first step of its script is somebody \
               who knows the way; the second meets what you met and quotes it.",
        hands: Some(Hands { tries: 12, secs: 120, reads: false, looks: true }),
        rounds: 3,
        priority: "improve",
        ..USES
    },
    Lens {
        key: "speed",
        name: "speed tester",
        good: "it stays quick when there is much of it",
        asks: "What becomes of it when there is much to do? Fill it with a hundred times what a test has, in the way \
               people fill it or straight into its store, then use what is used most. Count what no busy machine \
               changes: the queries, calls, rows and bytes of one answer, with little and with much. What grows with the \
               data though it shows the same is a finding, and so is what never ends or falls over. Seconds count only \
               where much takes ten times as long as little on the same machine and somebody waits for it. The first step \
               of the script shows it with little, the second with much, and names both numbers.",
        hands: Some(Hands { tries: 8, secs: 600, reads: true, looks: false }),
        fits: |p| p.runs && p.served,
        rounds: 1,
        priority: "improve",
        skill: Some("performance"),
        ..USES
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_question_is_one_of_its_kind_and_no_longer_than_its_task_carries() {
        let all: Vec<&Lens> = LENSES.iter().chain(&TYPES).chain([&WHOLE]).collect();
        for (n, lens) in all.iter().enumerate() {
            assert!(all[..n].iter().all(|l| l.key != lens.key), "{} twice", lens.key);
            assert!(lens.most <= super::super::NAMED && lens.rounds > 0, "{}", lens.key);
            assert!(!lens.good.is_empty() && !lens.asks.is_empty(), "{}", lens.key);
            assert!(crate::run::plan::TASK_PRIORITIES.contains(&lens.priority), "{}: {}", lens.key, lens.priority);
            if let Some(hands) = lens.hands {
                let sealed = Product { pages: true, runs: false, served: true };
                assert!(!(lens.fits)(sealed), "{} would use what cannot be started closed off", lens.key);
                assert!(
                    hands.tries > 0 && hands.secs <= crate::run::prove::proof::MAX_PROOF_SECS && lens.quiet > 0,
                    "{}",
                    lens.key
                );
            } else {
                assert!(!lens.show.is_empty(), "{}", lens.key);
            }
        }
        for lens in &TYPES {
            assert!(!lens.name.is_empty() && is_type(lens.key), "{}", lens.key);
            assert!(
                lens.skill.is_none_or(|skill| crate::run::skills::built_in().iter().any(|s| s.name == skill)),
                "{:?}",
                lens.skill
            );
        }
        assert!(!is_type("safe") && !is_type(""), "the critic's own questions are no types");
    }
}
