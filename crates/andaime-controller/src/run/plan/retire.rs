//! `retire_task`: the plan master and the overseer close a task that is obsolete or already done.
//! Without it they could only rewrite such a task into work that records its own end, which costs
//! an agent, a merge and the gate's time.

use super::store_failed;
use crate::run::gate::repair::alone_repairs;
use crate::run::lease_tools::bounded_reason;
use crate::run::prove::waiting_mend;
use crate::run::supervisor::RETIRED;
use crate::run::{Caller, ControllerTool, LiveSessions, RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{AgentState, Level, NewEvent, StoreError};
use async_trait::async_trait;
use serde_json::{Value, json};

/// The tool, never forced: work that runs, is in the gate or that others wait for stays.
pub(crate) struct RetireTask {
    live: LiveSessions,
}

impl RetireTask {
    pub(crate) fn new(live: LiveSessions) -> Self {
        Self { live }
    }

    async fn retire(&self, ctx: &RunCtx, caller: &Caller, id: &str, reason: &str) -> Result<HostResult, StoreError> {
        let Some(task) = ctx.store.task(id).await?.filter(|t| t.run_id == ctx.run_id) else {
            return Ok(HostResult::error(format!("Error: there is no task `{id}` in this run.")));
        };
        if !task.state.is_open() {
            return Ok(HostResult::ok(format!("{id} is closed already: it is {}.", task.state)));
        }
        if self.live.working_on().contains(id) {
            return Ok(HostResult::error(format!(
                "Error: {id} cannot be retired: an agent's session on it is running."
            )));
        }
        if let Some(tests) = alone_repairs(ctx, id).await {
            return Ok(HostResult::error(format!(
                "Error: {id} stays. Main fails these tests, and no other open task has them, whatever else repairs \
                 tests in the same folders:\n{tests}\nUntil they pass, everybody's checks are red. If its packet is \
                 wrong, have it reissued; if its agent is stuck, another takes it over."
            )));
        }
        if let Some(outcome) = waiting_mend(ctx, &task).await? {
            return Ok(HostResult::error(format!(
                "Error: {id} stays. The test of {outcome} was compared with the product and found wrong, and this \
                 task alone mends it. A repair of the product is no duplicate of it: the product has no fault there, \
                 so if a task looks for one, that task can go."
            )));
        }
        let owner = match ctx.store.retire_unused_task(ctx.run_id, id).await? {
            Ok(owner) => owner,
            Err(problem) => return Ok(HostResult::error(format!("Error: {problem}."))),
        };
        if let Some(owner) = owner {
            free_owner(ctx, &owner, id).await?;
        }
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: id.to_owned(),
            title: format!("{id} was retired"),
            detail: format!("Retired by {}: {reason}", caller.agent),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a retirement failed");
        }
        ctx.emit(RunEvent::Task { id: id.to_owned() });
        ctx.emit(RunEvent::Plan);
        Ok(HostResult::ok(format!("{id} is retired.")))
    }
}

/// Takes a retired task off the agent that still had it, paused or idle: it never resumes on it.
async fn free_owner(ctx: &RunCtx, owner: &str, id: &str) -> Result<(), StoreError> {
    let Some(agent) = ctx.store.agent(owner).await?.filter(|a| a.task_id.as_deref() == Some(id)) else {
        return Ok(());
    };
    let session = ctx.store.agent_session(owner, agent.session).await?;
    if session.is_some_and(|s| s.task_id.as_deref() == Some(id) && s.ended.is_empty()) {
        ctx.store.end_agent_session(owner, agent.session, RETIRED).await?;
    }
    ctx.store.set_agent_work(owner, None, None).await?;
    // A held agent stays held.
    ctx.store.set_agent_activity(owner, AgentState::Idle, "").await?;
    ctx.emit(RunEvent::Agent { id: owner.to_owned() });
    Ok(())
}

