//! What was given up is tried again.
//!
//! An outcome whose approaches failed, or whose test nobody could write, is stuck. The owner reads so on
//! the desk and may have it tried at once or left alone, and nothing waits for an answer: while builders
//! have nothing else to do the machine takes it up again by itself, after a pause that grows each time,
//! and at once when something changed that it was given up with.

use super::next::{APPROACHES_WAITED_FOR, Case, Width, free_seats, has_what_it_needs, waited_for, working};
use super::round::Prover;
use super::{Standing, needed, standing};
use crate::run::desk::{Action, CardOption, card_options};
use crate::run::{RunCtx, RunEvent};
use andaime_agent::Role;
use andaime_store::{
    CardKind, CardRow, CardState, Level, Matter, NewCard, OutcomeRow, OutcomeState, StoreError, now_ms,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The first pause, in minutes. Each one after it is twice as long, up to the longest.
const PAUSE: u32 = 30;
const PAUSE_AT_MOST: u32 = 8 * 60;
const MINUTE_MS: i64 = 60_000;
/// Why an outcome is tried again that nothing changed for.
const LONG_ENOUGH: &str = "it was left for a while";
/// Who tells the owner that an outcome is stuck.
const BY_RULES: &str = "rules";

/// Why the work on an outcome ends for now, and what the owner reads about it.
pub(super) struct End {
    /// In a few words.
    pub why: String,
    pub title: String,
    pub details: String,
    /// What waits for the outcome.
    pub waiting: String,
}

/// How an outcome stood when it was given up.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Rest {
    at: i64,
    /// How often in a row it was given up with the same steps working and the same test.
    times: u32,
    best: u32,
    /// The versions of its test and of the recipe; 0: there is none.
    proof: u32,
    recipe: u32,
    /// How many steps worked of each outcome that it needs.
    needs: BTreeMap<String, u32>,
    /// What the owner was told with.
    card: i64,
}

fn key(row: &OutcomeRow) -> String {
    format!("rest.{}.{}", row.project, row.id)
}

/// How long an outcome rests that was given up `times` times, in minutes.
fn pause(times: u32) -> u32 {
    PAUSE.saturating_mul(1 << times.saturating_sub(1).min(8)).min(PAUSE_AT_MOST)
}

/// `minutes` in words.
fn in_words(minutes: u32) -> String {
    match minutes {
        0..60 => format!("{minutes} minutes"),
        60 => "an hour".to_owned(),
        _ => format!("{} hours", minutes / 60),
    }
}

impl Rest {
    /// How `row` stands now.
    fn now(row: &OutcomeRow, cases: &[Case], recipe: u32) -> Self {
        let of = |id: &str| cases.iter().find(|c| c.row.id == id);
        let green = |need: &String| Some((needed(need).0.to_owned(), of(needed(need).0)?.green()));
        Self {
            at: now_ms(),
            times: 1,
            best: row.best,
            proof: of(&row.id).map_or(0, |c| c.version),
            recipe,
            needs: row.data.all_needs().filter_map(green).collect(),
            card: 0,
        }
    }

    async fn of(ctx: &RunCtx, row: &OutcomeRow) -> Result<Option<Self>, StoreError> {
        Ok(ctx.store.meta(&key(row)).await?.and_then(|text| serde_json::from_str(&text).ok()))
    }

    /// Why an outcome that stands as `now` is tried again, if it is time.
    fn over(&self, now: &Self) -> Option<&'static str> {
        let more = |(id, green): (&String, &u32)| *green > self.needs.get(id).copied().unwrap_or(0);
        if self.proof != now.proof {
            Some("its test is another one")
        } else if self.recipe != now.recipe {
            Some("the product is started in another way")
        } else if now.needs.iter().any(more) {
            Some("more works of what it needs")
        } else if now.at.saturating_sub(self.at) >= i64::from(pause(self.times)) * MINUTE_MS {
            Some(LONG_ENOUGH)
        } else {
            None
        }
    }
}

