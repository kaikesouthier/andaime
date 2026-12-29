//! The project's own standards, a section at a time: a task gets those for its files.

use super::skill::For;
use crate::run::pages::Pages;
use andaime_agent::Playbook;
use std::fmt::Write as _;

/// What `read_skill` calls the project's standards.
pub(super) const STANDARDS: &str = "standards";

/// One section of the project's standards.
pub(super) struct Section<'a> {
    title: &'a str,
    /// Nothing: it is for every task.
    goes_with: Option<For>,
    text: String,
}

/// The sections of a project's `standards`: each begins at a heading `## …`, and a line `for: …`
/// right below it says what it is for, in the words a skill uses. What stands before the first
/// heading is for every task.
fn sections(standards: &str) -> Result<Vec<Section<'_>>, String> {
    let mut found = vec![Section { title: "", goes_with: None, text: String::new() }];
    let (mut code, mut below) = (false, false);
    for line in standards.lines() {
        code ^= line.trim_start().starts_with("```");
        if let Some(title) = line.strip_prefix("## ").filter(|_| !code) {
            found.push(Section { title: title.trim(), goes_with: None, text: String::new() });
            below = true;
        } else if let Some(value) = line.strip_prefix("for:").filter(|_| below) {
            let goes_with = For::read(value.trim()).map_err(|why| format!("the section `{}`: {why}", title(&found)))?;
            if let Some(section) = found.last_mut() {
                section.goes_with = Some(goes_with);
            }
            below = false;
            continue;
        } else if !line.trim().is_empty() {
            below = false;
        }
        if let Some(section) = found.last_mut() {
            section.text.push_str(line);
            section.text.push('\n');
        }
    }
    Ok(found)
}

pub(super) fn title<'a>(sections: &[Section<'a>]) -> &'a str {
    sections.last().map_or("", |s| s.title)
}

/// Whether each section of a project's `standards` says rightly what it is for.
///
/// # Errors
/// The first that does not, and why.
pub(crate) fn check_standards(standards: &str) -> Result<(), String> {
    sections(standards).map(|_| ())
}

/// The part of the project's `standards` that is for `files`; all of it when those are not known.
pub(super) fn standards_for(standards: &Playbook, research: bool, files: Option<&[String]>, pages: &Pages) -> Playbook {
    let Ok(all) = sections(&standards.text) else { return standards.clone() };
    let (mut text, mut left_out) = (String::new(), Vec::new());
    for section in all {
        let fits = match (&section.goes_with, files) {
            (None, _) => true,
            (Some(For::Research), _) => research,
            (Some(_), Some([])) => !research,
            (Some(goes_with), Some(files)) => goes_with.covers(files, pages) > 0,
            (Some(_), None) => false,
        };
        if fits {
            text.push_str(&section.text);
        } else {
            left_out.push(section.title);
        }
    }
    if !left_out.is_empty() {
        let _ = write!(
            text,
            "\nThe project asks more of other files: {}. When your work gets there, read it first: `read_skill` with \
             the name `{STANDARDS}`.\n",
            left_out.join(", ")
        );
    }
    Playbook { name: standards.name.clone(), text: text.trim().to_owned() }
}
