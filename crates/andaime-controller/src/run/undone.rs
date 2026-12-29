//! A change that takes back what others brought: whoever made it is asked once at `finish`, and the auditor is
//! told. Seen live: a builder copied a file whole from an older try's branch over today's, and with it two tasks
//! that had landed since were gone. Nothing had conflicted, and nobody had noticed.

use super::RunCtx;
use crate::git::{GitError, MAIN, Undone, full_sha};
use andaime_agent::HostResult;
use andaime_store::{Level, NewEvent, StoreError};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// How many earlier changes are named, and how many files of each.
const NAMED: usize = 6;
const FILES_NAMED: usize = 3;
/// How many of a task's events are read to see whether it was asked before.
const EVENTS_READ: u32 = 100;

/// What the change from `from` to `to` takes back, without what `task` itself had brought. What git cannot tell
/// is left out: nothing waits for it.
pub(super) async fn of(ctx: &RunCtx, task: &str, (from, to): (&str, &str)) -> Vec<Undone> {
    let project = &ctx.settings.project;
    let found = async {
        if !full_sha(from) || !full_sha(to) || !ctx.repos.has_commit(project, to).await? {
            return Ok::<_, GitError>(Vec::new());
        }
        ctx.repos.undone(project, from, to).await
    };
    let mut undone = found.await.unwrap_or_else(|error| {
        tracing::warn!(%task, %error, "could not see whether a change takes back what others brought");
        Vec::new()
    });
    undone.retain(|one| named(&one.by) != task);
    undone
}

/// What `finish` answers, once, when the commit `sha` takes back what others brought.
pub(super) async fn asked_once(ctx: &RunCtx, task: &str, sha: &str) -> Result<Option<HostResult>, StoreError> {
    let main = ctx.repos.rev(&ctx.settings.project, MAIN).await.ok().flatten().unwrap_or_default();
    let undone = of(ctx, task, (&main, sha)).await;
    let Some(told) = told(&undone) else { return Ok(None) };
    let title = format!("{task} takes back what others brought");
    let before = ctx.store.subject_events(task, EVENTS_READ).await?;
    if before.iter().any(|event| event.title == title) {
        return Ok(None);
    }
    let mut files: Vec<&str> = undone.iter().map(|one| one.file.as_str()).collect();
    files.sort_unstable();
    files.dedup();
    let file = super::tools::in_quotes(files.first().copied().unwrap_or_default());
    let event = NewEvent {
        level: Level::Info,
        kind: "task",
        subject: task.to_owned(),
        title,
        detail: told.replace('\n', " "),
        link: "tasks",
    };
    ctx.store.add_event(event).await?;
    Ok(Some(HostResult::error(format!(
        "Error: your work takes away what others have brought to main:\n\n{told}\nThat happens when a file is copied \
         whole from an older branch. The task is not finished. See what is missing with `git diff origin/main -- \
         {file}`. Take such a file as it is on main (`git show origin/main:{file} > {file}`), put in only what this \
         task changes, and test again. Then call `finish` again. Does this task mean to take it away? Call `finish` again as \
         it is, and say why under `done`."
    ))))
}

/// What the auditor is asked about a change that takes `undone` back.
pub(super) fn question(undone: &[Undone]) -> Option<String> {
    told(undone).map(|told| {
        format!(
            "## It takes away what others brought\n\nThese lines came onto main in the last days, and with this change \
             they are gone:\n\n{told}\nA file copied whole from an older branch does that, without any conflict. Find \
             out whether it is meant: the task asks for it, or something better does the same now. If not, send the \
             change back and name what has to come back.\n\n"
        )
    })
}

/// One line for each earlier change, those that lost most first.
fn told(undone: &[Undone]) -> Option<String> {
    let mut by: BTreeMap<String, Vec<&Undone>> = BTreeMap::new();
    for one in undone {
        by.entry(named(&one.by)).or_default().push(one);
    }
    let mut by: Vec<(String, Vec<&Undone>)> = by.into_iter().collect();
    by.sort_by_key(|(_, files)| std::cmp::Reverse(files.iter().map(|one| one.gone).sum::<usize>()));
    let mut text = String::new();
    for (who, files) in by.iter().take(NAMED) {
        let shown: Vec<String> = files
            .iter()
            .take(FILES_NAMED)
            .map(|one| format!("{} of its {} lines in `{}`", one.gone, one.of, one.file))
            .collect();
        let more = files.len().saturating_sub(FILES_NAMED);
        let more = if more > 0 { format!(", and in {more} more files") } else { String::new() };
        let _ = writeln!(text, "- {who}: {}{more}", shown.join(", "));
    }
    if by.len() > NAMED {
        let _ = writeln!(text, "- and {} more", by.len() - NAMED);
    }
    (!text.is_empty()).then_some(text)
}

