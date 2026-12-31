//! `try_test`: a writer sees what its test says of the product and of every fault.

use super::around::{self, Around};
use super::desk::{AROUND, Desk};
use super::handed::{Handed, Stop, handed_with_news};
use crate::git::MAIN;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, HubExec};
use crate::run::host::WorkerLink;
use crate::run::preflight::LinkExec;
use crate::run::prove::beside::Given;
use crate::run::prove::exam::{Elsewhere, Exam, Other, Paper, Past};
use crate::run::prove::round::Site;
use crate::run::prove::{exam, script};
use crate::run::{Caller, ControllerTool, RunCtx, repo};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{StoreError, TaskState};
use async_trait::async_trait;
use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(crate) const TRY_TEST: &str = "try_test";

/// No exam takes longer.
const EXAM_AT_MOST: Duration = Duration::from_secs(2 * 3600);

/// What the machine remembers of a task that writes a test.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Tried {
    /// The draft that passed its exam, and the recipe it was tried with.
    pub(super) digest: String,
    pub(super) recipe: u32,
    pub(super) report: String,
    /// How often the auditor sent the test back.
    pub(super) reviews: usize,
    /// The files of that draft, for the next writer if this one brings no test.
    pub(super) files: BTreeMap<String, String>,
    /// Whether it says something else than the test that the outcome had then.
    pub(super) changed: Option<bool>,
    /// Its writer wanted to give it back all the same, and was told what that means.
    pub(super) warned: bool,
    /// What the auditor asked for each time, the newest last.
    pub(super) asked: Vec<String>,
    /// The draft the auditor approved.
    pub(super) approved: String,
    /// What its writer knows of the recipe and the other tests.
    pub(super) given: Option<Given>,
    /// What its exams found out about the other outcomes.
    pub(super) past: BTreeMap<String, Past>,
    /// The exam that was begun last.
    pub(super) begun: Option<Sitting>,
}

/// Where an exam takes place. Some take more than an hour. After a restart of the controller the same call is made
/// once more, and goes on where it was as long as it asks the same worker for the same: main may have moved, and
/// another test may have changed the recipe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Sitting {
    /// The call that asked for it.
    pub(super) call: String,
    main: String,
    worker: String,
    /// The version of the recipe.
    #[serde(default)]
    pub(super) recipe: u32,
    /// The other workers where a part of it can go on.
    #[serde(default)]
    around: Vec<String>,
}

fn tried_key(task: &str) -> String {
    format!("test.{task}")
}

pub(super) async fn tried(ctx: &RunCtx, task: &str) -> Result<Tried, StoreError> {
    let text = ctx.store.meta(&tried_key(task)).await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
}

pub(super) async fn remember(ctx: &RunCtx, task: &str, tried: &Tried) -> Result<(), StoreError> {
    let text = serde_json::to_string(tried).map_err(|_| StoreError::Encode("a test's exam"))?;
    ctx.store.set_meta(&tried_key(task), &text).await
}

/// Remembers what an exam of `task` that still goes on found out about other outcomes.
async fn learnt(ctx: &RunCtx, task: &str, past: BTreeMap<String, Past>) -> Result<(), StoreError> {
    let mut now = tried(ctx, task).await?;
    now.past.extend(past);
    remember(ctx, task, &now).await
}

