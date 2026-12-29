//! Questions to the owner: only what is the owner's to decide, once, and taken back when it is settled.

use super::{FLAGS_READ, arg, failed};
use crate::run::desk::{
    Action, CardOption, FROM_OVERSEER, MAX_OPEN_ASKS, card_options, fits_matter, line, matter_arg, not_the_owners,
    optional_line, optional_text,
};
use crate::run::plan::Queued;
use crate::run::{RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_store::{CardKind, CardState, NewCard};
use serde_json::Value;
use std::time::Duration;

/// A question for the owner, at most, in words and characters: the desk shortens it further.
const ASK_WORDS: usize = 30;
pub(super) const ASK_CHARS: usize = 240;
/// The newest cards a question is checked against, so an answered question is not asked again.
const RECENT_ASKS: u32 = 50;

/// How long a tool waits to hear what became of its plan request. The plan master answers at
/// once unless it is held.
pub(super) const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// Whether a pause reason is about money: the budget, its cap or the spend.
pub(super) fn about_spend(reason: &str) -> bool {
    let r = reason.to_lowercase();
    ["spend", "budget", "cost", "dollar", "money", "throttl", "price", "bill", "credit", "$"]
        .iter()
        .any(|w| r.contains(w))
}

/// What became of a plan request, as the overseer hears it: only what waits was accepted.
pub(super) fn told(queued: Option<Queued>, what: &str) -> Result<HostResult, HostResult> {
    Ok(HostResult::ok(match queued {
        None => format!("Sent: the plan master has not taken in {what} yet; it will when it goes on."),
        Some(Queued::Waiting { behind: 0 }) => format!("Queued: {what} is next."),
        Some(Queued::Waiting { behind }) => format!("Queued: {what} waits behind {behind} other request(s)."),
        Some(Queued::Joined) => format!("Added: {what} was waiting already, and has your instructions now."),
        Some(Queued::Running) => {
            return Err(HostResult::error(format!(
                "Error: not queued: a planner works on {what} now. See what it brings first."
            )));
        }
        Some(Queued::NoRoom) => {
            return Err(HostResult::error(format!(
                "Error: not queued: {what} waits already, with as many instructions as one plan takes. See what it \
                 brings first."
            )));
        }
        Some(Queued::Full) => {
            return Err(HostResult::error(
                "Error: not queued: as many plans wait as may. Ask again in a later review, if it still matters.",
            ));
        }
    }))
}

/// Whether a text asks the owner something.
pub(super) fn asks_something(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    lower.contains('?')
        || ["decide", "should ", "whether", "do you want", "please confirm", "let me know"]
            .iter()
            .any(|w| lower.starts_with(w) || lower.contains(&format!(" {w}")))
}

/// `ask_owner`: a question on the owner's desk, refused unless it is one of the owner's matters.
/// The answer comes back as the owner's escalation; meanwhile the machine goes on with
/// everything the question does not hold up.
pub(in crate::run) async fn ask_owner(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let matter = matter_arg(args)?;
    let question = line(args, "question", ASK_CHARS, ASK_WORDS)?;
    let waiting = optional_line(args, "waiting", 160)?;
    let details = optional_text(args, "details", 600)?;
    let list = args.get("options").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if !(2..=3).contains(&list.len()) {
        return Err(HostResult::error("Error: give two or three options."));
    }
    let mut options = Vec::with_capacity(list.len());
    for (o, key) in list.iter().zip(["a", "b", "c"]) {
        options.push(CardOption {
            key: key.into(),
            label: line(o, "label", 32, 4)?,
            consequence: line(o, "consequence", 120, usize::MAX)?,
            recommended: o.get("recommended").and_then(Value::as_bool).unwrap_or(false),
            action: Action::Answer,
        });
    }
    if options.iter().filter(|o| o.recommended).count() != 1 {
        return Err(HostResult::error("Error: mark exactly one option as recommended."));
    }
    // The question itself (or its details) says what it is about, not only its options.
    if !fits_matter(matter, &format!("{question} {waiting} {details}")) {
        return Err(not_the_owners(matter));
    }
    let open = ctx.store.open_cards(ctx.run_id).await.map_err(|e| failed(&e))?;
    let asks: Vec<_> = open.iter().filter(|c| c.kind == CardKind::Decision).collect();
    if let Some(same) = asks.iter().find(|c| c.title.eq_ignore_ascii_case(&question)) {
        return Ok(HostResult::ok(format!("The owner has this question already (D-{}); go on.", same.id)));
    }
    let recent = ctx.store.recent_cards(ctx.run_id, RECENT_ASKS).await.map_err(|e| failed(&e))?;
    if let Some(done) = recent
        .iter()
        .find(|c| matches!(c.state, CardState::Answered | CardState::Merged) && c.title.eq_ignore_ascii_case(&question))
    {
        return Ok(HostResult::ok(format!(
            "The owner answered this already (D-{}): the answer came as an escalation from the owner. Act on it.",
            done.id
        )));
    }
    if asks.iter().filter(|c| c.source == FROM_OVERSEER).count() >= MAX_OPEN_ASKS {
        return Err(HostResult::error(format!(
            "Error: {MAX_OPEN_ASKS} questions already wait for the owner. Decide this one yourself, or wait for their \
             answers."
        )));
    }
    let card = NewCard {
        run_id: ctx.run_id,
        kind: CardKind::Decision,
        matter,
        source: FROM_OVERSEER.into(),
        title: question,
        line: String::new(),
        options: serde_json::to_value(&options)
            .map_err(|_| HostResult::error("Error: the options could not be stored."))?,
        details,
        waiting,
        covers: Vec::new(),
        asks: Vec::new(),
    };
    let id = ctx.store.add_card(card).await.map_err(|e| failed(&e))?;
    ctx.emit(RunEvent::Desk);
    Ok(HostResult::ok(format!(
        "D-{id} is on the owner's desk. Go on with everything it does not hold up; the owner's answer comes as an \
         escalation from the owner."
    )))
}

/// `withdraw_question`: takes a question off the owner's desk that the run has settled since. Only
/// one that came from the overseer, asked or flagged: what the machine's rules put before the
/// owner, such as a budget, stays there.
pub(super) async fn withdraw_question(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let question = arg(args, "question")?;
    let reason = line(args, "reason", ASK_CHARS, usize::MAX)?;
    let id: i64 = question
        .trim_start_matches(['D', 'd', '-'])
        .parse()
        .map_err(|_| HostResult::error("Error: `question` is an id from the digest, such as D-12."))?;
    let open = ctx.store.open_cards(ctx.run_id).await.map_err(|e| failed(&e))?;
    let Some(card) = open.iter().find(|c| c.id == id && c.kind == CardKind::Decision) else {
        return Err(HostResult::error(format!("Error: no question D-{id} waits for the owner.")));
    };
    let flags = ctx.store.notable_events_of(vec!["owner".into()], FLAGS_READ).await.map_err(|e| failed(&e))?;
    let own = |event: &i64| flags.iter().any(|f| f.id == *event);
    if !card.covers.iter().all(own) || (card.covers.is_empty() && card.asks.is_empty() && card.source != FROM_OVERSEER)
    {
        return Err(HostResult::error(format!("Error: D-{id} is not from you: it stays until the owner answers it.")));
    }
    if ctx.store.close_card(id, &format!("the overseer withdrew it: {reason}")).await.map_err(|e| failed(&e))? {
        ctx.emit(RunEvent::Desk);
    }
    Ok(HostResult::ok(format!("D-{id} is off the owner's desk.")))
}

/// The answer to the overseer's question `card` with the option the owner picked, as the
/// owner's words for its next review.
#[must_use]
pub fn answer_line(card: &andaime_store::CardRow, picked: &CardOption) -> String {
    let others: Vec<String> =
        card_options(card).iter().filter(|o| o.key != picked.key).map(|o| format!("\"{}\"", o.label)).collect();
    format!(
        "Answer to D-{} \"{}\": \"{}\" ({}), not {}.",
        card.id,
        card.title,
        picked.label,
        picked.consequence,
        others.join(" or ")
    )
}

#[cfg(test)]
#[path = "ask_tests.rs"]
mod tests;
