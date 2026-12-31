//! A checkout on a worker in which the product is built, started and tried.

use crate::run::gate::{ExecCall, GateError, GateExec, env};
use crate::run::prove::next::Case;
use crate::run::prove::script::{self, Seen, Tried};
use crate::run::prove::travel::{self, Carry};
use crate::run::prove::{MAX_PACKED_BYTES, Proof, Recipe};
use crate::run::repo::{self, REPO_TIMEOUT};
use andaime_core::ToolOutput;
use andaime_store::{OTHER_CALL, ProofResult, ProofRunRow};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Files are laid into a checkout within this, in seconds.
const LAY_SECS: u32 = 60;

/// How long it may take to write a few names into a file, in seconds.
const EQUIP_SECS: u32 = 60;

/// A checkout a product is built and tried in.
pub(in crate::run::prove) struct Site<'a> {
    pub exec: &'a dyn GateExec,
    pub cancel: &'a CancellationToken,
    pub worker: &'a str,
    pub dir: &'a str,
    /// The start of its exec ids, stable over a restart.
    pub ids: &'a str,
}

/// What came of running something against the product once.
enum Ran {
    /// What the command answered, and how the lines of the machine's own begin in it.
    Out { out: ToolOutput, mark: String },
    /// It never ran.
    Not(Seen),
}

