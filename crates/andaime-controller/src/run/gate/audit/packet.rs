//! What the auditor of a change reads: the task, the change, and what is known beside them.

mod parts;

use super::Review;
use super::told::told;
use crate::git::{Held, Undone};
use crate::run::gate::{GateError, rounds, sources};
use crate::run::prove::{self, kept};
use crate::run::{RunCtx, shown, skills, undone};
use crate::sandbox::WORKDIR;
use andaime_store::{TaskRow, now_ms};
use parts::with_parts;

/// The auditor is told how the builder showed the pages if that was not longer ago than this.
const LOOK_KNOWN_FOR_MS: i64 = 7 * 24 * 3_600_000;
/// A longer call than this is no help to read.
const MAX_LOOK_CHARS: usize = 4000;
/// The most characters of an auditor's packet. Its system prompt, with the project's standards, comes on
/// top, and the models that audit take some 74,000 in one message.
pub(super) const MAX_PACKET_CHARS: usize = 60_000;
/// The most characters of what earlier audits asked for.
const ROUNDS_CHARS: usize = 8_000;
/// The most characters of what the builder reports, and of one field of it.
pub(super) const REPORT_CHARS: usize = 4_000;
/// What stays of each part of a packet that is too long, in characters.
const PART_FLOOR: usize = 1_500;
/// The most one table may hold for its sources to be looked up, and all tables of a change together.
const TABLE_BYTES: usize = 4 << 20;
const TABLES_BYTES: usize = 16 << 20;
/// Stands where the rest of such a part was.
pub(super) const LEFT_OUT: &str = "[the rest is left out]";

/// What the auditor is told beside the task and the change.
#[derive(Clone, Debug, Default)]
pub(super) struct Beside {
    /// What the task was first asked for.
    pub(super) asked: String,
    /// The owner's brief for the project.
    pub(super) brief: String,
    /// The files that belong to the owner.
    pub(super) owners: Option<String>,
    /// How the pages can be shown.
    pub(super) shown: Option<String>,
    /// The outcome the task is for, and what the tries of it found.
    pub(super) outcome: String,
    pub(super) tried: String,
    /// What the owner and the overseer told its builders.
    pub(super) told: String,
    /// What the builder says of tests that have to change for this.
    pub(super) claims: String,
    pub(super) skills: String,
    /// The services with a hidden key the change may use.
    pub(super) services: Option<String>,
    /// What earlier audits asked for, by round, the newest last.
    pub(super) rounds: Vec<Vec<String>>,
    /// The pages it names as sources that never gave anybody a page.
    pub(super) unopened: Vec<String>,
    /// What it takes away that others brought a short time ago.
    pub(super) undone: Vec<Undone>,
}

impl Beside {
    /// Reads it all. What cannot be read is left out: the change is judged all the same.
    pub(super) async fn of(ctx: &RunCtx, review: &Review<'_>, on_pages: bool, changed: &[String]) -> Self {
        let task = review.task;
        let unread = |what: &str, error: &dyn std::fmt::Display| {
            tracing::warn!(task = %task.id, %error, "could not read {what} for the auditor");
        };
        let asked = crate::run::origin::first_asked(&ctx.store, task).await.unwrap_or_else(|e| {
            unread("what a task was first asked for", &e);
            None
        });
        let brief = crate::brief::of(&ctx.store, &ctx.settings.project).await.unwrap_or_else(|e| {
            unread("the brief", &e);
            None
        });
        let (project, kept) = (&ctx.settings.project, &ctx.settings.gate.owned);
        let owners = crate::brief::owners(&ctx.store, project, kept).await.unwrap_or_else(|e| {
            unread("which files are the owner's", &e);
            None
        });
        let (outcome, tried) = prove::tool::tell_auditor(ctx, task)
            .await
            .unwrap_or_else(|e| {
                unread("the outcome a task is for", &e);
                None
            })
            .unwrap_or_default();
        let claims = kept::tell_auditor(ctx, task).await.unwrap_or_else(|e| {
            unread("which tests a builder says have to change", &e);
            None
        });
        let said = told(ctx, task).await.unwrap_or_else(|e| {
            unread("what a builder was told", &e);
            String::new()
        });
        let rounds = rounds::before(ctx, &task.id, review.entry).await.unwrap_or_else(|e| {
            unread("what earlier audits asked for", &e);
            Vec::new()
        });
        Self {
            asked: asked.unwrap_or_default(),
            brief: brief.map(|b| b.text).unwrap_or_default(),
            owners,
            shown: if on_pages { how_shown(ctx, &task.id).await } else { None },
            outcome,
            tried,
            told: said,
            claims: claims.unwrap_or_default(),
            skills: skills::for_auditor(&skills::of_task(ctx, task, changed).await.0).unwrap_or_default(),
            services: ctx.hub.services().and_then(|s| s.told_short(&ctx.settings.project)),
            rounds,
            unopened: unopened(ctx, review.between, changed).await.unwrap_or_else(|e| {
                unread("which sources were ever opened", &e);
                Vec::new()
            }),
            undone: undone::of(ctx, &task.id, review.between).await,
        }
    }
}

