//! Code that is only there to please a test.
//!
//! A goal's test says what a customer can do. A builder who cannot get a step to work may give the test what it looks for
//! instead, and says so in the code: a comment about the harness, a file that is written "so the test finds it". Seen
//! live: a game panel wrote down the number of a process and how it had ended, for the test of its goal read that, and
//! the "game" was a script of its own that printed what a game prints. Six steps of six were as good as done, and no game
//! ran.
//!
//! Such words are a sign and no proof. So nothing is refused for them: whoever hands them in is asked once, and the
//! auditor of the change is asked too.

use super::brought;
use crate::run::RunCtx;
use andaime_agent::HostResult;
use andaime_store::{StoreError, TaskRow};

/// What a product says that speaks of who tries it. In small letters, each as words of their own.
const WORDS: [&str; 18] = [
    "harness",
    "the prover",
    "the test expects",
    "the test sees",
    "the test finds",
    "the test needs",
    "the test reads",
    "the test looks",
    "the test checks",
    "the test wants",
    "the tests expect",
    "so the test",
    "so that the test",
    "for the test",
    "for the tests",
    "by the test",
    "test-only",
    "only for tests",
];

/// Whether `line` speaks of a test that tries the product.
fn speaks_of_tests(line: &str) -> bool {
    let line = line.to_lowercase();
    let word = |c: char| c.is_alphanumeric();
    WORDS.iter().any(|words| {
        line.match_indices(words).any(|(at, _)| {
            let before = line.get(..at).and_then(|text| text.chars().next_back());
            let after = line.get(at + words.len()..).and_then(|text| text.chars().next());
            !before.is_some_and(word) && !after.is_some_and(word)
        })
    })
}

/// What the auditor of the change `patch` is asked, when the product speaks of tests in it.
pub(crate) fn of_the_change(patch: &str) -> Option<String> {
    let lines = brought::of_patch(patch, speaks_of_tests);
    (!lines.is_empty()).then(|| {
        format!(
            "## Is it there for a customer, or for a test?\n\nWith this change the product itself speaks of what tries \
             it:\n\n{}\nRead what stands there. Is something done, written down or shown only because a test looks for \
             it, or is it other than what really happened? Send the change back then, and say what a customer has to get \
             instead. A limit or an address that anybody may set is fine, and so is what only plays something for tests.\n\n",
            brought::listed(&lines)
        )
    })
}

/// What `finish` answers, once, when the product speaks of tests with the commit `sha`.
pub(crate) async fn asked_once(
    ctx: &RunCtx,
    task: &TaskRow,
    sha: &str,
    changed: &[String],
) -> Result<Option<HostResult>, StoreError> {
    if task.aside() {
        return Ok(None);
    }
    let lines = brought::of_commit(ctx, sha, changed, speaks_of_tests).await.unwrap_or_else(|error| {
        tracing::warn!(task = %task.id, %error, "could not look for code that is only there for a test");
        Vec::new()
    });
    let title = format!("{} has the product speak of tests", task.id);
    let Some(told) = brought::told_once(ctx, &task.id, title, &lines).await? else { return Ok(None) };
    let goal = task.data.outcome.as_deref().unwrap_or("<goal>");
    Ok(Some(HostResult::error(format!(
        "Error: with your commit the product itself speaks of what tries it:\n\n{told}\nA customer has no test. The task \
         is not finished. Look at each of these places. Is something done, written down or shown there only because a \
         test looks for it, or is it other than what really happened? Then take it out, make what the customer is \
         promised really happen, and test again. Is it right for a customer too? Then say in the code why it is, and leave \
         the test out of it. Then call `finish` again. Can an honest product not do what the test of the goal asks for? \
         Then the test is wrong: write under `done`: \"The test of {goal} has to change: \" and what it asks. Is a \
         stand-in not true enough to the real service? Say under `done` what the real one does and it does not. Do \
         these files only play something for tests? Call `finish` again as it is, and say so under `done`."
    ))))
}

#[cfg(test)]
#[path = "pleasing_tests.rs"]
mod tests;
