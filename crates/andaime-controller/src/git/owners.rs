//! Commits of the owner's own on `main`: a file they wrote, or files put back as they were.

use super::{GitError, MAIN, Repos, full_sha, lies_in};

impl Repos {
    /// Puts `text` at `file`, a file at the top of the repository, on `main` as a commit of the
    /// owner's own. `expected` is what main points at, `None` for a repository without a commit.
    /// Returns main's new commit, `expected` when the file says that already, and `None` when main
    /// moved meanwhile.
    ///
    /// # Errors
    /// There is no repository, `file` is no plain name, or git failed.
    pub async fn put_file(
        &self,
        project: &str,
        expected: Option<&str>,
        (file, text): (&str, &str),
        message: &str,
    ) -> Result<Option<String>, GitError> {
        let bad = |message: String| GitError::Git { args: "commit-tree".into(), message };
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if file.is_empty() || file.starts_with(['.', '-']) || !file.chars().all(plain) {
            return Err(bad(format!("{file:?} is no plain file name")));
        }
        if let Some(id) = expected.filter(|id| !full_sha(id)) {
            return Err(bad(format!("{id:?} is not a commit id")));
        }
        let path = self.existing(project)?;
        let blob = self.feed_git(&path, &["hash-object", "-w", "--stdin"], text.as_bytes()).await?;
        // The tree of main with this one entry changed. The names are bytes, not always text.
        let mut tree = Vec::new();
        if let Some(id) = expected {
            let (ok, out, err) = self.run_bytes(Some(&path), &["ls-tree", "-z", "--full-tree", id]).await?;
            if !ok {
                return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
            }
            for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                let name = entry.iter().position(|b| *b == b'\t').and_then(|at| entry.get(at + 1..));
                if name != Some(file.as_bytes()) {
                    tree.extend_from_slice(entry);
                    tree.push(0);
                }
            }
        }
        tree.extend_from_slice(format!("100644 blob {blob}\t{file}\0").as_bytes());
        let tree = self.feed_git(&path, &["mktree", "-z"], &tree).await?;
        self.owners_commit(project, expected, &tree, message).await
    }

    /// Puts `owned`, files and folders, on `main` as they were in the commit `from`, as a commit of the owner's own:
    /// what was changed in them since goes, and so does what was added. `expected` is what main points at. Returns
    /// main's new commit, `expected` when nothing differs, and `None` when main moved meanwhile.
    ///
    /// # Errors
    /// There is no repository, main does not hold `from`, `from` holds nothing at one of the paths, or git failed.
    pub async fn put_back(
        &self,
        project: &str,
        expected: &str,
        from: &str,
        owned: &[String],
    ) -> Result<Option<String>, GitError> {
        let bad = |message: String| GitError::Git { args: "read-tree".into(), message };
        if !full_sha(from) || !full_sha(expected) || !self.is_ancestor(project, from, expected).await? {
            return Err(bad(format!("{from:?} is not the full id of a commit on main")));
        }
        let path = self.existing(project)?;
        // The files of main without the owner's, and of the owner's those that were there then. The names are
        // bytes, not always text.
        let (mut files, mut found) = (Vec::new(), vec![false; owned.len()]);
        for (id, then) in [(expected, false), (from, true)] {
            let (ok, out, err) = self.run_bytes(Some(&path), &["ls-tree", "-r", "-z", "--full-tree", id]).await?;
            if !ok {
                return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
            }
            for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                let name =
                    entry.iter().position(|b| *b == b'\t').and_then(|at| entry.get(at + 1..)).unwrap_or_default();
                let name = String::from_utf8_lossy(name);
                let mut theirs = false;
                for (own, found) in owned.iter().zip(&mut found) {
                    if lies_in(&name, own) {
                        theirs = true;
                        *found |= then;
                    }
                }
                if theirs == then {
                    files.extend_from_slice(entry);
                    files.push(0);
                }
            }
        }
        if let Some((own, _)) = owned.iter().zip(&found).find(|(_, found)| !**found) {
            return Err(bad(format!("there is no `{own}` in {from}")));
        }
        let index = path.join(format!("owners-index-{}", ulid::Ulid::new()));
        let tree = async {
            self.feed_git_at(&path, Some(&index), &["update-index", "-z", "--index-info"], &files).await?;
            self.feed_git_at(&path, Some(&index), &["write-tree"], b"").await
        };
        let tree = tree.await;
        let _ = tokio::fs::remove_file(&index).await;
        self.owners_commit(project, Some(expected), &tree?, "The owner's files, as they were").await
    }

    /// Makes `tree` main's next commit, the owner's own; see [`Repos::put_file`] for what it returns.
    async fn owners_commit(
        &self,
        project: &str,
        expected: Option<&str>,
        tree: &str,
        message: &str,
    ) -> Result<Option<String>, GitError> {
        let path = self.existing(project)?;
        if let Some(id) = expected
            && self.tree(project, id).await? == tree
        {
            return Ok(Some(id.to_owned()));
        }
        let mut args = vec!["commit-tree", tree, "-m", message];
        args.extend(expected.map(|id| ["-p", id]).into_iter().flatten());
        let commit = self.feed_git(&path, &args, b"").await?;
        let zero = "0".repeat(commit.len());
        let main = format!("refs/heads/{MAIN}");
        let args = ["update-ref", "-m", "andaime: the owner's file", &main, &commit, expected.unwrap_or(&zero)];
        let (ok, _, err) = self.run(Some(&path), &args).await?;
        if ok {
            return Ok(Some(commit));
        }
        if self.rev(project, MAIN).await?.as_deref() != expected {
            return Ok(None);
        }
        Err(GitError::Git { args: "update-ref main".into(), message: err.trim().to_owned() })
    }
}
