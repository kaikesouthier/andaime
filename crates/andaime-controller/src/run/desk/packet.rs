//! What the desk agent reads at the start of a pass.

use super::options::card_options;
use super::rules::{Class, Triage};
use super::{DETAILS_CHARS, FROM_OVERSEER, LINE_CHARS};
use crate::run::RunCtx;
use crate::run::overseer::{DATA_NOTE, digest};
use crate::run::plan::quote;
use andaime_store::{CardRow, StoreError};
use std::collections::{HashSet, VecDeque};
use std::fmt::Write as _;

/// An item's title or detail in the desk's packet.
const ITEM_CHARS: usize = 300;

/// A card's options in the packet, one per line.
fn option_lines(card: &CardRow) -> String {
    let mut out = String::new();
    for o in card_options(card) {
        let mark = if o.recommended { " (recommended)" } else { "" };
        let _ = writeln!(out, "  - {}{mark}: {}", quote(&o.label, 60), quote(&o.consequence, LINE_CHARS));
    }
    out
}

/// The desk's packet: the overseer's digest of the run, then what is the owner's.
pub(super) async fn packet(ctx: &RunCtx, triage: &Triage, cards: &[CardRow]) -> Result<String, StoreError> {
    let run = digest(ctx, &VecDeque::new(), &HashSet::new()).await?;
    let mut d = String::with_capacity(run.len() + 4096);
    d.push_str(&run);
    d.push_str("\n# The owner's desk\n\n");
    let _ = writeln!(d, "{DATA_NOTE}");

    d.push_str("\n## Questions from the overseer to the owner\n\n");
    let asks: Vec<&CardRow> = cards.iter().filter(|c| c.source == FROM_OVERSEER).collect();
    if asks.is_empty() {
        d.push_str("None.\n");
    }
    for c in &asks {
        let _ = writeln!(d, "- D-{} ({}): {}", c.id, c.matter, quote(&c.title, ITEM_CHARS));
        d.push_str(&option_lines(c));
        if !c.waiting.is_empty() {
            let _ = writeln!(d, "  waiting on it: {}", quote(&c.waiting, LINE_CHARS));
        }
        if !c.details.is_empty() {
            let _ = writeln!(d, "  details: {}", quote(&c.details, DETAILS_CHARS));
        }
    }

    d.push_str("\n## Open owner items\n\n");
    if triage.owner.is_empty() {
        d.push_str("None.\n");
    }
    for i in &triage.owner {
        let Class::Owner(matter) = i.class else { continue };
        let times = if i.count > 1 { format!(" ({}x)", i.count) } else { String::new() };
        let _ =
            write!(d, "- #{} [{}, {matter}]{times} {}", i.event.id, i.event.level, quote(&i.event.title, ITEM_CHARS));
        if !i.event.detail.is_empty() {
            let _ = write!(d, ": {}", quote(&i.event.detail, ITEM_CHARS));
        }
        d.push('\n');
    }

    d.push_str("\n## Cards on the desk\n\n");
    let own: Vec<&CardRow> = cards.iter().filter(|c| c.source != FROM_OVERSEER).collect();
    if own.is_empty() {
        d.push_str("None.\n");
    }
    for c in own {
        let covers: Vec<String> = c.covers.iter().map(|id| format!("#{id}")).collect();
        let _ = writeln!(
            d,
            "- D-{} {} ({}): {}; covers {}",
            c.id,
            c.kind,
            c.matter,
            quote(&c.title, ITEM_CHARS),
            covers.join(", ")
        );
    }

    let machine: u32 = triage.machine.iter().map(|i| i.count).sum();
    let _ = write!(
        d,
        "\n## Handled by the machine\n\n{machine} open items (failed tools, paused agents, send-backs and the like): the \
         machine resolves them and they never become cards.\n\nWrite only the cards that are needed, with \
         `decision_card` and `status_card`, then call `finish_desk`.\n"
    );
    Ok(d)
}
