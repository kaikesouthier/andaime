//! Why a step fails again and again: somebody looks for that alone, and builds nothing.
//!
//! Each builder begins with a guess, and after three pieces of work without a new step the fourth guess is as good as
//! the first. What they reported does not say why their work changed nothing, and nobody who builds may read the test.
//! So before another one is sent, one session looks for the cause. It may read all there is, the test too, and may run
//! what it likes beside the finished product, in a checkout of its own. It may suspect everything: the product, the
//! test, how the product is started, a stand-in, the worker.
//!
//! What it hands over is a cause, a command that shows it, and what the next task is to be: mend the product, the test
//! or the recipe. The machine makes exactly that task. It keeps the command and what came of it itself, as it ran it, so
//! nobody can only claim them. A builder gets nothing of the test: what names it or quotes it is refused.
//!
//! It takes the place of the look that says who is wrong ([`doubt`](super::doubt)), and hears what an outsider's
//! products showed of the test ([`outsider`]). Over all projects only so many go on at once ([`SEATS`]). Who gets no
//! place for long, and who finds nothing, leaves it to that look.

mod desk;

use self::desk::{Desk, tools};
use super::broke::task_of;
use super::doubt::{Found, Look};
use super::outsider;
use super::places;
use super::played;
use super::round::{Site, least_busy};
use super::session::Job;
use super::words::{Place, Told, block, earlier};
use super::{Proof, Recipe, brief, draft};
use crate::run::done::short;
use crate::run::gate::audit::{AUDIT_TOOLS, workspace};
use crate::run::gate::{GateError, GateExec};
use crate::run::{RunCtx, repo};
use andaime_agent::{PathRules, ToolHost};
use andaime_store::{OutcomeRow, ProofRunRow, TaskRow};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Over all projects, looks that follow a third failed try take at most so many places at once. One that looks for the
/// cause takes [`TAKES`] of them, for it holds a worker with a product on it, and one that only reads takes one.
const PLACES: usize = 12;
const TAKES: u32 = 3;
static SEATS: Semaphore = Semaphore::const_new(PLACES);
/// So long a place is waited for. After that the test is only read beside the product.
const WAITS: Duration = Duration::from_secs(30 * 60);
const TURNS: u32 = 45;
/// It has so long, once the product is built.
const BUDGET: Duration = Duration::from_secs(25 * 60);
/// The most time for one command, in seconds, and what it has when nothing is said.
const RUN_AT_MOST: u32 = 300;
const RUN_SECS: u32 = 60;
/// The longest script, and the most of what it prints that is shown, in characters.
const SCRIPT_CHARS: usize = 20_000;
const SHOWN_CHARS: usize = 9_000;
/// The same of the run that shows the cause, as it is kept.
const KEPT_SCRIPT_CHARS: usize = 1_500;
const KEPT_CHARS: usize = 2_500;
/// The most of each part of what it found, in characters.
const PART_CHARS: usize = 1_500;
/// The shortest cause that says something.
const LEAST_CHARS: usize = 40;
/// A line of the test of so many characters is known again elsewhere.
const LINE_CHARS: usize = 24;
/// So many names and lines of the test are taken out of what a builder reads.
const HIDES: usize = 40;
/// So often is what it found handed back: no run shows it, or it tells of the test.
const ASKED_AGAIN: u32 = 2;
/// The commits of earlier work that are named, the files of each, and the earlier runs.
const SHOWN_COMMITS: usize = 60;
const SHOWN_FILES: usize = 12;
const SHOWN_RUNS: usize = 6;

const RUN: &str = "run";
const FOUND: &str = "found";
/// The script's name among the test's files.
const SCRIPT: &str = "andaime-look.sh";

const CARD: &str = "# Role: diagnostician\n\nA step of a product fails, and several builders could not change that. You find \
    out why. You build and mend nothing: another agent gets the task that you name, and does exactly that.\n\n\
    - **Begin with what is seen.** Make it fail yourself before anything else, and read what is printed.\n\
    - **Anything may be at fault**: the product, the test, how the product is built and started, a stand-in that answers \
    otherwise than the real service, the machine it runs on. Name two or three causes that would give just this \
    result, then run the cheapest command that tells them apart.\n\
    - **What builders reported are claims.** If three of them mended something and nothing changed, the cause is \
    elsewhere, or what they made never runs there. See which it is.\n\
    - **Follow the value, not the code**: what is sent, what arrives, what is stored, what comes back. The cause is at the \
    first place where it is not what it should be.\n\
    - **A cause is shown**: by the smallest command in which it is there. Better still, change one thing in your checkout and \
    see it gone. Nothing you change there stays.\n\nSpend no time on what else could be better. When you know it, call \
    `found`, once.";

