//! What the branches point at: `main`, which only the controller moves, and those of the tasks and the gate.

use super::{GitError, MAIN, Repos, valid_branch};

impl Repos {
    /// The commit a branch points at, or `None` if it does not exist.
    ///
    /// # Errors
    /// There is no repository, the branch name is not one Andaime uses, or git failed.
    pub async fn rev(&self, project: &str, branch: &str) -> Result<Option<String>, GitError> {
        if branch != MAIN && !valid_branch(branch) {
            return Err(GitError::BadBranch(branch.to_owned()));
        }
        let path = self.existing(project)?;
        let spec = format!("refs/heads/{branch}^{{commit}}");
        match self.run(Some(&path), &["rev-parse", "--quiet", "--verify", &spec]).await? {
            (true, out, _) => Ok(Some(out.trim().to_owned())),
            (false, _, _) => Ok(None),
        }
    }

    /// Moves `main` from `expected` to `new`, if it still points at `expected`. Returns false
    /// when it moved meanwhile. `new` must contain `expected`: main never loses a commit.
    ///
    /// # Errors
    /// There is no repository, `new` does not contain `expected`, or git failed.
    pub async fn move_main(&self, project: &str, new: &str, expected: &str) -> Result<bool, GitError> {
        let path = self.existing(project)?;
        if !self.is_ancestor(project, expected, new).await? {
            return Err(GitError::Git {
                args: "update-ref main".into(),
                message: format!("{new} does not contain main's {expected}"),
            });
        }
        let main = format!("refs/heads/{MAIN}");
        let (ok, _, err) = self.run(Some(&path), &["update-ref", "-m", "andaime: merge", &main, new, expected]).await?;
        if ok {
            return Ok(true);
        }
        if self.rev(project, MAIN).await?.as_deref() != Some(expected) {
            return Ok(false);
        }
        Err(GitError::Git { args: "update-ref main".into(), message: err.trim().to_owned() })
    }

    /// Every branch whose name starts with `prefix` (such as `gate/`), short names, sorted.
    ///
    /// # Errors
    /// There is no repository, the prefix does not start a name Andaime uses, or git failed.
    pub async fn branches(&self, project: &str, prefix: &str) -> Result<Vec<String>, GitError> {
        let trimmed = prefix.trim_end_matches(['.', '-', '_']);
        if !(matches!(prefix, "gate/" | "task/") || valid_branch(trimmed)) {
            return Err(GitError::BadBranch(prefix.to_owned()));
        }
        let path = self.existing(project)?;
        let pattern = format!("refs/heads/{prefix}*");
        let listed = self.git(Some(&path), &["for-each-ref", "--format=%(refname:strip=2)", &pattern]).await?;
        let mut branches: Vec<String> =
            listed.lines().filter(|b| b.starts_with(prefix) && valid_branch(b)).map(str::to_owned).collect();
        branches.sort();
        branches.dedup();
        Ok(branches)
    }

    /// Deletes a `task/*` or `gate/*` branch, if it exists.
    ///
    /// # Errors
    /// There is no repository, the name is not one Andaime uses, or git failed.
    pub async fn delete_branch(&self, project: &str, branch: &str) -> Result<(), GitError> {
        if !valid_branch(branch) {
            return Err(GitError::BadBranch(branch.to_owned()));
        }
        let path = self.existing(project)?;
        let r = format!("refs/heads/{branch}");
        self.git(Some(&path), &["update-ref", "-d", &r]).await.map(drop)
    }

    /// Deletes every `task/*` or `gate/*` branch whose name starts with `prefix` (such as
    /// `gate/T-001.12.`). Returns how many it deleted.
    ///
    /// # Errors
    /// There is no repository, the prefix does not start a name Andaime uses, or git failed.
    pub async fn delete_branches(&self, project: &str, prefix: &str) -> Result<usize, GitError> {
        // No glob characters, and the part after `task/` or `gate/` is a plain id.
        if !valid_branch(prefix.trim_end_matches(['.', '-', '_'])) {
            return Err(GitError::BadBranch(prefix.to_owned()));
        }
        let path = self.existing(project)?;
        let pattern = format!("refs/heads/{prefix}*");
        let listed = self.git(Some(&path), &["for-each-ref", "--format=%(refname:strip=2)", &pattern]).await?;
        let mut deleted = 0;
        for branch in listed.lines().filter(|b| b.starts_with(prefix) && valid_branch(b)) {
            self.delete_branch(project, branch).await?;
            deleted += 1;
        }
        Ok(deleted)
    }
}
