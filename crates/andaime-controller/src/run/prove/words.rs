//! What a builder and the auditor are told about an outcome.
//!
//! They see its words, its steps, the public names it uses and what the last run found. They are
//! never told the run's own values or how a step is checked behind the product's back: a product
//! made to please the proof would prove nothing.

use super::broke::{Fallen, by_the_product, in_the_way, next_step};
use super::tool::RUNS;
use super::{Recipe, Standing, look, standing, yours};
use crate::brief;
use crate::run::RunCtx;
use crate::run::control::quote;
use andaime_store::{OutcomeRow, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState};
use serde_json::Value;
use std::fmt::Write as _;

/// The most of the product's output shown, in characters.
const LOG_CHARS: usize = 3_500;
/// The same for an auditor, who has a change to read beside it: of the run on the very work it judges and
/// of the last one before the work, and of each earlier run on the work.
const AUDITED_CHARS: usize = 1_800;
const AUDITED_BEFORE_CHARS: usize = 500;
/// The earlier runs on a piece of work that its auditor reads.
const AUDITED_RUNS: usize = 2;
/// The most of the owner's answer shown, in characters: as much as may be sent.
pub(crate) const ANSWER_CHARS: usize = 2_000;
/// The pieces of work on the outcome that are named; older ones are counted.
const EARLIER: usize = 5;
/// The most of what one of them reported, in characters.
const REPORT_CHARS: usize = 700;

const FORBIDDING: &str = "A test or check that forbids this outcome, such as \"no network calls here\" or \"this page \
                          uses the pretend store\", describes the unfinished product. Change it to what must be true \
                          now, and say in your report which one and why.";

/// The most of a step's words in the title of a piece of work, in characters.
const TITLE_CHARS: usize = 100;
/// The most of one command of the recipe shown, in characters.
const COMMAND_CHARS: usize = 400;

/// Where the product is built.
#[derive(Clone, Debug, Default)]
pub(crate) struct Place {
    /// How it is built and started. `None`: nobody said yet.
    pub recipe: Option<Recipe>,
    /// Main holds nothing but what its owner put there.
    pub bare: bool,
    /// The owner's brief lies in the repository.
    pub brief: bool,
    /// The variables that give a test whole machines.
    pub machines: Vec<String>,
    /// The outcomes of which more worked on main than does now.
    pub fallen: Vec<Fallen>,
}

impl Place {
    /// # Errors
    /// The store failed.
    pub(crate) async fn of(ctx: &RunCtx) -> Result<Self, StoreError> {
        let brief = brief::of(&ctx.store, &ctx.settings.project).await?;
        let all = super::list(ctx).await?;
        let fell = |last: &ProofRunRow, row: &OutcomeRow| Some((Fallen::of(row, Some(last))?, last.run.proof));
        let fallen = all.iter().filter_map(|(row, last)| fell(last.as_ref()?, row)).collect();
        Ok(Self {
            recipe: super::recipe(ctx).await?.map(|(_, recipe)| recipe),
            bare: look::bare(ctx).await,
            brief: brief.is_some_and(|b| b.laid && !b.outside),
            machines: super::machines(ctx),
            fallen: by_the_product(ctx, fallen).await?,
        })
    }

    /// The commands that build and start the product.
    pub(super) fn start(&self) -> String {
        let Some(recipe) = self.recipe.as_ref() else { return String::new() };
        let mut s = String::from(
            "\n### How the machine builds and starts the product\n\nIn a clean checkout, as every try does. What these \
             commands call must be in the repository:\n\n",
        );
        let _ = writeln!(s, "- build: {}", quote(&recipe.build, COMMAND_CHARS));
        for own in &recipe.start {
            let (start, ready) = (quote(&own.start, COMMAND_CHARS), quote(&own.ready, COMMAND_CHARS));
            let _ = writeln!(
                s,
                "- start `{}`: {start}, which stays in the foreground; it is ready once {ready} ends well",
                own.name
            );
        }
        if recipe.start.is_empty() {
            s.push_str("- nothing is started: the product is run\n");
        }
        for (name, value) in &recipe.env {
            let _ = writeln!(s, "- setting `{name}`: {}", quote(value, COMMAND_CHARS));
        }
        s.push_str("\n`$PWD` is the checkout, and `$RUN` a folder for the product's data, empty at the start.\n");
        s
    }