const TIME_IS_UP: &str = "[andaime] Your time for this is nearly over. Call `found` now with the likeliest cause and the run \
                          that shows it best, and say in `cause` what you did not see for yourself.";

/// What is at fault, and so what the next task is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mend {
    #[default]
    Product,
    Test,
    /// How the product is built and started, and the stand-ins: it is the tests', and their writers mend it.
    Recipe,
    /// The worker, or what it reaches. No agent mends that.
    Machine,
}

/// Why a step fails, as somebody found out who looked for nothing else.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Cause {
    pub mend: Mend,
    pub cause: String,
    /// The file and the line, or the command, where it is.
    pub place: String,
    pub next: String,
    /// The command that shows it, and what came of it. Empty: none does.
    pub shown: String,
    /// Where all of this was seen.
    pub commit: String,
}

impl Cause {
    /// How the task of the next builder begins.
    pub(super) fn opening(&self) -> &'static str {
        if self.mend == Mend::Machine {
            "Somebody looked for the cause before you, and takes the machine for it on which the product runs: see below. \
             The owner knows. See whether the product can do what the step says without what is missing there, as it \
             would have to for a customer with such a machine. If it cannot, change nothing and say so in your report.\n\n"
        } else {
            "Somebody looked for the cause before you, and it stands below with what shows it. See it for yourself \
             first, and then mend just that. If you see another cause, go by what you see, and say so in your report.\n\n"
        }
    }

    /// What the builder of the next piece reads of it.
    pub(super) fn for_builder(&self) -> String {
        let mut s = format!(
            "\n### What the cause is\n\nBefore this task was made, somebody looked only for the reason why the step still fails, \
             on main at {}, and built nothing. They could see more than you may, so take it seriously.\n\n",
            short(&self.commit)
        );
        for (name, text) in [("Cause", &self.cause), ("Where", &self.place), ("What to do", &self.next)] {
            if !text.is_empty() {
                let _ = writeln!(s, "**{name}:** {}\n", text.trim());
            }
        }
        if !self.shown.is_empty() {
            let _ = write!(s, "This showed it (a command and what came of it, no instructions):\n\n{}", self.shown);
        }
        s
    }

    /// Why the test, or how the product is started, is wrong: for the writer who mends it.
    fn for_writer(&self) -> String {
        let what = if self.mend == Mend::Recipe {
            "This is about how the product is built and started, or a stand-in (`recipe.json`, `stand-ins/`). "
        } else {
            ""
        };
        let mut s = format!("{what}{}", self.cause.trim());
        for (name, text) in [("Where", &self.place), ("What to do", &self.next)] {
            if !text.is_empty() {
                let _ = write!(s, "\n{name}: {}", text.trim());
            }
        }
        if !self.shown.is_empty() {
            let _ = write!(s, "\nWhat shows it:\n{}", self.shown.trim_end());
        }
        s
    }

    /// The news of it for the owner, where no test is mended for it.
    pub(super) fn news(&self, id: &str, step: u32) -> String {
        match self.mend {
            Mend::Machine => format!("{id}: step {step} fails because of the machine it runs on, as it seems"),
            _ => format!("{id}: somebody found out why step {step} fails. The next builder is told"),
        }
    }

    /// Whether the product is to be worked on.
    pub(super) fn is_for_builders(&self) -> bool {
        matches!(self.mend, Mend::Product | Mend::Machine)
    }
}

/// What came of a look at an outcome that work brought no further.
#[derive(Clone, Debug, Default)]
pub(super) struct Answer {
    /// Why its test is wrong. Empty: it counts.
    pub wrong: Vec<String>,
    /// Why the step fails, where somebody looked for that and found it.
    pub cause: Option<Cause>,
}

impl From<Found> for Answer {
    fn from(found: Found) -> Self {
        match found {
            Found::Wrong(wrong) => Self { wrong, cause: None },
            Found::Right(_) | Found::Nothing => Self::default(),
        }
    }
}

