//! How many lines the files of a commit have, and which files and lines a change brings. Its tests are with what uses it, in
//! `run/shape.rs`.

use super::{GitError, Repos, full_sha};

/// The tree that has no file, which every git knows: compared with it, every line of a commit is new.
const NO_FILES: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// A text file and its lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lines {
    pub file: String,
    pub added: usize,
    pub taken: usize,
}

impl Repos {
    /// How long the text files of the commit `id` are that `only` names by git's own patterns, or all of them where
    /// it is empty. Their lines are the `added` ones.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn lines(&self, project: &str, id: &str, only: &[String]) -> Result<Vec<Lines>, GitError> {
        self.numstat(project, &[NO_FILES, commit_id(id)?], only).await
    }

    /// The lines that text files gained and lost on the way to `to` since it left `from`.
    ///
    /// # Errors
    /// There is no repository, an id is not a full commit id, or git failed.
    pub async fn changed_lines(&self, project: &str, from: &str, to: &str) -> Result<Vec<Lines>, GitError> {
        let range = format!("{}...{}", commit_id(from)?, commit_id(to)?);
        self.numstat(project, &[&range], &[]).await
    }

    /// The files that `to` brought since it left `from`, by their paths.
    ///
    /// # Errors
    /// There is no repository, an id is not a full commit id, or git failed.
    pub async fn new_files(&self, project: &str, from: &str, to: &str) -> Result<Vec<String>, GitError> {
        let path = self.existing(project)?;
        let range = format!("{}...{}", commit_id(from)?, commit_id(to)?);
        let args = ["diff", "--name-only", "-z", "--no-renames", "--diff-filter=A", &range, "--"];
        let out = self.git(Some(&path), &args).await?;
        Ok(out.split('\0').filter(|name| !name.is_empty()).map(str::to_owned).collect())
    }

    async fn numstat(&self, project: &str, between: &[&str], only: &[String]) -> Result<Vec<Lines>, GitError> {
        let path = self.existing(project)?;
        let mut args = vec!["diff", "--numstat", "-z", "--no-renames"];
        args.extend(between);
        args.push("--");
        args.extend(only.iter().map(String::as_str));
        let out = self.git(Some(&path), &args).await?;
        Ok(out.split('\0').filter_map(line).collect())
    }
}

/// `added<tab>taken<tab>file`; a file that is no text has `-` for both numbers.
fn line(entry: &str) -> Option<Lines> {
    let mut parts = entry.splitn(3, '\t');
    let (added, taken) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    Some(Lines { file: parts.next()?.to_owned(), added, taken })
}

fn commit_id(id: &str) -> Result<&str, GitError> {
    let bad = || GitError::Git { args: "diff".to_owned(), message: format!("{id:?} is not a commit id") };
    if full_sha(id) { Ok(id) } else { Err(bad()) }
}
