//! Outcomes that work only sometimes are repaired, and the machine sees to it itself.
//!
//! What does worse than the last time is tried twice, on main and on a batch, and what passes then counts as
//! working. So nobody heard of it, and a customer meets it all the same: they paid, and the server they
//! ordered right after was refused for want of credit. Every such chance is noted here ([`note`]). Once an
//! outcome has several of a day, one task is made of all that are known ([`mend`]), for one cause often shows
//! in several outcomes, each time in other words. When it landed, what was noted before is forgotten; what
//! goes on failing by chance gets another task, up to [`REPAIRS`] a day. No model is asked.

use super::next::builders;
use super::script::Seen;
use super::words::block;
use super::{added, list};
use crate::run::RunCtx;
use crate::run::control::quote;
use andaime_store::{NewTask, OutcomeRow, OutcomeState, ProofResult, StoreError, TaskData, TaskState, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// A chance older than this says nothing of the product as it is.
const DAY_MS: i64 = 24 * 3_600_000;
/// So many of one outcome within a day make a repair.
const ENOUGH: usize = 3;
/// So many are kept of one outcome.
const KEPT: usize = 12;
/// One repair names so many outcomes at most, those that failed most often.
const MOST: usize = 8;
/// So many repairs within a day.
const REPAIRS: usize = 3;
/// What began before a repair landed still ran without it: so long it is not held against the repair.
const LAG_MS: i64 = 30 * 60_000;
/// Who made its tasks.
const FOR_CHANCE: &str = "chance";
/// The most of what a test found, and of what it asked last, in characters.
const FOUND_CHARS: usize = 700;
/// What a proof's log says before the last that was asked.
const ASKED: &str = "--- what the test asked last, and what came back ---\n";

/// A step that failed, and passed on the same files right after.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Chance {
    at: i64,
    /// The step that failed, from 1.
    step: u32,
    detail: String,
    /// What the test asked last, and what came back.
    asked: String,
    /// What others left in the checkout, where it failed only after them.
    left: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    /// By outcome, the newest last.
    seen: BTreeMap<String, Vec<Chance>>,
    /// The repairs of the last day, and when each was made.
    repairs: BTreeMap<String, i64>,
}

/// Rounds and trials of batches write at once.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Book {
    async fn of(ctx: &RunCtx) -> Result<Self, StoreError> {
        let text = ctx.store.meta(&key(ctx.run_id)).await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    async fn change(ctx: &RunCtx, with: impl FnOnce(&mut Self)) -> Result<(), StoreError> {
        let _one = WRITES.lock().await;
        let before = Self::of(ctx).await?;
        let mut book = before.clone();
        with(&mut book);
        if book == before {
            return Ok(());
        }
        let text = serde_json::to_string(&book).map_err(|_| StoreError::Encode("what works only sometimes"))?;
        ctx.store.set_meta(&key(ctx.run_id), &text).await
    }

    /// Without what is older than a day at `now`.
    fn lately(mut self, now: i64) -> Self {
        let new = |at: i64| now.saturating_sub(at) < DAY_MS;
        self.seen.values_mut().for_each(|all| all.retain(|c| new(c.at)));
        self.seen.retain(|_, all| !all.is_empty());
        self.repairs.retain(|_, at| new(*at));
        self
    }
}

fn key(run_id: i64) -> String {
    format!("shaky.{run_id}")
}

/// Notes that `outcome` failed as `seen` says and passed on the same files right after. A product that did not
/// start, or a test that failed by itself, is not such a chance.
pub(super) async fn note(ctx: &RunCtx, outcome: &str, seen: &Seen) -> Result<(), StoreError> {
    if !matches!(seen.result, ProofResult::Wrong | ProofResult::CouldNotAct) {
        return Ok(());
    }
    let asked = seen.log.split_once(ASKED).map_or("", |(_, went)| went).to_owned();
    let now = now_ms();
    let (step, detail, left) = (seen.green.saturating_add(1), seen.detail.clone(), seen.left.clone());
    let chance = Chance { at: now, step, detail, asked, left };
    tracing::info!(%outcome, step = chance.step, detail = %chance.detail, "an outcome works only sometimes");
    Book::change(ctx, |book| {
        *book = std::mem::take(book).lately(now);
        let all = book.seen.entry(outcome.to_owned()).or_default();
        all.push(chance);
        let old = all.len().saturating_sub(KEPT);
        all.drain(..old);
    })
    .await
}

