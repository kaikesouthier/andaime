//! Which lines a change takes away that others brought a short time ago. Its tests with a real repository are in
//! `run/undone.rs`.

use super::{GitError, Repos};
use std::collections::{BTreeMap, HashSet};

/// Shorter lines, such as a lone bracket, stand everywhere and say nothing about who brought them.
const SHORTEST_LINE: usize = 12;
/// Fewer lines than these are an ordinary change.
const FEWEST: usize = 4;
/// So much of what an earlier change brought to a file has to be gone, in percent.
const GONE: usize = 60;
/// So much of what it had replaced has to be there again, in percent.
const BACK: usize = 50;
/// The most files looked at, and how far back.
const FILES: usize = 60;
const COMMITS: &str = "--max-count=200";
const SINCE: &str = "--since=7.days";
const PATCH: [&str; 5] = ["-U0", "--no-renames", "--no-color", "--no-ext-diff", "--no-textconv"];

/// What a change takes away of what an earlier commit brought to a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Undone {
    /// The first line of the earlier commit's message.
    pub by: String,
    pub file: String,
    pub gone: usize,
    pub of: usize,
}

/// One place of a patch: the lines it takes and the ones it brings, without their indent.
#[derive(Debug)]
struct Hunk<'a> {
    file: &'a str,
    taken: Vec<&'a str>,
    brought: Vec<&'a str>,
}

impl Repos {
    /// What the change from `from` to `to` takes away of what came onto main in the last days: most of an earlier
    /// change's lines in a file are gone and what stood there before is back. A file copied whole from an older
    /// branch does that, and it merges without a conflict. What moved elsewhere or was written anew is not gone.
    ///
    /// # Errors
    /// There is no repository, an id is not a full commit id, or git failed.
    pub async fn undone(&self, project: &str, from: &str, to: &str) -> Result<Vec<Undone>, GitError> {
        let changed = self.changed_lines(project, from, to).await?;
        let files: Vec<String> = changed
            .into_iter()
            .filter(|lines| lines.taken >= FEWEST)
            .take(FILES)
            .map(|lines| format!(":(literal){}", lines.file))
            .collect();
        let Some(base) = self.merge_base(project, from, to).await?.filter(|_| !files.is_empty()) else {
            return Ok(Vec::new());
        };
        let path = self.existing(project)?;
        // The whole of it: what a file lost may stand in another one now.
        let args = [&["-c", "core.quotepath=off", "diff"], &PATCH[..], &[&base, to, "--"]].concat();
        let change = self.git(Some(&path), &args).await?;
        let log = ["-c", "core.quotepath=off", "log", "--first-parent", "-m", "--format=%x01%s", COMMITS, SINCE];
        let only: Vec<&str> = files.iter().map(String::as_str).collect();
        let earlier = self.git(Some(&path), &[&log[..], &PATCH[..], &[&base, "--"], &only].concat()).await?;
        let earlier: Vec<(&str, Vec<Hunk<'_>>)> = earlier
            .split('\u{1}')
            .filter_map(|commit| commit.split_once('\n'))
            .map(|(subject, patch)| (subject, hunks(patch)))
            .collect();
        Ok(compare(&hunks(&change), &earlier))
    }
}

/// The hunks of a patch without context lines.
fn hunks(patch: &str) -> Vec<Hunk<'_>> {
    let mut found: Vec<Hunk<'_>> = Vec::new();
    let (mut file, mut inside) = ("", false);
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            (file, inside) = ("", false);
        } else if line.starts_with("@@ ") {
            inside = true;
            found.push(Hunk { file, taken: Vec::new(), brought: Vec::new() });
        } else if !inside {
            // A file that is gone has its name only before the change.
            let name = line.strip_prefix("--- a/").or_else(|| line.strip_prefix("+++ b/"));
            file = name.map_or(file, |name| name.trim_end_matches('\t'));
        } else if let (Some(hunk), Some((sign, text))) = (found.last_mut(), line.split_at_checked(1)) {
            let text = text.trim();
            match sign {
                _ if text.len() < SHORTEST_LINE => {}
                "+" => hunk.brought.push(text),
                "-" => hunk.taken.push(text),
                _ => {}
            }
        }
    }
    found
}