impl Site<'_> {
    pub(in crate::run::prove) async fn ask(
        &self,
        step: &str,
        tool: &str,
        input: Value,
        timeout: Duration,
    ) -> Result<ToolOutput, GateError> {
        let call = ExecCall {
            worker: self.worker.to_owned(),
            id: format!("{}.{step}", self.ids),
            tool: tool.into(),
            input,
            cwd: (tool != "repo").then(|| self.dir.to_owned()),
            timeout,
        };
        match self.exec.exec(call.clone(), self.cancel).await {
            // What a restart cut short goes on by the same ids. A newer version may ask for something else
            // there, which is a command of its own: always the same one for the same words.
            Err(error) if error.to_string().contains(OTHER_CALL) => {
                if let Some(before) = self.exec.asked_before(&call).await
                    && travel::same_but_the_robot(&before, &call.input)
                {
                    return self.exec.exec(ExecCall { input: before, ..call }, self.cancel).await;
                }
                self.exec.abandon_prefix(&call.worker, &call.id, "its trial goes on with another command").await?;
                let words = repo::fingerprint(&format!("{} {:?} {}", call.worker, call.cwd, call.input));
                self.exec.exec(ExecCall { id: format!("{}.{words}", call.id), ..call }, self.cancel).await
            }
            answer => answer,
        }
    }

    /// Makes the checkout: `commit` and nothing else.
    pub(in crate::run::prove) async fn checkout(&self, project: &str, commit: &str) -> Result<(), GateError> {
        let input = repo::checkout_commit_input(project, self.dir, commit);
        let out = self.ask("checkout", "repo", input, REPO_TIMEOUT).await?;
        let answer = repo::repo_answer("checkout_commit", &out).map_err(GateError::Worker)?;
        if answer.get("head").and_then(Value::as_str) == Some(commit) {
            Ok(())
        } else {
            Err(GateError::Worker(format!("the checkout of {commit} answered {answer}")))
        }
    }

    /// Puts `files` into the folder `folder` of the checkout, with as many commands as they need.
    pub(in crate::run::prove) async fn lay(
        &self,
        folder: &str,
        files: BTreeMap<String, String>,
    ) -> Result<(), GateError> {
        let (mut parts, mut size) = (vec![BTreeMap::new()], 0);
        for (name, text) in files {
            let packed = script::pack(&text).len();
            if size > 0 && size + packed > MAX_PACKED_BYTES {
                parts.push(BTreeMap::new());
                size = 0;
            }
            size += packed;
            if let Some(part) = parts.last_mut() {
                part.insert(name, text);
            }
        }
        for (n, part) in parts.iter().enumerate() {
            let (input, timeout) = repo::shell_input(&script::lay_over(folder, part), LAY_SECS);
            let out = self.ask(&format!("lay.{n}"), "shell", input, timeout).await?;
            if out.is_error || out.metadata.get("exit_code").and_then(Value::as_i64).is_some_and(|code| code != 0) {
                return Err(GateError::Worker(format!(
                    "the files were not laid out: {}",
                    repo::first_line(&out.content)
                )));
            }
        }
        Ok(())
    }

    /// Builds the product. `Some`: it could not be built, which is what every proof finds.
    pub(in crate::run::prove) async fn build(&self, recipe: &Recipe) -> Result<Option<Seen>, GateError> {
        self.equip(recipe).await?;
        let mark = repo::fingerprint(self.dir);
        let (input, timeout) = repo::shell_input(&script::build(recipe, &mark), recipe.build_secs);
        let out = self.ask("build", "shell", input, timeout).await?;
        if let Some(seen) = without_tools(&out)? {
            return Ok(Some(seen));
        }
        script::read_build(&out, &mark, recipe.build_secs).map_err(GateError::Worker)
    }

    /// Has the checkout declare the packages that only the tests need as well: the worker installs what is
    /// declared before the next command, and says there what cannot be had. Asked again it changes nothing.
    async fn equip(&self, recipe: &Recipe) -> Result<(), GateError> {
        if !recipe.packages.is_empty() {
            let command = script::declare(&recipe.packages);
            let (input, timeout) = repo::shell_input(&command, EQUIP_SECS);
            self.ask(&format!("packages.{}", repo::fingerprint(&command)), "shell", input, timeout).await?;
        }
        Ok(())
    }

    /// Starts the built product and tries `outcome`, which has `steps` steps. `turn` tells one
    /// try from the next in the same checkout.
    pub(in crate::run::prove) async fn prove(
        &self,
        recipe: &Recipe,
        what: (&str, &Proof, u32),
        turn: u32,
    ) -> Result<Seen, GateError> {
        // Its own files were hardly there before, and those of the recipe were, for another outcome.
        self.carrying(recipe, what, turn, Carry { own: turn == 1, ..Carry::default() }).await
    }

    /// The same for the first try in a new checkout, whose sandbox has no files yet.
    pub(in crate::run::prove) async fn prove_first(
        &self,
        recipe: &Recipe,
        what: (&str, &Proof, u32),
    ) -> Result<Seen, GateError> {
        self.carrying(recipe, what, 1, Carry { own: true, shared: true, ..Carry::default() }).await
    }

    /// Starts the built product and runs `proof` against it, which may be any script: what it printed is what
    /// counts. `turn` tells one try from the next in the same checkout, whose first one is 1.
    pub(in crate::run::prove) async fn attempt(
        &self,
        recipe: &Recipe,
        what: (&str, &Proof),
        turn: u32,
    ) -> Result<Tried, GateError> {
        let carry = Carry { own: true, shared: turn == 1, ..Carry::default() };
        match self.ran(recipe, what, turn, carry, script::BRING_HOME).await? {
            Ran::Out { out, mark } => script::read_try(&out, &mark).map_err(GateError::Worker),
            Ran::Not(seen) => Ok(Tried::down(seen)),
        }
    }

    async fn carrying(
        &self,
        recipe: &Recipe,
        (outcome, proof, steps): (&str, &Proof, u32),
        turn: u32,
        carry: Carry,
    ) -> Result<Seen, GateError> {
        match self.ran(recipe, (outcome, proof), turn, carry, "").await? {
            Ran::Out { out, mark } => {
                let seen = script::read_proof(&out, &mark, steps).map_err(GateError::Worker)?;
                Ok(seen.with_ended(&proof.through))
            }
            Ran::Not(seen) => Ok(seen),
        }
    }

    /// Runs it with the files that `carry` says, and once more with those that were not there. `before`: what the
    /// command begins with.
    async fn ran(
        &self,
        recipe: &Recipe,
        (outcome, proof): (&str, &Proof),
        turn: u32,
        mut carry: Carry,
        before: &str,
    ) -> Result<Ran, GateError> {
        self.equip(recipe).await?;
        let mark = repo::fingerprint(self.dir);
        let seed = repo::fingerprint(&format!("{} {outcome} {turn}", self.dir));
        let secs = script::prove_secs(recipe, proof);
        carry.keeps = self.exec.sandboxed(self.worker, self.dir);
        // An id names one command for ever, and these differ.
        let ends: &[&str] = if carry.keeps { &[".kept", ".laid"] } else { &[""] };
        for end in ends {
            let command = format!("{before}{}", script::prove(recipe, proof, &carry, &mark, &seed));
            let (input, timeout) = repo::shell_input(&command, secs);
            let out = self.ask(&format!("{outcome}.{turn}{end}"), "shell", input, timeout).await?;
            if let Some(seen) = without_tools(&out)? {
                return Ok(Ran::Not(seen));
            }
            match travel::lacking(&out, &mark) {
                Some(lacking) => carry.lacking = lacking,
                None => return Ok(Ran::Out { out, mark }),
            }
        }
        Err(GateError::Worker("the files of a test did not stay where they were laid".to_owned()))
    }
}