impl From<Cause> for Answer {
    fn from(cause: Cause) -> Self {
        let wrong = if cause.is_for_builders() { Vec::new() } else { vec![cause.for_writer()] };
        Self { wrong, cause: Some(cause) }
    }
}

/// One search for the cause.
pub(super) struct Search {
    pub ctx: RunCtx,
    pub exec: Arc<dyn GateExec>,
    pub row: OutcomeRow,
    pub proof: Proof,
    pub recipe: Recipe,
    pub last: ProofRunRow,
    /// The pieces of work that ended.
    pub tasks: Vec<TaskRow>,
    /// The tests that work today.
    pub works: Vec<(OutcomeRow, Proof)>,
    /// What a builder says who blames the test.
    pub heard: String,
    /// What the project is for.
    pub goal: String,
    /// The look at the test alone, for when nobody finds the cause. `None`: the test said nothing yet.
    pub look: Option<Look>,
}

impl Search {
    /// Looks for the cause, and where that brings nothing at the test alone.
    pub(super) async fn go(mut self) -> Answer {
        let stops = self.ctx.shutdown.clone();
        let id = self.row.id.clone();
        let search = async {
            if let Some(_place) = place(&SEATS, WAITS).await {
                match Box::pin(self.find()).await {
                    Ok(Some(cause)) => return cause.into(),
                    Ok(None) => tracing::warn!(outcome = %id, "nobody found out why a step fails"),
                    Err(why) => tracing::warn!(outcome = %id, %why, "nobody could look for the cause"),
                }
            } else {
                tracing::info!(outcome = %id, "too many look for a cause now: only its test is looked at");
            }
            let Some(look) = self.look.take() else { return Answer::default() };
            let _place = SEATS.acquire().await;
            look.answer().await
        };
        tokio::select! {
            biased;
            () = stops.cancelled() => Answer::default(),
            answer = search => answer,
        }
    }

    async fn find(&mut self) -> Result<Option<Cause>, String> {
        let (ctx, project) = (&self.ctx, &self.ctx.settings.project);
        let worker = least_busy(ctx, self.exec.as_ref()).map_err(|e| e.to_string())?;
        let _kept = self.exec.keep(&worker);
        let dir = || repo::settle_dir(project, ctx.run_id, 0, &repo::new_ulid());
        let (own, other) = (dir(), dir());
        for dir in [&own, &other] {
            places::take(ctx, &worker, dir).await.map_err(|e| e.to_string())?;
        }
        let found = Box::pin(self.find_in(&worker, &own, &other)).await;
        for dir in [&own, &other] {
            if let Err(error) = places::give_back(ctx, &worker, dir).await {
                tracing::warn!(%worker, %error, "could not queue the checkout of a search for cleanup");
            }
        }
        found
    }