/// Makes a task of what works only sometimes, once there is enough of it and no other such task.
pub(super) async fn mend(ctx: &RunCtx, now: i64) -> Result<(), StoreError> {
    let book = Book::of(ctx).await?;
    if book.seen.is_empty() || ctx.store.open_tasks(ctx.run_id).await?.iter().any(|t| t.data.created_by == FOR_CHANCE) {
        return Ok(());
    }
    // What a repair ended is over.
    let mut since = 0;
    for id in book.repairs.keys() {
        let landed = ctx.store.task(id).await?.filter(|t| t.state == TaskState::Merged);
        since = landed.map_or(since, |t| since.max(t.updated_at.saturating_add(LAG_MS)));
    }
    let mut book = book.lately(now);
    book.seen.values_mut().for_each(|all| all.retain(|c| c.at > since));
    let mut shaky: Vec<(OutcomeRow, Vec<Chance>)> = Vec::new();
    for (row, _) in list(ctx).await?.into_iter().filter(|(row, _)| row.state == OutcomeState::Active) {
        shaky.extend(book.seen.remove(&row.id).filter(|all| !all.is_empty()).map(|all| (row, all)));
    }
    shaky.sort_by_key(|(row, all)| (std::cmp::Reverse(all.len()), row.rank));
    shaky.truncate(MOST);
    // What failed after others does so each time, and what those left is known: once is enough.
    let enough = |all: &[Chance]| all.len() >= ENOUGH || all.iter().any(|c| !c.left.is_empty());
    if !shaky.iter().any(|(_, all)| enough(all)) || book.repairs.len() >= REPAIRS {
        return Ok(());
    }
    let Some(cluster) = builders(ctx, &[]) else { return Ok(()) };
    let ids: Vec<&str> = shaky.iter().map(|(row, _)| row.id.as_str()).collect();
    let task = NewTask {
        key: "chance".into(),
        cluster,
        title: format!("Repair what works only sometimes: {}", ids.join(", ")),
        kind: "build".into(),
        priority: "path".into(),
        deps: Vec::new(),
        data: TaskData {
            description: told(&shaky),
            lease_mode: ctx.settings.lease_policy.mode(),
            created_by: FOR_CHANCE.into(),
            ..TaskData::default()
        },
    };
    let Some(id) = added(ctx, task).await? else { return Ok(()) };
    Book::change(ctx, |book| {
        *book = std::mem::take(book).lately(now);
        book.repairs.insert(id, now);
    })
    .await
}