impl Site<'_> {
    /// Tries an outcome on main, as often as it takes to believe the answer.
    pub(in crate::run::prove) async fn tried(
        &self,
        recipe: &Recipe,
        version: u32,
        case: &Case,
    ) -> Result<Seen, GateError> {
        let what = (case.row.id.as_str(), &case.proof, case.row.steps());
        let first = self.prove(recipe, what, 1).await?;
        // Worse than the last time, or no answer at all: that is looked at twice.
        let before = case.last.as_ref().map_or(0, |l| l.run.green);
        let seen = if first.result == ProofResult::Broken || first.green < before {
            let again = self.prove(recipe, what, 2).await?;
            let further = again.green > first.green && again.result != ProofResult::Broken;
            Seen { chance: further.then(|| Box::new(first)), ..again }
        } else {
            first
        };
        // It works for the first time, as this test and this recipe say it.
        let known = |l: &ProofRunRow| {
            l.run.result == ProofResult::Green && l.run.proof == case.version && l.run.recipe == version
        };
        if seen.result == ProofResult::Green && !case.last.as_ref().is_some_and(known) {
            return Ok(self.unplugged(recipe, what, 3, &seen).await?.unwrap_or(seen));
        }
        Ok(seen)
    }

    /// Tries an outcome that works once more without each program it says it goes through. `Some`:
    /// it works all the same, so what the customer sees comes from somewhere else. `turn` is the
    /// first that was not used yet, and `with` what was seen while all of them ran.
    pub(in crate::run::prove) async fn unplugged(
        &self,
        recipe: &Recipe,
        what: (&str, &Proof, u32),
        turn: u32,
        with: &Seen,
    ) -> Result<Option<Seen>, GateError> {
        for (turn, name) in (turn..).zip(&what.1.through) {
            let seen = self.prove(&recipe.without(name), what, turn).await?;
            if seen.result == ProofResult::Green {
                let detail = if seen.instead {
                    format!(
                        "Every step passes although `{name}` is switched off, and something that the product starts \
                         answers at its address in its place. Look at what `start` runs. Where that is a copy of a \
                         service outside, with data of its own, the product only pretends: a customer would see the \
                         copy and never the real service. It goes from the start, whoever put it there, and the \
                         product asks the address it is given. The test is not wrong because of it. It is wrong only \
                         where the product is meant to be what `{name}` plays, such as its own game server: then call \
                         `finish` with `blocked` and say that."
                    )
                } else {
                    format!(
                        "Every step passes although `{name}` is switched off, and nothing answers at its address. So \
                         what the customer sees does not come from `{name}`, as it has to: something in between only \
                         pretends. A product that asks whether `{name}` is there pretends too. If the product itself \
                         starts what `{name}` plays, no honest one has a reason to ask it: then the test is wrong, so \
                         call `finish` with `blocked` and say that."
                    )
                };
                let detail = detail + &with.asked_of(name);
                return Ok(Some(Seen {
                    green: what.2.saturating_sub(1),
                    ..Seen::none(ProofResult::Wrong, detail, seen.log)
                }));
            }
        }
        Ok(None)
    }
}

/// What it means that the checkout's declared tools could not be had: the product's fault when
/// it declares them wrongly.
fn without_tools(out: &ToolOutput) -> Result<Option<Seen>, GateError> {
    match env::no_tools(out) {
        None => Ok(None),
        Some(env::NoTools::Unavailable(why)) => Err(GateError::Worker(repo::first_line(&why))),
        Some(env::NoTools::Invalid(why)) => {
            let detail = format!("The tools the repository declares cannot be installed: {}", repo::first_line(&why));
            Ok(Some(Seen::none(ProofResult::NotStarted, detail, why)))
        }
    }
}