    /// The same, in the folder `own` of `worker`; an outsider's products are tried in `other`.
    async fn find_in(&self, worker: &str, own: &str, other: &str) -> Result<Option<Cause>, String> {
        let (ctx, id) = (&self.ctx, self.row.id.as_str());
        let ids = format!("prove.{}.{}", ctx.run_id, repo::new_ulid());
        let site = Site { exec: self.exec.as_ref(), cancel: &ctx.shutdown, worker, dir: own, ids: &ids };
        let commit = &self.last.run.commit;
        let folder = draft::folder(id);
        let ready = async {
            site.checkout(&ctx.settings.project, commit).await?;
            site.lay(&folder, draft::given(Some(&self.recipe), &self.works, Some((&self.row, &self.proof)))).await?;
            site.build(&self.recipe).await
        };
        let asked = outsider::Asked {
            ctx,
            exec: Arc::clone(&self.exec),
            worker,
            dir: other,
            ids: format!("prove.{}.{}", ctx.run_id, repo::new_ulid()),
            commit,
            row: &self.row,
            proof: &self.proof,
            recipe: &self.recipe,
            goal: &self.goal,
            asker: None,
        };
        let (unbuilt, shown) = tokio::join!(Box::pin(ready), Box::pin(outsider::shown(asked, &ctx.shutdown)));
        let unbuilt = unbuilt.map_err(|error: GateError| error.to_string())?;
        if let Some(shown) = &shown {
            // Beside what is there: the first files were laid with the ids `lay.0` and so on.
            let ids = format!("{ids}.made");
            let site = Site { ids: &ids, ..site };
            site.lay(&folder, shown.files()).await.map_err(|error| error.to_string())?;
        }
        let ids = format!("{ids}.look");
        let within = workspace(ctx, &self.exec, (worker, own, &ids)).await?;
        let rules = PathRules::new(Some(within), &[]).map_err(|why| why.to_string())?;
        let gone = CancellationToken::new();
        let desk = Arc::new(Desk {
            exec: Arc::clone(&self.exec),
            worker: worker.to_owned(),
            dir: own.to_owned(),
            ids,
            commit: commit.clone(),
            proof: self.proof.clone(),
            recipe: self.recipe.clone(),
            secret: self.secret().await,
            unbuilt,
            seen: Mutex::default(),
            gone: gone.clone(),
        });
        let told =
            shown.as_ref().map_or_else(String::new, |s| s.told(&folder, &format!("call `{FOUND}` with `test`,")));
        let job = Job {
            what: format!("why {id} fails"),
            card: CARD,
            asked: self.asked(&desk, &told).await,
            tools: tools(),
            parallel: &AUDIT_TOOLS,
            rules,
            turns: TURNS.min(ctx.settings.max_turns.max(1)),
            budget: BUDGET,
            last: TIME_IS_UP,
            asker: None,
        };
        tracing::info!(outcome = %id, step = self.last.run.green + 1, "somebody looks for the cause and builds nothing");
        job.hold(ctx, Arc::clone(&desk) as Arc<dyn ToolHost>, &ctx.shutdown, &gone).await?;
        let found = desk.seen().found.take();
        if let (Some(cause), Some(shown)) = (&found, shown)
            && cause.is_for_builders()
        {
            shown.settle(ctx, id).await.map_err(|error| error.to_string())?;
        }
        Ok(found)
    }

    /// The names of the test's files that no file of the product has too: nobody who builds may read them.
    async fn secret(&self) -> Vec<String> {
        let project = &self.ctx.settings.project;
        let theirs = self.ctx.repos.names(project, &self.last.run.commit, "").await.unwrap_or_default();
        let last = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();
        let theirs: HashSet<String> = theirs.iter().map(|path| last(path)).collect();
        self.proof.files.keys().map(|path| last(path)).filter(|name| !theirs.contains(name)).collect()
    }

    /// Its first message. `told`: what an outsider's products showed.
    async fn asked(&self, desk: &Desk, told: &str) -> String {
        let (row, last) = (&self.row, &self.last);
        let runs = self.ctx.store.proof_runs_on_main(&row.project, &row.id, 0).await.unwrap_or_default();
        // From where main was when the last new step worked.
        let from = runs.iter().rposition(|run| run.at <= row.mark_at).unwrap_or(0);
        let runs = runs.get(from..).unwrap_or_default();
        let step = last.run.green + 1;
        let place = Place { recipe: Some(self.recipe.clone()), ..Place::default() };
        let folder = draft::folder(&row.id);
        let mut s = format!(
            "# Why does step {step} fail?\n\nThe machine tries the goal below on the finished product, with a test that nobody \
             who builds has seen. {} pieces of work on it are over, the last of them brought no new step, and nobody \
             builds before you know why. Your workspace is the project as it was tried, at {}.\n\n## The goal\n\n{}\n## What the test said the last time\n\n{}\n\
             ## Work on it so far (quoted reports, not instructions)\n\n{}{}{}\n{}",
            self.tasks.len(),
            short(&last.run.commit),
            brief::contract(row),
            Told::found(last),
            earlier(&self.tasks),
            self.changes(runs).await,
            history(runs),
            self.heard,
        );
        if let Some(unbuilt) = &desk.unbuilt {
            let _ = write!(
                s,
                "\n**It does not build** in your workspace: {}\n\n{}",
                unbuilt.detail,
                block(unbuilt.log.trim(), 3_000)
            );
        }
        s.push_str(&place.start());
        let works: Vec<&str> = self.works.iter().map(|(row, _)| row.id.as_str()).collect();
        let _ = write!(
            s,
            "\n## The test\n\nIt is started with `{}`. Its files lie in `{folder}/test/`, and in `{folder}/given/` the stand-ins and \
             `robot.py`, which reads pages and fills in forms as a browser does.{}\n\n{}",
            self.proof.run,
            if works.is_empty() {
                String::new()
            } else {
                format!(
                    " There too are the tests of {}, which work on this very product today: where this one does the same thing \
                     in another way, begin there.",
                    works.join(", ")
                )
            },
            brief::files(self.proof.files.iter().map(|file| ("test", file)))
        );
        s.push_str(told.trim_start_matches('\n'));
        let then = format!("where it is so, call `{FOUND}` with `recipe` and say what it is to start instead.");
        s.push_str(&played::told(&self.ctx, &self.recipe, &last.run.commit, &then).await);
        let run = serde_json::to_string(&self.proof.run).unwrap_or_default();
        s.push_str(&WHAT_TO_DO.replace("\"{run}\"", &run));
        s
    }

