//! What the overseer does with one agent: pause it, let it go on, write to it.

use super::acts::{TOLD_OFTEN, acts, did};
use super::ask::about_spend;
use super::{OverseerTool, arg, failed};
use crate::run::RunCtx;
use crate::run::api::held_by_owner;
use crate::run::overseer::{PAUSE, PAUSED_BY, Told};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::watch::machine_works;
use andaime_agent::HostResult;
use andaime_store::now_ms;
use serde_json::Value;

/// Why pausing a worker for spend is refused.
const SPEND_PAUSE: &str = "Error: pause a worker only for how it works, never to save spend. Spending is bounded by \
     provider budgets and caps, not by pausing workers, and a worker may run on a budgeted route through the worker \
     pool. Only control sessions (you, the plan master, audits, watchdogs, summaries, the desk) may be paused or \
     stopped for their own budget.";

/// The agent, if it works in this run and the owner does not hold it: the owner's pause or
/// stop outranks the overseer, which neither lifts it nor changes the agent meanwhile.
async fn agent_of(ctx: &RunCtx, args: &Value) -> Result<String, HostResult> {
    let id = arg(args, "agent")?;
    match ctx.store.agent(id).await {
        Ok(Some(a)) if a.run_id == ctx.run_id && a.role != "overseer" => {
            if held_by_owner(&a) {
                return Err(HostResult::error(format!(
                    "Error: the owner holds {} ({}); only the owner lets it go on or changes it. Use \
                     `flag_owner` if it should go on.",
                    a.id, a.state
                )));
            }
            Ok(a.id)
        }
        Ok(_) => Err(HostResult::error(format!("Error: there is no agent `{id}` in this run."))),
        Err(e) => Err(failed(&e)),
    }
}

/// Whether the agent works in a worker cluster (any cluster but the control center).
async fn is_worker_agent(ctx: &RunCtx, id: &str) -> bool {
    matches!(ctx.store.agent(id).await, Ok(Some(a)) if a.cluster != CONTROL_CLUSTER)
}

impl OverseerTool {
    /// `pause_agent`.
    pub(super) async fn pause(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let agent = agent_of(ctx, args).await?;
        let reason = arg(args, "reason")?;
        if about_spend(reason) && is_worker_agent(ctx, &agent).await {
            return Err(HostResult::error(SPEND_PAUSE));
        }
        if ctx.store.agent(&agent).await.ok().flatten().is_some_and(|a| machine_works(&a, now_ms())) {
            return Err(HostResult::error(format!(
                "Error: {agent} handed in its work, and the machine builds, tries and reads it now. A pause \
                 would throw that away, and it would start over. Its answer comes by itself."
            )));
        }
        self.shared.control.pause(&agent, &format!("{PAUSED_BY} {reason}")).await;
        did(ctx, &format!("paused {agent}"), reason).await;
        Ok(HostResult::ok(format!(
            "{agent} pauses at its next turn boundary. It goes on by itself after {} minutes, or when you \
             resume it.",
            PAUSE.as_secs() / 60
        )))
    }

    /// `resume_agent`.
    pub(super) async fn resume(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let agent = agent_of(ctx, args).await?;
        self.shared.control.resume(&agent).await.map_err(|why| HostResult::error(format!("Error: {why}")))?;
        did(ctx, &format!("resumed {agent}"), "").await;
        Ok(HostResult::ok(format!("{agent} resumes.")))
    }

    /// `message_agent`.
    pub(super) async fn message(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let agent = agent_of(ctx, args).await?;
        let text = arg(args, "text")?;
        let told = match self.shared.control.message(&agent, &format!("[overseer] {text}")).await {
            Told::Now => format!("{agent} gets the message at its next turn."),
            Told::Later => format!("{agent} runs no session now: it gets the message when it goes on."),
            Told::NoTask => {
                return Err(HostResult::error(format!(
                    "Error: {agent} has no task, so it has nothing to do with a message; nothing was sent."
                )));
            }
        };
        let what = format!("wrote to {agent}");
        let before = acts(ctx, &what, now_ms()).await.map_err(|e| failed(&e))?.len();
        did(ctx, &what, text).await;
        let again = if before >= TOLD_OFTEN {
            format!(
                " You wrote to it {before} times in the last hours already. If that did not help, another \
                 message will not: look at what its task asks for (a done-test that cannot pass, a wrong \
                 path, two rules against each other) and have it repaired with `reissue_task`."
            )
        } else {
            String::new()
        };
        Ok(HostResult::ok(told + &again))
    }
}
