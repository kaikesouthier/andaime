//! The cards of the overseer's desk, as the page shows them.

use super::attention::{MAX_ATTENTION, attention_from_item};
use super::health::status_contradicts_health;
use super::issue::RunHealth;
use super::shape::{At, Attention, Card, CardOption, Desk};
use super::thresholds::STATUS_CARD_TTL_MS;
use crate::run::desk::rules::Triage;
use crate::run::desk::{FROM_OVERSEER, card_options};
use andaime_store::{CardKind, CardRow};
use std::collections::{HashMap, HashSet};

/// Cards of each kind the desk shows, and the machine's items its fold lists.
const MAX_CARDS: usize = 6;
const MAX_MACHINE_ITEMS: usize = 6;

/// The attention list and the desk from the rules' triage and the open cards: live health issues
/// first (added by the caller), the owner's items a card speaks for fold under it, the rest stay
/// listed; the machine's are only counted. A status card leaves the desk when its covered items
/// resolve, when it is older than [`STATUS_CARD_TTL_MS`], or when its words contradict the live
/// health snapshot.
pub(super) fn desk(triage: Triage, cards: &[CardRow], health: &RunHealth, now: i64) -> (Vec<Attention>, Desk) {
    let Triage { owner, machine } = triage;
    let open: HashSet<i64> = owner.iter().flat_map(|i| i.ids.iter().copied()).collect();
    let decisions_shown: Vec<&CardRow> =
        cards.iter().filter(|c| c.kind == CardKind::Decision).take(MAX_CARDS).collect();
    // A status whose items are all resolved, that is too old, or that contradicts the live facts
    // has nothing left to say; the desk's next pass takes it off.
    let statuses_shown: Vec<&CardRow> = cards
        .iter()
        .rev()
        .filter(|c| {
            c.kind == CardKind::Status
                && c.covers.iter().any(|id| open.contains(id))
                && now.saturating_sub(c.created_at) < STATUS_CARD_TTL_MS
                && status_contradicts_health(&format!("{} {}", c.title, c.line), health).is_none()
        })
        .take(MAX_CARDS)
        .collect();
    let covered: HashSet<i64> =
        decisions_shown.iter().chain(&statuses_shown).flat_map(|c| c.covers.iter().copied()).collect();
    // A covered item folds under the card that names any of its events.
    let mut by_id: HashMap<i64, Attention> = HashMap::new();
    let mut attention = Vec::new();
    for item in owner {
        if let Some(id) = item.ids.iter().copied().find(|id| covered.contains(id)) {
            by_id.insert(id, attention_from_item(item));
        } else if attention.len() < MAX_ATTENTION {
            attention.push(attention_from_item(item));
        }
    }
    let card =
        |c: &CardRow| Card { covered: c.covers.iter().filter_map(|id| by_id.get(id).cloned()).collect(), ..card_of(c) };
    let decisions = decisions_shown.into_iter().map(&card).collect();
    let statuses = statuses_shown.into_iter().map(&card).collect();
    let desk = Desk {
        decisions,
        statuses,
        machine: machine.iter().map(|i| i.count).sum(),
        machine_items: machine.into_iter().take(MAX_MACHINE_ITEMS).map(attention_from_item).collect(),
    };
    (attention, desk)
}

/// `c` for the panel, without the items it covers and without pictures.
fn card_of(c: &CardRow) -> Card {
    Card {
        id: c.id,
        kind: c.kind,
        matter: c.matter,
        title: c.title.clone(),
        line: c.line.clone(),
        options: card_options(c)
            .into_iter()
            .map(|o| CardOption {
                does: o.action.does(),
                words: o.action.takes_words(),
                key: o.key,
                label: o.label,
                consequence: o.consequence,
                recommended: o.recommended,
            })
            .collect(),
        details: c.details.clone(),
        waiting: c.waiting.clone(),
        from: if c.source == FROM_OVERSEER { FROM_OVERSEER } else { "desk" },
        at: At::Ms(c.created_at),
        covered: Vec::new(),
        shots: Vec::new(),
    }
}

/// The questions among `cards` that a project's page shows, as [`card_of`] says them.
pub(crate) fn questions(cards: &[CardRow]) -> Vec<Card> {
    cards.iter().filter(|c| c.kind == CardKind::Decision).take(MAX_CARDS).map(card_of).collect()
}

#[cfg(test)]
#[path = "desk_tests.rs"]
mod tests;
