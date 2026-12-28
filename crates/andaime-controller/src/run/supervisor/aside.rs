//! What an agent is told in short, whole, as files beside its work.
//!
//! Its first message stays with an agent for the whole task, so of long texts it holds what
//! matters most and names the file with the rest. The files are laid only when something was left
//! out, and git never takes them: their folder ignores itself.

use super::back::told;
use super::packet::told_notes;
use crate::run::prove::lay_over;
use andaime_store::NoteRow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

const FOLDER: &str = ".andaime";
/// All the gate said, from the root of the checkout.
pub(super) const BACK: &str = ".andaime/sent-back.md";
/// The notes that were found for the task.
pub(super) const NOTES: &str = ".andaime/notes.md";
/// The most characters of one file: all of them travel inside one command.
const FILE_CHARS: usize = 60_000;

/// The command that lays into the checkout it runs in what the agent of `task` is told in short of
/// the gate's `reasons` and of `notes`. `None` if it is told all of it.
pub(super) fn lay(task: &str, reasons: &[String], notes: &[NoteRow]) -> Option<String> {
    let mut files = BTreeMap::new();
    if told(reasons).is_some_and(|told| told.cut) {
        let mut text = format!("# Why the merge gate sent {task} back, the latest first\n");
        for (i, reason) in reasons.iter().enumerate() {
            let _ = write!(text, "\n## {}\n\n{}\n", i + 1, reason.trim());
        }
        files.insert(BACK, text);
    }
    if told_notes(notes, false).1 {
        let mut text = format!("# Notes of other agents that may help with {task}\n");
        for note in notes {
            let _ = write!(text, "\n## {} ({})\n\n{}\n", note.title.trim(), note.agent_id, note.body.trim());
        }
        files.insert(NOTES, text);
    }
    if files.is_empty() {
        return None;
    }
    let inside = |path: &str| path.trim_start_matches(FOLDER).trim_start_matches('/').to_owned();
    let mut files: BTreeMap<String, String> =
        files.into_iter().map(|(path, text)| (inside(path), text.chars().take(FILE_CHARS).collect())).collect();
    files.insert(".gitignore".into(), "*\n".into());
    Some(lay_over(FOLDER, &files))
}

/// `check` as it runs in an agent's checkout: without the files that lie there for the agent alone. No
/// commit takes them, but a check that looks at every file there is (a formatter, a list of what may be
/// in the folder) would find fault with them.
pub(crate) fn without(check: &str) -> String {
    format!(
        "ASIDE=\n[ ! -d {FOLDER} ] || {{ ASIDE=$(mktemp -d) && mv {FOLDER} \"$ASIDE/\"; }}\n(\n{check}\n)\nCODE=$?\n\
         [ -z \"$ASIDE\" ] || {{ mv \"$ASIDE/{FOLDER}\" . && rmdir \"$ASIDE\"; }}\nexit $CODE"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(body: &str) -> NoteRow {
        NoteRow {
            id: 1,
            run_id: 1,
            at: 0,
            agent_id: "research-01".into(),
            task_id: None,
            title: "Links".into(),
            body: body.into(),
        }
    }

    #[test]
    fn a_file_is_laid_only_for_what_was_left_out() {
        let (short, long) = (vec!["The page is empty.".to_owned()], vec!["word ".repeat(900)]);
        let some = "It ends. ".repeat(200);
        assert_eq!(lay("T-007", &short, &[note("links.json")]), None);
        assert_eq!(lay("T-007", &[], &[]), None);
        let names = |command: String| ["sent-back.md", "notes.md", ".gitignore"].map(|name| command.contains(name));
        assert_eq!(names(lay("T-007", &long, &[note("links.json")]).unwrap()), [true, false, true]);
        assert_eq!(names(lay("T-007", &short, &[note(&some)]).unwrap()), [false, true, true]);
    }

    /// Seen in a project whose check refuses every file that is not on its list.
    #[cfg(unix)]
    #[test]
    fn a_check_does_not_see_them_and_they_are_back_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let run = |command: &str| {
            let out =
                std::process::Command::new("bash").args(["-c", command]).current_dir(dir.path()).output().unwrap();
            (out.status.code(), String::from_utf8(out.stdout).unwrap())
        };
        let every = "find . -type f; [ ! -e bad ] || exit 3";
        std::fs::write(dir.path().join("a"), "").unwrap();
        assert_eq!(run(&without(every)), (Some(0), "./a\n".into()), "nothing is there to move");
        run(&lay("T-007", &["word ".repeat(900)], &[]).unwrap());
        assert_eq!(run(&without(every)), (Some(0), "./a\n".into()));
        assert!(dir.path().join(BACK).exists(), "the agent has them again");
        std::fs::write(dir.path().join("bad"), "").unwrap();
        assert_eq!(run(&without(every)).0, Some(3), "the check's own answer");
        assert_eq!(run(&without("exec false")).0, Some(1));
        assert!(dir.path().join(BACK).exists());
    }

    /// The command does what it says, whatever the texts hold, and git sees nothing of it.
    #[cfg(unix)]
    #[test]
    fn the_files_hold_the_texts_and_no_commit_takes_them() {
        let dir = tempfile::tempdir().unwrap();
        let run = |program: &str, args: &[&str]| {
            let out = std::process::Command::new(program).args(args).current_dir(dir.path()).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        run("git", &["init", "--quiet"]);
        let odd = "It's `$(touch owned)` \"${HOME}\" \\n %s\nANDAIME\n'; touch owned; '".repeat(80);
        for turn in ["first", "second"] {
            let command = lay("T-007", &[format!("{turn} {odd}")], &[note(&odd)]).unwrap();
            run("bash", &["-c", &command]);
            let back = std::fs::read_to_string(dir.path().join(BACK)).unwrap();
            assert!(back.contains(&format!("## 1\n\n{turn} {odd}\n")), "{back}");
        }
        assert!(std::fs::read_to_string(dir.path().join(NOTES)).unwrap().contains(&odd));
        assert!(!dir.path().join("owned").exists());
        assert_eq!(run("git", &["status", "--porcelain", "--untracked-files=all"]), "");
        run("git", &["add", "--all"]);
        assert_eq!(run("git", &["diff", "--cached", "--name-only"]), "");
    }
}