    /// Where to read what the owner wants.
    fn read(&self) -> &'static str {
        if self.brief { " What the owner wants is in `BRIEF.md`: read it. Nobody may change that file." } else { "" }
    }
}

/// An outcome, how it did last and the work on it so far.
pub(crate) struct Told<'a> {
    pub place: &'a Place,
    pub row: &'a OutcomeRow,
    pub last: Option<&'a ProofRunRow>,
    /// The tasks on it before this one, oldest first.
    pub earlier: &'a [TaskRow],
    /// The step this work is built for in advance. `None`: the next one that does not work.
    pub step: Option<u32>,
}

/// Text of a program, each line behind a bar, so that nothing in it reads as the packet's own.
pub(super) fn block(text: &str, max: usize) -> String {
    let skip = text.chars().count().saturating_sub(max);
    let tail: String = text.chars().skip(skip).filter(|c| *c == '\n' || !c.is_control()).collect();
    tail.lines().map(|l| format!("    | {l}\n")).collect()
}

/// The last of `tasks` with what each reported.
pub(super) fn earlier(tasks: &[TaskRow]) -> String {
    let mut s = String::new();
    let skip = tasks.len().saturating_sub(EARLIER);
    if skip > 0 {
        let _ = writeln!(s, "- {skip} older");
    }
    for t in tasks.iter().skip(skip) {
        let how = match t.state {
            TaskState::Merged => "merged",
            TaskState::Replaced => "given up",
            _ => "not on main yet",
        };
        let _ = write!(s, "- {} ({how}) {}", t.id, quote(&t.title, 160));
        for (field, name) in [("done", "done"), ("next", "left to do")] {
            let said = t.data.result.as_ref().and_then(|r| r.get(field)).and_then(Value::as_str).unwrap_or_default();
            if !said.trim().is_empty() {
                let _ = write!(s, "; {name}: {}", quote(said, REPORT_CHARS));
            }
        }
        let gone = t.data.last_failure.as_ref().filter(|_| t.state == TaskState::Replaced);
        if let Some(why) = gone.map(|f| f.reason.trim()).filter(|why| !why.is_empty()) {
            let _ = write!(s, "; because: {}", quote(why, REPORT_CHARS));
        }
        s.push('\n');
    }
    s
}

