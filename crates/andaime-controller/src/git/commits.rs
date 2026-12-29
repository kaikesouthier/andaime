//! How commits hang together: whether one is there, what it comes from, and whether two can be merged.

use super::{GitError, Repos, full_sha};

impl Repos {
    /// Whether the repository has the commit `id` (a full commit id).
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn has_commit(&self, project: &str, id: &str) -> Result<bool, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git {
                args: "rev-parse --verify".into(),
                message: format!("{id:?} is not a commit id"),
            });
        }
        let path = self.existing(project)?;
        let spec = format!("{id}^{{commit}}");
        Ok(self.run(Some(&path), &["rev-parse", "--quiet", "--verify", &spec]).await?.0)
    }

    /// The parents of the commit `id` (a full commit id), in order.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id or not a commit here, or git failed.
    pub async fn parents(&self, project: &str, id: &str) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git {
                args: "rev-list --parents".into(),
                message: format!("{id:?} is not a commit id"),
            });
        }
        let path = self.existing(project)?;
        let out = self.git(Some(&path), &["rev-list", "--parents", "--max-count=1", id]).await?;
        // `<id> <parent>…`
        Ok(out.split_whitespace().skip(1).map(str::to_owned).collect())
    }

    /// Whether `ancestor` is `commit` or one of its ancestors.
    ///
    /// # Errors
    /// There is no repository, or git failed.
    pub async fn is_ancestor(&self, project: &str, ancestor: &str, commit: &str) -> Result<bool, GitError> {
        let path = self.existing(project)?;
        let (ok, _, err) = self.run(Some(&path), &["merge-base", "--is-ancestor", ancestor, commit]).await?;
        if !ok && !err.trim().is_empty() {
            return Err(GitError::Git { args: "merge-base --is-ancestor".into(), message: err.trim().to_owned() });
        }
        Ok(ok)
    }

    /// The tree OID of the commit `id` (a full commit id).
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn tree(&self, project: &str, commit: &str) -> Result<String, GitError> {
        if !full_sha(commit) {
            return Err(GitError::Git {
                args: "rev-parse --verify".into(),
                message: format!("{commit:?} is not a commit id"),
            });
        }
        let path = self.existing(project)?;
        let spec = format!("{commit}^{{tree}}");
        let out = self.git(Some(&path), &["rev-parse", "--verify", &spec]).await?;
        Ok(out.trim().to_owned())
    }

    /// The merge-base of two commits (full ids), or `None` when they share no history.
    ///
    /// # Errors
    /// There is no repository, an id is not a full commit id, or git failed.
    pub async fn merge_base(&self, project: &str, a: &str, b: &str) -> Result<Option<String>, GitError> {
        for id in [a, b] {
            if !full_sha(id) {
                return Err(GitError::Git { args: "merge-base".into(), message: format!("{id:?} is not a commit id") });
            }
        }
        let path = self.existing(project)?;
        let (ok, out, err) = self.run(Some(&path), &["merge-base", a, b]).await?;
        if ok {
            return Ok(Some(out.trim().to_owned()));
        }
        if err.trim().is_empty() {
            Ok(None)
        } else {
            Err(GitError::Git { args: "merge-base".into(), message: err.trim().to_owned() })
        }
    }

    /// The files in which the commits `ours` and `theirs` (full ids) conflict when they are merged. No
    /// branch moves, and nothing is checked out.
    ///
    /// # Errors
    /// There is no repository, an id is not a full commit id, or git failed.
    pub async fn conflicts(&self, project: &str, ours: &str, theirs: &str) -> Result<Vec<String>, GitError> {
        let failed = |message: String| GitError::Git { args: "merge-tree".into(), message };
        if let Some(id) = [ours, theirs].into_iter().find(|id| !full_sha(id)) {
            return Err(failed(format!("{id:?} is not a commit id")));
        }
        let path = self.existing(project)?;
        let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", ours, theirs];
        let (merged, out, err) = self.run(Some(&path), &args).await?;
        if merged {
            return Ok(Vec::new());
        }
        // Where it does not merge git fails too, but says the tree it got to and then the files.
        let mut said = out.split('\0');
        if !said.next().is_some_and(full_sha) {
            return Err(failed(err.trim().to_owned()));
        }
        Ok(said.take_while(|name| !name.is_empty()).map(str::to_owned).collect())
    }
}
