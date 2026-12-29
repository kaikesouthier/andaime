//! How a new list takes the place of the one before.

use super::list::{Item, words};
use super::owner::goals;
use super::passages::Passages;
use super::state::{Asked, Keeping, Look, save};
use super::{WAITS_FOR_EYES, WAITS_FOR_YES};
use crate::brief::Brief;
use crate::run::{RunCtx, RunEvent};
use andaime_store::{FOR_OUTCOMES, Level, NewEvent, OutcomeData, OutcomeRow, OutcomeState, OutcomeStep, StoreError};

/// Makes the best list of the reading the one to keep, if there is one.
pub(super) fn keep_best(look: &mut Look) -> bool {
    let Some(reading) = &look.reading else { return false };
    let Some((list, missed)) = reading.best.clone() else { return false };
    let (version, answers) = (reading.version, reading.answers.clone());
    look.keeping = Some(Keeping { list, missed, version, answers });
    true
}

/// Puts the list in [`Look::keeping`] in the place of the one before. Doing it twice changes
/// nothing more.
pub(super) async fn replace(ctx: &RunCtx, brief: &Brief, look: &mut Look) -> Result<(), StoreError> {
    let Some(new) = look.keeping.clone() else { return Ok(()) };
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let first_time = look.read == 0;
    if first_time && brief.show_first && look.agreed.is_none() {
        look.agreed = Some(false);
    }
    let before = store.outcomes(project).await?;
    let mut questions: Vec<Asked> = look.questions.iter().filter(|q| q.answer.is_some()).cloned().collect();
    for asked in &mut questions {
        asked.followed |= new.answers.contains(&asked.question.asks);
    }
    for question in &new.list.questions {
        let old = look.open().find(|q| q.question.asks == question.asks);
        questions.push(Asked { question: question.clone(), card: old.and_then(|q| q.card), ..Asked::default() });
    }
    for old in look.open().filter(|old| !new.list.questions.iter().any(|q| q.asks == old.question.asks)) {
        if let Some(card) = old.card {
            store.close_card(card, "the brief answers it now").await?;
            ctx.emit(RunEvent::Desk);
        }
    }
    let (mut added, mut changed, mut gone) = (0, 0, Vec::new());
    for (n, item) in new.list.items.iter().enumerate() {
        let old = before.iter().find(|row| row.id == item.id);
        let (data, other) = merged(item, old, &questions);
        let new_words = old.is_none_or(|old| words(&old.data) != words(&data));
        store.put_outcome(project, &item.id, item.rank, data).await?;
        if other {
            store.drop_proof(project, &item.id, FOR_OUTCOMES).await?;
        }
        // One that was for the owner's eyes and that the machine can try by now begins like a new one.
        let was = old.map(|old| match old.state {
            OutcomeState::Waits if old.why == WAITS_FOR_EYES && !item.data.is_approval() => OutcomeState::Retired,
            state => state,
        });
        let state = match was {
            None | Some(OutcomeState::Retired) if item.data.is_approval() => {
                Some((OutcomeState::Waits, WAITS_FOR_EYES))
            }
            None | Some(OutcomeState::Retired) if n > 0 && look.agreed == Some(false) => {
                Some((OutcomeState::Waits, WAITS_FOR_YES))
            }
            Some(OutcomeState::Retired) => Some((OutcomeState::Active, "")),
            Some(OutcomeState::Stuck) if new_words => Some((OutcomeState::Active, "")),
            _ => None,
        };
        if let Some((state, why)) = state {
            store.set_outcome_state(project, &item.id, state, why).await?;
        }
        added += usize::from(old.is_none_or(|old| old.state == OutcomeState::Retired));
        changed += usize::from(old.is_some_and(|old| old.state != OutcomeState::Retired) && new_words);
    }
    let kept = |id: &str| new.list.items.iter().any(|i| i.id == id);
    for row in before.iter().filter(|row| row.state != OutcomeState::Retired && !kept(&row.id)) {
        let why = new.list.why_gone(&row.id).unwrap_or("the brief does not ask for it");
        store.set_outcome_state(project, &row.id, OutcomeState::Retired, why).await?;
        gone.push(format!("Gone: {}: {} ({why})", row.id, row.data.says));
    }
    // A brief that was replaced once more since is read again: its passages are not these.
    if new.version == brief.version {
        look.lines = Look::lines_of(&Passages::of(&brief.text), &new.list);
    }
    look.read = new.version;
    (look.questions, look.missed) = (questions, new.missed);
    (look.reading, look.keeping, look.stuck) = (None, None, false);
    save(store, project, look).await?;
    let (open, left) = (look.open().count(), gone.len());
    let title = match first_time {
        true => format!("The brief is read: {}, {open} open questions", goals(new.list.items.len())),
        false => format!("The list follows the brief again: {added} new, {changed} changed, {left} gone"),
    };
    let mut detail = gone;
    detail.extend(new.list.items.iter().map(|i| format!("{}: {}", i.id, i.data.says)));
    let (level, subject) = (Level::Info, String::new());
    store
        .add_event(NewEvent { level, kind: "outcome", subject, title, detail: detail.join("\n"), link: "overview" })
        .await?;
    tracing::info!(project, version = look.read, added, changed, gone = left, open, "the outcomes follow the brief");
    ctx.emit(RunEvent::Run);
    Ok(())
}

/// The words of `item` with what the project knows about `old`, and whether its steps are others.
fn merged(item: &Item, old: Option<&OutcomeRow>, questions: &[Asked]) -> (OutcomeData, bool) {
    let mut data = item.data.clone();
    let mut other = false;
    if let Some(old) = old {
        data.answer.clone_from(&old.data.answer);
        other = !old.data.steps.iter().map(OutcomeStep::asks).eq(data.steps.iter().map(OutcomeStep::asks));
        if !other {
            data.steps.clone_from(&old.data.steps);
        }
    }
    data.assumed = questions.iter().filter(|q| q.question.outcomes.contains(&item.id)).map(Asked::holds).collect();
    (data, other)
}
