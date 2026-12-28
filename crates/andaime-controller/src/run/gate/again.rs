//! What runs again of a check that failed: the test files that its failures are in, and not all of it.
//!
//! A failed check runs up to twice more, to see whether it was chance and whether main fails it too. Both
//! times nothing matters but the tests that failed. Seen live: of 48 hours that a check of twenty minutes
//! ran, 20 were such runs, for one file in most cases.
//!
//! Only the check itself knows how to run a part of its tests. So it is told which ones, in [`ONLY`], and one
//! that does not mention that name in its command or in a script the command starts is run in full. So is one
//! with a failure of which nobody can tell where it is.

use super::chance;
use super::failure::ran_out_of_time;
use crate::run::RunCtx;
use andaime_core::ToolOutput;
use std::collections::BTreeSet;

/// The test files that a check is to run, a space between them. It leaves out the other tests, and nothing
/// that is no test.
pub(in crate::run) const ONLY: &str = "CHECK_ONLY";
/// With more files than this the whole check is as good.
const MOST_FILES: usize = 24;
/// So many of them say whose fault it is, if main passes them all.
const SOME_FILES: usize = 6;
/// A failure that names more things that may be files is no line of a test runner.
const MOST_WORDS: usize = 40;
/// The longest script that is searched for [`ONLY`].
const SCRIPT_BYTES: usize = 512 * 1024;

/// The files of `commit` that the failures in `out` are in, as `command` ended there. `None` if a second run
/// of it takes the whole command.
pub(in crate::run) async fn files(ctx: &RunCtx, command: &str, out: &ToolOutput, commit: &str) -> Option<Vec<String>> {
    if ran_out_of_time(out) {
        return None; // what it did not come to may have failed too
    }
    let mut lines = Vec::new();
    for line in chance::failed_lines(out)? {
        let words: Vec<String> = words(line).take(MOST_WORDS).collect();
        lines.push(words);
    }
    if lines.is_empty() || !takes(ctx, command, commit).await {
        return None;
    }
    let all: Vec<String> = lines.iter().flatten().cloned().collect::<BTreeSet<_>>().into_iter().collect();
    let there = present(ctx, commit, &all).await?;
    let mut files = BTreeSet::new();
    for words in lines {
        // The longest is the file, and not a folder that is named beside it.
        files.insert(words.into_iter().filter(|w| there.contains(w)).max_by_key(String::len)?);
    }
    (files.len() <= MOST_FILES).then(|| files.into_iter().collect())
}

/// A few of the files that failures in `out` are in, where [`files`] knows of no part that is enough: the output was
/// cut, or too much broke. If main passes these, the work is at fault, whatever else failed.
///
/// Seen live: a change broke the start of the server, and the tests in forty files with it. All of a check of
/// fifteen minutes ran on main to hear whose fault that was.
pub(super) async fn some(ctx: &RunCtx, command: &str, out: &ToolOutput, commit: &str) -> Vec<String> {
    if ran_out_of_time(out) || !takes(ctx, command, commit).await {
        return Vec::new();
    }
    files_in(ctx, chance::unknown(ctx, out).await, commit, SOME_FILES).await
}

/// The files that failures in `out` are seen in, though more may have failed than it has room for: the first few.
pub(super) async fn seen(ctx: &RunCtx, command: &str, out: &ToolOutput, commit: &str) -> Vec<String> {
    if ran_out_of_time(out) || !takes(ctx, command, commit).await {
        return Vec::new();
    }
    files_in(ctx, chance::seen(out), commit, MOST_FILES).await
}

