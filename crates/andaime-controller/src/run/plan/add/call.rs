//! One call of `add_tasks`: from what the model wrote to the tasks in the store.

use super::{AddTasks, PlanAdded, added, added_key, replayed};
use crate::run::flow::FlowLimits;
use crate::run::plan::args::{AddTasksArgs, parse_targets};
use crate::run::plan::commands::{TestNeed, missing_tests, written};
use crate::run::plan::request::{PlanRequest, request_key};
use crate::run::plan::store_failed;
use crate::run::{Caller, RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_store::{AdmissionPolicy, BatchOptions, Level, NewEvent, NewTask, TaskRow};
use serde_json::Value;

/// Adds the tasks that `args` hold. `Err`: nothing was added, with why.
pub(super) async fn add(ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> Result<HostResult, HostResult> {
    // A call repeated after a restart answers what the first one did, and adds nothing: the
    // marker is written with the tasks, in one transaction.
    let marker = format!("exec:{exec_id}");
    let parsed: Result<AddTasksArgs, _> = serde_json::from_value(args.clone());
    if let Some(done) = ctx.store.meta(&marker).await.map_err(|e| store_failed(&e))? {
        return Ok(HostResult::ok(replayed(parsed.as_ref().ok(), &done)));
    }
    let AddTasksArgs { tasks, replaces } =
        parsed.map_err(|e| HostResult::error(format!("Error: the arguments do not fit add_tasks: {e}")))?;
    let replaces = parse_targets(replaces.as_ref());
    let plan = SoFar::of(ctx, caller).await?;
    let (request, existing) = (plan.request.as_ref(), &plan.existing);
    let (tasks, notes) = AddTasks::validate(ctx, tasks, &replaces, existing, &caller.agent, request, &plan.added)
        .map_err(|problems| refused(&problems))?;
    let problems = missing_tests(ctx, &tests_needed(&tasks, existing)).await;
    if !problems.is_empty() {
        return Err(refused(&problems));
    }
    let keys: Vec<String> = tasks.iter().map(|t| t.key.clone()).collect();
    let new = PlanAdded { tasks: tasks.len(), non_improve: tasks.iter().filter(|t| t.priority != "improve").count() };
    let ids = store(ctx, tasks, &replaces, marker).await?;
    plan.count(ctx, caller, new).await;
    tracing::info!(agent = %caller.agent, tasks = ids.len(), replaces = ?replaces, "tasks added");
    tell_replaced(ctx, &replaces, &ids).await;
    ctx.emit(RunEvent::Plan);
    Ok(HostResult::ok(added(&keys, &ids, &replaces, &notes)))
}

/// The plan as it is before the call.
struct SoFar {
    /// What the caller's session was asked for, if it was started for a request.
    request: Option<PlanRequest>,
    /// What that session added already.
    added: PlanAdded,
    /// The tasks of the run.
    existing: Vec<TaskRow>,
}

impl SoFar {
    async fn of(ctx: &RunCtx, caller: &Caller) -> Result<Self, HostResult> {
        let failed = |e| store_failed(&e);
        let request = ctx.store.meta(&request_key(&caller.agent, caller.session)).await.map_err(failed)?;
        let request = request.map(|v| PlanRequest::parse(&v));
        let added = ctx.store.meta(&added_key(&caller.agent, caller.session)).await.map_err(failed)?;
        let added = added.map(|raw| serde_json::from_str(&raw).unwrap_or_default()).unwrap_or_default();
        let existing = ctx.store.tasks(ctx.run_id).await.map_err(failed)?;
        Ok(Self { request, added, existing })
    }

    /// Notes for the caller's request, if it has one, that its session added `new` besides.
    async fn count(&self, ctx: &RunCtx, caller: &Caller, new: PlanAdded) {
        let Some(req) = self.request.as_ref() else { return };
        let now_added = PlanAdded {
            tasks: self.added.tasks.saturating_add(new.tasks),
            non_improve: self.added.non_improve.saturating_add(new.non_improve),
        };
        if let Ok(value) = serde_json::to_string(&now_added)
            && let Err(e) = ctx.store.set_meta(&added_key(&caller.agent, caller.session), &value).await
        {
            tracing::warn!(error = %e, kind = req.kind.name(), "could not record the plan session's added count");
        }
    }
}

fn refused(problems: &[String]) -> HostResult {
    HostResult::error(format!(
        "Error: nothing was added. Fix these and call `add_tasks` again:\n- {}",
        problems.join("\n- ")
    ))
}

/// The test files that each build task counts on, and the files it could have them from.
fn tests_needed<'a>(tasks: &'a [NewTask], existing: &'a [TaskRow]) -> Vec<TestNeed<'a>> {
    tasks
        .iter()
        .filter(|t| t.kind == "build")
        .map(|t| {
            let in_batch = tasks.iter().filter(|d| t.deps.contains(&d.key)).map(|d| &d.data);
            let before = existing.iter().filter(|d| t.deps.contains(&d.id)).map(|d| &d.data);
            TestNeed {
                label: format!("\"{}\": ", t.title),
                done_test: &t.data.done_test,
                files: written(&t.data.files, &t.data.exclusive),
                deps_files: in_batch.chain(before).flat_map(|d| written(&d.files, &d.exclusive)).collect(),
            }
        })
        .collect()
}

/// Writes the tasks with their `marker`, and gives back their ids.
///
/// The store checks and retires the replace target(s) and the delta/lane-aware admission
/// caps in the same write transaction, so two planners racing to split the same task or
/// racing past a cap cannot both commit: the loser gets the refusal here.
async fn store(
    ctx: &RunCtx,
    tasks: Vec<NewTask>,
    replaces: &[String],
    marker: String,
) -> Result<Vec<String>, HostResult> {
    let options = BatchOptions { replaces: None, marker: Some(marker) };
    let limits = FlowLimits::for_settings(&ctx.settings);
    let cluster_agents: Vec<(String, u32)> = ctx.settings.clusters.iter().map(|c| (c.id.clone(), c.agents)).collect();
    let admission = AdmissionPolicy {
        gate_wip_limit: limits.wip_limit(),
        ready_headroom: limits.gate_parallelism,
        repair_headroom: limits.repair_headroom(),
        cluster_wip_per_agent: limits.cluster_wip_per_agent,
        cluster_agents,
        lease_policy: ctx.settings.lease_policy,
        reject_born_blocked: true,
    };
    match ctx.store.add_tasks_with_admission(ctx.run_id, tasks, options, replaces.to_vec(), admission).await {
        Ok(Ok(ids)) => Ok(ids),
        Ok(Err(problem)) => {
            Err(HostResult::error(format!("Error: nothing was added: {problem}. Fix it and call again.")))
        }
        Err(e) => Err(store_failed(&e)),
    }
}

/// Says of each task that the new ones, `ids`, replace what became of it.
async fn tell_replaced(ctx: &RunCtx, replaces: &[String], ids: &[String]) {
    for old in replaces {
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: old.clone(),
            title: if replaces.len() == 1 { format!("{old} was split") } else { format!("{old} was replaced") },
            detail: format!("Replaced by {}.", ids.join(", ")),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a split failed");
        }
        ctx.emit(RunEvent::Task { id: old.clone() });
    }
}