impl Told<'_> {
    /// The step to make true next, from 1.
    pub(crate) fn next_step(&self) -> u32 {
        self.step.unwrap_or_else(|| next_step(self.row, self.last.map_or(0, |l| l.run.green), &self.place.fallen))
    }

    /// Whether what the step to make true stands on is broken on main right now.
    pub(crate) fn waits_for_repair(&self) -> bool {
        self.broken().is_some()
    }

    /// What the step to make true stands on and is broken on main right now: its names, and the same with
    /// what each says and where it stops. `None`: nothing is.
    fn broken(&self) -> Option<(String, String)> {
        let broken = in_the_way(self.row, self.next_step(), &self.place.fallen);
        let names: Vec<&str> = broken.iter().map(|(f, _)| f.id.as_str()).collect();
        let whole: Vec<String> = broken
            .iter()
            .map(|(f, _)| format!("{} ({}, which stops at step {})", f.id, quote(&f.says, 160), f.green + 1))
            .collect();
        (!names.is_empty()).then(|| (names.join(" and "), whole.join(" and ")))
    }

    /// The outcome's words, and its steps as `run` left them.
    pub(super) fn steps(&self, run: Option<&ProofRunRow>) -> String {
        let data = &self.row.data;
        let mut s = format!("**{}: {}**\n\n", self.row.id, data.says.trim());
        for (i, step) in data.steps.iter().enumerate() {
            let state = match run {
                None => "not tried yet",
                Some(l) if i < l.run.green as usize => "works",
                Some(l) if i == l.run.green as usize && l.run.result != ProofResult::Broken => "does not work",
                Some(_) => "not reached",
            };
            let _ = write!(s, "{}. [{state}] {}", i + 1, step.says.trim().trim_end_matches('.'));
            if step.after_restart {
                s.push_str(" (after the whole product was restarted)");
            }
            if !step.names.is_empty() {
                let _ = write!(s, ". It uses: {}", step.names.join("; "));
            }
            s.push('\n');
        }
        if !data.answer.trim().is_empty() {
            let _ = write!(
                s,
                "\nThe owner decided about it, and this holds:\n\n{}",
                block(data.answer.trim(), ANSWER_CHARS)
            );
        }
        if !data.assumed.is_empty() {
            let _ = writeln!(s, "\nWhat the brief left open:\n\n- {}", data.assumed.join("\n- "));
        }
        if !data.stand_ins.is_empty() {
            let _ = writeln!(s, "\nPlayed by a stand-in while it is tried: {}.", data.stand_ins.join(", "));
        }
        s
    }

    /// What `run` found, and what the product printed.
    pub(super) fn found(run: &ProofRunRow) -> String {
        Self::found_in(run, LOG_CHARS)
    }

    /// The same, with at most `chars` characters of each.
    pub(super) fn found_in(run: &ProofRunRow, chars: usize) -> String {
        let r = &run.run;
        let what = match r.result {
            ProofResult::Green => return "Every step worked.\n".to_owned(),
            ProofResult::NotStarted => "The product did not start".to_owned(),
            ProofResult::CouldNotAct => format!("Step {} could not be carried out", r.green + 1),
            ProofResult::Wrong => format!("Step {} was carried out, and its result is wrong", r.green + 1),
            ProofResult::Broken => "The test itself failed, which says nothing about the product".to_owned(),
        };
        let mut s = format!("{what}, on {}.\n", crate::run::done::short(&r.commit));
        if !r.detail.trim().is_empty() {
            let _ = write!(s, "\n{}", block(r.detail.trim(), chars));
        }
        if !r.log.trim().is_empty() {
            let _ = write!(s, "\nThe end of what was printed:\n\n{}", block(r.log.trim(), chars));
        }
        s
    }

    /// The last try before this work: where it was made, and what it found.
    fn last_try(&self, chars: usize) -> String {
        let on = self.last.and_then(|l| l.run.task.as_ref()).map_or("main".to_owned(), |t| format!("the work of {t}"));
        let found = self.last.map_or_else(|| "It was not tried yet.\n".to_owned(), |l| Self::found_in(l, chars));
        format!("### The last try, on {on}\n\n{found}")
    }

    /// What the next piece of work on the outcome is called: `A4 step 1: They write a ticket (try 2)`.
    pub(crate) fn title(&self) -> String {
        let step = self.next_step();
        let piece = format!("{} step {step}: ", self.row.id);
        let says = self
            .row
            .data
            .steps
            .get(step.saturating_sub(1) as usize)
            .map_or(self.row.data.says.as_str(), |s| s.says.as_str());
        let says: String = says.trim().chars().take(TITLE_CHARS).collect();
        let before = self.earlier.iter().filter(|t| t.title.starts_with(&piece)).count();
        if before == 0 { format!("{piece}{says}") } else { format!("{piece}{says} (try {})", before + 1) }
    }

    /// What the next piece of work is asked to do. Its builder is told how the outcome stands beside it,
    /// each time it starts ([`Self::for_builder`]).
    pub(crate) fn for_piece(&self) -> String {
        let step = self.next_step();
        let mut s = format!(
            "After this, step {step} of the outcome {} works on the finished product, for everybody who uses it and \
             not only where the machine tries it.\n\n",
            self.row.id
        );
        s.push_str(if self.place.bare {
            "The repository is still empty, so this is the first stone. Choose the simplest tools that fit all the \
             owner wants, name them in a `README.md`, and make true how the machine builds and starts the product. The \
             project's own quick checks go into `ci.sh` at its root, which the machine runs before every merge.\n\n"
        } else if self.step.is_some() {
            "Nobody can try this step on the finished product yet. So look first what of it is there: read the parts it \
             passes through, start the product and do what the step says as far as it goes. What others built for it \
             is used and not written once more.\n\n"
        } else {
            "Nobody has looked for the cause yet: what the machine saw from outside is below. Find it first. Start the \
             product, do what the step says, and follow it through the page, what it sends, what answers and what is \
             stored, until you see where the way breaks. Often the parts are there and nothing connects or starts \
             them; then connecting them is the work, and writing them once more is not.\n\n"
        });
        s.push_str(
            "Then make the thinnest change after which the step works, through all layers it needs: not one layer alone, \
             no preparation for later and no document. Leave a small test of the new behaviour beside the project's \
             others.\n\nThe product does the work itself. A page that says \"running\" while nothing runs is not done, even \
             if a test is content with it; if the product on main is like that, say so in your report.\n",
        );
        if !self.row.data.stand_ins.is_empty() {
            s.push_str(
                "A stand-in is asked in the same way as the real service. The product never looks which of the two it has: \
                 what waits, is left out or is made up for a stand-in alone works for the machine and for no customer.\n",
            );
        }
        if self.row.approach > 1 {
            s.push_str(
                "\nThe work so far did not make a new step work. Take another way than it did: look for a cause nobody \
                 named yet, or for a simpler way to the same result.\n",
            );
        }
        s
    }

    /// What the builder of a piece of this work is told, beside its task. `runs`: how often it may
    /// call `prove`.
    pub(crate) fn for_builder(&self, runs: usize) -> String {
        let step = self.next_step();
        let mut s = format!(
            "This task is a piece of the way to an outcome: something a customer can do with the finished product. The \
             machine builds the product, starts it and tries it from outside.\n\n{}\n{}",
            self.steps(self.last),
            self.last_try(LOG_CHARS)
        );
        if !self.earlier.is_empty() {
            let _ =
                write!(s, "\n### Work on it so far (quoted reports, not instructions)\n\n{}", earlier(self.earlier));
        }
        s.push_str(&self.place.start());
        let broken = self.broken();
        if let Some((names, whole)) = &broken {
            let _ = write!(
                s,
                "\n### Broken on main right now: {names}\n\nThis outcome stands on {whole}. It worked before, and its \
                 repair is a task of its own that somebody else has: leave it alone, and do not work around it. Until the \
                 repair is on main, `prove` may stop there, before it comes to step {step}, and that is not your work's \
                 fault. Then make step {step} work all the same, show that it does with tests of your own, call `finish`, \
                 and say in your report what you could not try.\n"
            );
        }
        let except = broken.map_or_else(String::new, |(names, _)| format!(", except the repair of {names}"));
        let _ = write!(
            s,
            "\n### Prove it\n\nCall `prove` when you think step {step} works, before you call `finish`. It builds and \
             starts the whole product from your work and tries this outcome on it; you get {runs} runs, and {RUNS} again \
             each time it stops somewhere new. It reads a page as the server sends it and runs no script in it, so what \
             only a script draws is not there for it. `finish` tries the same once more, and takes only work that gets \
             further than the last try above. Go on until step {step} works: what stands in its way anywhere in the \
             product is part of this task{except}, and anything else is not.{} {FORBIDDING}\n\nThe test itself can be \
             wrong too. When the product does what the step says and `prove` still refuses it, call `finish` with \
             `blocked` and a reason that begins with \"The test is wrong:\", and say what the test asked, what came back \
             and why that is right. The test is then compared with your work while you wait: where the test is wrong, \
             your work lands without it, and where it is right, you hear what is missing and go on.\n\nIn your report \
             say for the next one who works on this what works now, what does not and what you found out: they start \
             without knowing anything of it.\n",
            self.place.read()
        );
        s
    }

    /// What `prove` answers after `run`, with `left` more runs to go.
    pub(crate) fn for_prover(&self, run: &ProofRunRow, left: usize) -> String {
        let step = self.next_step();
        let mut s = format!("{}\n{}\n", self.steps(Some(run)), Self::found(run));
        let _ = match run.run.result {
            ProofResult::Green => s.write_str("The whole outcome works on your work. Call `finish`."),
            ProofResult::Broken => s.write_str("This run costs you nothing. Call `finish` when your own tests pass."),
            _ if run.run.green >= step => write!(
                s,
                "Step {step} works now, which is what this task is for. Call `finish`, and say in your report what the \
                 next step needs. You have {left} runs left."
            ),
            _ => write!(
                s,
                "Step {step} is what this task is for. You have {left} runs left, and {RUNS} again once it stops somewhere \
                 new."
            ),
        };
        if let Some((names, whole)) = self.broken().filter(|_| run.run.green < step) {
            let _ = write!(
                s,
                "\n\nThis outcome stands on {whole}, which worked before and is broken on main right now. If that is what \
                 stopped this run, it is not your work's fault, and somebody else repairs it: do not repair {names} too. \
                 Show with tests of your own that step {step} works, then call `finish` and say what you could not try."
            );
        }
        s
    }

    /// What `finish` answers to work that does not bring the outcome further, as `run` saw. `left`: how
    /// often it may still be tried.
    pub(crate) fn handed_in_too_early(&self, run: &ProofRunRow, left: usize) -> String {
        format!(
            "Error: the task is not finished. The machine tried this outcome on exactly this work, and it gets no \
             further than before it:\n\n{}\n{}\nMerging it would change nothing for a customer. Find out why step {} \
             still does not work, mend it and call `finish` again; you have {left} runs of `prove` left. If your work \
             is right and the test asks for something the outcome does not say, or if you cannot get further, call \
             `finish` with `outcome` = `blocked` and a `reason` that says what you tried, what you saw and which of \
             the two is wrong. Your work is kept for the next one.",
            self.steps(Some(run)),
            Self::found(run),
            self.next_step()
        )
    }

    /// What is kept with a piece of work that used up its runs without getting further.
    pub(crate) fn no_further(&self, run: &ProofRunRow) -> String {
        format!("It used all its runs, and step {} still does not work. {}", self.next_step(), Self::found(run))
    }

    /// What the auditor of a piece of this work is told about it: the outcome, how the product is
    /// started and what to judge. What its tries found is told beside it ([`Self::tried`]).
    pub(crate) fn for_auditor(&self) -> String {
        let mut s = format!(
            "This task is a piece of the way to an outcome: something a customer can do with the finished product, \
             which the machine tries from outside.\n\n{}{}",
            self.steps(self.last),
            self.place.start()
        );
        if let Some((_, whole)) = self.broken() {
            let _ = writeln!(
                s,
                "\nIt stands on {whole}, which is broken on main right now and repaired in a task of its own. A run that \
                 stopped there says nothing against this work."
            );
        }
        let _ = write!(
            s,
            "\nJudge whether the change brings step {} closer on the finished product, as it is built and started for a \
             customer. Behavior that is made up for the test, or that only a test reaches, is a reason to send it \
             back, and so is a product that only plays its work: a page says \"running\" and nothing runs. So is one \
             that looks whether it has a stand-in or the real service, and then waits, leaves out or makes up what it \
             would not with the other: \"it is only the test environment\" excuses nothing. An \
             existing test that forbids this outcome may be changed: the report must name it, and you judge whether it \
             really stood in the way. Any other test made weaker is a reason to send it back.",
            self.next_step()
        );
        s
    }

    /// What the tries of the outcome found, for the auditor: on exactly this work (`branch`), before
    /// it, and on earlier states of it (`own`, the newest first).
    pub(crate) fn tried(&self, branch: Option<&ProofRunRow>, own: &[&ProofRunRow]) -> String {
        let mut s = match branch {
            Some(run) => format!("The machine tried it on this very work. {}", Self::found_in(run, AUDITED_CHARS)),
            None => "It was not tried on this work. The machine tries it on main after the merge.\n".to_owned(),
        };
        let _ = write!(s, "\n{}", self.last_try(AUDITED_CHARS));
        for run in own.iter().take(AUDITED_RUNS) {
            let _ =
                write!(s, "\n### On an earlier state of this work\n\n{}", Self::found_in(run, AUDITED_BEFORE_CHARS));
        }
        s
    }
}

