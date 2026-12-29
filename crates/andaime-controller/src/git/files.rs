//! What a commit holds: the names of its files, and the contents of some.

use super::{GitError, Repos, full_sha};
use std::collections::BTreeMap;

impl Repos {
    /// The text of `file` in the commit `id`, or `None` when it has no such file.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, git failed, or the file is no text or
    /// holds more than `max` bytes.
    pub async fn text(&self, project: &str, id: &str, file: &str, max: usize) -> Result<Option<String>, GitError> {
        let bad = |message: String| GitError::Git { args: "cat-file".into(), message };
        let path = self.existing(project)?;
        if self.present(project, id, &[file.to_owned()]).await?.is_empty() {
            return Ok(None);
        }
        let spec = format!("{id}:{file}");
        let size = self.git(Some(&path), &["cat-file", "-s", &spec]).await?;
        if size.trim().parse::<usize>().map_or(true, |n| n > max) {
            return Err(bad(format!("{file} holds more than {max} bytes")));
        }
        let (ok, out, err) = self.run_bytes(Some(&path), &["cat-file", "blob", &spec]).await?;
        if !ok {
            return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
        }
        String::from_utf8(out).map(Some).map_err(|_| bad(format!("{file} is no text")))
    }

    /// Which of `paths` (relative file or folder names, taken literally) the commit `id` has.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn present(&self, project: &str, id: &str, paths: &[String]) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git { args: "ls-tree".into(), message: format!("{id:?} is not a commit id") });
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let path = self.existing(project)?;
        let mut args = vec!["ls-tree", "--name-only", "-z", "--full-tree", id, "--"];
        args.extend(paths.iter().map(String::as_str));
        let out = self.git(Some(&path), &args).await?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
    }

    /// The paths of the files below `folder` in the commit `id`, or of all where it is empty.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn names(&self, project: &str, id: &str, folder: &str) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git { args: "ls-tree".into(), message: format!("{id:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let below = format!("{}/", folder.trim_end_matches('/'));
        let mut args = vec!["ls-tree", "-r", "--name-only", "-z", "--full-tree", id];
        if !folder.is_empty() {
            args.extend(["--", &below]);
        }
        let out = self.git(Some(&path), &args).await?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
    }

    /// The files of the commit `id` that have `word` for itself in their text.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn naming(&self, project: &str, id: &str, word: &str) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git { args: "grep".into(), message: format!("{id:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let args =
            ["grep", "--files-with-matches", "-z", "-I", "--fixed-strings", "--word-regexp", "-e", word, id, "--"];
        let (ok, out, err) = self.run(Some(&path), &args).await?;
        // It fails without a word where no file has it.
        if !ok && !err.trim().is_empty() {
            return Err(GitError::Git { args: "grep".into(), message: err.trim().to_owned() });
        }
        let before = format!("{id}:");
        Ok(out.split('\0').filter_map(|p| p.strip_prefix(&before)).map(str::to_owned).collect())
    }

    /// The names of the files and folders at the top of the commit `id`.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, or git failed.
    pub async fn top(&self, project: &str, id: &str) -> Result<Vec<String>, GitError> {
        if !full_sha(id) {
            return Err(GitError::Git { args: "ls-tree".into(), message: format!("{id:?} is not a commit id") });
        }
        let path = self.existing(project)?;
        let out = self.git(Some(&path), &["ls-tree", "--name-only", "-z", "--full-tree", id]).await?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
    }

    /// The files below `folder` in the commit `id`, by their path below it.
    ///
    /// # Errors
    /// There is no repository, `id` is not a full commit id, git failed, or they hold more than
    /// `max` bytes together.
    pub async fn files(
        &self,
        project: &str,
        id: &str,
        folder: &str,
        max: usize,
    ) -> Result<BTreeMap<String, Vec<u8>>, GitError> {
        let bad = |message: String| GitError::Git { args: "ls-tree".into(), message };
        if !full_sha(id) {
            return Err(bad(format!("{id:?} is not a commit id")));
        }
        let path = self.existing(project)?;
        let below = format!("{}/", folder.trim_end_matches('/'));
        let args = ["ls-tree", "-r", "-l", "-z", "--full-tree", id, "--", &below];
        let list = self.git(Some(&path), &args).await?;
        let mut blobs = Vec::new();
        let mut all = 0usize;
        for entry in list.split('\0').filter(|e| !e.is_empty()) {
            let Some((about, name)) = entry.split_once('\t') else { continue };
            let mut about = about.split_whitespace();
            let (Some(_), Some("blob"), Some(blob)) = (about.next(), about.next(), about.next()) else { continue };
            all = all.saturating_add(about.next().and_then(|n| n.parse().ok()).unwrap_or(usize::MAX));
            if let Some(name) = name.strip_prefix(&below) {
                blobs.push((name.to_owned(), blob.to_owned()));
            }
        }
        if all > max {
            return Err(bad(format!("the files in {folder} hold more than {max} bytes")));
        }
        let mut files = BTreeMap::new();
        for (name, blob) in blobs {
            let (ok, out, err) = self.run_bytes(Some(&path), &["cat-file", "blob", &blob]).await?;
            if !ok {
                return Err(bad(String::from_utf8_lossy(&err).trim().to_owned()));
            }
            files.insert(name, out);
        }
        Ok(files)
    }
}
