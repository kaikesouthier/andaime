//! One look of an auditor at a test beside the product.

use crate::run::gate::audit::{Audit, Question, judge_and_remark};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec};
use crate::run::prove::cause::Answer;
use crate::run::prove::draft;
use crate::run::prove::round::{Site, least_busy};
use crate::run::verdict::VerdictTool;
use crate::run::{RunCtx, repo};
use andaime_agent::Role;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// The auditor has so long.
const BUDGET: Duration = Duration::from_secs(900);

/// What an auditor hears who calls the test wrong and speaks of nothing but the product.
const WHICH: &str = "`send_back` says here that the test is wrong, and none of your reasons names one of its files: they \
                     speak of the product. Does the product not do what the steps promise? Then the test is right to \
                     refuse it: call `verdict` with `approve`, and say in `remarks` what the product lacks. Is the test \
                     wrong all the same, or a command by which the product is started? Then say in which of the test's \
                     files, or in which command, and how it has to be mended.";

/// What came of a look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::prove) enum Found {
    /// The test is wrong, for these reasons.
    Wrong(Vec<String>),
    /// It is right. What the product lacks, for whoever goes on.
    Right(Vec<String>),
    /// Nobody could say.
    Nothing,
}

/// One look: what the auditor is asked and shown.
pub(in crate::run::prove) struct Look {
    pub ctx: RunCtx,
    pub exec: Arc<dyn GateExec>,
    pub asked: String,
    /// The test's folder.
    pub files: BTreeMap<String, String>,
    pub outcome: String,
    /// The last piece of work, on whose account the auditor reads.
    pub task: String,
    /// What the test was tried on.
    pub commit: String,
    /// The worker and the folder of the checkout. `None`: the least busy, and one of its own.
    pub place: Option<(String, String)>,
}

/// What a reason has in it that is about the test in `files`: one of its files, or where they lie.
fn of_the_test(files: &BTreeMap<String, String>) -> Vec<String> {
    let own = files.keys().filter_map(|path| path.strip_prefix("test/"));
    let places = ["test/", "given/", "stand-ins/", "pretend/", "robot.py", "recipe"];
    own.chain(places).map(str::to_owned).collect()
}

impl Look {
    /// The auditor has so long.
    pub(in crate::run::prove) const BUDGET: Duration = BUDGET;

    /// Why the test is wrong. Where nobody could say, it counts.
    pub(in crate::run::prove) async fn answer(self) -> Answer {
        let outcome = self.outcome.clone();
        match Box::pin(self.go()).await {
            Ok(found) => found.into(),
            Err(error) => {
                tracing::warn!(%outcome, %error, "nobody could compare a test with the product");
                Answer::default()
            }
        }
    }

    pub(in crate::run::prove) async fn go(self) -> Result<Found, GateError> {
        let (ctx, project) = (&self.ctx, &self.ctx.settings.project);
        let ulid = repo::new_ulid();
        let (worker, dir) = if let Some(place) = self.place.clone() {
            place
        } else {
            let worker = least_busy(ctx, self.exec.as_ref())?;
            (worker, repo::settle_dir(project, ctx.run_id, 0, &ulid))
        };
        let _kept = self.exec.keep(&worker);
        let ids = format!("prove.{}.{ulid}", ctx.run_id);
        let site = Site { exec: self.exec.as_ref(), cancel: &ctx.shutdown, worker: &worker, dir: &dir, ids: &ids };
        let looked = async {
            site.checkout(project, &self.commit).await?;
            site.lay(&draft::folder(&self.outcome), self.files.clone()).await?;
            let question = Question {
                what: format!("the test of {} beside the product", self.outcome),
                task: &self.task,
                asked: self.asked.clone(),
                worker: &worker,
                cwd: &dir,
                exec_prefix: ids.clone(),
                session: 1,
                pages: Vec::new(),
                can_look: false,
                must_see: false,
                web: false,
                standards: None,
                role: Role::Doubt,
                budget: BUDGET,
                asker: None,
            };
            let verdict = VerdictTool::of_change(Vec::new()).about(of_the_test(&self.files), WHICH.to_owned());
            let (audit, remarks) = judge_and_remark(ctx, &self.exec, question, verdict, &ctx.shutdown).await;
            Ok(match audit {
                Audit::SendBack(reasons) => Found::Wrong(reasons),
                Audit::Approve => Found::Right(remarks),
                Audit::Skipped(why) | Audit::Unavailable(why) | Audit::NoVerdict(why) | Audit::WorkerGone(why) => {
                    tracing::warn!(outcome = %self.outcome, %why, "nobody said who is wrong, so the test counts");
                    Found::Nothing
                }
                Audit::Stopped => Found::Nothing,
            })
        }
        .await;
        enqueue_dir_clean(ctx, &worker, &dir).await?;
        looked
    }
}
