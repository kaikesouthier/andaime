//! Addresses that are only there for tests.
//!
//! A stand-in has addresses under `/_test/` for what a person does at the real service, and for what a goal's test asks
//! behind the product's back. No real service has them. So a product that asks one works in the tests and nowhere else,
//! and one that answers there has a door that nobody else knows of. Seen live: a panel took shell commands from whoever
//! held a machine's key, for the test of its goal asked for that, and a shop sent its letters only to a stand-in.
//!
//! Whoever hands in such a change is asked once, and the auditor of the change is asked about it too. A test that asks
//! the product for such an address leaves its builders no other way, so its writer and its auditor are told of it.

use super::brought::{self, Line};
use super::{Proof, Recipe};
use crate::git::{GitError, full_sha};
use crate::run::RunCtx;
use andaime_agent::HostResult;
use andaime_store::{StoreError, TaskRow};
use std::collections::{BTreeMap, BTreeSet};

/// Where a stand-in has what only a test asks.
const DOOR: &str = "/_test/";
/// The same as a word of its own, which git can look for.
const DOOR_WORD: &str = "_test";
/// So many addresses are named.
const NAMED: usize = 6;

/// The addresses under [`DOOR`] in `text`, without what is filled in.
fn addresses(text: &str) -> BTreeSet<&str> {
    let ends = |c: char| !(c.is_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'));
    let found = text.match_indices(DOOR).filter_map(|(at, _)| text.get(at..)?.split(ends).next());
    found.map(|address| address.trim_end_matches(['/', '.'])).filter(|address| address.len() > DOOR.len()).collect()
}

/// The addresses that a test asks for, that its pretend product has and that no stand-in of the recipe does.
pub(super) fn of_the_product<'a>(proof: &'a Proof, recipe: &'a Recipe) -> Vec<&'a str> {
    let all = |files: &'a BTreeMap<String, String>| -> BTreeSet<&'a str> {
        files.values().flat_map(|text| addresses(text)).collect()
    };
    let Some(pretend) = &proof.pretend else { return Vec::new() };
    let (asked, has, others) = (all(&proof.files), all(&pretend.files), all(&recipe.files));
    asked.into_iter().filter(|address| has.contains(address) && !others.contains(address)).collect()
}

fn listed(addresses: &[&str]) -> String {
    format!("`{}`", addresses.join("`, `"))
}

/// What the writer of a test that asks for `addresses` is told.
pub(super) fn note(addresses: &[&str]) -> String {
    if addresses.is_empty() {
        return String::new();
    }
    format!(
        "\n\nNote: your test asks for {}, and of all programs only your pretend product has that. Where it plays the \
         product there, the real one would have to have the address too: a door for tests that is open to whoever finds \
         it. Reach the same as a customer can, or from behind, in the stored data. Days go by with \
         `robot.later(days=15)`.",
        listed(addresses)
    )
}

/// What the auditor of such a test is asked.
pub(super) fn question(addresses: &[&str]) -> String {
    if addresses.is_empty() {
        return String::new();
    }
    format!(
        "\n\n## Does it ask the product for a door?\n\nThe test asks for {}. Only the pretend product has that, and none \
         of the shared stand-ins. If a stand-in is asked there, all is well. If it is the product, send the test back: \
         the real product would have to have an address that only tests use and that is open to whoever finds it. What \
         should be older gets older with `robot.later`.",
        listed(addresses)
    )
}

/// What the auditor of the change `patch` is asked, when it brings such addresses into the product.
pub(crate) fn of_the_change(patch: &str) -> Option<String> {
    let lines = brought::of_patch(patch, |line| line.contains(DOOR));
    let each = lines.iter().flat_map(|(path, line)| addresses(line).into_iter().map(move |at| (at, path)));
    let found: BTreeSet<String> = each.map(|(address, path)| format!("`{address}` in `{path}`")).collect();
    let more = found.len().saturating_sub(NAMED);
    let named = found.into_iter().take(NAMED).collect::<Vec<_>>().join(", ");
    let more = if more > 0 { format!(", and {more} more") } else { String::new() };
    (!named.is_empty()).then(|| {
        format!(
            "## Does it have a door for tests?\n\nWith this change the product knows addresses that are only there for \
             tests: {named}{more}. No real service has them, so what the product asks there works in the tests and \
             nowhere else, and what it answers there is open to whoever finds it. Send the change back, unless these files \
             only play something for tests. That the test of a goal asks for it is no reason: then that test has to \
             change, and the builder says so at `finish`.\n\n"
        )
    })
}

/// The lines about such addresses that the commit `sha` brings into the product, each with its file.
async fn doors_in(ctx: &RunCtx, sha: &str, changed: &[String]) -> Result<Vec<Line>, GitError> {
    let (repos, project) = (&ctx.repos, ctx.settings.project.as_str());
    if !full_sha(sha) || !repos.has_commit(project, sha).await? {
        return Ok(Vec::new());
    }
    let mut naming = repos.naming(project, sha, DOOR_WORD).await?;
    naming.retain(|file| changed.contains(file));
    brought::of_commit(ctx, sha, &naming, |line| line.contains(DOOR)).await
}

/// What `finish` answers, once, when the commit `sha` has the product know an address that is only there for tests.
pub(crate) async fn asked_once(
    ctx: &RunCtx,
    task: &TaskRow,
    sha: &str,
    changed: &[String],
) -> Result<Option<HostResult>, StoreError> {
    if task.aside() {
        return Ok(None);
    }
    let lines = doors_in(ctx, sha, changed).await.unwrap_or_else(|error| {
        tracing::warn!(task = %task.id, %error, "could not look for addresses that are only there for tests");
        Vec::new()
    });
    let title = format!("{} has the product know addresses for tests", task.id);
    let Some(told) = brought::told_once(ctx, &task.id, title, &lines).await? else { return Ok(None) };
    let goal = task.data.outcome.as_deref().unwrap_or("<goal>");
    Ok(Some(HostResult::error(format!(
        "Error: with your commit the product knows addresses under `{DOOR}`, which are only there for tests:\n\n{told}\n\
         No real service has them: what the product asks there works in the tests and nowhere else. And what it answers \
         there itself is a door that is open to whoever finds it. The task is not finished. Ask the service as its own \
         documentation says, take such an address out of the product, and test again. Then call `finish` again. Is there \
         no other way to a goal, because its test asks the product for the address? Then the test is wrong: leave the \
         address out all the same, and write under `done`: \"The test of {goal} has to change: it asks the product for an \
         address that only tests use\". Do these files only play something for tests? Call `finish` again as it is, and \
         say so under `done`."
    ))))
}

#[cfg(test)]
#[path = "doors_tests.rs"]
mod tests;
