//! One look at what is finished: the auditor judges it, or somebody uses it.

use super::super::round::Site;
use super::super::trial::{self, Again, At, Held, Hunt};
use super::super::{draft, list, proof, recipe};
use super::memory::{Judged, came_of};
use super::of::Of;
use super::part::Part;
use super::{BUDGET, EXAMPLES, PAGE_BUDGET, Said, works};
use crate::run::gate::audit::{Audit, Question, judge};
use crate::run::gate::{GateError, GateExec};
use crate::run::{RunCtx, shown, skills};
use andaime_agent::Role;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::OnceCell;

/// One look at something.
pub(super) struct Look {
    pub of: Of,
    /// What is known of it from earlier rounds.
    pub before: Judged,
    /// What it was judged by and is another now, if that is why it is judged again.
    pub since: Vec<String>,
    pub main: String,
    /// Where it is judged: the worker, and the checkout there.
    pub worker: String,
    pub dir: String,
    /// The checkout where the machine tries what is claimed, if the product is used.
    pub court: String,
    /// Whether the first is there already: see [`Place`].
    pub made: Arc<OnceCell<()>>,
    /// How the ids of its calls begin.
    pub ids: String,
}

impl Look {
    /// Has the auditor judge it.
    pub(super) async fn go(&self, ctx: &RunCtx, exec: &Arc<dyn GateExec>) -> Result<Said, GateError> {
        let (project, worker, dir, ids) = (&ctx.settings.project, &self.worker, &self.dir, &self.ids);
        let _kept = exec.keep(worker);
        if let Of::Part(part) = &self.of
            && let Some(hands) = part.hands()
        {
            return Box::pin(self.used(ctx, exec, part, hands)).await;
        }
        let site = Site { exec: exec.as_ref(), cancel: &ctx.shutdown, worker, dir, ids };
        async {
            self.made.get_or_try_init(|| site.checkout(project, &self.main)).await?;
            let last = ctx.store.task(&self.before.task).await?;
            let came = last.as_ref().and_then(came_of);
            let pages = match &self.of {
                Of::Page(page) => vec![page.path.clone()],
                Of::Part(_) => Vec::new(),
            };
            let name = self.of.name();
            let looks = !pages.is_empty();
            let question = Question {
                what: format!("the critic on {name}"),
                task: &name,
                asked: self.of.asked(ctx, &self.before.named, came.as_deref(), &self.since).await,
                worker,
                cwd: dir,
                exec_prefix: ids.clone(),
                session: 1,
                pages,
                can_look: looks,
                must_see: looks,
                web: false,
                standards: ctx.settings.standards.clone(),
                role: Role::Critic,
                budget: if looks { PAGE_BUDGET } else { BUDGET },
                asker: None,
            };
            Ok(match judge(ctx, exec, question, &ctx.shutdown).await {
                Audit::SendBack(says) => Said::Faults(says),
                Audit::Approve => Said::Faults(Vec::new()),
                Audit::Stopped | Audit::Skipped(_) | Audit::Unavailable(_) | Audit::WorkerGone(_) => Said::Later,
                Audit::NoVerdict(why) => {
                    tracing::info!(part = %name, %why, "the critic gave no verdict");
                    Said::Nothing
                }
            })
        }
        .await
    }

    /// Has somebody use the product.
    async fn used(
        &self,
        ctx: &RunCtx,
        exec: &Arc<dyn GateExec>,
        part: &Part,
        (key, hands): (&str, trial::Hands),
    ) -> Result<Said, GateError> {
        let Some((_, recipe)) = recipe(ctx).await? else { return Ok(Said::Later) };
        let at = At { worker: &self.worker, main: &self.main, dir: &self.dir, court: &self.court, ids: &self.ids };
        let agent = &ctx.names.of(key);
        let found = &self.before.probes;
        // First whether what was found before is gone: that costs no model.
        if !found.is_empty() {
            return Ok(match trial::again(ctx, exec, &recipe, at, (agent, found, hands.secs)).await? {
                Again::Seen(seen) => Said::Again(seen),
                Again::NotStarted(why) => Said::Down(why),
                Again::NotBuilt(why) => {
                    tracing::info!(part = %self.of.name(), %why, "there was nothing to try again");
                    Said::Nothing
                }
                Again::Later => Said::Later,
            });
        }
        let works = works(ctx).await?;
        let mut examples = Vec::new();
        for (row, _) in list(ctx).await? {
            if examples.len() < EXAMPLES
                && works.iter().any(|(id, _)| *id == row.id)
                && let Some((_, proof)) = proof(ctx, &row.id).await?
            {
                examples.push((row, proof));
            }
        }
        let brief = crate::brief::of(&ctx.store, &ctx.settings.project).await?;
        let kit = (!hands.reads).then(|| trial::kit(&recipe));
        let sees = hands.looks && exec.worker_info(&self.worker).is_some_and(|w| w.look);
        let how = if sees { shown::tours(ctx, 1, 0, &[]).await.pop().map(|tour| tour.how) } else { None };
        let skill = match part.skill() {
            Some(name) => skills::named(ctx, name).await,
            None => None,
        };
        let hunt = Hunt {
            agent,
            hands,
            most: part.most(),
            asked: part.sent(
                (brief.as_ref().map(|b| b.text.as_str()), &works),
                &self.before,
                (kit.as_deref(), skill.as_deref()),
            ),
            given: if hands.reads { draft::given(Some(&recipe), &examples, None) } else { BTreeMap::new() },
            how,
        };
        Ok(match trial::hold(ctx, exec, &recipe, at, hunt).await? {
            Held::Found(found) => Said::Used(found),
            Held::NotStarted(why) => Said::Down(why),
            Held::Nothing(why) => {
                tracing::info!(part = %self.of.name(), %why, "whoever used the product said nothing");
                Said::Nothing
            }
            Held::Later => Said::Later,
        })
    }
}