/// The task whose merge has the message `subject`, or else the message itself.
fn named(subject: &str) -> String {
    let task = subject.strip_prefix("Merge task/").and_then(|rest| rest.split_whitespace().next());
    task.unwrap_or(subject).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::plan::testkit::Kit;
    use crate::run::tools::testgit::TestGit;

    const OLD: &str = "def sign_up(email):\n    save_the_user(email)\n\n\ndef last_line():\n    return 'of the file'\n";
    const NEW: &str = "def sign_up(email):\n    if email in the_users():\n        refuse(409, 'is taken already')\n        \
                       return the_answer()\n    if not looks_right(email):\n        refuse(400, 'is no address')\n    \
                       save_the_new_user(email)\n\n\ndef last_line():\n    return 'of the file'\n";

    /// The kit, its repository and main, after T-7 brought its lines to `panel.py`.
    async fn landed() -> (Kit, TestGit, String) {
        let kit = Kit::new().await;
        let git = TestGit::new(&kit).await;
        let before = git.land("panel.py", OLD).await;
        git.commit_on(&before, "task/T-7", "panel.py", NEW);
        let [_, _, main] = git.merge("task/T-7", "main", "gate/landing").unwrap();
        git.move_main(&main).await;
        (kit, git, main)
    }

    #[tokio::test]
    async fn a_file_copied_from_an_older_branch_is_asked_about_once() {
        let (kit, git, main) = landed().await;
        let older = OLD.replace("of the file", "of the old file");
        let sha = git.commit_on(&main, "task/T-9", "panel.py", &older);
        let refused = asked_once(&kit.ctx, "T-9", &sha).await.unwrap().unwrap();
        assert!(
            refused.is_error && refused.content.contains("\n- T-7: 6 of its 6 lines in `panel.py`\n"),
            "{}",
            refused.content
        );
        assert!(refused.content.contains("git show origin/main:'panel.py' > 'panel.py'"), "{}", refused.content);
        assert!(asked_once(&kit.ctx, "T-9", &sha).await.unwrap().is_none(), "it may be meant");
        let question = question(&of(&kit.ctx, "T-9", (&main, &sha)).await).unwrap();
        assert!(question.contains("- T-7: 6 of its 6 lines in `panel.py`"), "{question}");
    }

    #[tokio::test]
    async fn what_a_task_does_with_its_own_lines_or_beside_others_is_no_question() {
        let (kit, git, main) = landed().await;
        let beside = git.commit_on(&main, "task/T-9", "panel.py", &NEW.replace("of the file", "of this file"));
        assert!(asked_once(&kit.ctx, "T-9", &beside).await.unwrap().is_none(), "the others' lines are all there");
        let back = git.commit_on(&main, "task/T-7", "panel.py", OLD);
        assert!(asked_once(&kit.ctx, "T-7", &back).await.unwrap().is_none(), "it brought them itself");
        // A branch from before T-7 landed knows nothing of it: the merge keeps both.
        let start = git.git(&["rev-parse", &format!("{main}^1")]);
        let late = git.commit_on(&start, "task/T-8", "panel.py", &OLD.replace("of the file", "of its own"));
        assert!(asked_once(&kit.ctx, "T-8", &late).await.unwrap().is_none());
    }

    #[test]
    fn the_list_stays_short_and_starts_with_the_most() {
        let one = |by: &str, file: &str, gone| Undone { by: by.into(), file: file.into(), gone, of: 90 };
        let mut undone: Vec<Undone> = (0..8).map(|n| one(&format!("Merge task/T-{n} (batch 1)"), "a.py", 4)).collect();
        undone.extend((0..5).map(|n| one("feat: more", &format!("{n}.py"), 80)));
        let told = told(&undone).unwrap();
        assert!(told.starts_with("- feat: more: 80 of its 90 lines in `0.py`, "), "{told}");
        assert!(told.contains(", and in 2 more files\n") && told.ends_with("- and 3 more\n"), "{told}");
        assert_eq!(super::told(&[]), None);
    }
}