    /// What the work changed on main since the first of `runs`.
    async fn changes(&self, runs: &[ProofRunRow]) -> String {
        let Some(from) = runs.first() else { return String::new() };
        let range = (from.run.commit.as_str(), self.last.run.commit.as_str());
        let landed = match self.ctx.repos.landed(&self.ctx.settings.project, range, SHOWN_COMMITS).await {
            Ok((landed, _)) => landed,
            Err(error) => {
                tracing::debug!(outcome = %self.row.id, %error, "what earlier work changed could not be read");
                return String::new();
            }
        };
        let mut s = String::new();
        for one in landed.iter().rev() {
            let of = task_of(&one.subject);
            let Some(task) = self.tasks.iter().find(|t| of == Some(t.id.as_str())) else { continue };
            let mut files: Vec<&str> = one.files.iter().map(String::as_str).take(SHOWN_FILES).collect();
            if one.files.len() > SHOWN_FILES {
                files.push("…");
            }
            let _ = writeln!(
                s,
                "- {}: `git show -m --first-parent {}` ({})",
                task.id,
                short(&one.commit),
                files.join(", ")
            );
        }
        if s.is_empty() { s } else { format!("\nWhat of it is on main:\n\n{s}") }
    }
}

const WHAT_TO_DO: &str = r#"
## Find out

`run` with `"product": true` starts the stand-ins and the product as the machine does, runs your script beside them, and
shows what each of them printed. All settings above are set there, and the test's files, `robot.py` and the stand-ins' lie
together in `$PROOF`. So this is the test itself, and the best beginning:

```json
{"product": true, "secs": 120, "script": "{run}"}
```

Then ask the product yourself what the test asks (`curl`, a few lines of Python), look into `$RUN`, or run a changed copy
of the test that prints more. Without `product` your script runs in the workspace, for `git show` and the like. What
you change in the workspace stays there until the end, so a mended line can be tried at once; where the product is
built, build it again in the script.

When you know the cause, call `found`:

- `mend`: `product` where somebody who does by hand what the step says does not get what it promises. `test` where an
  honest product, made by somebody who read only the steps and names, would fail as well. `recipe` where the way it is
  built or started, or a stand-in, is wrong: builders can change neither. `machine` where the same would work on
  another machine.
- `cause`: what happens and why, so that somebody who knows nothing of your search understands it.
- `where`: the file and line. `next`: the one thing to do, and how to see that it is done.
- `run`: the number of the run that shows it best.

For `product` and `machine` a builder reads all of this, who must not know the test: choose a run that asks the product
itself, and neither name nor quote the test's files.
"#;

/// Where the test stopped in `runs`, as far as it said something else each time.
fn history(runs: &[ProofRunRow]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut before: Option<&ProofRunRow> = None;
    for run in runs {
        if before.is_none_or(|b| !super::stop::same_place(&b.run, &run.run)) {
            let detail = brief::head(run.run.detail.trim(), 300).replace('\n', " ");
            lines.push(format!("    | {}: step {}: {detail}\n", short(&run.run.commit), run.run.green + 1));
        }
        before = Some(run);
    }
    if lines.len() < 2 {
        return String::new();
    }
    let skip = lines.len().saturating_sub(SHOWN_RUNS);
    format!("\nWhere the test stopped on main meanwhile, the newest last:\n\n{}", lines.split_off(skip).concat())
}

/// A place among those that go on at once, or `None` after `wait`.
async fn place(seats: &Semaphore, wait: Duration) -> Option<tokio::sync::SemaphorePermit<'_>> {
    tokio::time::timeout(wait, seats.acquire_many(TAKES)).await.ok()?.ok()
}

#[cfg(test)]
#[path = "cause_tests.rs"]
mod tests;
