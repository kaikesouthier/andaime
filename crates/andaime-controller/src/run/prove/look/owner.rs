//! What the owner is shown of the list and asked about it, and what follows from what they say.

use super::state::{Look, load, rows, save};
use super::{LOOK, WAITS_FOR_YES};
use crate::run::desk::{Action, CardOption};
use crate::run::prove::round::Prover;
use crate::run::prove::write::why;
use crate::run::prove::{Standing, standing, wave};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{
    CardKind, CardRow, CardState, Level, Matter, NewCard, OutcomeRow, OutcomeState, StoreError, TaskRow,
};
use serde::{Deserialize, Serialize};

/// What the owner says about what was made of their brief.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum Say {
    /// Yes to the whole list.
    Agree,
    /// Only the first outcome, until they say yes.
    Hold,
    /// Read the brief again after nobody could make a list from it.
    Again,
    /// Leave it at that.
    Leave,
    /// The answer to a question the brief left open.
    Answer { asks: String, option: usize },
    /// The answer to a question the plan of the whole project leaves to them ([`wave`]).
    Plan { asks: String, option: usize },
}

impl Say {
    /// What a click does, for the panel.
    pub(crate) fn does(&self) -> String {
        match self {
            Self::Agree => "Works on the whole list".into(),
            Self::Hold => "Works on the first goal only".into(),
            Self::Again => "Has the brief read again".into(),
            Self::Leave => "Leaves it as it is".into(),
            Self::Answer { option: 0, .. } | Self::Plan { option: 0, .. } => "Keeps what was taken for granted".into(),
            Self::Plan { .. } => "Has the plan changed to it".into(),
            Self::Answer { .. } => "Changes the goals that depend on it".into(),
        }
    }
}

impl Prover {
    /// Asks the owner once whether the brief is read again after nobody made a list from it.
    pub(super) async fn no_list(&self, look: &mut Look, ended: &[TaskRow]) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        look.stuck = true;
        save(&ctx.store, &ctx.settings.project, look).await?;
        let reasons: Vec<String> = ended.iter().map(|t| format!("- {}: {}", t.id, why(t))).collect();
        let options = [
            option("a", "Try again", "The brief is read again from the start", true, Say::Again),
            option("b", "Leave it", "Nothing happens until you change the brief", false, Say::Leave),
        ];
        let title = "Your brief did not become a list of goals. Try again?";
        card(ctx, title, "Three agents tried. A clearer brief helps most.", &options, reasons.join("\n"), "").await?;
        self.tell(Level::Warn, "", "Nobody could make a list from the brief".into(), reasons.join("\n")).await;
        Ok(())
    }

    /// Puts before the owner what they have not seen: what was understood, and what is open.
    pub(super) async fn ask_owner(&self, look: &mut Look, rows: &[OutcomeRow]) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let (store, project) = (&ctx.store, &ctx.settings.project);
        if look.read == 0 || look.questions.is_empty() && look.shown > 1 {
            return Ok(());
        }
        let before = look.clone();
        let open: Vec<i64> = store.open_cards(ctx.run_id).await?.into_iter().map(|c| c.id).collect();
        for asked in look.questions.iter_mut().filter(|q| q.answer.is_none()) {
            if let Some(id) = asked.card {
                // Answered: what follows from it is on its way.
                let there = |c: CardRow| c.run_id == ctx.run_id && c.state == CardState::Answered;
                if open.contains(&id) || store.card(id).await?.is_some_and(there) {
                    continue;
                }
            }
            let q = &asked.question;
            let options = q.options.iter().zip(["a", "b", "c"]).enumerate().map(|(n, (o, key))| {
                let say = Say::Answer { asks: q.asks.clone(), option: n };
                option(key, &o.label, &o.means, n == 0, say)
            });
            let options: Vec<CardOption> = options.collect();
            let touches: Vec<&str> =
                rows.iter().filter(|r| q.outcomes.contains(&r.id)).map(|r| r.data.says.as_str()).collect();
            let default = q.options.first().map_or("", |o| o.label.as_str());
            let line = format!("Your brief leaves it open. Until you answer: {default}");
            asked.card = Some(card(ctx, &q.asks, &line, &options, String::new(), &touches.join("; ")).await?);
        }
        let first_works = match rows.iter().find(|r| !r.data.is_approval()) {
            Some(first) => {
                let last = store.last_proof_runs(project).await?;
                standing(first, last.get(&first.id)) == Standing::Works
            }
            None => false,
        };
        let again = look.shown == 1 && look.agreed == Some(false) && first_works;
        if look.shown == 0 || again {
            self.show_list(look, rows, again).await?;
            look.shown += 1;
        }
        if *look != before {
            save(store, project, look).await?;
        }
        Ok(())
    }

    /// The card with what was understood of the brief.
    async fn show_list(&self, look: &Look, rows: &[OutcomeRow], again: bool) -> Result<(), StoreError> {
        let lines: Vec<String> =
            rows.iter().enumerate().map(|(n, row)| format!("{}. {}", n + 1, row.data.says)).collect();
        let mut details = lines.join("\n");
        if !look.missed.is_empty() {
            details += &format!("\n\nThe one who checked the list still misses:\n- {}", look.missed.join("\n- "));
        }
        let waits = look.agreed == Some(false);
        let title = if again { "The first goal works. Build the rest?" } else { "Is this what you want built?" };
        let (line, yes, no) = match waits {
            true => (
                "Only the first is worked on until you say yes.",
                "The others are worked on too, in this order",
                "Only the first is worked on. Change the list, then say yes",
            ),
            false => (
                "Work on it has begun. You can change the list at any time.",
                "Work goes on in this order",
                "Only the first is worked on until you say yes",
            ),
        };
        let line = format!("{} from your brief. {line}", goals(rows.len()));
        let options =
            [option("a", "Yes, build it", yes, true, Say::Agree), option("b", "Not yet", no, false, Say::Hold)];
        card(&self.ctx, title, &line, &options, details, "").await.map(drop)
    }
}

