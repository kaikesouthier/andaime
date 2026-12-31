//! The draft of a writer, as it stands in its folder.

use super::desk::Desk;
use super::try_test::{Tried, remember, tried};
use super::{measures, one_by_one, which_form};
use crate::run::host::WorkerLink;
use crate::run::prove::beside::Given;
use crate::run::prove::draft::Draft;
use crate::run::prove::{Recipe, doors, draft, script};
use crate::run::tools::{Committed, commit_work, lay_beside};
use crate::run::{Caller, RunCtx, repo};
use andaime_store::{StoreError, TaskRow};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// A draft that can be tried: what it is, and the recipe it makes of the one that holds.
pub(super) struct Handed {
    pub(super) draft: Draft,
    pub(super) recipe: Recipe,
    pub(super) digest: String,
    pub(super) worker: String,
    pub(super) files: BTreeMap<String, String>,
    /// What the writer is told with whatever comes of it.
    pub(super) note: String,
}

/// Why something came to no answer about a test or a list.
pub(in crate::run::prove) enum Stop {
    /// What the writer is told.
    Tell(String),
    Store(StoreError),
}

impl From<StoreError> for Stop {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Makes the writer's own what it changed in the stand-ins that lie in its folder to be read: in `files`, and in
/// the folder itself. Returns what it is told of that.
async fn own_stand_ins(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    (task, desk): (&TaskRow, &Desk),
    files: &mut BTreeMap<String, Vec<u8>>,
) -> String {
    let over = draft::takes_over(files, desk.recipe());
    let (at, own) = (draft::GIVEN, draft::STAND_INS);
    let mut said = String::new();
    for name in &over.names {
        let _ = write!(
            said,
            "\n\nYou changed `{at}{own}{name}`, which lies there to be read. Your copy is `{own}{name}` now and takes the \
             place of that one: go on with it there."
        );
    }
    for name in &over.idle {
        let _ = write!(said, "\n\nYou changed `{at}{own}{name}`. That counts for nothing: change your `{own}{name}`.");
    }
    if !over.files.is_empty() {
        let command = script::lay_over(&draft::folder(&desk.row.id), &over.files);
        if let Err(why) = lay_beside(link, ctx, caller, &format!("{exec_id}.own"), (task, &command)).await {
            tracing::warn!(task = %task.id, %why, "a writer's stand-in could not be put into its place");
        }
    }
    said
}

/// Commits what the writer has and reads its draft from there.
async fn handed(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    desk: &Desk,
) -> Result<Handed, Stop> {
    let done = commit_work(link, ctx, caller, exec_id, task, "").await.map_err(Stop::Tell)?;
    let Committed { sha: commit, worker, mut note } = done;
    let folder = draft::folder(&desk.row.id);
    let read = ctx.repos.files(&ctx.settings.project, &commit, &folder, draft::MAX_BYTES).await;
    let mut files = read.map_err(|e| Stop::Tell(format!("your folder could not be read: {e}")))?;
    note += &own_stand_ins(link, ctx, (caller, exec_id), (task, desk), &mut files).await;
    let list = |wrong: Vec<String>| {
        let lines: Vec<String> = wrong.iter().map(|w| format!("- {w}")).collect();
        Stop::Tell(format!("the test in `{folder}/` cannot be tried yet:\n{}{note}", lines.join("\n")))
    };
    files.retain(|name, _| !name.starts_with(draft::GIVEN));
    let mut draft = Draft::read(&files).map_err(list)?;
    draft.installs = draft.proof.installs(&crate::run::prove::machines(ctx));
    let recipe = draft.check(&desk.row, desk.recipe(), (desk.fixed.as_ref(), desk.starts)).map_err(list)?;
    if draft.installs {
        draft.proof.goes_past(&recipe);
    }
    let whole: Vec<String> = files
        .iter()
        .map(|(name, bytes)| format!("{name}\0{}\0{}", bytes.len(), String::from_utf8_lossy(bytes)))
        .collect();
    let digest = repo::fingerprint(&whole.join("\0"));
    let texts = files.into_iter().filter_map(|(name, bytes)| Some((name, String::from_utf8(bytes).ok()?)));
    let files: BTreeMap<String, String> = texts.collect();
    note += &one_by_one::told(&files);
    note += &which_form::told(&files);
    note += &measures::told(&files);
    note += &doors::note(&doors::of_the_product(&draft.proof, &recipe));
    Ok(Handed { draft, recipe, digest, worker, files, note })
}

/// Tells the writer of `task` once what other tests brought since it was told last, and lays it into its
/// folder. `more`: what its own draft adds to the recipe. Returns what it is told, and whether it has to
/// look at its test for it.
async fn hear(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    (task, desk): (&TaskRow, &Desk),
    more: Option<&Recipe>,
) -> Result<(String, bool), StoreError> {
    let before = tried(ctx, &task.id).await?;
    let Some(given) = &before.given else { return Ok(Default::default()) };
    let news = given.news(&desk.row, desk.recipe(), more, desk.beside());
    if news.told.is_empty() {
        return Ok(Default::default());
    }
    let mut shown = desk.others.clone();
    shown.retain(|(row, _)| news.tests.contains(&row.id));
    let mut files = draft::given(desk.recipe(), &shown, None);
    // One command carries only so much: the tests can do without the rest of what is new.
    if files.values().map(|text| script::pack(text).len()).sum::<usize>() > crate::run::prove::MAX_PACKED_BYTES {
        files = draft::given(None, &shown, None);
    }
    let command = script::lay_over(&draft::folder(&desk.row.id), &files);
    let version = desk.version();
    let ids = format!("{exec_id}.news{version}.{}", given.tests.len());
    if let Err(why) = lay_beside(link, ctx, caller, &ids, (task, &command)).await {
        tracing::warn!(task = %task.id, %why, "a writer could not be given what is new");
        return Ok(Default::default());
    }
    let mut now = Given::of(desk.recipe(), &news.tests);
    now.tests.extend(given.tests.iter().cloned());
    remember(ctx, &task.id, &Tried { given: Some(now), ..before }).await?;
    Ok((news.told, news.weighs))
}

/// Reads the draft of `task` and what is new for its writer. An exam that this call began before a restart goes on
/// first ([`Desk::goes_on`]): what is new since would only end it.
pub(super) async fn handed_with_news(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    desk: &mut Desk,
) -> Result<(Handed, String, bool), Stop> {
    if desk.goes_on(ctx, &task.id, exec_id).await? {
        return Ok((handed(link, ctx, (caller, exec_id), task, desk).await?, String::new(), false));
    }
    handed_and_told(link, ctx, (caller, exec_id), task, desk).await
}

/// Reads the draft of `task` and what is new for its writer, who is told that also where the draft cannot be
/// tried yet.
pub(super) async fn handed_and_told(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    desk: &Desk,
) -> Result<(Handed, String, bool), Stop> {
    let handed = handed(link, ctx, (caller, exec_id), task, desk).await;
    let more = handed.as_ref().ok().map(|handed| &handed.draft.more);
    let (told, weighs) = hear(link, ctx, (caller, exec_id), (task, desk), more).await?;
    match handed {
        Ok(handed) => Ok((handed, told, weighs)),
        Err(Stop::Tell(why)) if !told.is_empty() => Err(Stop::Tell(format!("{why}\n\n{told}"))),
        Err(stop) => Err(stop),
    }
}
