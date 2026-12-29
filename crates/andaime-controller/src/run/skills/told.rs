//! What is said of skills: to the agent of a task, to who judges pages, and to the auditor of a change.

use super::AT_ONCE;
use super::on_main::on_main;
use super::skill::{For, Skill};
use crate::run::RunCtx;
use std::fmt::Write as _;
use std::sync::Arc;

/// The heading of a skill below which it names its parts.
const MORE: &str = "## More";

/// The texts, as a part of a longer message. Who reads them without `read_skill` is not told of the
/// parts.
fn texts(skills: &[Arc<Skill>], parts: bool) -> String {
    let mut s = String::new();
    for skill in skills {
        let (mut code, mut told) = (false, true);
        for line in skill.text.lines() {
            code ^= line.trim_start().starts_with("```");
            let heading = line.starts_with('#') && !code;
            if line.starts_with("## ") && heading {
                told = parts || line.trim_end() != MORE;
            }
            if !told {
                continue;
            }
            // Below the message's own headings.
            s.push_str(if heading { "##" } else { "" });
            s.push_str(line);
            s.push('\n');
        }
        s.push('\n');
    }
    s
}

/// What the packet of a task says of its skills and of the others.
pub(crate) fn for_agent(with: &[Arc<Skill>], rest: &[Arc<Skill>]) -> String {
    let mut s = String::new();
    if !with.is_empty() {
        s.push_str("What experience with work of this kind says. Where the task or the project asks for something else, that holds.\n\n");
        s.push_str(&texts(with, true));
    }
    if !rest.is_empty() {
        s.push_str("Open another with `read_skill` when your work gets there:\n\n");
        for skill in rest {
            let _ = writeln!(s, "- `{}`: {}", skill.name, skill.about);
        }
    }
    if with.iter().chain(rest).any(|skill| !skill.parts.is_empty()) {
        s.push_str("\nThe parts a skill names at its end open with `read_skill` too: give its `name` and `part`.\n");
    }
    s
}

/// What experience says about pages, for somebody who judges them.
pub(crate) async fn for_pages(ctx: &RunCtx) -> Option<String> {
    let mut with = on_main(ctx).await.skills.clone();
    with.retain(|s| matches!(s.goes_with, For::Pages));
    with.sort_by_key(|s| !s.own);
    with.truncate(AT_ONCE);
    (!with.is_empty()).then(|| texts(&with, false))
}

/// What experience says in the skill `name`, the project's own before the one that ships with Andaime.
pub(crate) async fn named(ctx: &RunCtx, name: &str) -> Option<String> {
    let mut with = on_main(ctx).await.skills.clone();
    with.retain(|s| s.name == name);
    with.sort_by_key(|s| !s.own);
    with.truncate(1);
    (!with.is_empty()).then(|| texts(&with, false))
}

/// What the auditor of a change reads of the skills that fit it.
pub(crate) fn for_auditor(with: &[Arc<Skill>]) -> Option<String> {
    (!with.is_empty()).then(|| {
        format!(
            "What experience with work of this kind says; who made the change could read it too. Use it to know where \
             to look. Send the change back for what it names only where that would hurt somebody who uses or maintains \
             the product, not for how it is written.\n\n{}",
            texts(with, false)
        )
    })
}
