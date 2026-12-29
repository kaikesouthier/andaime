//! What only the owner can judge: the outcomes of the kind [`APPROVAL`], such as "the pages look
//! finished".
//!
//! No test says whether one of these works, so the owner is asked once there is something to see: what
//! it needs works, and the critic has nothing more to say about its pages or had a day for it. The card
//! on their desk shows the pages of main as they are. A yes makes the outcome work until its words
//! change. What they want to be different becomes work at once, and when that ended they are asked
//! again, with new pictures. A document it speaks of that nobody wrote yet, such as the README, is written
//! before they are asked: there would be nothing to look at.
//!
//! Nothing waits for them: an outcome they were asked about and did not answer does not keep the project
//! from being done ([`super::all_work`]).

mod names;
mod wish;

use self::names::about;
use super::critic::is_through_with;
use super::look::{self, card};
use super::next::lost;
use super::write::{give_up, pieces};
use super::{Standing, is_there, standing};
use crate::git::MAIN;
use crate::run::desk::{Action, CardOption, card_options};
use crate::run::done::is_done;
use crate::run::gate::{GateError, GateExec};
use crate::run::repo::gist;
use crate::run::shots::{Shot, Shots, page};
use crate::run::{RunCtx, RunEvent, shown, wait_while_paused};
use andaime_store::{
    CardRow, CardState, OutcomeData, OutcomeRow, OutcomeState, OwnerLook, ProofRunRow, StoreError, TaskRow, TaskState,
    now_ms,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

/// How often it looks whether there is something to ask.
const ASKS: Duration = Duration::from_secs(60);
/// So long the critic may work on the pages before the owner is asked all the same.
const CRITIC_HAS_MS: i64 = 24 * 3_600_000;
/// So long it waits for new pictures after a change the owner asked for.
const PICTURES_WITHIN_MS: i64 = 2 * 3_600_000;
/// So long an answer takes at most until it is kept.
const ANSWERED_WITHIN_MS: i64 = 60_000;
/// The most pages of the product that are known, and the most a card shows.
const PAGES: usize = 40;
const SHOWN: usize = 6;

/// What it remembers of each outcome over a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Known {
    /// Since when there is something to see. 0: there is nothing yet.
    since: i64,
    /// The card it was asked with last.
    card: Option<i64>,
    /// When the owner's last wish became work.
    changed: i64,
    /// What of it nobody got done, and why.
    not_done: Vec<String>,
}

type Memory = BTreeMap<String, Known>;

/// Asks the owner about what only they can judge, and makes work of what they say, until the run ends.
/// It listens from this call on.
pub fn run_yours(ctx: RunCtx, exec: Arc<dyn GateExec>) -> impl Future<Output = ()> + Send {
    let (events, desk) = (ctx.events.subscribe(), ctx.events.subscribe());
    asks_on(Yours { ctx, exec, shots: Shots::default() }, events, desk)
}

async fn asks_on(yours: Yours, mut events: broadcast::Receiver<RunEvent>, mut desk: broadcast::Receiver<RunEvent>) {
    loop {
        if is_done(&yours.ctx).await || !wait_while_paused(&yours.ctx, &mut events).await {
            return;
        }
        match yours.go(now_ms()).await {
            Ok(()) | Err(GateError::Stopped) => {}
            Err(error) => tracing::warn!(%error, "the owner could not be asked for their look"),
        }
        tokio::select! {
            () = yours.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(ASKS) => {}
            () = answered(&mut desk) => {}
        }
    }
}

/// Waits until something happens on the owner's desk.
async fn answered(desk: &mut broadcast::Receiver<RunEvent>) {
    loop {
        match desk.recv().await {
            Ok(RunEvent::Desk) | Err(broadcast::error::RecvError::Lagged(_)) => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Closed) => return std::future::pending().await,
        }
    }
}

/// Why an outcome waits or is stuck, in words for the owner.
pub(crate) fn why(row: &OutcomeRow) -> &str {
    let look = &row.data.look;
    match row.data.is_approval() {
        false => &row.why,
        true if !look.change.is_empty() => "what you want to be different becomes work",
        true if look.is_open() => "have a look and say whether it is finished",
        true => look::WAITS_FOR_EYES,
    }
}

/// The owner says that `id` looks finished. `false`: there is no such outcome any more.
///
/// # Errors
/// The store or git failed.
pub(crate) async fn good(ctx: &RunCtx, id: &str) -> Result<bool, GateError> {
    let commit = ctx.repos.rev(&ctx.settings.project, MAIN).await?.unwrap_or_default();
    Ok(said(ctx, id, |look| OwnerLook { yes: Some(commit), change: String::new(), ..look }).await?)
}

