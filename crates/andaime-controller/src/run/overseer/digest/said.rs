//! What the owner said lately, and what the overseer did itself.

use super::is_overseer;
use super::lines::how_long;
use crate::run::RunCtx;
use crate::run::overseer::tools::acts_lines;
use crate::run::overseer::{OWNER, OWNER_WROTE};
use andaime_store::{AgentRow, StoreError};
use std::collections::VecDeque;
use std::fmt::Write as _;

/// How long what the owner told an agent stays in the digest.
const OWNER_WORDS_MS: i64 = 6 * 3_600_000;
/// Most of these messages in the digest, and how much of each, in characters.
const OWNER_WORDS_LISTED: u32 = 12;
const OWNER_WORDS_CHARS: usize = 1500;
/// How much of an act's detail and of a review the digest repeats, in characters.
const ACT_CHARS: usize = 200;
const REVIEW_CHARS: usize = 500;
/// The overseer's last reviews in the digest.
const REVIEWS_LISTED: u32 = 3;

/// What the owner told the agents that work now, and the overseer, in the last hours; empty when
/// nothing. A review starts without the last one's memory, and would tell an agent the opposite.
pub(super) async fn owner_words(
    ctx: &RunCtx,
    agents: &[AgentRow],
    escalations: &VecDeque<(String, String)>,
    now: i64,
) -> Result<String, StoreError> {
    let mut d = String::new();
    let events = ctx.store.events_titled("agent", now - OWNER_WORDS_MS, OWNER_WROTE, OWNER_WORDS_LISTED).await?;
    for e in &events {
        let Some(agent) = agents.iter().find(|a| a.id == e.subject) else { continue };
        // What came in since the last review stands under the escalations.
        let is_news = escalations.iter().any(|(from, words)| from == OWNER && words.contains(&e.detail));
        let to = match &agent.task_id {
            _ if is_overseer(agent) && !is_news => "you".to_owned(),
            Some(task) => format!("{} (now on {task})", agent.id),
            None => continue,
        };
        let ago = how_long(u64::try_from(now.saturating_sub(e.at)).unwrap_or(0));
        let _ = writeln!(d, "- to {to}, {ago} ago: {}", on_one_line(&e.detail, OWNER_WORDS_CHARS));
    }
    if !d.is_empty() {
        d.insert_str(
            0,
            "\n## What the owner said in the last hours\n\nThese are the owner's words, newest first, and they stand: \
             never tell an agent the opposite, nor to undo what they allow.\n\n",
        );
    }
    Ok(d)
}

/// What the overseer did and found in its last reviews; empty before the first.
pub(super) async fn own_acts(ctx: &RunCtx, now: i64) -> Result<String, StoreError> {
    let ago = |at: i64| how_long(u64::try_from(now.saturating_sub(at)).unwrap_or(0));
    let line = |at: i64, what: &str, detail: &str| {
        let detail = if detail.is_empty() { String::new() } else { format!(": {}", on_one_line(detail, ACT_CHARS)) };
        format!("- {} ago: {what}{detail}", ago(at))
    };
    let acts = acts_lines(ctx, now, line).await?;
    let reviews = ctx.store.recent_reviews(ctx.run_id, REVIEWS_LISTED).await?;
    if acts.is_empty() && reviews.is_empty() {
        return Ok(String::new());
    }
    let mut d = "\n## What you did in the last hours\n\nNewest first. Do not say or ask the same again: look at what \
                 came of it, and try something else if nothing did.\n\n"
        .to_owned();
    for act in acts {
        let _ = writeln!(d, "{act}");
    }
    for r in reviews {
        let _ = writeln!(d, "- {} ago, your review: {}", ago(r.at), on_one_line(&r.summary, REVIEW_CHARS));
    }
    Ok(d)
}

/// The owner's words on one line, cut to `max` characters.
pub(super) fn on_one_line(words: &str, max: usize) -> String {
    let line: String = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line = line.chars().filter(|c| !c.is_control());
    let kept: String = line.by_ref().take(max).collect();
    if line.next().is_some() { kept + "…" } else { kept }
}
