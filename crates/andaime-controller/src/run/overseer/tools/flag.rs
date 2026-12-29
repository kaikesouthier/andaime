//! The overseer tells the owner something, and asks nothing with it.

use super::ask::asks_something;
use super::failed;
use crate::run::RunCtx;
use crate::run::desk::{fits_matter, line, matter_arg, not_the_owners, optional_text};
use andaime_agent::HostResult;
use andaime_store::{Level, NewEvent};
use serde_json::Value;

/// `flag_owner`.
pub(super) async fn flag_owner(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let matter = matter_arg(args)?;
    let title = line(args, "title", 120, 16)?;
    let detail = optional_text(args, "detail", 600)?;
    if asks_something(&title) || asks_something(&detail) {
        return Err(HostResult::error(
            "Error: `flag_owner` tells the owner; it asks nothing. A question only the owner answers goes \
             through `ask_owner`; anything else, decide yourself.",
        ));
    }
    if !fits_matter(matter, &format!("{title} {detail}")) {
        return Err(not_the_owners(matter));
    }
    let event = NewEvent {
        level: Level::Warn,
        kind: "owner",
        subject: matter.as_str().into(),
        title,
        detail,
        link: "overview",
    };
    ctx.store.add_event(event).await.map_err(|e| failed(&e))?;
    Ok(HostResult::ok("The owner is told."))
}