/// The pages that the tables among the `changed` files name as sources since the first commit of `between`, and that
/// no agent ever got to see. Only a project that reads under a limit has a record to tell by.
pub(super) async fn unopened(
    ctx: &RunCtx,
    between: (&str, &str),
    changed: &[String],
) -> Result<Vec<String>, GateError> {
    let project = &ctx.settings.project;
    let Some(reader) = ctx.hub.services().and_then(|s| s.reading().of(project).cloned()) else { return Ok(Vec::new()) };
    let tables: Vec<&str> = changed.iter().map(String::as_str).filter(|path| sources::is_data(path)).collect();
    if tables.is_empty() {
        return Ok(Vec::new());
    }
    let texts = async |commit: &str| -> Result<String, GateError> {
        let ids = ctx.repos.ids(project, commit, &tables).await?;
        let ids: Vec<String> = ids.into_iter().flatten().collect();
        let held = ctx.repos.contents(project, &ids, (TABLE_BYTES, TABLES_BYTES)).await?;
        let text = held.into_iter().filter_map(|held| match held {
            Held::Bytes(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Held::Long | Held::Over => None,
        });
        Ok(text.collect::<Vec<_>>().join("\n"))
    };
    let pages = sources::new_pages(&texts(between.0).await?, &texts(between.1).await?);
    reader.never_opened(pages).await.map_err(|e| GateError::Worker(format!("the record of read pages: {e}")))
}

/// The lines of a diff action's answer.
pub(super) fn patch_of(diff: &serde_json::Value) -> &str {
    diff.get("patch").and_then(|s| s.as_str()).unwrap_or_default().trim_end()
}

/// The task packet. One that is too long loses of what earlier audits asked for, then of what the
/// tries found and of the skills, and of the change itself last.
pub(super) fn packet(
    t: &TaskRow,
    diff: &serde_json::Value,
    checks: &[String],
    pages: &[String],
    beside: &Beside,
) -> String {
    let patch = patch_of(diff);
    let points = rounds::told(&beside.rounds, ROUNDS_CHARS);
    let whole = with_parts(t, diff, checks, pages, beside, [&points, &beside.tried, &beside.skills, patch]);
    let mut over = whole.chars().count().saturating_sub(MAX_PACKET_CHARS);
    if over == 0 {
        return whole;
    }
    let shorter = rounds::told(&beside.rounds, points.chars().count().saturating_sub(over).max(PART_FLOOR));
    over = over.saturating_sub(points.chars().count().saturating_sub(shorter.chars().count()));
    let mut cut = |part: &str| {
        let length = part.chars().count();
        let kept = length.saturating_sub(over).max(PART_FLOOR).min(length);
        over -= length - kept;
        let text: String = part.chars().take(kept).collect();
        if kept < length { format!("{text}\n{LEFT_OUT}") } else { text }
    };
    let (tried, skills, patch) = (cut(&beside.tried), cut(&beside.skills), cut(patch));
    with_parts(t, diff, checks, pages, beside, [&shorter, &tried, &skills, &patch])
}

/// How the pages of `task` can be shown: as its builder last did, or else as others did lately.
async fn how_shown(ctx: &RunCtx, task: &str) -> Option<String> {
    match last_look(ctx, task).await {
        Some((input, alone)) => {
            let session = if alone {
                " Its cookie is a session of the builder's own copy, which yours does not know: sign in with `sign_in` \
                 and a test account instead."
            } else {
                ""
            };
            Some(format!(
                "This call showed the pages to who made the change; build, start and sign in the same way, and choose \
                 pages, widths, themes and actions yourself.{session}\n\n```json\n{input}\n```"
            ))
        }
        None => shown::told(&shown::ways(ctx).await, None),
    }
}

/// The `look` that last showed the pages of `task` to its builder, as JSON, and whether its session is of no use to
/// anybody else.
async fn last_look(ctx: &RunCtx, task: &str) -> Option<(String, bool)> {
    match ctx.store.last_look_of(task, now_ms() - LOOK_KNOWN_FOR_MS).await {
        // The builder's checkout has another place than the merged tree.
        Ok(input) => input
            .map(|i| (i.to_string().replace(&format!("{WORKDIR}/{task}"), "."), shown::signs_in_alone(&i)))
            .filter(|(text, _)| text.len() <= MAX_LOOK_CHARS),
        Err(error) => {
            tracing::warn!(task, %error, "could not read how the pages were shown");
            None
        }
    }
}

/// The files a diff action's answer names.
pub(super) fn changed_files(diff: &serde_json::Value) -> Vec<&str> {
    let files = diff.get("files").and_then(serde_json::Value::as_array);
    files.map(|a| a.iter().filter_map(serde_json::Value::as_str).collect()).unwrap_or_default()
}
