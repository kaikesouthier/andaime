//! `narrow_lease` and `release_lease`: monotonic, compare-and-set lease edits. The plan master
//! and the overseer may edit any task's scopes in an editable state; a running builder may
//! monotonically narrow or release its own running task's scopes.

use super::{Caller, ControllerTool, RunCtx, RunEvent};
use andaime_agent::{HostResult, Role};
use andaime_core::ToolSpec;
use andaime_store::{
    LeaseChange, LeasePatch, LeaseProblem, LeaseRelease, Level, NewEvent, StoreError, TaskRow, TaskState,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

/// The longest lease-edit reason kept in a persisted event, in characters.
pub(crate) const MAX_LEASE_REASON_CHARS: usize = 500;

/// A model- or owner-supplied lease reason, trimmed, control characters flattened to spaces and
/// bounded so one event never carries unbounded text.
pub(crate) fn bounded_reason(reason: &str) -> String {
    let cleaned: String = reason.trim().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let mut out: String = cleaned.chars().take(MAX_LEASE_REASON_CHARS).collect();
    if cleaned.chars().count() > MAX_LEASE_REASON_CHARS {
        out.push('…');
    }
    out
}

/// The lists in a lease tool call: omitted lists stay unchanged (narrow) or release nothing.
#[derive(Debug, Deserialize)]
struct LeaseArgs {
    task: String,
    lease_rev: u64,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    exclusive: Option<Vec<String>>,
    #[serde(default)]
    reads: Option<Vec<String>>,
    #[serde(default)]
    reason: String,
}

fn list_property(description: &str) -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": description})
}

/// Whether `caller` may narrow (`release == false`) or release (`release == true`) `task`'s lease.
/// The plan master and the overseer may edit any task's scopes in an editable state; a running
/// builder may narrow (monotonically: a subset only, enforced by the store) or release its own
/// running task's scopes.
fn authorize(caller: &Caller, task: &TaskRow, release: bool) -> Result<(), String> {
    match caller.role {
        Role::Planner | Role::Overseer => Ok(()),
        Role::Builder => {
            let own_running = caller.task.as_deref() == Some(task.id.as_str())
                && task.owner.as_deref() == Some(caller.agent.as_str())
                && task.state == TaskState::Running;
            if own_running {
                Ok(())
            } else {
                Err(if release {
                    "a builder may release only its own running task's scopes".into()
                } else {
                    "a builder may narrow only its own running task's lease".into()
                })
            }
        }
        _ => Err(if release {
            "only the plan master, the overseer or the task's own running builder may release a lease".into()
        } else {
            "only the plan master, the overseer or the task's own running builder may narrow a lease".into()
        }),
    }
}

fn problem_text(task: &str, problem: LeaseProblem) -> String {
    match problem {
        LeaseProblem::NotFound(id) => format!("Error: there is no task {id} in this run."),
        LeaseProblem::State { task, state } => {
            if state == "gate" {
                format!(
                    "Error: {task} is {state}; its lease cannot change while it is {state}: the gate holds its lease \
                     until it merges or is sent back."
                )
            } else {
                format!("Error: {task} is {state}; its lease cannot change while it is {state}.")
            }
        }
        LeaseProblem::StaleRev { task, given, current } => format!(
            "Error: {task} is at lease revision {current}, not {given}. Read the task again (its task line shows \
             lease_rev) and retry."
        ),
        LeaseProblem::NotSubset { field, entry, current } => format!(
            "Error: `{entry}` is not inside {task}'s current {field} ({current}); narrow_lease can only replace a scope \
             with a subset. Use release_lease to remove a scope."
        ),
        LeaseProblem::NotPresent { field, entry } => format!("Error: `{entry}` is not in {task}'s {field}."),
        LeaseProblem::WouldWiden => format!(
            "Error: releasing the last entry of `files` would make {task}'s lease any file. Use narrow_lease to \
             narrow it, or split the task instead."
        ),
        LeaseProblem::InvalidEntry { why, .. } => format!("Error: {why}."),
        LeaseProblem::Empty => "Error: give at least one of files, exclusive or reads.".to_owned(),
    }
}

