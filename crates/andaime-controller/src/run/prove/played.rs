//! A program that a recipe starts out of the repository although it is no part of the product.
//!
//! A test's writer brings a pretend product of its own, and that one lies outside the repository. But a builder can
//! commit one as well, and a recipe that starts it has every step work while the product does nothing. Seen live: main
//! of a project ran such a program for days, and all was green.
//!
//! There is a cheap sign for it. A part of a product is named by another part of it, or uses one; a program that only
//! plays the product is named by tests and by whatever starts it, and stands for itself. That is a sign and no proof, so
//! nothing is refused for it: whoever judges the test is told, and reads the program. Where it is not clear, such as in a
//! product of a file or two, nothing is said.

use super::Recipe;
use crate::git::GitError;
use crate::run::RunCtx;
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// A file with one of these endings is a part of a program.
const CODE: [&str; 16] =
    ["py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "rb", "php", "pl", "lua", "go", "rs", "java", "kt", "cs"];
/// So many other files with code make a product of which one that stands alone is no part.
const LEAST_CODE: usize = 4;
/// A program and a script of more bytes are not looked at.
const MOST_BYTES: usize = 256 * 1024;
/// The shortest name that is not found by chance.
const LEAST_NAME: usize = 3;
/// So many programs are looked at.
const MOST: usize = 12;

fn ending(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or("", |(_, ending)| ending)
}

/// The name of a file without its ending: what an import or a command has of it.
fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.split_once('.').map_or(name, |(stem, _)| stem)
}

/// What other files call it by: its folder's name where a language takes that for the file.
fn known_as(path: &str) -> &str {
    let name = stem(path);
    let folder = path.rsplit('/').nth(1).filter(|_| matches!(name, "index" | "__init__" | "mod"));
    folder.unwrap_or(name)
}

fn is_code(path: &str) -> bool {
    CODE.contains(&ending(path))
}

/// Whether a file is there for tests, by its folder or its name.
pub(super) fn is_test(path: &str) -> bool {
    let word = |w: &str| matches!(w, "test" | "tests" | "spec" | "specs" | "e2e" | "testing" | "testdata" | "fixtures");
    path.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(word)
}

/// Whether a file only tells people of others.
pub(in crate::run) fn is_text(path: &str) -> bool {
    matches!(ending(path), "md" | "txt" | "rst" | "adoc")
}

/// The files of the repository, `all`, that `command` names.
fn named<'a>(command: &str, all: &'a BTreeSet<String>) -> Vec<&'a str> {
    let ends = |c: char| c.is_whitespace() || "\"'`;&|()=<>{}".contains(c);
    let plain = |word: &str| {
        let word = word.trim_start_matches("$PWD/").trim_start_matches("${PWD}/");
        word.trim_start_matches("./").trim_end_matches([',', ':']).to_owned()
    };
    let words = command.split(ends).map(plain).filter(|word| !word.is_empty());
    words.filter_map(|word| all.get(&word).map(String::as_str)).collect()
}

/// Whether `text` has `word` for itself.
fn has(text: &str, word: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')).any(|w| w == word)
}

/// The programs that `recipe` starts out of the repository at `commit` and that seem to be no part of the product.
async fn alone(ctx: &RunCtx, recipe: &Recipe, commit: &str) -> Result<Vec<String>, GitError> {
    let (repos, project) = (&ctx.repos, ctx.settings.project.as_str());
    let all: BTreeSet<String> = repos.names(project, commit, "").await?.into_iter().collect();
    let product: Vec<&str> = all.iter().map(String::as_str).filter(|path| is_code(path) && !is_test(path)).collect();
    let mut started: BTreeSet<&str> = BTreeSet::new();
    let mut scripts: BTreeSet<&str> = BTreeSet::new();
    for path in recipe.start.iter().flat_map(|service| named(&service.start, &all)) {
        if is_code(path) {
            started.insert(path);
            continue;
        }
        // What a script starts is meant as well.
        if let Ok(Some(text)) = repos.text(project, commit, path, MOST_BYTES).await {
            scripts.insert(path);
            started.extend(named(&text, &all).into_iter().filter(|path| is_code(path)));
        }
    }
    let mut found = Vec::new();
    for path in started.into_iter().take(MOST) {
        let others: Vec<&str> = product.iter().copied().filter(|other| *other != path).collect();
        let name = known_as(path);
        if others.len() < LEAST_CODE || name.len() < LEAST_NAME {
            continue;
        }
        let Ok(Some(text)) = repos.text(project, commit, path, MOST_BYTES).await else { continue };
        if others.iter().any(|other| has(&text, known_as(other))) {
            continue;
        }
        let by = repos.naming(project, commit, name).await?;
        let nobodys = |by: &String| by == path || is_test(by) || is_text(by) || scripts.contains(by.as_str());
        if by.iter().all(nobodys) {
            found.push(path.to_owned());
        }
    }
    Ok(found)
}

/// What whoever judges a test is told of such programs. Empty: there is none, or nobody can say. `then`: what to do
/// about one.
pub(super) async fn told(ctx: &RunCtx, recipe: &Recipe, commit: &str, then: &str) -> String {
    let found = match alone(ctx, recipe, commit).await {
        Ok(found) => found,
        Err(error) => {
            tracing::debug!(%error, "nobody could see whether a recipe starts a part of the product");
            return String::new();
        }
    };
    if found.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n\n## Is this the product?\n\n");
    let _ = writeln!(
        s,
        "The machine starts `{}` out of the repository. Only tests and what starts it name it, and it uses no other file \
         of the product. That may be right. But if it only plays what the product is to do, every step works with it \
         and nothing is built: read it, and {then}",
        found.join("` and `")
    );
    s
}

#[cfg(test)]
#[path = "played_tests.rs"]
mod tests;
