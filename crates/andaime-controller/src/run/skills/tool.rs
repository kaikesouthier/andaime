//! `read_skill`: an agent opens what its task did not come with.

use super::on_main::on_main;
use super::standards::STANDARDS;
use crate::run::{Caller, ControllerTool, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use async_trait::async_trait;
use serde_json::{Value, json};

/// `read_skill`: an agent opens a skill its task did not come with, or a part of one.
pub(crate) struct ReadSkill;

#[async_trait]
impl ControllerTool for ReadSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_skill".into(),
            description:
                "Read what experience says about a kind of work, or one part of it. Your task names the skills \
                          there are, and a skill its parts."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "part": {"type": "string", "description": "A part the skill names, such as `locks`; without it, its text."}
                },
                "required": ["name"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
        let name = arg("name");
        if let (STANDARDS, Some(standards)) = (name, &ctx.settings.standards) {
            return HostResult::ok(standards.text.clone());
        }
        let main = on_main(ctx).await;
        let Some(skill) = main.skills.iter().find(|s| s.name == name) else {
            let names: Vec<&str> = main.skills.iter().map(|s| s.name.as_str()).collect();
            return HostResult::error(format!("Error: there is no skill `{name}`. There are: {}.", names.join(", ")));
        };
        let text = match skill.open(arg("part")) {
            Ok(text) => text,
            Err(why) => return HostResult::error(format!("Error: {why}.")),
        };
        // Only the panel asks which were opened: the agent gets the text whatever becomes of that.
        if let Some(task) = &caller.task
            && let Err(error) = ctx.store.add_opened_skill(task, &skill.id()).await
        {
            tracing::warn!(%task, skill = %skill.name, %error, "could not remember that a skill was opened");
        }
        HostResult::ok(text)
    }
}