fn store_failed(e: &StoreError) -> HostResult {
    tracing::error!(error = %e, "a lease tool's store call failed");
    HostResult::error("Error: the controller could not store this; try the call again.")
}

/// Records a successful lease edit: a persisted `kind = "lease"` event and the run events that
/// wake the dispatcher and the gate. Shared by the tools and the owner's API handlers.
pub(crate) async fn record_lease_change(
    ctx: &RunCtx,
    task: &str,
    old_rev: u64,
    change: &LeaseChange,
    op: &str,
    actor: &str,
    reason: &str,
) -> Result<(), StoreError> {
    let reason = bounded_reason(reason);
    let event = NewEvent {
        level: Level::Info,
        kind: "lease",
        subject: task.to_owned(),
        title: format!("{task}'s lease {op}"),
        detail: format!(
            "lease_rev {old_rev} -> {}; files {:?}; exclusive {:?}; reads {:?}; by {actor}{}",
            change.lease_rev,
            change.files,
            change.exclusive,
            change.reads,
            if reason.is_empty() { String::new() } else { format!(": {reason}") }
        ),
        link: "tasks",
    };
    ctx.store.add_event(event).await?;
    ctx.emit(RunEvent::Task { id: task.to_owned() });
    ctx.emit(RunEvent::Gate);
    Ok(())
}

fn success_text(task: &str, change: &LeaseChange) -> String {
    format!(
        "{task}'s lease is now revision {}: files {:?}; exclusive {:?}; reads {:?}. Blocked work can run now.",
        change.lease_rev, change.files, change.exclusive, change.reads
    )
}

/// `narrow_lease`: replace one or more declared lists with a subset of themselves.
pub struct NarrowLease;

#[async_trait]
impl ControllerTool for NarrowLease {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "narrow_lease".into(),
            description: "Narrow a task's declared lease monotonically: each given list replaces the current one, and \
                          every new entry must lie inside a current entry of the same list. The plan master, the \
                          overseer, or the task's own running builder may narrow a task. Works on Ready, Waiting, \
                          Running, SentBack and Paused tasks; not on a task in the merge gate. Requires the task's \
                          current `lease_rev` (shown in its task line). Wakes the dispatcher so blocked work can run."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "The task id, such as T-004"},
                    "lease_rev": {"type": "integer", "description": "The task's current lease_rev from its task line"},
                    "files": list_property("Replacement write globs, a subset of the current files"),
                    "exclusive": list_property("Replacement exclusive globs or `resource:<name>`, a subset of the current exclusive list"),
                    "reads": list_property("Replacement read globs, a subset of the current reads"),
                    "reason": {"type": "string", "description": "Why the lease is narrowed"}
                },
                "required": ["task", "lease_rev"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let parsed: LeaseArgs = match serde_json::from_value(args.clone()) {
            Ok(a) => a,
            Err(e) => return HostResult::error(format!("Error: {e}")),
        };
        let task = match ctx.store.task(&parsed.task).await {
            Ok(Some(t)) if t.run_id == ctx.run_id => t,
            Ok(_) => return HostResult::error(format!("Error: there is no task {} in this run.", parsed.task)),
            Err(e) => return store_failed(&e),
        };
        if let Err(why) = authorize(caller, &task, false) {
            return HostResult::error(format!("Error: {why}"));
        }
        let patch = LeasePatch { files: parsed.files, exclusive: parsed.exclusive, reads: parsed.reads };
        let result = match ctx
            .store
            .narrow_lease(ctx.run_id, &task.id, parsed.lease_rev, &patch, ctx.settings.lease_policy)
            .await
        {
            Ok(r) => r,
            Err(e) => return store_failed(&e),
        };
        let change = match result {
            Ok(change) => change,
            Err(problem) => return HostResult::error(problem_text(&task.id, problem)),
        };
        if let Err(e) = record_lease_change(
            ctx,
            &task.id,
            parsed.lease_rev,
            &change,
            "narrowed",
            &caller.agent,
            parsed.reason.trim(),
        )
        .await
        {
            return store_failed(&e);
        }
        tracing::info!(task = %task.id, rev = change.lease_rev, by = %caller.agent, "lease narrowed");
        HostResult::ok(success_text(&task.id, &change))
    }
}

