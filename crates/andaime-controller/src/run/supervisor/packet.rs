mod parts;

use super::WORKSPACES;
use super::aside::NOTES;
use andaime_agent::Role;
use andaime_store::{AgentRow, LeaseMode, NoteRow, TaskRow};
use parts::Packet;
use serde_json::Value;

/// The most characters of the notes a task starts with, and of each of them. What an agent is given
/// first stays with it for the whole task, and `note_search` has the rest.
const NOTES_CHARS: usize = 1_800;
const NOTE_CHARS: usize = 300;

/// A message from the machine, as the charter tells agents to recognize it.
pub(super) fn machine_message(text: &str) -> String {
    format!("[andaime] {text}")
}

/// The role as the store keeps it.
pub(super) fn role_name(role: Role) -> String {
    match serde_json::to_value(role) {
        Ok(Value::String(s)) => s,
        _ => role.prefix().to_owned(),
    }
}

/// The absolute path of the agent's checkout of `task`, if `pwd` gave one when it was made.
pub(super) fn workspace_of(agent: &AgentRow, task: &str) -> Option<String> {
    agent.data.get(WORKSPACES).and_then(|w| w.get(task)).and_then(Value::as_str).map(str::to_owned)
}

/// What stands at the end of a text that goes on.
const CUT: &str = " …";

/// The start of `text` in one line of at most `max` characters: up to the end of a sentence if there
/// is one in its second half, else of a word.
pub(super) fn start_of(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let start: String = line.chars().take(max.saturating_sub(2)).collect();
    let end = start.rfind(". ").map(|at| at + 1).filter(|at| *at > start.len() / 2);
    let end = end.or_else(|| start.rfind(' ')).unwrap_or(start.len());
    format!("{}{CUT}", start.get(..end).unwrap_or_default())
}

/// The helper's report text (`done`, else `summary`), trimmed, or "no summary recorded".
pub(super) fn helper_report(row: &TaskRow) -> String {
    row.data
        .result
        .as_ref()
        .and_then(|result| {
            result.get("done").and_then(Value::as_str).or_else(|| result.get("summary").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("no summary recorded")
        .to_owned()
}

/// What the project knows of a task besides the task itself, for the agent that starts on it.
#[derive(Debug, Default)]
pub struct Before {
    /// The done-test is a long check that the merge gate runs for every change anyway.
    pub gate_runs: bool,
    /// What it was first asked for, when it was split off another or made again.
    pub asked: Option<String>,
    /// The files an earlier session changed on the task's own branch: pushed, not on main yet.
    pub own: Vec<String>,
    /// The tasks this one replaces that left work: the id, and the files changed on its branch.
    pub replaced: Vec<(String, Vec<String>)>,
    /// The outcome it is a piece of the way to.
    pub outcome: Option<String>,
    /// The files it is expected to change that are too long already, and what to do about it.
    pub long: Option<String>,
    /// All about the test it is to write, for a task that writes one.
    pub test: Option<String>,
    /// All about the document it is to write, for a task of the project's first wave.
    pub wave: Option<String>,
    /// Where the plan of the whole project is, for every other task.
    pub plan: Option<String>,
    /// How pages of the project were shown to others, for a task that may change one.
    pub shown: Option<String>,
    /// What the skills say that go with it, and which others there are.
    pub skills: String,
    /// The services with a hidden key it may use, and how.
    pub services: Option<String>,
    /// What the packet leaves out of the notes lies in a file beside the work.
    pub laid: bool,
}

/// The task packet: layer 4 of the agent's context, its first message. `branch` comes with the
/// files its pushed work changes. `back` says why the merge gate sent the task back, if it did.
/// `helpers` are the task's helper children.
#[must_use]
pub fn packet(
    (task, mode): (&TaskRow, LeaseMode),
    (branch, before): (&str, &Before),
    workspace: Option<&str>,
    dir: &str,
    back: Option<&str>,
    notes: &[NoteRow],
    helpers: &[TaskRow],
) -> String {
    let mut p = Packet { text: String::with_capacity(2048), task, before };
    p.kind_of_work();
    p.what_is_asked(back);
    p.done_test();
    p.files(mode);
    p.workspace(workspace, dir, branch);
    p.earlier_work();
    p.what_helps();
    p.helper_tasks(helpers);
    p.text.push_str(&told_notes(notes, before.laid).0);
    p.text
}

/// The start of each of `notes`, the best first, as many as fit, and whether something was left out;
/// nothing if there is none. `laid`: what was left out is in [`NOTES`].
pub(super) fn told_notes(notes: &[NoteRow], laid: bool) -> (String, bool) {
    let mut lines = String::new();
    let (mut left, mut cut) = (NOTES_CHARS, false);
    for n in notes {
        let from = n.task_id.as_ref().map_or_else(|| n.agent_id.clone(), |t| format!("{}, {t}", n.agent_id));
        let start = start_of(&n.body, NOTE_CHARS);
        let line = format!("- **{}** ({from}): {start}\n", n.title.trim());
        let Some(rest) = left.checked_sub(line.chars().count()) else {
            cut = true;
            break;
        };
        // On one line it may have lost its shape, but no word.
        cut |= start.ends_with(CUT);
        left = rest;
        lines.push_str(&line);
    }
    if lines.is_empty() {
        return (lines, false);
    }
    let more = match (cut, laid) {
        (false, _) => String::new(),
        (true, true) => format!("How each starts; all of them whole: `{NOTES}`.\n\n"),
        (true, false) => "How each starts; `note_search` with its title shows more.\n\n".to_owned(),
    };
    (format!("\n## Notes from other agents\n\n{more}{lines}"), cut)
}

#[cfg(test)]
#[path = "packet_tests.rs"]
mod tests;