/// Tries a draft in a clean checkout of main on its writer's worker.
pub(super) async fn examine(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    (desk, handed): (&Desk, &Handed),
    only: Option<&str>,
) -> Result<Exam, Stop> {
    let project = &ctx.settings.project;
    let pretend = handed.draft.proof.pretend.clone().unwrap_or_default();
    if let Some(only) = only
        && ![exam::GOOD, exam::MAIN].contains(&only)
        && !pretend.faults.iter().any(|f| f.name == only)
    {
        let names: Vec<&str> = pretend.faults.iter().map(|f| f.name.as_str()).collect();
        return Err(Stop::Tell(format!("there is no fault `{only}`; there are `good`, `main`, {}", names.join(", "))));
    }
    // What works must go on working, whatever this test changes about how the product starts.
    let changed = desk.recipe().is_some_and(|now| *now != handed.recipe);
    let others: Vec<Other> = desk
        .others
        .iter()
        .filter(|_| changed)
        .filter_map(|(row, proof)| {
            let came = desk.green.get(&row.id)?;
            Some(Other { row: row.clone(), proof: proof.clone(), green: came.green, ms: came.ms })
        })
        .collect();
    let task = caller.task.as_deref().unwrap_or_default();
    let before = tried(ctx, task).await?;
    let runs = pretend.faults.len() + handed.draft.proof.through.len() + others.len() + 3;
    let each = script::prove_secs(&handed.recipe, &handed.draft.proof);
    let time = Duration::from_secs(u64::from(handed.recipe.build_secs))
        + Duration::from_secs(u64::from(each)).saturating_mul(u32::try_from(runs).unwrap_or(u32::MAX));
    let until = Instant::now() + (time + AROUND).min(EXAM_AT_MOST);
    let begun = before.begun.clone().filter(|b| b.call == exec_id);
    let goes_on = begun.is_some();
    let sitting = if let Some(begun) = begun {
        begun
    } else {
        let main = ctx.repos.rev(project, MAIN).await;
        let main = main.map_err(|e| Stop::Tell(format!("main could not be read: {e}")))?;
        let Some(main) = main else { return Err(Stop::Tell("the project has nothing on main yet".into())) };
        let proofs = others.iter().map(|other| &other.proof).chain([&handed.draft.proof]);
        let worker = crate::run::prove::where_to_try(ctx, &HubExec::of_run(ctx), proofs, &handed.worker);
        let around = around::workers(ctx, &worker, &others);
        let new = Sitting { call: exec_id.to_owned(), main, worker, recipe: desk.version(), around };
        remember(ctx, task, &Tried { begun: Some(new.clone()), ..before.clone() }).await?;
        new
    };
    let Sitting { main, worker, around: workers, .. } = sitting;
    let exec = LinkExec::new(ctx, link, caller, &worker, until);
    let dir =
        repo::preflight_dir(project, caller.task.as_deref().unwrap_or("test"), &main, &repo::fingerprint(exec_id));
    let (cancel, ids) = (CancellationToken::new(), format!("{exec_id}.exam"));
    let site = Site { exec: &exec, cancel: &cancel, worker: &worker, dir: &dir, ids: &ids };
    let around = Around { ctx, link, caller, main: &main, ids: &ids, until, workers: &workers, made: Mutex::default() };
    let one = Arc::new(tokio::sync::Mutex::new(()));
    let keeps = |past| {
        let (ctx, task, one) = (ctx.clone(), task.to_owned(), Arc::clone(&one));
        async move {
            let _one = one.lock().await;
            if let Err(error) = learnt(&ctx, &task, past).await {
                tracing::warn!(%task, %error, "what an exam found out so far was not kept");
            }
        }
        .boxed()
    };
    let paper = Paper {
        row: &desk.row,
        proof: &handed.draft.proof,
        recipe: &handed.recipe,
        before: desk.recipe(),
        others: &others,
        past: before.past.clone(),
        elsewhere: Elsewhere { project, commit: &main, places: &|wanted| around.take(wanted), keeps: &keeps },
        only,
    };
    let done: Result<Exam, GateError> = async {
        site.checkout(project, &main).await?;
        exam::examine(&site, &paper, &pretend).await
    }
    .await;
    if let Err(error) = enqueue_dir_clean(ctx, &worker, &dir).await {
        tracing::warn!(%worker, %error, "could not queue an exam's checkout for cleanup");
    }
    around.clear(goes_on).await;
    let exam = done.map_err(|error| {
        tracing::warn!(outcome = %desk.row.id, %error, "a test could not be tried");
        let said = error.to_string();
        let next = if said.contains(script::BROKE) {
            "If that program is one of your files, mend it before you call it again"
        } else {
            "That is not its fault: call it once more"
        };
        Stop::Tell(format!("the test could not be tried ({said}). {next}"))
    })?;
    tracing::info!(outcome = %desk.row.id, bad = exam.bad, only, "a test was tried");
    let mut now = Tried { past: exam.past.clone(), ..tried(ctx, task).await? };
    if exam.bad == 0 && only.is_none() {
        let (digest, files) = (handed.digest.clone(), handed.files.clone());
        let changed = Some(desk.is_changed(&files));
        now = Tried { digest, recipe: desk.version(), report: exam.report.clone(), files, changed, ..now };
    }
    remember(ctx, task, &now).await?;
    Ok(exam)
}

/// `try_test`: its writer has a draft tried.
pub(crate) struct TryTestTool {
    link: Arc<dyn WorkerLink>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TryArgs {
    only: Option<String>,
}

impl TryTestTool {
    #[must_use]
    pub(crate) fn new(link: Arc<dyn WorkerLink>) -> Self {
        Self { link }
    }

    async fn try_it(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> Result<String, Stop> {
        let tell = |why: &str| Err(Stop::Tell(why.to_owned()));
        let args: TryArgs = match serde_json::from_value(args.clone()) {
            Ok(args) => args,
            Err(why) => return tell(&why.to_string()),
        };
        let task = match caller.task.as_deref() {
            Some(id) => ctx.store.task(id).await?,
            None => None,
        };
        let Some(task) = task.filter(|t| t.owner.as_deref() == Some(&caller.agent) && t.state == TaskState::Running)
        else {
            return tell("your task is not running under you any more. Call `finish`.");
        };
        let Some(outcome) = task.writes_test() else { return tell("this task writes no test.") };
        let Some(mut desk) = Desk::of(ctx, outcome).await? else {
            return tell("the outcome does not exist any more.");
        };
        let (handed, news, _) = handed_with_news(self.link.as_ref(), ctx, (caller, exec_id), &task, &mut desk).await?;
        let only = args.only.as_deref().map(str::trim).filter(|o| !o.is_empty());
        let exam = examine(&self.link, ctx, (caller, exec_id), (&desk, &handed), only).await?;
        let next = match (exam.bad, only) {
            (0, None) => "All of it is right. Call `finish`: another agent reads the test before it counts.",
            (0, Some(_)) => "That one is right. Before you finish, call `try_test` without `only`.",
            _ => "Mend what is not right, then try again. What could not be tried because of it is not listed.",
        };
        let news = if news.is_empty() { news } else { format!("\n\n{news}") };
        Ok(format!("{}\n{next}{news}{}", exam.report, handed.note))
    }
}

#[async_trait]
impl ControllerTool for TryTestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TRY_TEST.into(),
            description: "Try the test you write: the machine commits your folder as it is now and runs the test on \
                          your pretend product, on each of its faults, without each stand-in in `through`, and on the \
                          real product as it is on main. It answers with a line for each and with what was printed \
                          where one did not end as it must. All of it takes some minutes."
                .into(),
            parameters: json!({"type": "object", "properties": {
                "only": {"type": "string", "description": "Only this one: `good`, `main` or the name of a fault."}
            }}),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        match self.try_it(ctx, caller, exec_id, args).await {
            Ok(text) => HostResult::ok(text),
            Err(Stop::Tell(why)) => HostResult::error(format!("Error: {why}")),
            Err(Stop::Store(error)) => {
                tracing::warn!(agent = %caller.agent, %error, "a test could not be tried");
                HostResult::error(format!("Error: the test could not be tried: {error}. Try again."))
            }
        }
    }
}
