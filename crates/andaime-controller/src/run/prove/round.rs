//! Rounds: the proofs run on main, one after another in one clean checkout.
//!
//! A round is kept in the store before anything of it is asked for, so after a restart the same
//! calls are asked for again and the worker's journal answers those that ran. Only a worker that
//! went away or gave no answer makes a new round.

use super::apart;
use super::doubt::Looking;
use super::left;
use super::look;
use super::next::{Case, has_what_it_needs};
use super::script::{self, Seen};
use super::shaky;
use super::took;
use super::travel::{self, Carry};
use super::write::pieces;
use super::{MAX_PACKED_BYTES, Proof, Recipe, Standing, Tally, standing};
use crate::git::MAIN;
use crate::run::done::{is_done, short};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{ExecCall, GateError, GateExec, env};
use crate::run::repo::{self, REPO_TIMEOUT};
use crate::run::{RunCtx, RunEvent, run_paused, wait_while_paused};
use andaime_core::ToolOutput;
use andaime_store::{
    Level, NewEvent, NewProofRun, OTHER_CALL, OutcomeState, ProofResult, ProofRunRow, Store, StoreError, TaskRow,
    TaskState, now_ms,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// How often the prover looks.
const LOOK: Duration = Duration::from_secs(15);
/// Main moves often; it is proven again at most this often, unless work on an outcome landed.
const EVERY_MS: i64 = 10 * 60_000;
/// A round starts no further proof after this long. The next round goes on with the oldest.
const ROUND_MS: i64 = 25 * 60_000;
/// After a round that could not run: this long for each failure in a row.
const PAUSE: Duration = Duration::from_secs(60);
/// Files are laid into a checkout within this, in seconds.
const LAY_SECS: u32 = 60;
/// So many rounds in a row that could not run, and the owner is told.
const TELL_AFTER: u32 = 3;

/// The round that runs now, as the store keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Round {
    pub commit: String,
    pub worker: String,
    pub dir: String,
    /// The start of its exec ids.
    pub(super) ids: String,
    pub(super) recipe: u32,
    pub since: i64,
    /// The outcome tried now, and since when.
    pub now: Option<(String, i64)>,
}

/// What the prover remembers over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Memory {
    /// Where main was when it looked last.
    pub main: String,
    /// When the last round started.
    last: i64,
    pub round: Option<Round>,
    /// Nothing can be done about what does not work, and that was said.
    rests: bool,
}

fn key(run_id: i64) -> String {
    format!("prove.{run_id}")
}

/// The key of the owner's wish to have the outcomes tried now.
fn asked_key(run_id: i64) -> String {
    format!("prove.asked.{run_id}")
}

/// Has the outcomes tried at once instead of when main moves next.
///
/// # Errors
/// The store failed.
pub(crate) async fn ask_now(ctx: &RunCtx) -> Result<(), StoreError> {
    ctx.store.set_meta(&asked_key(ctx.run_id), "1").await
}

/// What every outcome finds while main holds nothing but the brief and documents.
/// How long it may take to write a few names into a file, in seconds.
const EQUIP_SECS: u32 = 60;
pub(super) const NOTHING_THERE: &str = "Nothing of the product is on main yet.";

/// What the prover of a run does now.
///
/// # Errors
/// The store failed.
pub(crate) async fn memory(store: &Store, run_id: i64) -> Result<Memory, StoreError> {
    let text = store.meta(&key(run_id)).await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
}

/// A checkout a product is built and tried in.
pub(super) struct Site<'a> {
    pub exec: &'a dyn GateExec,
    pub cancel: &'a CancellationToken,
    pub worker: &'a str,
    pub dir: &'a str,
    /// The start of its exec ids, stable over a restart.
    pub ids: &'a str,
}

