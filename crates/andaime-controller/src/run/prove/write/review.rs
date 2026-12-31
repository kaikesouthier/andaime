//! The auditor reads a test before it counts.

use super::desk::{AROUND, Desk};
use super::handed::{Handed, Stop};
use super::try_test::Tried;
use crate::git::MAIN;
use crate::run::gate::GateExec;
use crate::run::gate::audit::{Audit, Question, judge};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::host::WorkerLink;
use crate::run::preflight::LinkExec;
use crate::run::prove::outsider::Shown;
use crate::run::prove::round::Site;
use crate::run::prove::{beside, brief, doors, draft, played};
use crate::run::{Caller, RunCtx, repo};
use andaime_agent::Role;
use andaime_store::{OutcomeData, OutcomeRow, OutcomeStep, TaskRow};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The auditor has so long for one test.
const REVIEW_BUDGET: Duration = Duration::from_secs(900);
/// While the audit model cannot be used, it is asked again this often, for so long.
const AUDIT_AGAIN: Duration = Duration::from_secs(60);
const AUDIT_WAITS: u32 = 60;

/// Has the auditor read a test that passed its exam. `Err`: what it wants changed.
pub(super) async fn review(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (desk, handed): (&Desk, &Handed),
    (before, shown): (&Tried, Option<&Shown>),
) -> Result<Result<(), Vec<String>>, Stop> {
    let begun = desk.begun.iter().flat_map(|begun| &begun.asked);
    let asked: Vec<&str> = desk.wrong.iter().chain(begun).chain(&before.asked).map(String::as_str).collect();
    let says = task.data.result.as_ref().and_then(|result| result.get("done")?.as_str()).unwrap_or_default();
    // It reads the test where it lies, beside the project.
    let mut files = draft::around(&handed.recipe, &handed.draft.more);
    files.extend(handed.files.clone());
    files.extend(shown.map(Shown::files).unwrap_or_default());
    let folder = draft::folder(&desk.row.id);
    let then = "send the test back if it is so. Say what the recipe is to start instead, or that nothing is there yet.";
    let played = match ctx.repos.rev(&ctx.settings.project, MAIN).await {
        Ok(Some(main)) => played::told(ctx, &handed.recipe, &main, then).await,
        _ => String::new(),
    };
    let kin = beside::kin(&desk.row, &desk.others);
    let kin: Vec<&OutcomeRow> = desk.others.iter().map(|(row, _)| row).filter(|row| kin.contains(&row.id)).collect();
    let reading = Reading {
        what: format!("the test of {}", desk.row.id),
        asked: brief::for_reviewer(
            &desk.row,
            &handed.draft,
            (desk.recipe(), &crate::run::prove::machines(ctx)),
            (&before.report, &asked, says),
        ) + &beside::for_reviewer(desk.fixed.as_ref(), &handed.draft.more, &kin)
            + &shown.map_or_else(String::new, |shown| shown.told(&folder, "send the test back"))
            + &played
            + &doors::question(&doors::of_the_product(&handed.draft.proof, &handed.recipe)),
        worker: handed.worker.clone(),
        files: Some((folder, files)),
        web: !desk.row.data.stand_ins.is_empty(),
        commit: None,
    };
    read_by_auditor(link, ctx, (caller, exec_id), task, reading).await
}

/// What the auditor is to read, and where it looks around.
pub(in crate::run::prove) struct Reading {
    pub what: String,
    pub asked: String,
    pub worker: String,
    /// A folder of its checkout, and what the machine puts there: main has none of it.
    pub files: Option<(String, BTreeMap<String, String>)>,
    /// Whether it needs what others say on the web.
    pub web: bool,
    /// What it looks around in, where that is not main: the commit with what it judges.
    pub commit: Option<String>,
}

/// Has the auditor read what the agent of `task` wrote, in a clean checkout. `Err`: what it
/// wants changed. While the audit model cannot be used, it is waited for.
pub(in crate::run::prove) async fn read_by_auditor(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    reading: Reading,
) -> Result<Result<(), Vec<String>>, Stop> {
    let (project, worker) = (&ctx.settings.project, &reading.worker);
    let commit = match &reading.commit {
        Some(commit) => commit.clone(),
        None => ctx.repos.rev(project, MAIN).await.ok().flatten().unwrap_or_default(),
    };
    let dir = repo::preflight_dir(project, &task.id, &commit, &repo::fingerprint(&format!("{exec_id} review")));
    let mut answer = Err(Stop::Tell(format!("nobody could read {} now. Call `finish` again in a while", reading.what)));
    let cancel = CancellationToken::new();
    for turn in 1..=AUDIT_WAITS {
        let until = Instant::now() + REVIEW_BUDGET + AROUND;
        let exec: Arc<dyn GateExec> = Arc::new(LinkExec::new(ctx, link, caller, worker, until));
        let ids = format!("{exec_id}.review.{}", repo::new_ulid());
        let site = Site { exec: exec.as_ref(), cancel: &cancel, worker, dir: &dir, ids: &ids };
        let ready = async {
            site.checkout(project, &commit).await?;
            match &reading.files {
                Some((folder, files)) => site.lay(folder, files.clone()).await,
                None => Ok(()),
            }
        };
        if let Err(error) = ready.await {
            tracing::warn!(task = %task.id, %error, "the auditor got no checkout");
            break;
        }
        let question = Question {
            what: reading.what.clone(),
            task: &task.id,
            asked: reading.asked.clone(),
            worker,
            cwd: &dir,
            exec_prefix: ids.clone(),
            session: turn,
            pages: Vec::new(),
            can_look: false,
            must_see: false,
            web: reading.web,
            standards: crate::run::skills::standards_of(ctx, task, &[]).await,
            role: Role::TestReviewer,
            budget: REVIEW_BUDGET,
            asker: Some(&caller.agent),
        };
        match judge(ctx, &exec, question, &ctx.shutdown).await {
            Audit::Approve => answer = Ok(Ok(())),
            Audit::Skipped(why) => {
                tracing::warn!(task = %task.id, %why, what = %reading.what, "it counts on the checks of code alone");
                answer = Ok(Ok(()));
            }
            Audit::SendBack(reasons) => answer = Ok(Err(reasons)),
            Audit::Unavailable(why) => {
                tracing::info!(task = %task.id, %why, "the auditor is waited for");
                tokio::select! {
                    () = ctx.shutdown.cancelled() => break,
                    () = tokio::time::sleep(AUDIT_AGAIN) => continue,
                }
            }
            Audit::NoVerdict(why) if turn < 3 => {
                tracing::warn!(task = %task.id, %why, what = %reading.what, "it is read once more");
                continue;
            }
            Audit::NoVerdict(why) | Audit::WorkerGone(why) => {
                tracing::warn!(task = %task.id, %why, what = %reading.what, "nobody read it to the end");
            }
            Audit::Stopped => {}
        }
        break;
    }
    if let Err(error) = enqueue_dir_clean(ctx, worker, &dir).await {
        tracing::warn!(%worker, %error, "could not queue a review's checkout for cleanup");
    }
    answer
}

/// What an outcome says, without the names its builders are told.
pub(crate) fn words(data: &OutcomeData) -> (&str, Vec<(&str, bool, bool)>) {
    (&data.says, data.steps.iter().map(OutcomeStep::asks).collect())
}
