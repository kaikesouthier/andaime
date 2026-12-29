//! What changed between two commits: which files, in which landings, and which were left without a byte.

use super::{GitError, Repos, full_sha};
use std::collections::HashSet;

/// One commit of main, and the files it changed there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
    pub commit: String,
    pub subject: String,
    pub files: Vec<String>,
}

/// What git calls a file without a byte, in a SHA-1 and in a SHA-256 repository.
const EMPTY_BLOBS: [&str; 2] =
    ["e69de29bb2d1d6434b8b29ae775ad8c2e48c5391", "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"];
/// Most empty files of one commit whose history [`Repos::emptied`] reads.
const EMPTY_LOOKED_UP: usize = 20;

/// The blobs before and after in one entry of git's raw format:
/// `:100644 100644 <before> <after> M`, and what follows.
pub(super) fn raw_blobs(entry: &str) -> Option<(&str, &str)> {
    let mut fields = entry.strip_prefix(':')?.split([' ', '\t']).skip(2);
    Some((fields.next()?, fields.next()?))
}

impl Repos {
    /// Files changed between two commits, for the audit lens and the task's lease check.
    ///
    /// # Errors
    /// There is no repository, or git failed.
    pub async fn changed_files(&self, project: &str, from: &str, to: &str) -> Result<Vec<String>, GitError> {
        let path = self.existing(project)?;
        let range = format!("{from}...{to}");
        let out = self.git(Some(&path), &["diff", "--name-only", "-z", "--no-renames", &range]).await?;
        Ok(out.split('\0').filter(|name| !name.is_empty()).map(str::to_owned).collect())
    }

    /// Files changed on the way to `to` that `from` does not have in the same form by now: what a merge of `to`
    /// would change there. A file that was copied from the newer `from` is none of them.
    ///
    /// # Errors
    /// There is no repository, or git failed.
    pub async fn new_to(&self, project: &str, from: &str, to: &str) -> Result<Vec<String>, GitError> {
        let mut files = self.changed_files(project, from, to).await?;
        if !files.is_empty() {
            let path = self.existing(project)?;
            let out = self.git(Some(&path), &["diff", "--name-only", "-z", "--no-renames", from, to, "--"]).await?;
            let differ: HashSet<&str> = out.split('\0').collect();
            files.retain(|file| differ.contains(file.as_str()));
        }
        Ok(files)
    }

    /// What came onto main after the commit `from` up to `to`, the newest first: at most `most`, and how
    /// many there are in all.
    ///
    /// # Errors
    /// There is no repository, a commit id is not a full one, or git failed.
    pub async fn landed(
        &self,
        project: &str,
        (from, to): (&str, &str),
        most: usize,
    ) -> Result<(Vec<Landed>, usize), GitError> {
        if let Some(bad) = [from, to].into_iter().find(|id| !full_sha(id)) {
            return Err(GitError::Git { args: "log".into(), message: format!("{bad:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let range = format!("{from}..{to}");
        let count = self.git(Some(&path), &["rev-list", "--count", "--first-parent", &range]).await?;
        let most = format!("--max-count={most}");
        // A merge is compared with what main was before it.
        let names = ["-c", "core.quotepath=off", "log", "--first-parent", "-m", "--name-only", "--no-renames"];
        let out = self.git(Some(&path), &[&names[..], &["--format=%x01%H %s", &most, &range]].concat()).await?;
        let one = |text: &str| {
            let mut lines = text.lines();
            let (commit, subject) = lines.next()?.split_once(' ')?;
            let files = lines.filter(|l| !l.is_empty()).map(str::to_owned).collect();
            Some(Landed { commit: commit.to_owned(), subject: subject.to_owned(), files })
        };
        Ok((out.split('\u{1}').filter_map(one).collect(), count.trim().parse().unwrap_or(0)))
    }

    /// The files that are empty in the commit `to` and had content before it: on `from`, or in a
    /// commit made since. Each comes with a commit that still has the content (`<id>~1`).
    ///
    /// # Errors
    /// There is no repository, a commit id is not a full one, or git failed.
    pub async fn emptied(&self, project: &str, from: &str, to: &str) -> Result<Vec<(String, String)>, GitError> {
        if let Some(bad) = [from, to].into_iter().find(|id| !full_sha(id)) {
            return Err(GitError::Git { args: "diff".into(), message: format!("{bad:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let range = format!("{from}...{to}");
        let out = self.git(Some(&path), &["diff", "--raw", "-z", "--no-abbrev", "--no-renames", &range]).await?;
        let mut parts = out.split('\0');
        let mut empty = Vec::new();
        while let (Some(entry), Some(name)) = (parts.next(), parts.next()) {
            if raw_blobs(entry).is_some_and(|(_, new)| EMPTY_BLOBS.contains(&new)) {
                empty.push(name);
            }
        }
        let range = format!("{from}..{to}");
        let mut emptied = Vec::new();
        for name in empty.into_iter().take(EMPTY_LOOKED_UP) {
            let only = format!(":(literal){name}");
            let args = ["log", "--format=%H", "--raw", "--no-abbrev", "--no-renames", &range, "--", &only];
            let log = self.git(Some(&path), &args).await?;
            let mut commit = "";
            for line in log.lines() {
                if full_sha(line) {
                    commit = line;
                } else if let Some((old, new)) = raw_blobs(line)
                    && EMPTY_BLOBS.contains(&new)
                    && !EMPTY_BLOBS.contains(&old)
                    && old.contains(|c| c != '0')
                {
                    emptied.push((name.to_owned(), format!("{commit}~1")));
                    break;
                }
            }
        }
        Ok(emptied)
    }
}
