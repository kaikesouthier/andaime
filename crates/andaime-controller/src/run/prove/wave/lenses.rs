//! The subjects of a first wave: ten that find something out and ten that plan. They are the same for
//! every kind of project. Whoever gets one fits it to the project, and takes something that matters more
//! where it does not matter.

/// One subject, and the document that is written about it.
pub(super) struct Lens {
    pub file: &'static str,
    pub title: &'static str,
    pub asks: &'static str,
    /// It plans; otherwise it finds something out.
    pub plans: bool,
}

const fn finds(file: &'static str, title: &'static str, asks: &'static str) -> Lens {
    Lens { file, title, asks, plans: false }
}

const fn plans(file: &'static str, title: &'static str, asks: &'static str) -> Lens {
    Lens { file, title, asks, plans: true }
}

/// Everything the first wave begins with, those that find out and those that plan in turn.
pub(super) const LENSES: [Lens; 20] = [
    finds(
        "docs/research/people.md",
        "Who it is for and what they expect",
        "Who uses this, or reads its results, and what for? What do they do today without it, what annoys them there, \
         and what do they take for granted? Look for their own words: reviews, forums, issue trackers. End with what \
         the first version must do for them, and what they would not miss.",
    ),
    plans(
        "docs/plan/architecture.md",
        "The parts and the borders between them",
        "Which parts does it have, what is each for, and what do they say to each other? Draw the borders so that many \
         agents can build at the same time without changing the same files: give each part its folder and what it \
         offers the others. Name the language and the frameworks with the reason, and what is bought, borrowed or \
         left out.",
    ),
    finds(
        "docs/research/others.md",
        "The best there is, and where it falls short",
        "Which products, tools or studies do this best today? Try them or read their documents. For each: what it does \
         very well, what it does badly or not at all, what it costs, how old it is. End with what this project takes \
         from them and where it has to be better.",
    ),
    plans(
        "docs/plan/data.md",
        "The data and its formats",
        "What does it keep, read and write? Give each kind of data its fields, its limits, who writes it and how long \
         it stays. Decide where it lies, how it changes from one version to the next, how it is backed up and brought \
         back, and which formats others can read.",
    ),
    finds(
        "docs/research/building-blocks.md",
        "Open source to build on",
        "Which libraries, tools, data sets and services can it stand on instead of making them itself? For each that \
         comes into question: what it does here, its licence and whether that fits, when it was last released, how \
         large it is, what is known to be wrong with it. Decide: use it, take an idea from it, or leave it.",
    ),
    plans(
        "docs/plan/interfaces.md",
        "The interfaces: commands, API and pages",
        "How is it used from outside? Write down every command with its options and exit codes, every API call with \
         what goes in and out, every page with what can be done on it: whatever this project has. Say how faults look \
         there and what stays the same between versions. Two agents must be able to build both sides from this alone.",
    ),
    finds(
        "docs/research/standards.md",
        "Standards, protocols and data formats",
        "Which standards, protocols and formats does it have to follow or read, in which version? Read the \
         specifications themselves. Note the parts that matter here, where real programs do otherwise than the text \
         says, and what others expect to be able to import and export.",
    ),
    plans(
        "docs/plan/first-slice.md",
        "The thinnest first slice and the order after it",
        "What is the smallest thing that goes all the way through and is of use to somebody? Then: in which order does \
         the rest come, what has to be there before what, and what can be built side by side? Put what is most \
         uncertain early. Name what can be left for later without harm.",
    ),
    finds(
        "docs/research/traps.md",
        "Traps and failures of such products",
        "How do products of this kind fail? Look for post-mortems, long issue threads, bug lists and complaints. For \
         each trap: what happened, why, and what would have kept it from happening. End with the ones this project has \
         to be built against from its first day.",
    ),
    plans(
        "docs/plan/tests.md",
        "How it is tested, and on what",
        "How does the project know that it works? Name the few journeys that matter most and how a program carries \
         each of them out from outside. Say what stands in for services, devices and data that are not at hand, how \
         the test bed is set up in a few minutes with one command, and what is measured again and again.",
    ),
    finds(
        "docs/research/security.md",
        "Security and abuse",
        "Who would attack or abuse this, and how? Look at what happened to others: known holes in such products and in \
         the parts it may stand on. Say what is worth most to an attacker here, what a careless user can break, and \
         what the law or the providers expect to be prevented. Rank them by how bad and how likely they are.",
    ),
    plans(
        "docs/plan/faults.md",
        "Faults, and what it says when something is wrong",
        "What can go wrong at each step, and what does the product do then: try again, stop, go on with less? Decide \
         what is said to the user in which words, what is written to the log, and how it says honestly that it does \
         not know something or did only a part. Nothing may look like success that is none.",
    ),
    finds(
        "docs/research/limits.md",
        "Speed and limits, with numbers",
        "How fast are the best at this, how much do they handle, and what does the work itself cost? Find numbers with \
         their source, or measure in your checkout and give the command. Look at the limits of services and formats \
         it depends on: rates, sizes, times, prices. End with where it will hit a wall first.",
    ),
    plans(
        "docs/plan/budgets.md",
        "Budgets for speed and size",
        "How fast must it be so that nobody waits, and how much memory, disk, traffic and money may it use? Give a \
         number for each thing a user does and for the largest case it has to bear, and say how each is measured in \
         the checks. Say what is done first when a number is not reached.",
    ),
    finds(
        "docs/research/test-data.md",
        "Test data, and how others test this",
        "Where are real examples to test with: samples, corpora, public instances, recorded answers, devices that can \
         be played by a program? For each: where it is, its licence, how large it is, what it covers and what it does \
         not. How do the best projects of this kind test themselves? What is hard to test, and how do they get around \
         it?",
    ),
    plans(
        "docs/plan/security.md",
        "The security design",
        "Who may do what, and how does the product know who it is? Decide how secrets are kept, where data from \
         outside is checked, what runs with which rights, what is recorded, and what a break-in at one place can \
         reach. Give the rules that every builder follows, each short enough to be checked.",
    ),
    finds(
        "docs/research/law.md",
        "Law, licences and terms",
        "What do the law, the licences and the terms of the services it touches say about this? Personal data, \
         copyright, what may be scanned, copied, sold or published, and what has to be shown to users. Give the \
         source and what follows for the product. Say plainly where only a lawyer can answer.",
    ),
    plans(
        "docs/plan/look-and-words.md",
        "How it looks and speaks",
        "How should it look and sound? For pages, one idea taken from the subject itself, then what all of them are \
         made of: a palette by role (ground, surface, text, muted, line, action, good, warning, bad) with measured \
         values for light and dark, the sizes of type, one scale of spaces, and every shared part with its states: \
         page frame, stack, grid, card, button, field, alert, table, menu, empty and loading. Say in which folder they \
         live and at which address one page shows them all. Then the tone, with the most important texts: the first \
         screen, a result, an error, an empty page. For a tool: what it prints, for people and for programs. For a \
         report: its form.",
    ),
    finds(
        "docs/research/feel.md",
        "How the good ones look, read and feel",
        "Look closely at the three to five best of this kind: how the first minute goes, what is on the first screen \
         or in the first output, how they name things, how they answer a mistake, how fast they feel. Say what makes \
         them pleasant, with an example each, and what looks cheap or tires people.",
    ),
    plans(
        "docs/plan/running.md",
        "Install, run, update and documents",
        "How does somebody get it, start it, keep it running and move to the next version, with how few steps? Decide \
         how it is packed, what it needs, how it is set up, how one sees that it is well, how an update goes back, \
         and which documents there are, for whom, and how they are kept true.",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ten_find_out_and_ten_plan_each_in_a_file_of_its_own() {
        let files: HashSet<&str> = LENSES.iter().map(|l| l.file).collect();
        assert_eq!((files.len(), LENSES.iter().filter(|l| l.plans).count()), (20, 10));
        for l in &LENSES {
            assert!(l.file.starts_with(if l.plans { "docs/plan/" } else { "docs/research/" }), "{}", l.file);
            assert!(!l.asks.contains("  ") && l.asks.len() < 850, "{}: {}", l.file, l.asks.len());
        }
    }
}