/// The owner says what of `id` they want to be different: it becomes work at the next look. `false`:
/// there is no such outcome any more.
///
/// # Errors
/// The store failed.
pub(crate) async fn change(ctx: &RunCtx, id: &str, words: &str) -> Result<bool, StoreError> {
    said(ctx, id, |_| OwnerLook { change: words.to_owned(), ..OwnerLook::default() }).await
}

async fn said(ctx: &RunCtx, id: &str, with: impl FnOnce(OwnerLook) -> OwnerLook) -> Result<bool, StoreError> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let mut rows = store.outcomes(project).await?;
    rows.retain(|row| row.id == id && row.state != OutcomeState::Retired);
    let Some(row) = rows.pop() else { return Ok(false) };
    let kept = store.set_owner_look(project, id, with(row.data.look)).await?;
    ctx.emit(RunEvent::Run);
    Ok(kept)
}

/// The outcome whose looks `card` asks about.
pub(crate) fn asked_by(card: &CardRow) -> Option<String> {
    card_options(card).into_iter().find_map(|o| match o.action {
        Action::Look { id, .. } => Some(id),
        _ => None,
    })
}

/// The pictures for the card about `data`: those of its pages, or of the newest where none is named.
pub(crate) fn pictures(data: &OutcomeData, mut shots: Vec<Shot>) -> Vec<Shot> {
    let known: Vec<String> = shots.iter().map(|s| s.page.clone()).collect();
    let pages = about(data, &known);
    if !pages.is_empty() {
        let place = |s: &Shot| pages.iter().position(|p| *p == s.page);
        shots.retain(|s| place(s).is_some());
        shots.sort_by_key(place);
    }
    shots.truncate(SHOWN);
    shots
}

struct Yours {
    ctx: RunCtx,
    exec: Arc<dyn GateExec>,
    shots: Shots,
}

impl Yours {
    fn key(&self) -> String {
        format!("yours.{}", self.ctx.run_id)
    }

    async fn go(&self, now: i64) -> Result<(), GateError> {
        let store = &self.ctx.store;
        let all = super::list(&self.ctx).await?;
        let text = store.meta(&self.key()).await?;
        let before: Memory = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut memory = Memory::new();
        for (row, _) in all.iter().filter(|(row, _)| row.data.is_approval()) {
            let mut known = before.get(&row.id).cloned().unwrap_or_default();
            let done = self.see_to(row, &all, &mut known, now).await;
            memory.insert(row.id.clone(), known);
            if let Err(error) = done {
                tracing::warn!(outcome = %row.id, %error, "the owner could not be asked about an outcome");
            }
        }
        for known in before.iter().filter(|(id, _)| !memory.contains_key(*id)).map(|(_, known)| known) {
            self.take_off(known.card, "it is not asked for any more").await?;
        }
        if memory != before {
            let text = serde_json::to_string(&memory).map_err(|_| StoreError::Encode("what the owner is asked"))?;
            store.set_meta(&self.key(), &text).await?;
        }
        Ok(())
    }

    async fn take_off(&self, card: Option<i64>, why: &str) -> Result<(), StoreError> {
        if let Some(id) = card
            && self.ctx.store.close_card(id, why).await?
        {
            self.ctx.emit(RunEvent::Desk);
        }
        Ok(())
    }

    /// Does what is next for `row`: makes work of what the owner said, or asks them.
    async fn see_to(
        &self,
        row: &OutcomeRow,
        all: &[(OutcomeRow, Option<ProofRunRow>)],
        known: &mut Known,
        now: i64,
    ) -> Result<(), GateError> {
        let store = &self.ctx.store;
        let look = &row.data.look;
        if let Some(card) = known.card.filter(|_| !look.is_open()) {
            // It was answered in another way, or its words are others now.
            self.take_off(Some(card), "it is not asked any more").await?;
            (known.card, known.since) = (None, 0);
        }
        if look.yes.is_some() {
            return Ok(());
        }
        if !look.change.is_empty() {
            *known = Known { changed: now, ..Known::default() };
            return self.to_work(row).await;
        }
        if look.is_open() && known.card.is_none() {
            // An earlier run asked: its card is gone with it.
            store.set_owner_look(&row.project, &row.id, OwnerLook::default()).await?;
        }
        if let Some(card) = known.card {
            let there = store.card(card).await?;
            let waits = |c: &CardRow| match c.state {
                CardState::Open => true,
                CardState::Answered => now.saturating_sub(c.answered_at.unwrap_or(0)) < ANSWERED_WITHIN_MS,
                _ => false,
            };
            if there.as_ref().is_some_and(waits) {
                return Ok(());
            }
        }
        let mut tasks = pieces(store.outcome_tasks(self.ctx.run_id, &row.id).await?);
        tasks.retain(|t| t.state.is_open() || t.updated_at >= known.changed);
        for task in tasks.iter().filter(|t| lost(t, now)) {
            let why = task.data.last_failure.as_ref().map(|f| f.reason.trim()).filter(|r| !r.is_empty());
            let why = why.unwrap_or("nobody got on with it");
            give_up(&self.ctx, task, why).await?;
            let wish = task.title.split_once(": ").map_or(task.title.as_str(), |(_, wish)| wish);
            known.not_done.push(format!("Not done: {wish} ({}).", gist(why)));
        }
        if tasks.iter().any(|t| t.state.is_open())
            || !something_to_see(row, all)
            || self.is_written_first(row, known).await?
        {
            known.since = 0;
            return Ok(());
        }
        if known.since == 0 {
            known.since = now;
        }
        if !self.is_good_enough(row, &tasks, now.saturating_sub(known.since), now).await? {
            return Ok(());
        }
        known.card = Some(self.ask(row, &known.not_done).await?);
        store.set_owner_look(&row.project, &row.id, OwnerLook { asked: now, ..OwnerLook::default() }).await?;
        tracing::info!(outcome = %row.id, "the owner is asked for their look");
        self.ctx.emit(RunEvent::Run);
        Ok(())
    }

