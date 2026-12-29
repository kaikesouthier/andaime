//! An agent and a task as the store has them, for the tests of this folder.

use andaime_store::{AgentRow, AgentState, TaskData, TaskRow, TaskState};
use serde_json::json;

pub(super) fn agent_row(id: &str, state: AgentState, task: Option<&str>, doing: &str, updated_at: i64) -> AgentRow {
    AgentRow {
        id: id.into(),
        run_id: 1,
        cluster: "core".into(),
        role: "builder".into(),
        state,
        updated_at,
        worker_id: None,
        task_id: task.map(str::to_owned),
        doing: doing.into(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: json!({}),
        origin: andaime_store::AgentOrigin::Configured,
    }
}

pub(super) fn task_row(id: &str, state: TaskState, owner: Option<&str>, files: &[&str]) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "core".into(),
        title: "Task".into(),
        kind: "build".into(),
        priority: "normal".into(),
        state,
        owner: owner.map(str::to_owned),
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData { files: files.iter().map(|s| (*s).to_owned()).collect(), ..TaskData::default() },
    }
}