/// The files of `commit` that these `failures` are in, each a line that names one; `most` of them.
async fn files_in(ctx: &RunCtx, failures: Vec<&str>, commit: &str, most: usize) -> Vec<String> {
    let lines: Vec<Vec<String>> = failures.into_iter().map(|line| words(line).take(MOST_WORDS).collect()).collect();
    let all: Vec<String> = lines.iter().flatten().cloned().collect::<BTreeSet<_>>().into_iter().collect();
    let there = present(ctx, commit, &all).await.unwrap_or_default();
    let mut files = Vec::new();
    for words in lines {
        let file = words.into_iter().filter(|w| there.contains(w)).max_by_key(String::len);
        files.extend(file.filter(|file| !files.contains(file)));
        if files.len() == most {
            break;
        }
    }
    files
}

/// Those of `files` that `commit` has, if `command` can run a part of its tests there.
pub(super) async fn on(ctx: &RunCtx, command: &str, files: &[String], commit: &str) -> Option<Vec<String>> {
    if files.is_empty() || !takes(ctx, command, commit).await {
        return None;
    }
    present(ctx, commit, files).await
}

/// `command`, told to run the tests in `files` alone; as it is if there are none.
pub(super) fn told(command: &str, files: &[String]) -> String {
    if files.is_empty() { command.to_owned() } else { format!("export {ONLY}='{}'\n{command}", files.join(" ")) }
}

/// Whether `command` or a script of `commit` that it names mentions [`ONLY`].
pub(in crate::run) async fn takes(ctx: &RunCtx, command: &str, commit: &str) -> bool {
    if ctx.settings.only_reads() {
        // There a check runs word for word as the owner wrote it.
        return false;
    }
    if command.contains(ONLY) {
        return true;
    }
    let named: Vec<String> = words(command).take(MOST_WORDS).collect();
    for script in present(ctx, commit, &named).await.unwrap_or_default() {
        // One that is a folder, too long or no text is no script that says so.
        let text = ctx.repos.text(&ctx.settings.project, commit, &script, SCRIPT_BYTES).await;
        if text.is_ok_and(|t| t.is_some_and(|t| t.contains(ONLY))) {
            return true;
        }
    }
    false
}

async fn present(ctx: &RunCtx, commit: &str, paths: &[String]) -> Option<Vec<String>> {
    match ctx.repos.present(&ctx.settings.project, commit, paths).await {
        Ok(there) => Some(there),
        Err(error) => {
            tracing::warn!(%error, "could not read which test files failed: the whole check runs again");
            None
        }
    }
}

/// What in `line` may be a file: without what a runner puts around it or behind it, such as `::test_name` or a
/// line number, and only what needs no quotes in a shell.
fn words(line: &str) -> impl Iterator<Item = String> + '_ {
    line.split(|c: char| c.is_whitespace() || "'\"`()[]{},;=<>|&".contains(c)).filter_map(|word| {
        let word = word.split(':').next().unwrap_or_default();
        let word = word.strip_prefix("./").unwrap_or(word).trim_end_matches(['.', '/']);
        let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@".contains(c);
        let file = word.contains(['/', '.']) && !word.starts_with(['/', '-', '.']) && !word.contains("..");
        (file && word.chars().all(plain)).then(|| word.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_may_be_a_file_is_taken_out_of_what_a_runner_says() {
        let of = |line: &str| words(line).collect::<Vec<_>>();
        assert_eq!(of("FAIL: tests/test_a.py (exit 1)"), ["tests/test_a.py"]);
        assert_eq!(of("FAILED tests/test_a.py::Case::test_b - assert 1 == 2"), ["tests/test_a.py"]);
        assert_eq!(of(" FAIL  src/cart.test.ts > adds [2.5 ms]"), ["src/cart.test.ts", "2.5"]);
        assert_eq!(of("sh ./ci.sh && node 'a b.js' /etc/x.sh ../up.sh"), ["ci.sh", "b.js"]);
        assert_eq!(told("sh ./ci.sh", &[]), "sh ./ci.sh");
        assert_eq!(told("sh ./ci.sh", &["a.py".into(), "b.py".into()]), "export CHECK_ONLY='a.py b.py'\nsh ./ci.sh");
    }
}