impl Site<'_> {
    pub(super) async fn ask(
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
    pub(super) async fn checkout(&self, project: &str, commit: &str) -> Result<(), GateError> {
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
    pub(super) async fn lay(&self, folder: &str, files: BTreeMap<String, String>) -> Result<(), GateError> {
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
    pub(super) async fn build(&self, recipe: &Recipe) -> Result<Option<Seen>, GateError> {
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
    pub(super) async fn prove(&self, recipe: &Recipe, what: (&str, &Proof, u32), turn: u32) -> Result<Seen, GateError> {
        // Its own files were hardly there before, and those of the recipe were, for another outcome.
        self.carrying(recipe, what, turn, Carry { own: turn == 1, ..Carry::default() }).await
    }

    /// The same for the first try in a new checkout, whose sandbox has no files yet.
    pub(super) async fn prove_first(&self, recipe: &Recipe, what: (&str, &Proof, u32)) -> Result<Seen, GateError> {
        self.carrying(recipe, what, 1, Carry { own: true, shared: true, ..Carry::default() }).await
    }

    /// Tries it with the files that `carry` says, and once more with those that were not there.
    async fn carrying(
        &self,
        recipe: &Recipe,
        (outcome, proof, steps): (&str, &Proof, u32),
        turn: u32,
        mut carry: Carry,
    ) -> Result<Seen, GateError> {
        self.equip(recipe).await?;
        let mark = repo::fingerprint(self.dir);
        let seed = repo::fingerprint(&format!("{} {outcome} {turn}", self.dir));
        let secs = script::prove_secs(recipe, proof);
        carry.keeps = self.exec.sandboxed(self.worker, self.dir);
        // An id names one command for ever, and these differ.
        let ends: &[&str] = if carry.keeps { &[".kept", ".laid"] } else { &[""] };
        for end in ends {
            let (input, timeout) = repo::shell_input(&script::prove(recipe, proof, &carry, &mark, &seed), secs);
            let out = self.ask(&format!("{outcome}.{turn}{end}"), "shell", input, timeout).await?;
            if let Some(seen) = without_tools(&out)? {
                return Ok(seen);
            }
            match travel::lacking(&out, &mark) {
                Some(lacking) => carry.lacking = lacking,
                None => return script::read_proof(&out, &mark, steps).map_err(GateError::Worker),
            }
        }
        Err(GateError::Worker("the files of a test did not stay where they were laid".to_owned()))
    }
}

impl Site<'_> {
    /// Tries an outcome on main, as often as it takes to believe the answer.
    pub(super) async fn tried(&self, recipe: &Recipe, version: u32, case: &Case) -> Result<Seen, GateError> {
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
            return Ok(self.unplugged(recipe, what, 3).await?.unwrap_or(seen));
        }
        Ok(seen)
    }

    /// Tries an outcome that works once more without each program it says it goes through. `Some`:
    /// it works all the same, so what the customer sees comes from somewhere else. `turn` is the
    /// first that was not used yet.
    pub(super) async fn unplugged(
        &self,
        recipe: &Recipe,
        what: (&str, &Proof, u32),
        turn: u32,
    ) -> Result<Option<Seen>, GateError> {
        for (turn, name) in (turn..).zip(&what.1.through) {
            let seen = self.prove(&recipe.without(name), what, turn).await?;
            if seen.result == ProofResult::Green {
                let detail = format!(
                    "Every step passes although `{name}` is switched off. So what the customer sees does not come from \
                     `{name}`, as it has to: something in between only pretends. A product that asks whether \
                     `{name}` is there pretends too. If the product itself starts what `{name}` plays, no honest one \
                     has a reason to ask it: then the test is wrong, so call `finish` with `blocked` and say that."
                );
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

/// Whether the outcomes are to be tried now on `main`. `landed`: work on one of them landed
/// since the last round started.
fn due(cases: &[Case], recipe: u32, main: &str, last_round: i64, landed: bool, now: i64) -> bool {
    let current = |c: &Case, l: &ProofRunRow| l.run.proof == c.version && l.run.recipe == recipe;
    if cases.iter().any(|c| !c.last.as_ref().is_some_and(|l| current(c, l))) {
        return true;
    }
    let behind = cases.iter().any(|c| c.last.as_ref().is_some_and(|l| l.run.commit != main));
    behind && (landed || now.saturating_sub(last_round) >= EVERY_MS)
}

/// The order of a round: first what somebody waits for, the outcomes on which work `landed`, then what does
/// not work, then the rest. In each of them what was not looked at for the longest comes first, so that
/// those at the end have their turn too where a round is too short for all, and then the rank decides.
pub(super) fn order(cases: &mut [Case], landed: &HashSet<String>) {
    cases.sort_by_key(|c| {
        let works = c.last.as_ref().is_some_and(|l| l.run.result == ProofResult::Green);
        let at = c.last.as_ref().map_or(0, |l| l.at);
        (!landed.contains(&c.row.id), works, at, c.row.rank)
    });
}

/// Where work `landed` on an outcome that worked once, all others that worked and do not now wait for the same
/// repair, or may.
///
/// Seen live: one line broke 21 outcomes, and after its repair the round began with those that never worked. For half
/// an hour the machine took the product for dead, and nothing of what worked in it was protected.
fn with_what_broke(cases: &[Case], landed: &mut HashSet<String>) {
    let broke = |c: &&Case| c.worked() && c.fallen().is_some();
    if cases.iter().filter(broke).any(|c| landed.contains(&c.row.id)) {
        landed.extend(cases.iter().filter(broke).map(|c| c.row.id.clone()));
    }
}

/// Whether nothing could be tried, for the product or one of its stand-ins did not start.
fn did_not_start(result: ProofResult, detail: &str) -> bool {
    result == ProofResult::NotStarted || detail.starts_with(script::STAND_IN)
}

/// What does not start keeps every outcome from being tried, and each try waits for it. Once two in a row
/// found the same, the others take that answer.
#[derive(Default)]
struct Down {
    seen: Option<Seen>,
    again: bool,
}

impl Down {
    fn saw(&mut self, seen: &Seen) {
        let down = did_not_start(seen.result, &seen.detail);
        self.again = down && self.seen.as_ref().is_some_and(|s| s.detail == seen.detail);
        self.seen = down.then(|| seen.clone());
    }

    fn known(&self) -> Option<&Seen> {
        self.seen.as_ref().filter(|_| self.again)
    }
}

/// Proves a run's outcomes and hands out the work they need, until the run ends.
pub async fn run_prover(ctx: RunCtx, exec: Arc<dyn GateExec>) {
    let mut events = ctx.events.subscribe();
    let mut prover = Prover::new(ctx, exec);
    loop {
        if is_done(&prover.ctx).await || !wait_while_paused(&prover.ctx, &mut events).await {
            return;
        }
        if let Err(error) = prover.look().await {
            tracing::warn!(%error, "the outcomes could not be looked at");
        }
        tokio::select! {
            () = prover.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(LOOK) => {}
        }
    }
}

/// How long the prover lets something be before it does more about it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Patience {
    /// A paused piece of work that other outcomes wait for, in milliseconds. Whatever takes up paused work
    /// had its turn by then.
    pub paused: i64,
    /// The same for one that a builder is at.
    pub slow: i64,
    /// All that is not part of a round, while one goes on.
    pub round: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self { paused: 10 * 60_000, slow: 60 * 60_000, round: Duration::from_secs(60) }
    }
}

pub(super) struct Prover {
    pub ctx: RunCtx,
    pub exec: Arc<dyn GateExec>,
    pub patience: Patience,
    /// Rounds in a row that could not run.
    failures: u32,
    not_before: Instant,
    /// The tests the auditor compares with the product now, by their outcome.
    pub looking: HashMap<String, Looking>,
}

/// The workers that can take a checkout of main, the least busy first.
pub(super) fn idle_first(ctx: &RunCtx, exec: &dyn GateExec) -> Vec<String> {
    let away = &ctx.settings.exclude_workers;
    let mut online: Vec<String> = exec.workers().into_iter().filter(|w| !away.contains(w) && exec.stays(w)).collect();
    online.sort_by_cached_key(|w| {
        let load = exec.worker_capacity(w).map_or(0, |c| c.running * 100 / c.capacity.max(1));
        let info = exec.worker_info(w).unwrap_or_default();
        (info.strained || info.short_of_disk, info.pressure / 50, load, w.clone())
    });
    online
}

/// The least busy worker that can take a checkout of main.
pub(super) fn least_busy(ctx: &RunCtx, exec: &dyn GateExec) -> Result<String, GateError> {
    idle_first(ctx, exec).into_iter().next().ok_or(GateError::NoWorker)
}

/// A round's commit on another worker.
struct Elsewhere {
    round: Round,
    /// Whether it was built there: `None` where the worker gave no answer.
    built: Option<Result<(), Seen>>,
    /// What does not start there either.
    down: Down,
}

impl Prover {
    pub(super) fn new(ctx: RunCtx, exec: Arc<dyn GateExec>) -> Self {
        let patience = Patience::default();
        Self { ctx, exec, patience, failures: 0, not_before: Instant::now(), looking: HashMap::new() }
    }

    /// The outcomes that can be tried, in order.
    pub(super) async fn cases(&self) -> Result<Vec<Case>, StoreError> {
        let mut cases = Vec::new();
        for (row, last) in super::list(&self.ctx).await? {
            if let Some((version, proof)) = super::proof(&self.ctx, &row.id).await? {
                cases.push(Case { row, last, version, proof });
            }
        }
        Ok(cases)
    }

    /// Has the brief read and the tests written that are missing, tries the outcomes when they are
    /// due, then sees to those that do not work, and last to those that were given up. Until the first
    /// wave has a plan, nothing new is begun on an outcome.
    pub(super) async fn look(&mut self) -> Result<(), GateError> {
        self.read_brief().await?;
        self.take_off().await?;
        let waits = Box::pin(self.wave()).await?;
        self.clear_cards().await?;
        shaky::mend(&self.ctx, now_ms()).await?;
        if waits {
            return Box::pin(self.on_main(false)).await.map(drop);
        }
        let writing = self.write().await?;
        let tried = Box::pin(self.on_main(true)).await?;
        let again = self.take_up().await?;
        let Some((mut memory, rests)) = tried else { return Ok(()) };
        let rests = rests && !writing && !again;
        if rests != memory.rests {
            memory.rests = rests;
            self.keep(&memory).await?;
            if rests {
                self.say_rest().await?;
            }
        }
        Ok(())
    }

    /// Tries the outcomes on main when they are due, and hands out what those that do not work need, if
    /// they are to be worked on (`go`). Returns whether nothing can be done about any of them; `None`
    /// while there is nothing to try.
    async fn on_main(&mut self, go: bool) -> Result<Option<(Memory, bool)>, GateError> {
        let mut cases = self.cases().await?;
        if cases.is_empty() {
            return Ok(None);
        }
        let Some((version, recipe)) = super::recipe(&self.ctx).await? else { return Ok(None) };
        // Taken before main is read: what lands after this is not in what is tried.
        let since = now_ms();
        let Some(main) = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await? else { return Ok(None) };
        let mut memory = memory(&self.ctx.store, self.ctx.run_id).await?;
        if memory.main != main {
            memory.main.clone_from(&main);
            self.keep(&memory).await?;
        }
        // Those that make machines are tried beside the rounds, by `run_apart`, and so is what somebody waits for.
        let (machines, beside) = (super::machines(&self.ctx), apart::under_way(&self.ctx).await?);
        let ours = |c: &&Case| !c.proof.makes_machines(&machines) && !beside.contains_key(&c.row.id);
        let mut here: Vec<Case> = cases.iter().filter(ours).cloned().collect();
        if Instant::now() >= self.not_before && !here.is_empty() {
            let asked = self.ctx.store.meta(&asked_key(self.ctx.run_id)).await?.is_some();
            let mut landed = self.landed(&cases).await?;
            landed.retain(|id| here.iter().any(|c| c.row.id == *id));
            let due = asked || due(&here, version, &main, memory.last, !landed.is_empty(), now_ms());
            if due || memory.round.is_some() {
                with_what_broke(&here, &mut landed);
                order(&mut here, &landed);
                let done = self.round(&mut memory, (&main, since), (version, &recipe), (&here, go)).await;
                self.after(&mut memory, done, asked).await?;
                cases = self.cases().await?;
            }
        }
        let rests = go && self.next(&cases, version, &main).await?;
        Ok(Some((memory, rests)))
    }

    /// Says once that no outcome is worked on, and what each of those that do not work waits for.
    async fn say_rest(&self) -> Result<(), StoreError> {
        let all = super::list(&self.ctx).await?;
        let works = |last: Option<&ProofRunRow>, row| standing(row, last) == Standing::Works;
        if all.iter().all(|(row, last)| row.data.is_approval() || works(last.as_ref(), row)) {
            return Ok(()); // the merge gate ends the run
        }
        let mut detail = String::new();
        for (row, last) in &all {
            let why = match standing(row, last.as_ref()) {
                Standing::Works => continue,
                Standing::Stuck => "stuck, and tried again after a pause",
                Standing::Waits => "waits for you",
                Standing::Untested => "has no test yet",
                Standing::Broke | Standing::ToDo => "needs one of the others first, or its test has to be mended",
            };
            detail += &format!("{}: {why}. {}\n", row.id, row.data.says);
        }
        let title = format!("Nothing is worked on for now: {}", Tally::of(&all));
        self.tell(Level::Warn, "", title, detail).await;
        Ok(())
    }

    /// The outcomes on which work landed since they were tried last. What was built in advance shows nothing
    /// before the outcome has what it needs.
    pub(super) async fn landed(&self, cases: &[Case]) -> Result<HashSet<String>, StoreError> {
        let mut landed = HashSet::new();
        for c in cases {
            let tasks = pieces(self.ctx.store.outcome_tasks(self.ctx.run_id, &c.row.id).await?);
            let (since, ready) = (c.last.as_ref().map_or(0, |l| l.run.began), has_what_it_needs(&c.row, cases));
            let new = |t: &TaskRow| t.state == TaskState::Merged && t.updated_at > since;
            if tasks.iter().any(|t| new(t) && (ready || !t.data.in_advance)) {
                landed.insert(c.row.id.clone());
            }
        }
        Ok(landed)
    }

    /// All that is no part of a round, while one goes on: tests are begun, and work is handed out on what the
    /// outcomes showed so far. A round takes up to half an hour.
    async fn meanwhile(&mut self) -> Result<(), GateError> {
        self.take_off().await?;
        self.write().await?;
        let cases = self.cases().await?;
        let Some((recipe, _)) = super::recipe(&self.ctx).await? else { return Ok(()) };
        let Some(main) = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await? else { return Ok(()) };
        self.next(&cases, recipe, &main).await?;
        Ok(())
    }

    async fn keep(&self, memory: &Memory) -> Result<(), StoreError> {
        let text = serde_json::to_string(memory).map_err(|_| StoreError::Encode("the prover's round"))?;
        self.ctx.store.set_meta(&key(self.ctx.run_id), &text).await?;
        // The panel shows what is tried now.
        self.ctx.emit(RunEvent::Run);
        Ok(())
    }

    async fn round(
        &mut self,
        memory: &mut Memory,
        (main, since): (&str, i64),
        (version, recipe): (u32, &Recipe),
        cases: (&[Case], bool),
    ) -> Result<(), GateError> {
        let project = self.ctx.settings.project.clone();
        let stands = |r: &Round| r.recipe == version && self.exec.workers().contains(&r.worker);
        let mut round = match memory.round.take() {
            Some(round) if stands(&round) => round,
            old => {
                if let Some(old) = old {
                    enqueue_dir_clean(&self.ctx, &old.worker, &old.dir).await?;
                }
                let ulid = repo::new_ulid();
                memory.last = since;
                Round {
                    commit: main.to_owned(),
                    worker: least_busy(&self.ctx, self.exec.as_ref())?,
                    dir: repo::settle_dir(&project, self.ctx.run_id, 0, &ulid),
                    ids: format!("prove.{}.{ulid}", self.ctx.run_id),
                    recipe: version,
                    since,
                    now: None,
                }
            }
        };
        let mut elsewhere = None;
        let done = self.tried_all(memory, &mut round, recipe, cases, &mut elsewhere).await;
        if let Some(Elsewhere { round, .. }) = elsewhere {
            enqueue_dir_clean(&self.ctx, &round.worker, &round.dir).await?;
        }
        done
    }

    /// Tries the outcomes `cases` in `round`, in their order. `go`: they are to be worked on, which does not
    /// wait for the end of the round. `elsewhere`: the checkout on another worker, once one is asked.
    async fn tried_all(
        &mut self,
        memory: &mut Memory,
        round: &mut Round,
        recipe: &Recipe,
        (cases, go): (&[Case], bool),
        elsewhere: &mut Option<Elsewhere>,
    ) -> Result<(), GateError> {
        let project = self.ctx.settings.project.clone();
        memory.round = Some(round.clone());
        self.keep(memory).await?;
        let _kept = self.exec.keep(&round.worker);
        tracing::info!(commit = %short(&round.commit), worker = %round.worker, "the outcomes are tried on main");
        let exec = Arc::clone(&self.exec);
        let cancel = self.ctx.shutdown.clone();
        let at = round.clone();
        let site = Site { exec: exec.as_ref(), cancel: &cancel, worker: &at.worker, dir: &at.dir, ids: &at.ids };
        // Before anything is built, a try finds no fault in the product and none in the test. A test that
        // falls over there would be mended for nothing, and one that passes there says nothing either.
        let unbuilt = if look::bare(&self.ctx).await {
            // What is said to have worked did so with a stand-in alone, or is gone.
            self.ctx.store.outcomes_begin_anew(&project).await?;
            Some(Seen::none(ProofResult::NotStarted, NOTHING_THERE.to_owned(), String::new()))
        } else {
            site.checkout(&project, &at.commit).await?;
            site.build(recipe).await?
        };
        // One that cannot be tried does not keep the others from it; two in a row are the worker's fault.
        let mut failed = None;
        let mut in_a_row = false;
        let (mut down, mut before) = (Down::default(), Instant::now());
        // Whether others were tried in this checkout before.
        let mut others = false;
        for case in cases {
            if case.last.as_ref().is_some_and(|l| l.run.began == at.since) {
                others = true;
                continue; // it was tried before the restart
            }
            if self.tried_beside(&case.row.id, at.since).await? {
                continue; // on a main at least as new
            }
            if now_ms().saturating_sub(at.since) > ROUND_MS || run_paused(&self.ctx).await {
                break;
            }
            if go && before.elapsed() >= self.patience.round {
                Box::pin(self.meanwhile()).await?;
                before = Instant::now();
            }
            let began = Instant::now();
            round.now = Some((case.row.id.clone(), now_ms()));
            memory.round = Some(round.clone());
            self.keep(memory).await?;
            let seen = if let Some(seen) = unbuilt.as_ref().or(down.known()) {
                Ok(seen.clone())
            } else {
                let mut tried = Box::pin(site.tried(recipe, at.recipe, case));
                loop {
                    tokio::select! {
                        biased;
                        seen = &mut tried => break seen,
                        // One test can take ten minutes, and nobody is to wait for work as long.
                        () = tokio::time::sleep(self.patience.round), if go => {
                            if let Err(error) = Box::pin(self.meanwhile()).await {
                                tracing::warn!(%error, "no work could be handed out while an outcome is tried");
                            }
                            before = Instant::now();
                        }
                    }
                }
            };
            if let Ok(seen) = &seen {
                down.saw(seen);
            }
            let (worker, seen) = match seen {
                Ok(seen) => self.believed((case, others), &at, recipe, seen, elsewhere).await?,
                Err(GateError::Worker(why)) if !in_a_row => {
                    tracing::warn!(outcome = %case.row.id, %why, "an outcome could not be tried on main");
                    failed = Some(GateError::Worker(why));
                    in_a_row = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            in_a_row = false;
            others = true;
            let ms = i64::try_from(began.elapsed().as_millis()).unwrap_or(i64::MAX);
            self.found(case, &Round { worker, ..at.clone() }, ms, seen).await?;
        }
        failed.map_or(Ok(()), Err)
    }

    /// Whether the outcome `id` is tried beside the round that began at `since`, or was since then.
    async fn tried_beside(&self, id: &str, since: i64) -> Result<bool, StoreError> {
        Ok(apart::under_way(&self.ctx).await?.contains_key(id) || self.newer(id, since).await?)
    }

    /// Whether the store has an answer about the outcome `id` on a main that was read after `since`.
    async fn newer(&self, id: &str, since: i64) -> Result<bool, StoreError> {
        let runs = self.ctx.store.proof_runs_on_main(&self.ctx.settings.project, id, since).await?;
        Ok(runs.iter().any(|r| r.run.began > since))
    }

    /// As [`Prover::believed`], for an outcome that is tried alone.
    pub(super) async fn believed_alone(
        &self,
        case: &Case,
        round: &Round,
        recipe: &Recipe,
        seen: Seen,
    ) -> Result<(String, Seen), GateError> {
        let mut elsewhere = None;
        let told = self.believed((case, false), round, recipe, seen, &mut elsewhere).await;
        if let Some(Elsewhere { round, .. }) = elsewhere {
            enqueue_dir_clean(&self.ctx, &round.worker, &round.dir).await?;
        }
        told
    }

    /// What `seen`, the answer of the round's worker, comes to, and whose answer that is. Another worker is
    /// asked before anything else is believed where more depends on the worker than on the product: all of
    /// the outcome worked before on this very commit, with this test and this recipe; or nothing starts now,
    /// and it did when the outcome was tried last. A build that was too slow on one worker took all outcomes
    /// of a project with it, and the next changes landed untried. And with `others` tried before it in the
    /// round's checkout, one that worked the last time may stumble over what they left there ([`left`]).
    async fn believed(
        &self,
        (case, others): (&Case, bool),
        round: &Round,
        recipe: &Recipe,
        seen: Seen,
        elsewhere: &mut Option<Elsewhere>,
    ) -> Result<(String, Seen), GateError> {
        let row = &case.row;
        let own = (round.worker.clone(), seen);
        if own.1.result == ProofResult::Green || own.1.detail == NOTHING_THERE {
            return Ok(own);
        }
        let started = case.last.as_ref().is_some_and(|l| !did_not_start(l.run.result, &l.run.detail));
        let good = self.ctx.store.last_good_run(&row.project, &row.id, row.steps()).await?;
        let same = |r: &ProofRunRow| {
            (r.run.commit.as_str(), r.run.proof, r.run.recipe) == (&round.commit, case.version, round.recipe)
        };
        let after_others = others && case.last.as_ref().is_some_and(|l| l.run.result == ProofResult::Green);
        let nothing_starts = started && did_not_start(own.1.result, &own.1.detail);
        if !nothing_starts && !after_others && !good.is_some_and(|r| same(&r)) {
            return Ok(own);
        }
        match self.asked_elsewhere(case, round, recipe, elsewhere).await {
            Ok(Some((worker, mut other))) => {
                tracing::warn!(outcome = %row.id, worker = %round.worker, found = %own.1.result, other = %worker,
                    says = %other.result, "an outcome that worked, or a product that started, did not, so another worker was asked");
                let slow = self.exec.worker_info(&round.worker).is_some_and(|w| w.strained);
                if after_others && other.result == ProofResult::Green && !nothing_starts && !slow {
                    let (exec, cancel) = (self.exec.as_ref(), &self.ctx.shutdown);
                    let site = Site { exec, cancel, worker: &round.worker, dir: &round.dir, ids: &round.ids };
                    let left = left::behind(&site, &format!("{}.left", row.id)).await;
                    other.chance = Some(Box::new(Seen { left, ..own.1 }));
                }
                Ok((worker, other))
            }
            Ok(None) => Ok(own),
            Err(GateError::Stopped) => Err(GateError::Stopped),
            Err(error) => {
                tracing::warn!(outcome = %row.id, %error, "no other worker could try an outcome once more");
                Ok(own)
            }
        }
    }

    /// Tries `case` as `round` does, on another worker. `None`: there is no other.
    async fn asked_elsewhere(
        &self,
        case: &Case,
        round: &Round,
        recipe: &Recipe,
        elsewhere: &mut Option<Elsewhere>,
    ) -> Result<Option<(String, Seen)>, GateError> {
        let known = elsewhere.is_some();
        if !known {
            let mut others = idle_first(&self.ctx, self.exec.as_ref()).into_iter();
            let Some(worker) = others.find(|w| *w != round.worker) else { return Ok(None) };
            let ulid = repo::new_ulid();
            let (dir, ids) = (
                repo::settle_dir(&self.ctx.settings.project, self.ctx.run_id, 0, &ulid),
                format!("prove.{}.{ulid}", self.ctx.run_id),
            );
            let round = Round { worker, dir, ids, ..round.clone() };
            *elsewhere = Some(Elsewhere { round, built: None, down: Down::default() });
        }
        let Some(Elsewhere { round: at, built, down }) = elsewhere else { return Ok(None) };
        let _kept = self.exec.keep(&at.worker);
        let cancel = self.ctx.shutdown.clone();
        let site = Site { exec: self.exec.as_ref(), cancel: &cancel, worker: &at.worker, dir: &at.dir, ids: &at.ids };
        if !known {
            site.checkout(&self.ctx.settings.project, &at.commit).await?;
            *built = Some(site.build(recipe).await?.map_or(Ok(()), Err));
        }
        let seen = match (&*built, down.known()) {
            (None, _) => return Ok(None),
            (Some(Err(seen)), _) | (Some(Ok(())), Some(seen)) => seen.clone(),
            (Some(Ok(())), None) => site.tried(recipe, at.recipe, case).await?,
        };
        down.saw(&seen);
        Ok(Some((at.worker.clone(), seen)))
    }

    /// Stores what a proof found on main, and says so when it changes how the outcome stands.
    pub(super) async fn found(&self, case: &Case, round: &Round, ms: i64, seen: Seen) -> Result<(), StoreError> {
        let row = &case.row;
        let seen = took::judged(&self.ctx, row, case.version, seen).await?;
        if !seen.notes.is_empty() {
            tracing::info!(outcome = %row.id, notes = %seen.notes, "a proof's notes");
        }
        if self.newer(&row.id, round.since).await? {
            tracing::info!(outcome = %row.id, result = %seen.result, "an outcome was tried on a newer main meanwhile");
            return Ok(());
        }
        let run = NewProofRun {
            project: row.project.clone(),
            outcome: row.id.clone(),
            proof: case.version,
            recipe: round.recipe,
            commit: round.commit.clone(),
            worker: round.worker.clone(),
            task: None,
            result: seen.result,
            green: seen.green,
            detail: seen.detail.clone(),
            log: seen.log,
            began: round.since,
            ms,
        };
        self.ctx.store.add_proof_run(run).await?;
        if let Some(chance) = &seen.chance {
            shaky::note(&self.ctx, &row.id, chance).await?;
        }
        let works = seen.result == ProofResult::Green;
        if works || seen.green > row.best {
            self.ctx.store.outcome_reached(&row.project, &row.id, seen.green).await?;
        }
        if works && row.state == OutcomeState::Stuck {
            self.ctx.store.set_outcome_state(&row.project, &row.id, OutcomeState::Active, "").await?;
        }
        tracing::info!(outcome = %row.id, result = %seen.result, green = seen.green, commit = %short(&round.commit), ms,
            "an outcome was tried on main");
        if let Some((level, title)) = news(case, seen.result, seen.green) {
            let detail = if works { row.data.says.clone() } else { format!("{}\n{}", row.data.says, seen.detail) };
            self.tell(level, &row.id, title, detail).await;
        }
        Ok(())
    }

    pub(super) async fn tell(&self, level: Level, outcome: &str, title: String, detail: String) {
        let event = NewEvent { level, kind: "outcome", subject: outcome.to_owned(), title, detail, link: "overview" };
        if let Err(error) = self.ctx.store.add_event(event).await {
            tracing::warn!(%error, "could not record an outcome's news");
        }
        self.ctx.emit(RunEvent::Run);
    }

    /// Ends a round: its checkout goes, and one that could not run is tried again after a pause.
    async fn after(&mut self, memory: &mut Memory, done: Result<(), GateError>, asked: bool) -> Result<(), StoreError> {
        if matches!(done, Err(GateError::Stopped)) {
            return Ok(()); // it goes on after the restart
        }
        if let Some(round) = memory.round.take() {
            let clean = enqueue_dir_clean(&self.ctx, &round.worker, &round.dir).await;
            if let Err(error) = clean {
                tracing::warn!(%error, "could not queue the outcomes' checkout for cleanup");
            }
        }
        self.keep(memory).await?;
        let Err(error) = done else {
            self.failures = 0;
            if asked {
                self.ctx.store.take_meta(&asked_key(self.ctx.run_id)).await?;
            }
            return Ok(());
        };
        self.failures = self.failures.saturating_add(1);
        self.not_before = Instant::now() + PAUSE.saturating_mul(self.failures.min(10));
        tracing::warn!(failures = self.failures, %error, "the outcomes could not be tried on main");
        if self.failures == TELL_AFTER {
            let title = "The finished product could not be tried".to_owned();
            self.tell(Level::Warn, "", title, format!("{TELL_AFTER} times in a row; the last time: {error}")).await;
        }
        Ok(())
    }
}

/// What a run changed, for the owner: a new step works, all of them do, or they no longer do.
fn news(case: &Case, result: ProofResult, green: u32) -> Option<(Level, String)> {
    let row = &case.row;
    let was = standing(row, case.last.as_ref());
    let steps = row.steps();
    match result {
        ProofResult::Green if was != Standing::Works => Some((Level::Info, format!("{} works now", row.id))),
        ProofResult::Green => None,
        ProofResult::Broken if case.last.as_ref().is_some_and(|l| l.run.result == ProofResult::Broken) => None,
        ProofResult::Broken => Some((Level::Warn, format!("The test of {} failed by itself", row.id))),
        _ if was == Standing::Works => {
            Some((Level::Warn, format!("{} does not work any more: step {} of {steps}", row.id, green + 1)))
        }
        _ if green > row.best => Some((Level::Info, format!("{}: step {green} of {steps} works now", row.id))),
        _ => None,
    }
}