fn compare(change: &[Hunk<'_>], earlier: &[(&str, Vec<Hunk<'_>>)]) -> Vec<Undone> {
    let there: HashSet<&str> = change.iter().flat_map(|h| h.brought.iter().copied()).collect();
    let mut places: BTreeMap<&str, Vec<&Hunk<'_>>> = BTreeMap::new();
    for hunk in change {
        places.entry(hunk.file).or_default().push(hunk);
    }
    let mut undone = Vec::new();
    for (subject, theirs) in earlier {
        for (file, brought, replaced) in by_file(theirs) {
            let Some(places) = places.get(file) else { continue };
            let gone: HashSet<&str> = places
                .iter()
                // Where nothing had stood before, other lines in their place are a new version of them.
                .filter(|place| !replaced.is_empty() || place.brought.is_empty())
                .flat_map(|place| place.taken.iter().copied())
                .filter(|line| brought.contains(line) && !there.contains(line))
                .collect();
            let back = places.iter().flat_map(|place| &place.brought).filter(|line| replaced.contains(*line));
            let back = back.collect::<HashSet<_>>().len();
            let most = gone.len() * 100 >= brought.len() * GONE && back * 100 >= replaced.len() * BACK;
            if gone.len() >= FEWEST && most {
                let (by, file) = ((*subject).to_owned(), file.to_owned());
                undone.push(Undone { by, file, gone: gone.len(), of: brought.len() });
            }
        }
    }
    undone
}

/// By file, the lines that these hunks brought and the ones they took, without those they only moved.
fn by_file<'a>(hunks: &[Hunk<'a>]) -> Vec<(&'a str, HashSet<&'a str>, HashSet<&'a str>)> {
    let mut files: BTreeMap<&str, [HashSet<&str>; 2]> = BTreeMap::new();
    for hunk in hunks {
        let [brought, taken] = files.entry(hunk.file).or_default();
        brought.extend(&hunk.brought);
        taken.extend(&hunk.taken);
    }
    let without = |a: &HashSet<&'a str>, b: &HashSet<&'a str>| a.difference(b).copied().collect();
    files
        .into_iter()
        .map(|(file, [brought, taken])| (file, without(&brought, &taken), without(&taken, &brought)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EARLIER: &str = "diff --git a/p.py b/p.py\n--- a/p.py\n+++ b/p.py\n@@ -10,1 +10,5 @@\n-    save_the_user(email)\n\
                           +    if known(email):\n+        refuse(409, email)\n+        return early()\n\
                           +    check_the_password(pw)\n+    save_the_new_user(email)\n";

    fn found(change: &str) -> Vec<(String, usize, usize)> {
        let earlier = [("Merge task/T-7", hunks(EARLIER))];
        compare(&hunks(change), &earlier).into_iter().map(|u| (u.by, u.gone, u.of)).collect()
    }

    fn change(file: &str, taken: &[&str], brought: &[&str]) -> String {
        let lines = |sign: char, lines: &[&str]| lines.iter().map(|l| format!("{sign}{l}\n")).collect::<String>();
        let (taken, brought) = (lines('-', taken), lines('+', brought));
        format!("diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1,9 +1,9 @@\n{taken}{brought}")
    }

    const BROUGHT: [&str; 5] = [
        "    if known(email):",
        "        refuse(409, email)",
        "        return early()",
        "    check_the_password(pw)",
        "    save_the_new_user(email)",
    ];

    #[test]
    fn an_older_version_of_a_file_takes_back_what_was_brought_since() {
        assert_eq!(
            found(&change("p.py", &BROUGHT, &["    save_the_user(email)"])),
            [("Merge task/T-7".to_owned(), 5, 5)]
        );
    }

    #[test]
    fn new_versions_moved_lines_and_small_changes_take_nothing_back() {
        assert!(found(&change("p.py", &BROUGHT, &["    create_user_or_refuse(email)"])).is_empty(), "written anew");
        let moved = change("p.py", &BROUGHT, &["    save_the_user(email)"]) + &change("q.py", &[], &BROUGHT);
        assert!(found(&moved).is_empty(), "it stands in another file now");
        assert!(found(&change("p.py", &BROUGHT[..3], &["    save_the_user(email)"])).is_empty(), "too few lines");
        assert!(found(&change("q.py", &BROUGHT, &["    save_the_user(email)"])).is_empty(), "another file");
    }

    #[test]
    fn what_was_only_added_is_taken_back_where_nothing_comes_in_its_place() {
        let earlier = [(
            "feat: more",
            hunks(
                "diff --git a/p.py b/p.py\n--- a/p.py\n+++ b/p.py\n@@ -3,0 +4,4 @@\n+first new line\n+second new line\n+third new line\n+fourth new line\n",
            ),
        )];
        let new = ["first new line", "second new line", "third new line", "fourth new line"];
        let of = |brought: &[&str]| compare(&hunks(&change("p.py", &new, brought)), &earlier).len();
        assert_eq!((of(&[]), of(&["one line instead of all four"])), (1, 0));
    }

    #[test]
    fn a_line_that_looks_like_a_header_belongs_to_the_change() {
        let patch = "diff --git a/n.md b/n.md\n--- a/n.md\n+++ b/n.md\n@@ -1 +1 @@\n--- a/not a file name\n+++ b/not one either\n";
        let one = hunks(patch);
        assert_eq!((one.len(), one[0].file, &one[0].taken[..]), (1, "n.md", &["-- a/not a file name"][..]));
    }
}
