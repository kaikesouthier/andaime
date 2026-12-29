//! What the last reviews did, so that the next one does not do it again.

use crate::run::RunCtx;
use andaime_store::{EventRow, Level, NewEvent, StoreError};

/// How the title of an event about an act of the overseer's starts.
const DID: &str = "The overseer ";
/// How long its acts stand in the digest.
const ACTS_MS: i64 = 4 * 3_600_000;
/// Most of them, newest first.
const ACTS_LISTED: u32 = 30;
/// After how many messages to one agent within [`ACTS_MS`] another one is no help.
pub(super) const TOLD_OFTEN: usize = 3;

/// Records what the overseer did, for the panel and for its own next reviews: a review starts
/// without the last one's memory, and told an agent the same thing a dozen times in a night.
pub(super) async fn did(ctx: &RunCtx, what: &str, detail: &str) {
    let event = NewEvent {
        level: Level::Info,
        kind: "overseer",
        subject: ctx.names.overseer(),
        title: format!("{DID}{what}"),
        detail: detail.to_owned(),
        link: "agents",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording what the overseer did failed");
    }
}

/// The overseer's acts of the last hours whose words start with `what`, newest first.
pub(super) async fn acts(ctx: &RunCtx, what: &str, now: i64) -> Result<Vec<EventRow>, StoreError> {
    ctx.store.events_titled("overseer", now - ACTS_MS, &format!("{DID}{what}"), ACTS_LISTED).await
}

/// What the overseer did in the last hours, one act a line with how long ago; empty when nothing.
pub(in crate::run::overseer) async fn acts_lines(
    ctx: &RunCtx,
    now: i64,
    line: impl Fn(i64, &str, &str) -> String,
) -> Result<Vec<String>, StoreError> {
    let acts = acts(ctx, "", now).await?;
    Ok(acts.iter().map(|e| line(e.at, e.title.strip_prefix(DID).unwrap_or(&e.title), &e.detail)).collect())
}
