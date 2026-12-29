//! What the overseer's model is told of each tool.

use super::Act;
use super::ask::ASK_CHARS;
use crate::run::desk::MATTERS;
use crate::run::plan::TASK_PRIORITIES;
use andaime_core::ToolSpec;
use serde_json::{Value, json};

impl Act {
    pub(super) fn spec(self) -> ToolSpec {
        ToolSpec { name: self.name().into(), description: self.description().into(), parameters: self.parameters() }
    }

    fn name(self) -> &'static str {
        match self {
            Act::Pause => "pause_agent",
            Act::Resume => "resume_agent",
            Act::Message => "message_agent",
            Act::Replan => "replan",
            Act::Split => "split_task",
            Act::Reissue => "reissue_task",
            Act::Priority => "set_priority",
            Act::Phase => "set_phase",
            Act::Ask => "ask_owner",
            Act::Withdraw => "withdraw_question",
            Act::Flag => "flag_owner",
            Act::Finish => "finish_review",
            Act::FinishRun => "finish_run",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Act::Pause => {
                "Pause an agent at its next turn boundary, because of how it works; its state is kept. It goes on by \
                 itself after 45 minutes. Never to keep two tasks apart that change the same files: main moves on \
                 meanwhile, and the paused work only gets older. The merge gate settles overlaps."
            }
            Act::Resume => "Resume a paused agent.",
            Act::Message => "Send an agent a concrete hint or correction; it reads it at its next turn.",
            Act::Replan => {
                "Ask the plan master to add missing tasks, with instructions. What you ask for a cluster whose \
                 re-plan waits already is added to it."
            }
            Act::Split => {
                "Ask the plan master for smaller tasks that do a task's work. A stuck task goes off its agent at once; \
                 refused while its agent makes progress (send it a message instead) and for a task in the merge gate, \
                 merged or replaced."
            }
            Act::Reissue => {
                "Ask the plan master to repair or replace a paused, sent-back or stuck task whose packet is wrong; at \
                 most twice a task. Refused while its agent makes progress (send it a message instead) and for a task \
                 in the merge gate, merged or replaced."
            }
            Act::Priority => "Move a task up or down: path (others wait on it), normal, or improve.",
            Act::Phase => "Move the run to another phase of the project.",
            Act::Ask => {
                "Ask the person who owns the machine a question only they can answer. Only for their matters; \
                 anything else, decide yourself. The machine goes on meanwhile; the answer comes as an owner \
                 escalation."
            }
            Act::Withdraw => {
                "Take a question that came from you off the owner's desk, once it needs no answer any more: what it \
                 was about is fixed, or the owner has settled it elsewhere."
            }
            Act::Flag => {
                "Tell the person who owns the machine something they should know, on their matters only. It asks \
                 nothing: questions go through ask_owner."
            }
            Act::Finish => "End the review: how the run is going, what you changed and why.",
            Act::FinishRun => {
                "End the run: every task is merged and the goal is met. Refused while any task is open. Nothing \
                 starts after it."
            }
        }
    }

    fn parameters(self) -> Value {
        let s = |t: &str| json!({"type": "string", "description": t});
        match self {
            Act::Pause => {
                object(&json!({"agent": s("The agent's id"), "reason": s("Why, for the panel")}), &["agent", "reason"])
            }
            Act::Resume => object(&json!({"agent": s("The agent's id")}), &["agent"]),
            Act::Message => {
                object(&json!({"agent": s("The agent's id"), "text": s("The message")}), &["agent", "text"])
            }
            Act::Replan => object(
                &json!({
                    "instructions": s("What is missing and why"),
                    "cluster": s("The cluster it is about; leave it out when it is about several")
                }),
                &["instructions"],
            ),
            Act::Split => object(
                &json!({"task": s("The task's id, such as T-012"), "instructions": s("How to split it")}),
                &["task", "instructions"],
            ),
            Act::Reissue => object(
                &json!({"task": s("The task's id, such as T-012"), "instructions": s("What is wrong and how to repair it")}),
                &["task", "instructions"],
            ),
            Act::Priority => object(
                &json!({"task": s("The task's id"), "priority": {"type": "string", "enum": TASK_PRIORITIES}}),
                &["task", "priority"],
            ),
            Act::Phase => object(&json!({"phase": s("The phase")}), &["phase"]),
            Act::Ask => question(),
            Act::Withdraw => object(
                &json!({"question": s("Its id, such as D-12"), "reason": s("One line: what settled it")}),
                &["question", "reason"],
            ),
            Act::Flag => notice(),
            Act::Finish => object(&json!({"summary": s("The short review")}), &["summary"]),
            Act::FinishRun => object(&json!({"summary": s("What the run built, for the owner")}), &["summary"]),
        }
    }
}

fn object(props: &Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

/// The owner's matters, for a tool's schema.
fn matter_schema() -> Value {
    let names: Vec<&str> = andaime_store::Matter::ALL.iter().map(|m| m.as_str()).collect();
    json!({"type": "string", "enum": names, "description": format!("Only these reach the owner: {MATTERS}.")})
}

/// The parameters of `ask_owner`.
fn question() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["matter", "question", "options"],
        "properties": {
            "matter": matter_schema(),
            "question": {"type": "string", "maxLength": ASK_CHARS, "description": "One short question."},
            "options": {
                "type": "array", "minItems": 2, "maxItems": 3,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["label", "consequence", "recommended"],
                    "properties": {
                        "label": {"type": "string", "maxLength": 32, "description": "One to four words."},
                        "consequence": {"type": "string", "maxLength": 120, "description": "One line: what follows."},
                        "recommended": {"type": "boolean"}
                    }
                }
            },
            "waiting": {"type": "string", "maxLength": 160, "description": "What waits on the answer."},
            "details": {"type": "string", "maxLength": 600, "description": "What the owner may want to read."}
        }
    })
}

/// The parameters of `flag_owner`.
fn notice() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["matter", "title"],
        "properties": {
            "matter": matter_schema(),
            "title": {"type": "string", "maxLength": 120, "description": "One short line."},
            "detail": {"type": "string", "maxLength": 600, "description": "What they need to know."}
        }
    })
}