    /// Whether it may be shown: the critic is through with it, or had its time. After a change the owner
    /// asked for, new pictures are all it takes.
    async fn is_good_enough(
        &self,
        row: &OutcomeRow,
        tasks: &[TaskRow],
        waited: i64,
        now: i64,
    ) -> Result<bool, GateError> {
        let ctx = &self.ctx;
        let pages = about(&row.data, &self.pages().await?);
        let landed = tasks.iter().filter(|t| t.state == TaskState::Merged).map(|t| t.updated_at).max();
        if let Some(landed) = landed {
            let shots = self.shots.of_main(&ctx.store, &row.project, ctx.run_id).await?;
            let anew = |page: &String| shots.iter().any(|s| s.page == *page && s.at > landed);
            return Ok(pages.iter().all(anew) || now.saturating_sub(landed) >= PICTURES_WITHIN_MS);
        }
        if !tasks.is_empty() || waited >= CRITIC_HAS_MS {
            return Ok(true);
        }
        let Some(main) = ctx.repos.rev(&row.project, MAIN).await? else { return Ok(false) };
        Ok(is_through_with(ctx, &self.exec, &main, &pages).await?)
    }

    /// The names of the product's pages: those its agents opened, and those main was seen with.
    async fn pages(&self) -> Result<Vec<String>, StoreError> {
        let ctx = &self.ctx;
        let shots = self.shots.of_main(&ctx.store, &ctx.settings.project, ctx.run_id).await?;
        let mut pages: Vec<String> = shots.into_iter().map(|s| s.page).collect();
        for path in shown::tours(ctx, PAGES, 0, &[]).await.iter().flat_map(|tour| &tour.pages) {
            let page = page(path);
            if !pages.contains(&page) {
                pages.push(page);
            }
        }
        Ok(pages)
    }

    /// Puts the question on the owner's desk.
    async fn ask(&self, row: &OutcomeRow, not_done: &[String]) -> Result<i64, StoreError> {
        let option = |key: &str, label: &str, consequence: &str, good: bool| CardOption {
            key: key.into(),
            label: label.into(),
            consequence: consequence.into(),
            recommended: good,
            action: Action::Look { id: row.id.clone(), good },
        };
        let options = [
            option("a", "Looks good", "It counts as done", true),
            option("b", "Change this", "What you write becomes work at once, and you are asked again after it", false),
        ];
        let steps = row.data.steps.iter().enumerate().map(|(n, step)| format!("{}. {}", n + 1, step.says));
        let details = steps.collect::<Vec<_>>().join("\n");
        let title = format!("Have a look: {}", row.data.says);
        let line = match not_done.is_empty() {
            true => "It is built. Nothing waits for your answer.".to_owned(),
            false => not_done.join(" "),
        };
        card(&self.ctx, &title, &line, &options, details, "").await
    }
}

/// Whether what `row` is about is there: all it needs works. One that names nothing is about the whole
/// product: then something works, and nothing else can be made to work.
fn something_to_see(row: &OutcomeRow, all: &[(OutcomeRow, Option<ProofRunRow>)]) -> bool {
    let stands = |(row, last): &(OutcomeRow, Option<ProofRunRow>)| standing(row, last.as_ref());
    if row.data.all_needs().next().is_some() {
        return row.data.all_needs().all(|need| is_there(need, all));
    }
    let mut others: Vec<Standing> = all.iter().filter(|(row, _)| !row.data.is_approval()).map(stands).collect();
    let all_of_them = others.len();
    others.retain(|s| *s != Standing::Stuck && *s != Standing::Waits);
    (all_of_them == 0 || !others.is_empty()) && others.iter().all(|s| *s == Standing::Works)
}

#[cfg(test)]
#[path = "yours_tests.rs"]
mod tests;