#[async_trait]
impl ControllerTool for RetireTask {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "retire_task".into(),
            description: "Close a task that is obsolete or already done; nothing is written or merged for it. Refused \
                          while an agent works on it, its work is in the merge gate or other tasks wait for it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "The task's id, such as T-012"},
                    "reason": {"type": "string", "description": "Why it is not needed, in a sentence: what replaced it or already does it"}
                },
                "required": ["task", "reason"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let (Some(id), Some(reason)) = (text("task"), text("reason")) else {
            return HostResult::error("Error: `task` and `reason` must be non-empty strings.");
        };
        match self.retire(ctx, caller, id, &bounded_reason(reason)).await {
            Ok(result) => result,
            Err(e) => store_failed(&e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testkit::Kit;
    use andaime_agent::Role;
    use andaime_store::{TaskData, TaskState};
    use std::collections::HashSet;

    #[tokio::test]
    async fn the_only_repair_of_a_broken_main_is_no_duplicate() {
        let kit = Kit::new().await;
        let store = &kit.ctx.store;
        let (only, other) = (kit.add_task("Repair a test").await, kit.add_task("Repair another").await);
        let said = "FAIL: tests/test_login.py (exit 1)\n  500 != 200";
        let red = json!({"since": 1, "check": "ci", "said": said, "passes": 0});
        let at = andaime_store::now_ms();
        let book = json!({"FAIL: tests/test_login.py (exit #)":
            {"at": at, "red": red, "repairs": 1, "repair": {"task": only, "since": at}}});
        store.set_meta(&format!("chance.{}", kit.ctx.settings.project), &book.to_string()).await.unwrap();
        let caller = Caller { agent: "overseer".into(), session: 1, role: Role::Overseer, task: None };
        let tool = RetireTask::new(LiveSessions::none());
        let args = |id: &str| json!({"task": id, "reason": "the other one repairs tests too"});

        let r = tool.call(&kit.ctx, &caller, "x", &args(&only)).await;
        assert!(r.is_error && r.content.contains("tests/test_login.py (exit 1)"), "{}", r.content);
        assert!(store.task(&only).await.unwrap().unwrap().state.is_open());
        let r = tool.call(&kit.ctx, &caller, "x", &args(&other)).await;
        assert!(!r.is_error, "{}", r.content);
    }

    #[tokio::test]
    async fn an_obsolete_task_is_retired_with_its_reason_and_frees_its_agent() {
        let kit = Kit::new().await;
        let store = &kit.ctx.store;
        let id = kit.add_task("Withdrawn work").await;
        kit.add_agent("builder-01").await;
        assert!(store.claim_task(&id, "builder-01", TaskData::default()).await.unwrap());
        store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
        let session = store.start_agent_session("builder-01", "task", Some(&id), "packet").await.unwrap();
        let caller = Caller { agent: "overseer".into(), session: 1, role: Role::Overseer, task: None };
        let args = json!({"task": id, "reason": "T-009 already\ndoes it"});
        let tool = RetireTask::new(LiveSessions::none());

        let r = tool.call(&kit.ctx, &caller, "x", &args).await;
        assert!(r.is_error && r.content.contains("an agent is working on it"), "{}", r.content);
        // The overseer paused the agent: its task is still called running, and nobody works on it.
        store.set_agent_hold("builder-01", AgentState::Paused, "a rule").await.unwrap();
        // Its session still winds down: the store says paused, the live set says it runs.
        let working = id.clone();
        let live = RetireTask::new(LiveSessions::new(move || HashSet::from([working.clone()])));
        let r = live.call(&kit.ctx, &caller, "x", &args).await;
        assert!(r.is_error && r.content.contains("session on it is running"), "{}", r.content);
        let r = tool.call(&kit.ctx, &caller, "x", &json!({"task": id, "reason": " "})).await;
        assert!(r.is_error && r.content.contains("`reason`"), "a reason is required: {}", r.content);
        assert_eq!(store.task(&id).await.unwrap().unwrap().state, TaskState::Running);

        let r = tool.call(&kit.ctx, &caller, "x", &args).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(store.task(&id).await.unwrap().unwrap().state, TaskState::Replaced);
        let agent = store.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((agent.state, agent.task_id), (AgentState::Paused, None), "still held, on nothing");
        assert_eq!(store.agent_session("builder-01", session).await.unwrap().unwrap().ended, "retired");
        let events = store.recent_events(10).await.unwrap();
        let event = events.iter().find(|e| e.title == format!("{id} was retired")).unwrap();
        assert_eq!((event.subject.as_str(), event.kind.as_str()), (id.as_str(), "task"));
        assert_eq!(event.detail, "Retired by overseer: T-009 already does it");
        let again = tool.call(&kit.ctx, &caller, "x", &args).await;
        assert!(!again.is_error && again.content.contains("closed already"), "{}", again.content);
    }
}