/// The task for them.
fn told(shaky: &[(OutcomeRow, Vec<Chance>)]) -> String {
    let mut s = String::from(
        "The outcomes below work, but not every time. The machine starts the finished product afresh and uses it as a \
         customer does, and a step failed that passed on the very same files right after. A customer meets that too, and \
         has no second try. It also sends back work of others that has nothing to do with it.\n",
    );
    for (row, all) in shaky {
        let times = if all.len() == 1 { "once".to_owned() } else { format!("{} times", all.len()) };
        let _ = writeln!(s, "\n**{}: {}** failed {times} within a day.", row.id, quote(&row.data.says, 200));
        let Some(last) = all.last() else { continue };
        let says = row.data.steps.get(last.step.saturating_sub(1) as usize).map_or("", |step| step.says.as_str());
        let _ = writeln!(s, "The last time it was step {} ({}):\n", last.step, quote(says, 300));
        s.push_str(&block(&last.detail, FOUND_CHARS));
        if !last.asked.is_empty() {
            let _ = writeln!(s, "\nWhat was asked last, and what came back:\n\n{}", block(&last.asked, FOUND_CHARS));
        }
        if let Some(chance) = all.iter().rfind(|c| !c.left.is_empty()) {
            let _ = writeln!(s, "\n{}", chance.left);
        }
    }
    s.push_str(
        "\nFind out why, and end the cause. Read first what they have in common: one cause often shows in several, each \
         time in other words. Look for these, in this order:\n\n\
         1. An answer that comes too early: the page says that something is paid, stored or made, and a thread, a queue \
         or a second program does it only then. Whoever goes on at once does not find it. Do it before the answer, or \
         let the next step wait for it.\n\
         2. Two that read, reckon and write the same thing: a balance, a number, a list in a file. The later one \
         overwrites the earlier. Let the database do it in one step, or lock.\n\
         3. Something kept from before: a cache, a second process, a connection that does not see what the first one \
         wrote. Or data that a file beside the program or in `/tmp` holds, and not the folder that is meant for data: \
         a customer loses it with the next version.\n\
         4. The first seconds: a part of the product is not up yet when it is asked, and nobody asks it again.\n\n\
         Waiting a fixed time, or trying again until it works, hides the cause: do that only where the other side is not \
         ours.\n\n\
         The machine's tests are not in the repository. If the product is right each time and a test expects too much, \
         say so in `done`: \"The test of A1 has to change: \" and why.\n\n\
         Show that it worked: do what failed fifty times in a row against the started product, several at once, with a \
         test that stays in the repository, and say in your report how often it failed before and after, and what the \
         cause was.",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::super::loop_tests::Loop;
    use super::*;
    use andaime_store::TaskRow;

    impl Loop {
        async fn for_chance(&self) -> Vec<TaskRow> {
            let mut tasks = self.kit.ctx.store.tasks(self.kit.ctx.run_id).await.unwrap();
            tasks.retain(|t| t.data.created_by == FOR_CHANCE);
            tasks
        }

        /// One round more on main, in which the first try of A fails.
        async fn stumbles(&mut self) {
            *self.bench.fails.lock().unwrap() = &[".A.1"];
            super::super::ask_now(&self.kit.ctx).await.unwrap();
            assert!(self.look().await.is_empty(), "it works on main");
            *self.bench.fails.lock().unwrap() = &[];
        }
    }

    /// Seen live: a payment was booked a moment after the page said so, five outcomes failed for that now and
    /// then, and for days nobody was asked to look.
    #[tokio::test]
    async fn what_works_only_sometimes_becomes_one_task() {
        let mut l = Loop::new(&["A", "B"]).await;
        *l.bench.green.lock().unwrap() = 3;
        assert!(l.look().await.is_empty());
        l.stumbles().await;
        l.stumbles().await;
        let seen = Seen::none(ProofResult::Wrong, "402: no credit".into(), format!("up\n{ASKED}POST /buy -> 402\n"));
        note(&l.kit.ctx, "B", &Seen { green: 1, ..seen.clone() }).await.unwrap();
        for other in [ProofResult::Broken, ProofResult::NotStarted] {
            note(&l.kit.ctx, "B", &Seen { result: other, ..seen.clone() }).await.unwrap();
        }
        assert!(l.for_chance().await.is_empty(), "twice may be chance");
        l.stumbles().await;
        l.look().await;
        let tasks = l.for_chance().await;
        assert_eq!(tasks.len(), 1, "one of all");
        assert_eq!(tasks[0].title, "Repair what works only sometimes: A, B");
        for part in [
            "**A: \"A works\"** failed 3 times within a day.\nThe last time it was step 1 (\"the page opens\"):",
            "**B: \"B works\"** failed once within a day.\nThe last time it was step 2",
            "    | 402: no credit\n\nWhat was asked last, and what came back:\n\n    | POST /buy -> 402\n",
        ] {
            assert!(tasks[0].data.description.contains(part), "{part}\n---\n{}", tasks[0].data.description);
        }

        // As long as it is open there is no second one, and what it ended is forgotten.
        l.stumbles().await;
        assert_eq!(l.for_chance().await.len(), 1);
        l.kit.ctx.store.set_task_state(&tasks[0].id, TaskState::Merged, None).await.unwrap();
        l.look().await;
        assert_eq!(l.for_chance().await.len(), 1);
        let later = now_ms() + DAY_MS;
        mend(&l.kit.ctx, later).await.unwrap();
        assert_eq!(l.for_chance().await.len(), 1, "a day later nothing is known any more");
    }
}
