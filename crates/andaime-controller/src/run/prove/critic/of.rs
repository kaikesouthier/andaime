//! What can be judged: a page, or a part of what works. What is asked about it, and what its task says.

use super::page::Page;
use super::part::Part;
use super::{SINCE, trial};
use crate::run::{RunCtx, repo, skills};
use std::fmt::Write as _;

/// What is judged.
#[derive(Clone, Debug)]
pub(super) enum Of {
    Page(Page),
    Part(Part),
}

impl Of {
    /// Its name in what is remembered.
    pub(super) fn name(&self) -> String {
        match self {
            Self::Page(page) => page.name.clone(),
            Self::Part(part) => part.name(),
        }
    }

    /// The title of the task that mends it.
    pub(super) fn title(&self) -> String {
        match self {
            Self::Page(page) => page.title(),
            Self::Part(part) => part.title(),
        }
    }

    /// So often is it judged. What is still said then is a matter of taste.
    pub(super) fn rounds(&self) -> u32 {
        match self {
            Self::Page(_) => 3,
            Self::Part(part) => part.rounds(),
        }
    }

    /// Who uses the product for it, by the plain name, and what they may do; none where it is only read.
    pub(super) fn hands(&self) -> Option<(&'static str, trial::Hands)> {
        match self {
            Self::Page(_) => None,
            Self::Part(part) => part.hands(),
        }
    }

    /// Whether one of the types of agents looks for it, and not the critic itself.
    pub(super) fn is_type(&self) -> bool {
        matches!(self, Self::Part(part) if part.is_type())
    }

    /// After so many times in a row without anything found is it done.
    pub(super) fn quiet(&self) -> u32 {
        match self {
            Self::Page(_) => 1,
            Self::Part(part) => part.quiet(),
        }
    }

    pub(super) fn priority(&self) -> &'static str {
        match self {
            Self::Page(_) => "improve",
            Self::Part(part) => part.priority(),
        }
    }

    /// What the critic is asked, who gets told what was `named` before, what `came` of the last of it, and
    /// what it was judged by that is another `since`.
    pub(super) async fn asked(&self, ctx: &RunCtx, named: &[String], came: Option<&str>, since: &[String]) -> String {
        let mut s = match self {
            Self::Page(page) => page.asked(skills::for_pages(ctx).await.as_deref()),
            Self::Part(part) => {
                let skill = match part.skill() {
                    Some(name) => skills::named(ctx, name).await,
                    None => None,
                };
                part.asked(skill.as_deref())
            }
        };
        let (project, kept) = (&ctx.settings.project, &ctx.settings.gate.owned);
        if let Some(owners) = crate::brief::owners(&ctx.store, project, kept).await.unwrap_or_default() {
            let _ = writeln!(
                s,
                "\n## The owner's files\n\n{owners}: only the owner changes these. Compare the rest with them, and name \
                 nothing that could only be mended there, such as how they are written or what they leave open."
            );
        }
        if !since.is_empty() {
            let _ = writeln!(
                s,
                "\n## Judged before\n\nSomebody judged this earlier, and it was done with then. Since that day these files \
                 changed, so begin with them: {}",
                since.iter().take(SINCE).map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
            );
        }
        if !named.is_empty() {
            s.push_str(
                "\n## Named before\n\nThis was sent back earlier and worked on since. Name one of them again only if you \
                 still find it, and never ask for the opposite.\n\n",
            );
            for says in named {
                let _ = writeln!(s, "- {}", repo::first_line(says));
            }
            if let Some(came) = came {
                let _ = writeln!(s, "\nWhoever took the last of them reports: {came}");
            }
        }
        s
    }

    /// What the builder is told who mends what `says` names.
    pub(super) fn told(&self, says: &[String]) -> String {
        match self {
            Self::Page(page) => page.told(says),
            Self::Part(part) => part.told(says),
        }
    }

    /// The same for what was seen to happen, also after the task `last` that was to mend it.
    pub(super) fn shown(&self, probes: &[trial::Probe], last: Option<&str>) -> String {
        match self {
            Self::Page(_) => String::new(),
            Self::Part(part) => part.shown(probes, last),
        }
    }

    /// The news that it is good.
    pub(super) fn good(&self) -> (String, String) {
        match self {
            Self::Page(page) => page.good(),
            Self::Part(part) => part.good(),
        }
    }
}