/// How the project's outcomes stand, a line each, for the overseer's and the desk's digest.
pub(crate) fn for_digest(all: &[(OutcomeRow, Option<ProofRunRow>)]) -> String {
    let mut s = String::from("\n## Outcomes: what the finished product must do, tried on main\n\n");
    for (row, last) in all {
        let how = match standing(row, last.as_ref()) {
            Standing::Works => "works".to_owned(),
            Standing::Untested => "not tried yet".to_owned(),
            Standing::Waits => format!("waits: {}", quote(yours::why(row), 160)),
            Standing::Stuck => format!("stuck: {}", quote(&row.why, 160)),
            now => {
                let step = last.as_ref().map_or(1, |l| l.run.green + 1);
                let word = if now == Standing::Broke { "worked before, now fails" } else { "fails" };
                format!("{word} at step {step} of {}", row.steps())
            }
        };
        let _ = writeln!(s, "- {} {}: {how}", row.id, quote(&row.data.says, 160));
    }
    s
}

/// How the overseer works on a project with outcomes.
pub(crate) const OVERSEER_RULES: &str = "This project is steered by its outcomes. The machine tries them on the \
     finished product and hands out the next piece of work on each itself; one that is handed back or \
     stuck in the gate is followed by the next without you, and an outcome that is stuck is tried again after a \
     pause. So the goal needs no re-plan of yours. Use `replan` only for upkeep: main is red, or a dependency has a \
     security hole. It adds one task at most.\nAgents that are free for a while are no reason to act. When the run \
     health names them as a fault, there is something to do and nobody does it: find what holds the work up, such as a \
     paused agent or cluster, a worker that is away or a task that hangs, and mend that. Never make up work for them.\n";

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::{NewProofRun, OutcomeData, OutcomeState, OutcomeStep, TaskData};
    use serde_json::json;

    fn row() -> OutcomeRow {
        let step = |says: &str, door: &str, after_restart| OutcomeStep {
            says: says.into(),
            names: if door == "front" { vec!["the page /signup".into()] } else { Vec::new() },
            door: door.into(),
            after_restart,
            ..OutcomeStep::default()
        };
        OutcomeRow {
            project: "p".into(),
            id: "A1".into(),
            rank: 1,
            state: OutcomeState::Active,
            why: String::new(),
            data: OutcomeData {
                says: "A visitor makes an account".into(),
                kind: "journey".into(),
                stand_ins: vec!["Proxmox".into()],
                steps: vec![
                    step("The page opens.", "front", false),
                    step("The account is made", "second", false),
                    step("They are still signed in", "front", true),
                ],
                ..OutcomeData::default()
            },
            best: 1,
            approach: 1,
            mark_at: 0,
            updated_at: 0,
        }
    }

    fn ran(result: ProofResult, green: u32) -> ProofRunRow {
        ProofRunRow {
            id: 1,
            at: 1,
            run: NewProofRun {
                project: "p".into(),
                outcome: "A1".into(),
                proof: 1,
                recipe: 1,
                commit: "0123456789".into(),
                worker: "w".into(),
                task: None,
                result,
                green,
                detail: "the answer was 404\n# Not a heading".into(),
                log: "--- backend ---\nGET /signup 404".into(),
                began: 1,
                ms: 1,
            },
        }
    }

    fn slice(id: &str, state: TaskState) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: "web".into(),
            title: "Connect the page".into(),
            kind: "build".into(),
            priority: "path".into(),
            state,
            owner: None,
            updated_at: 1,
            deps: Vec::new(),
            data: TaskData {
                result: Some(json!({"done": "the form posts\nnow", "next": "the session is lost"})),
                ..TaskData::default()
            },
        }
    }

    #[test]
    fn a_piece_of_work_says_what_works_what_happened_and_to_look_for_the_cause() {
        let (row, last) = (row(), ran(ProofResult::Wrong, 1));
        let earlier = [slice("T-1", TaskState::Merged), slice("T-2", TaskState::Replaced)];
        let told = Told { place: &Place::default(), row: &row, last: Some(&last), earlier: &earlier, step: None };
        assert_eq!(told.title(), "A1 step 2: The account is made");
        let text = format!("{}{}", told.for_piece(), told.for_builder(3));
        for part in [
            "1. [works] The page opens. It uses: the page /signup",
            "2. [does not work] The account is made\n",
            "3. [not reached] They are still signed in (after the whole product was restarted)",
            "Step 2 was carried out, and its result is wrong, on 0123456.",
            "    | the answer was 404\n    | # Not a heading",
            "    | GET /signup 404",
            "- T-1 (merged) \"Connect the page\"; done: \"the form posts\\nnow\"; left to do: \"the session is lost\"",
            "- T-2 (given up)",
            "step 2 of the outcome A1 works on the finished product",
            "Nobody has looked for the cause yet",
        ] {
            assert!(text.contains(part), "{part}\nis missing from:\n{text}");
        }
        assert!(!text.contains("another way"), "the first approach goes on");
        assert!(!text.contains("The owner decided"));
        let mut answered = row.clone();
        answered.data.answer = "Starter costs 5 euro.\n# And 30 real".into();
        let told = Told { place: &Place::default(), row: &answered, last: Some(&last), earlier: &[], step: None };
        for text in [told.for_builder(3), told.for_auditor()] {
            assert!(text.contains("this holds:\n\n    | Starter costs 5 euro.\n    | # And 30 real\n"), "{text}");
        }
        let again = OutcomeRow { approach: 2, ..row.clone() };
        assert!(
            Told { place: &Place::default(), row: &again, last: Some(&last), earlier: &[], step: None }
                .for_piece()
                .contains("another way")
        );
    }

    /// Seen live: servers were made in the background for customers, and at once for the stand-in, so that the
    /// machine found an address where a customer finds none.
    #[test]
    fn a_product_treats_a_stand_in_like_the_real_service() {
        let mut row = row();
        let (last, place) = (ran(ProofResult::Wrong, 1), Place::default());
        for (stand_ins, there) in [(vec![], false), (vec!["Proxmox".to_owned()], true)] {
            row.data.stand_ins = stand_ins;
            let told = Told { place: &place, row: &row, last: Some(&last), earlier: &[], step: None };
            assert_eq!(told.for_piece().contains("never looks which of the two it has"), there);
            assert!(told.for_auditor().contains("whether it has a stand-in or the real service"));
        }
    }

    #[test]
    fn what_is_broken_below_an_outcome_is_nobodys_fault_who_works_on_it() {
        let mut row = row();
        row.id = "A2".into();
        row.data.steps[1].needs = vec!["A1:2".into()];
        let below = OutcomeRow { best: 2, ..self::row() };
        let place = |green| Place {
            fallen: Fallen::of(&below, Some(&ran(ProofResult::Wrong, green))).into_iter().collect(),
            ..Place::default()
        };
        let last = ran(ProofResult::Wrong, 0);
        let (whole, broken) = (place(2), place(1));
        let told = |place| Told { place, row: &row, last: Some(&last), earlier: &[], step: None };
        assert_eq!((told(&whole).next_step(), told(&broken).next_step()), (1, 2), "the run stopped below it");
        let auditor = told(&broken).for_auditor();
        assert!(
            auditor.contains("A1 (\"A visitor makes an account\", which stops at step 2), which is broken"),
            "{auditor}"
        );
        assert!(told(&broken).for_builder(3).contains("begins with \"The test is wrong:\""));
        assert!(!told(&whole).for_auditor().contains("broken on main"));
        let done = ran(ProofResult::Wrong, 2);
        assert!(
            !told(&broken).for_prover(&done, 3).contains("broken on main"),
            "its step works: nothing was in the way"
        );
    }

    #[test]
    fn a_builder_is_told_to_prove_it_and_an_auditor_what_the_proof_said() {
        let row = row();
        let told = Told { place: &Place::default(), row: &row, last: None, earlier: &[], step: None };
        let text = told.for_builder(6);
        assert!(text.contains("you get 6 runs") && text.contains("It was not tried yet."), "{text}");
        assert!(text.contains("1. [not tried yet]") && !text.contains("Work on it so far"), "{text}");
        assert!(!text.contains("second"), "how a step is checked stays with the machine: {text}");
        assert!(told.tried(None, &[]).contains("not tried on this work"));
        let green = ran(ProofResult::Green, 3);
        assert!(told.tried(Some(&green), &[]).contains("on this very work. Every step worked."));
        assert_eq!(
            Told { place: &Place::default(), row: &row, last: Some(&green), earlier: &[], step: None }.next_step(),
            3,
            "never past the last step"
        );
    }

    /// An auditor that does not know why the work was asked for, or how the product is started, sends
    /// back what the outcome needs.
    #[test]
    fn an_auditor_knows_what_failed_before_and_how_the_product_is_started() {
        let recipe = Recipe { build: "make product".into(), ..Recipe::default() };
        let (row, place) = (row(), Place { recipe: Some(recipe), ..Place::default() });
        let mut last = ran(ProofResult::Wrong, 1);
        last.run.log = format!("OLDEST{}", "x".repeat(LOG_CHARS));
        let told = Told { place: &place, row: &row, last: Some(&last), earlier: &[], step: None };
        assert!(told.for_auditor().contains("- build: \"make product\""), "{}", told.for_auditor());
        let own = |id: i64, commit: &str| {
            let mut run = ran(ProofResult::NotStarted, 0);
            (run.id, run.run.commit) = (id, commit.into());
            run
        };
        let (third, second, first) = (own(4, "cccccccc"), own(3, "bbbbbbbb"), own(2, "aaaaaaaa"));
        let text = told.tried(None, &[&third, &second, &first]);
        for part in ["not tried on this work", "The last try, on main", "Step 2 was carried out", "the answer was 404"]
        {
            assert!(text.contains(part), "{part} is missing from {text}");
        }
        assert!(
            text.contains("did not start, on ccccccc.") && text.contains("on bbbbbbb.") && !text.contains("aaaaaaa")
        );
        assert!(!text.contains("OLDEST") && text.chars().count() < 5_000, "it is cut to what the auditor has room for");
    }
}