pub(super) fn goals(n: usize) -> String {
    if n == 1 { "1 goal".to_owned() } else { format!("{n} goals") }
}

pub(in crate::run::prove) fn option(
    key: &str,
    label: &str,
    consequence: &str,
    recommended: bool,
    say: Say,
) -> CardOption {
    CardOption {
        key: key.into(),
        label: label.into(),
        consequence: consequence.into(),
        recommended,
        action: Action::Brief { say },
    }
}

/// Puts a decision on the owner's desk, once: one that is there already is found by its title.
pub(in crate::run::prove) async fn card(
    ctx: &RunCtx,
    title: &str,
    line: &str,
    options: &[CardOption],
    details: String,
    waiting: &str,
) -> Result<i64, StoreError> {
    if let Some(there) = ctx.store.open_cards(ctx.run_id).await?.into_iter().find(|c| c.title == title) {
        return Ok(there.id);
    }
    let card = NewCard {
        run_id: ctx.run_id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "rules".into(),
        title: title.to_owned(),
        line: line.to_owned(),
        options: serde_json::to_value(options).map_err(|_| StoreError::Encode("a card's options"))?,
        details,
        waiting: waiting.to_owned(),
        covers: Vec::new(),
        asks: Vec::new(),
    };
    let id = ctx.store.add_card(card).await?;
    ctx.emit(RunEvent::Desk);
    Ok(id)
}

/// Does what the owner said about what was made of their brief.
///
/// # Errors
/// The store failed.
pub(crate) async fn said(ctx: &RunCtx, say: &Say) -> Result<(), StoreError> {
    if let Say::Plan { asks, option } = say {
        return wave::said(ctx, asks, *option).await;
    }
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let _one = LOOK.lock().await;
    let mut look = load(store, project).await?;
    match say {
        Say::Leave | Say::Plan { .. } => return Ok(()),
        Say::Again => {
            look.stuck = false;
            look.reading = None;
        }
        Say::Agree => {
            look.agreed = look.agreed.map(|_| true);
            for row in rows(store, project).await? {
                if row.state == OutcomeState::Waits && row.why == WAITS_FOR_YES {
                    store.set_outcome_state(project, &row.id, OutcomeState::Active, "").await?;
                }
            }
        }
        Say::Hold => {
            look.agreed = Some(false);
            for row in rows(store, project).await?.iter().skip(1) {
                if row.state == OutcomeState::Active && row.best == 0 {
                    store.set_outcome_state(project, &row.id, OutcomeState::Waits, WAITS_FOR_YES).await?;
                }
            }
        }
        Say::Answer { asks, option } => {
            let Some(asked) = look.questions.iter_mut().find(|q| q.question.asks == *asks) else { return Ok(()) };
            if *option >= asked.question.options.len() {
                return Ok(());
            }
            asked.answer = Some(*option);
            // What was taken for granted holds: the list says it already.
            asked.followed = *option == 0;
            if asked.followed {
                let (asked, holds) = (asked.clone(), asked.holds());
                for mut row in rows(store, project).await? {
                    if asked.question.outcomes.contains(&row.id) {
                        row.data.assumed.retain(|a| !a.starts_with(asks.as_str()));
                        row.data.assumed.push(holds.clone());
                        store.put_outcome(project, &row.id, row.rank, row.data).await?;
                    }
                }
            }
        }
    }
    save(store, project, &look).await?;
    ctx.emit(RunEvent::Run);
    Ok(())
}