impl Prover {
    /// Ends the work on `row` for now: it is stuck, and the owner reads why.
    pub(super) async fn rest(&self, row: &OutcomeRow, end: End) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        if !ctx.store.set_outcome_state(&row.project, &row.id, OutcomeState::Stuck, &end.why).await? {
            return Ok(());
        }
        let recipe = super::recipe(ctx).await?.map_or(0, |(version, _)| version);
        let mut now = Rest::now(row, &self.cases().await?, recipe);
        let before = Rest::of(ctx, row).await?.filter(|b| (b.best, b.proof) == (now.best, now.proof));
        now.times += before.map_or(0, |b| b.times);
        let (title, detail) = (format!("{} is stuck: {}", row.id, end.why), row.data.says.clone());
        now.card = self.put_card(&row.id, end, pause(now.times)).await?;
        let text = serde_json::to_string(&now).map_err(|_| StoreError::Encode("how an outcome was given up"))?;
        ctx.store.set_meta(&key(row), &text).await?;
        self.tell(Level::Warn, &row.id, title, detail).await;
        Ok(())
    }

    /// Tells the owner that the outcome `id` rests for so many `minutes`. Nothing waits for the answer.
    async fn put_card(&self, id: &str, end: End, minutes: u32) -> Result<i64, StoreError> {
        let option = |key: &str, label: &str, consequence: &str, go: bool| CardOption {
            key: key.into(),
            label: label.into(),
            consequence: consequence.into(),
            recommended: go,
            action: Action::Outcome { id: id.to_owned(), go },
        };
        let options = [
            option("a", "Try now", "The machine starts over with it at once", true),
            option(
                "b",
                "Leave it alone",
                "Nothing more is spent on it until you set it going; the rest goes on",
                false,
            ),
        ];
        let card = NewCard {
            run_id: self.ctx.run_id,
            kind: CardKind::Decision,
            matter: Matter::Scope,
            source: BY_RULES.into(),
            title: end.title,
            line: String::new(),
            options: serde_json::to_value(options).map_err(|_| StoreError::Encode("a card's options"))?,
            details: format!(
                "Nothing waits for your answer: the machine tries it again by itself in {}, once builders are free, and \
                 at once when something changes that it depends on.\n\n{}",
                in_words(minutes),
                end.details
            ),
            waiting: end.waiting,
            covers: Vec::new(),
            asks: Vec::new(),
        };
        let id = self.ctx.store.add_card(card).await?;
        self.ctx.emit(RunEvent::Desk);
        Ok(id)
    }

    /// Works again on what is stuck, as much as builders are free for beside what can be worked on without
    /// it. Returns whether there was any.
    pub(super) async fn take_up(&self) -> Result<bool, StoreError> {
        let (ctx, mut found) = (&self.ctx, false);
        let mut stuck = super::list(ctx).await?;
        stuck.retain(|(row, last)| standing(row, last.as_ref()) == Standing::Stuck);
        if stuck.is_empty() {
            return Ok(false);
        }
        stuck.sort_by_key(|(row, _)| row.rank);
        let cases = self.cases().await?;
        let recipe = super::recipe(ctx).await?.map_or(0, |(version, _)| version);
        let open = ctx.store.open_tasks(ctx.run_id).await?;
        let free: usize = free_seats(ctx, &open, Role::Builder).into_iter().map(|(_, seats)| seats).sum();
        let going = |c: &&Case| c.row.state == OutcomeState::Active && !c.works() && has_what_it_needs(&c.row, &cases);
        let most = Width::of(ctx).await?.outcomes(working(&cases));
        let mut room = most.saturating_sub(cases.iter().filter(going).count()).min(free);
        for (row, _) in stuck {
            if room == 0 {
                break;
            }
            let before = Rest::of(ctx, &row).await?;
            if self.left_alone(before.as_ref().map_or(0, |b| b.card)).await? {
                continue;
            }
            let hurry = waited_for(&row, &cases) && row.approach < APPROACHES_WAITED_FOR;
            let over = before.map_or(Some(LONG_ENOUGH), |b| b.over(&Rest::now(&row, &cases, recipe)));
            let Some(why) = over.or(hurry.then_some("others wait for it")) else { continue };
            // Without a test there was no approach yet.
            let another = cases.iter().any(|c| c.row.id == row.id);
            if ctx.store.take_up_outcome(&row.project, &row.id, another).await? {
                self.tell(Level::Info, &row.id, format!("{} is tried again: {why}", row.id), row.data.says.clone())
                    .await;
                (found, room) = (true, room - 1);
            }
        }
        Ok(found)
    }

    /// Whether the owner answered `card` with leaving its outcome alone.
    async fn left_alone(&self, card: i64) -> Result<bool, StoreError> {
        let card = self.ctx.store.card(card).await?.filter(|c| c.state == CardState::Answered);
        let picked =
            card.and_then(|card| card_options(&card).into_iter().find(|o| Some(&o.key) == card.answer.as_ref()));
        Ok(picked.is_some_and(|option| matches!(option.action, Action::Outcome { go: false, .. })))
    }

    /// Takes the cards of [`Self::rest`] off the owner's desk whose outcome is not stuck any more: it is
    /// worked on again, by the machine itself or because the owner said so on its own page.
    pub(super) async fn clear_cards(&self) -> Result<(), StoreError> {
        let about = |card: &CardRow| {
            card_options(card).into_iter().find_map(|option| match option.action {
                Action::Outcome { id, go: true } => Some((card.id, id)),
                _ => None,
            })
        };
        let cards = self.ctx.store.open_cards(self.ctx.run_id).await?;
        let told: Vec<(i64, String)> = cards.iter().filter(|c| c.source == BY_RULES).filter_map(about).collect();
        if told.is_empty() {
            return Ok(());
        }
        let rows = self.ctx.store.outcomes(&self.ctx.settings.project).await?;
        for (card, id) in told {
            let stuck = rows.iter().any(|row| row.id == id && row.state == OutcomeState::Stuck);
            if !stuck && self.ctx.store.close_card(card, "it is worked on again").await? {
                self.ctx.emit(RunEvent::Desk);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "again_tests.rs"]
mod tests;