/// `release_lease`: remove exact declared scopes a task does not need.
pub struct ReleaseLease;

#[async_trait]
impl ControllerTool for ReleaseLease {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "release_lease".into(),
            description:
                "Give up files a task holds and does not need, so that others can work on them. Each list names \
                          entries exactly as the task has them; at least one of `files` stays. A builder can do it \
                          only for its own task, which must not change those files any more."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string"},
                    "lease_rev": {"type": "integer", "description": "The one the task has now"},
                    "files": list_property("Exact file globs to remove"),
                    "exclusive": list_property("Exact exclusive entries to remove"),
                    "reads": list_property("Exact read globs to remove"),
                    "reason": {"type": "string"}
                },
                "required": ["task", "lease_rev"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let parsed: LeaseArgs = match serde_json::from_value(args.clone()) {
            Ok(a) => a,
            Err(e) => return HostResult::error(format!("Error: {e}")),
        };
        let task = match ctx.store.task(&parsed.task).await {
            Ok(Some(t)) if t.run_id == ctx.run_id => t,
            Ok(_) => return HostResult::error(format!("Error: there is no task {} in this run.", parsed.task)),
            Err(e) => return store_failed(&e),
        };
        if let Err(why) = authorize(caller, &task, true) {
            return HostResult::error(format!("Error: {why}"));
        }
        let release = LeaseRelease {
            files: parsed.files.unwrap_or_default(),
            exclusive: parsed.exclusive.unwrap_or_default(),
            reads: parsed.reads.unwrap_or_default(),
        };
        let result = match ctx
            .store
            .release_lease(ctx.run_id, &task.id, parsed.lease_rev, &release, ctx.settings.lease_policy)
            .await
        {
            Ok(r) => r,
            Err(e) => return store_failed(&e),
        };
        let change = match result {
            Ok(change) => change,
            Err(problem) => return HostResult::error(problem_text(&task.id, problem)),
        };
        if let Err(e) = record_lease_change(
            ctx,
            &task.id,
            parsed.lease_rev,
            &change,
            "released",
            &caller.agent,
            parsed.reason.trim(),
        )
        .await
        {
            return store_failed(&e);
        }
        tracing::info!(task = %task.id, rev = change.lease_rev, by = %caller.agent, "lease released");
        HostResult::ok(success_text(&task.id, &change))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::plan::testkit::Kit;
    use andaime_store::{LeaseMode, NewTask, TaskData};
    use serde_json::json;

    fn planner() -> Caller {
        Caller { agent: "master-plan".into(), session: 1, role: Role::Planner, task: None }
    }

    fn overseer() -> Caller {
        Caller { agent: "overseer".into(), session: 1, role: Role::Overseer, task: None }
    }

    fn builder(agent: &str, task: &str) -> Caller {
        Caller { agent: agent.into(), session: 1, role: Role::Builder, task: Some(task.into()) }
    }

    async fn kit_with_task() -> Kit {
        let kit = Kit::new().await;
        let task = NewTask {
            key: "a".into(),
            cluster: "core".into(),
            title: "Build it".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                done_test: "pytest".into(),
                files: vec!["docs/**".into(), "src/**".into()],
                reads: vec!["docs/spec.md".into()],
                exclusive: vec!["resource:db".into()],
                lease_mode: LeaseMode::Serial,
                ..TaskData::default()
            },
        };
        kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap();
        kit
    }

    #[tokio::test]
    async fn planner_overseer_and_owner_can_narrow_and_release_a_builder_only_releases_its_own() {
        let kit = kit_with_task().await;
        let args = json!({"task": "T-001", "lease_rev": 0, "files": ["docs/a.md"]});
        // Builder cannot narrow another task or a non-running task.
        let r = NarrowLease.call(&kit.ctx, &builder("builder-01", "T-001"), "e0", &args).await;
        assert!(r.is_error && r.content.contains("only its own running task's lease"), "{}", r.content);
        let r = ReleaseLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-001"),
                "e1",
                &json!({"task": "T-001", "lease_rev": 0, "reads": ["docs/spec.md"]}),
            )
            .await;
        assert!(r.is_error && r.content.contains("own running task"), "{}", r.content);

        // Planner narrows successfully, emitting the task and gate events plus a lease event.
        let mut events = kit.ctx.events.subscribe();
        let r = NarrowLease.call(&kit.ctx, &planner(), "e2", &args).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("T-001's lease is now revision 1"), "{}", r.content);
        let mut got = Vec::new();
        while let Ok(e) = events.try_recv() {
            got.push(e);
        }
        assert!(got.contains(&RunEvent::Task { id: "T-001".into() }) && got.contains(&RunEvent::Gate), "{got:?}");
        let lease_events: Vec<_> =
            kit.ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == "lease").collect();
        assert_eq!(lease_events.len(), 1);
        assert_eq!(lease_events[0].title, "T-001's lease narrowed");
        assert!(lease_events[0].detail.contains("lease_rev 0 -> 1"), "{}", lease_events[0].detail);
        let task = kit.ctx.store.task("T-001").await.unwrap().unwrap();
        assert_eq!(task.data.files, ["docs/a.md"]);

        // Stale revision and non-subset errors name the revision and the entry.
        let stale = NarrowLease.call(&kit.ctx, &planner(), "e3", &args).await;
        assert!(stale.is_error && stale.content.contains("lease revision 1, not 0"), "{}", stale.content);
        let bad = NarrowLease
            .call(&kit.ctx, &planner(), "e4", &json!({"task": "T-001", "lease_rev": 1, "files": ["src/**"]}))
            .await;
        assert!(bad.is_error && bad.content.contains("is not inside T-001's current files"), "{}", bad.content);

        // A task in the gate cannot be edited.
        kit.ctx.store.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
        let gate =
            NarrowLease.call(&kit.ctx, &overseer(), "e5", &json!({"task": "T-001", "lease_rev": 1, "reads": []})).await;
        assert!(gate.is_error && gate.content.contains("the gate holds its lease"), "{}", gate.content);
        kit.ctx.store.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();
        // The builder may release scopes of its own running task.
        let r = ReleaseLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-001"),
                "e6",
                &json!({"task": "T-001", "lease_rev": 1, "reads": ["docs/spec.md"], "reason": "done reading"}),
            )
            .await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("T-001's lease is now revision 2"), "{}", r.content);
        let task = kit.ctx.store.task("T-001").await.unwrap().unwrap();
        assert!(task.data.reads.is_empty());
        let r = ReleaseLease
            .call(&kit.ctx, &overseer(), "e7", &json!({"task": "T-001", "lease_rev": 2, "exclusive": ["resource:db"]}))
            .await;
        assert!(!r.is_error, "{}", r.content);
        let r = ReleaseLease
            .call(&kit.ctx, &overseer(), "e8", &json!({"task": "T-001", "lease_rev": 3, "files": ["docs/a.md"]}))
            .await;
        assert!(r.is_error && r.content.contains("would make T-001's lease any file"), "{}", r.content);
        let empty = NarrowLease.call(&kit.ctx, &planner(), "e9", &json!({"task": "T-001", "lease_rev": 3})).await;
        assert!(empty.is_error && empty.content.contains("give at least one of files"), "{}", empty.content);
        let missing =
            NarrowLease.call(&kit.ctx, &planner(), "e10", &json!({"task": "T-404", "lease_rev": 0, "reads": []})).await;
        assert!(
            missing.is_error && missing.content.contains("there is no task T-404 in this run"),
            "{}",
            missing.content
        );
    }

    #[tokio::test]
    async fn lease_reason_is_bounded_and_flattened_in_the_event() {
        let kit = kit_with_task().await;
        let long = format!("  first line \n{}  ", "r".repeat(2000));
        let r = NarrowLease
            .call(
                &kit.ctx,
                &planner(),
                "e1",
                &json!({"task": "T-001", "lease_rev": 0, "reads": ["docs/spec.md"], "reason": long}),
            )
            .await;
        assert!(!r.is_error, "{}", r.content);
        let events: Vec<_> =
            kit.ctx.store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == "lease").collect();
        assert_eq!(events.len(), 1);
        let detail = &events[0].detail;
        assert!(
            detail.chars().filter(|c| *c == 'r').count() <= MAX_LEASE_REASON_CHARS,
            "reason must be bounded: {} chars",
            detail.len()
        );
        assert!(!detail.contains('\n'), "control characters are flattened: {detail:?}");
        assert!(detail.contains("first line"), "{detail}");
    }

    #[tokio::test]
    async fn builder_can_narrow_only_its_own_running_task_monotonically() {
        let kit = Kit::new().await;
        let task = NewTask {
            key: "a".into(),
            cluster: "core".into(),
            title: "Build it".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                done_test: "pytest".into(),
                files: vec!["docs/**".into(), "src/**".into()],
                reads: vec!["docs/spec.md".into()],
                lease_mode: LeaseMode::Serial,
                ..TaskData::default()
            },
        };
        kit.ctx.store.add_tasks(kit.ctx.run_id, vec![task]).await.unwrap().unwrap();
        kit.ctx.store.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();

        let ok = NarrowLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-001"),
                "e1",
                &json!({"task": "T-001", "lease_rev": 0, "files": ["docs/a.md"]}),
            )
            .await;
        assert!(!ok.is_error, "a builder may narrow its own running task: {}", ok.content);
        assert!(ok.content.contains("revision 1"), "{}", ok.content);

        // The store still enforces monotonicity: a wider or different scope is refused.
        let wider = NarrowLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-001"),
                "e2",
                &json!({"task": "T-001", "lease_rev": 1, "files": ["src/**"]}),
            )
            .await;
        assert!(wider.is_error && wider.content.contains("is not inside T-001's current files"), "{}", wider.content);
        let widen_empty = NarrowLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-001"),
                "e3",
                &json!({"task": "T-001", "lease_rev": 1, "files": []}),
            )
            .await;
        assert!(
            widen_empty.is_error && widen_empty.content.contains("would make T-001's lease any file"),
            "{}",
            widen_empty.content
        );
        let blank = NarrowLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-001"),
                "e4",
                &json!({"task": "T-001", "lease_rev": 1, "files": ["  "]}),
            )
            .await;
        assert!(blank.is_error && blank.content.contains("empty"), "{}", blank.content);

        // Another agent, another task, or a non-running task is refused.
        let wrong_agent = NarrowLease
            .call(
                &kit.ctx,
                &builder("builder-02", "T-001"),
                "e5",
                &json!({"task": "T-001", "lease_rev": 1, "files": ["docs/a.md"]}),
            )
            .await;
        assert!(
            wrong_agent.is_error && wrong_agent.content.contains("own running task's lease"),
            "{}",
            wrong_agent.content
        );
        let wrong_task = NarrowLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-404"),
                "e6",
                &json!({"task": "T-001", "lease_rev": 1, "files": ["docs/a.md"]}),
            )
            .await;
        assert!(
            wrong_task.is_error && wrong_task.content.contains("own running task's lease"),
            "{}",
            wrong_task.content
        );
        kit.ctx.store.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
        let paused = NarrowLease
            .call(
                &kit.ctx,
                &builder("builder-01", "T-001"),
                "e7",
                &json!({"task": "T-001", "lease_rev": 1, "files": ["docs/a.md"]}),
            )
            .await;
        assert!(paused.is_error && paused.content.contains("own running task's lease"), "{}", paused.content);

        let stored = kit.ctx.store.task("T-001").await.unwrap().unwrap();
        assert_eq!((stored.data.files.clone(), stored.data.lease_rev), (vec!["docs/a.md".to_owned()], 1));
    }
}
