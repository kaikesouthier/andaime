//! Files as git keeps them: what a commit has at a path, how one file changed from landing to
//! landing, and the contents of many small files at once. Its tests are with what uses it, in
//! `run/results/tests.rs`.

use super::changes::raw_blobs;
use super::{GitError, Repos, full_sha};
use std::fmt::Write as _;

/// A file of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// Its path below the folder that was asked for.
    pub name: String,
    pub id: String,
}

/// A landing on main that changed a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changed {
    pub commit: String,
    pub subject: String,
    /// When it was committed, in Unix milliseconds.
    pub at: i64,
    /// The file's contents after it; nothing when it took the file away.
    pub id: Option<String>,
}

/// What a file holds, as far as it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    Bytes(Vec<u8>),
    /// It is no file, or it holds more than one file may.
    Long,
    /// With it the files would hold more than all of them may.
    Over,
}

fn commit_id(id: &str) -> Result<&str, GitError> {
    if full_sha(id) { Ok(id) } else { Err(failed("ls-tree", format!("{id:?} is not a commit id"))) }
}

fn failed(args: &str, message: String) -> GitError {
    GitError::Git { args: args.to_owned(), message }
}

impl Repos {
    /// Git's ids of what the commit has at `paths`, files or folders: the same id is the same
    /// content. In the order of `paths`, nothing where the commit has nothing.
    ///
    /// # Errors
    /// There is no repository, `commit` is not a full commit id, or git failed.
    pub async fn ids(&self, project: &str, commit: &str, paths: &[&str]) -> Result<Vec<Option<String>>, GitError> {
        let path = self.existing(project)?;
        let args = [&["ls-tree", "-z", "--full-tree", commit_id(commit)?, "--"], paths].concat();
        let out = self.git(Some(&path), &args).await?;
        let there: Vec<(&str, &str)> = out
            .split('\0')
            .filter_map(|entry| {
                let (about, name) = entry.split_once('\t')?;
                Some((name, about.split(' ').nth(2)?))
            })
            .collect();
        let id = |path: &&str| there.iter().find(|(name, _)| name == path).map(|(_, id)| (*id).to_owned());
        Ok(paths.iter().map(id).collect())
    }

    /// The files right in `folder` of the commit, by name.
    ///
    /// # Errors
    /// There is no repository, `commit` is not a full commit id, or git failed.
    pub async fn listed(&self, project: &str, commit: &str, folder: &str) -> Result<Vec<Listed>, GitError> {
        let path = self.existing(project)?;
        let below = format!("{}/", folder.trim_end_matches('/'));
        let args = ["ls-tree", "-z", "--full-tree", commit_id(commit)?, "--", &below];
        let out = self.git(Some(&path), &args).await?;
        let file = |entry: &str| {
            let (about, name) = entry.split_once('\t')?;
            let mut about = about.split(' ').skip(1);
            let (kind, id) = (about.next()?, about.next()?);
            (kind == "blob").then_some(())?;
            Some(Listed { name: name.strip_prefix(&below)?.to_owned(), id: id.to_owned() })
        };
        let mut files: Vec<Listed> = out.split('\0').filter_map(file).collect();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(files)
    }

    /// The landings up to `commit` that changed `file`, the newest first, at most `most`. A merge is
    /// compared with what main was before it.
    ///
    /// # Errors
    /// There is no repository, `commit` is not a full commit id, or git failed.
    pub async fn changes_of(
        &self,
        project: &str,
        commit: &str,
        file: &str,
        most: usize,
    ) -> Result<Vec<Changed>, GitError> {
        let path = self.existing(project)?;
        let (most, only) = (format!("--max-count={most}"), format!(":(literal){file}"));
        let how = ["log", "--first-parent", "-m", "--raw", "--no-abbrev", "--no-renames", "--format=%x01%H %ct %s"];
        let out = self.git(Some(&path), &[&how[..], &[&most, commit_id(commit)?, "--", &only]].concat()).await?;
        let one = |text: &str| {
            let mut lines = text.lines();
            let mut about = lines.next()?.splitn(3, ' ');
            let (commit, secs) = (about.next()?, about.next()?.parse::<i64>().ok()?);
            let (_, id) = lines.find_map(raw_blobs)?;
            Some(Changed {
                commit: commit.to_owned(),
                subject: about.next().unwrap_or_default().to_owned(),
                at: secs.saturating_mul(1000),
                id: id.contains(|c| c != '0').then(|| id.to_owned()),
            })
        };
        Ok(out.split('\u{1}').filter_map(one).collect())
    }

    /// What the files with these `ids` hold, in their order. None is read that holds more than `each`
    /// bytes, nor one with which they would hold more than `all` together.
    ///
    /// # Errors
    /// There is no repository, or git failed.
    pub async fn contents(
        &self,
        project: &str,
        ids: &[String],
        (each, all): (usize, usize),
    ) -> Result<Vec<Held>, GitError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let path = self.existing(project)?;
        let ask = async |args: [&str; 2], ids: Vec<&String>| {
            let mut input = String::new();
            for id in ids {
                let _ = writeln!(input, "{id}");
            }
            let mut cmd = self.command(Some(&path));
            cmd.args(args).stdin(std::process::Stdio::piped());
            match self.finish(cmd, &args, input.as_bytes()).await? {
                (true, out, _) => Ok(out),
                (false, _, err) => Err(failed("cat-file", String::from_utf8_lossy(&err).trim().to_owned())),
            }
        };
        let sizes = ask(["cat-file", "--batch-check=%(objecttype) %(objectsize)"], ids.iter().collect()).await?;
        let mut whole = 0_usize;
        let plan: Vec<Result<usize, Held>> = String::from_utf8_lossy(&sizes)
            .lines()
            .map(|line| match line.strip_prefix("blob ").and_then(|size| size.parse::<usize>().ok()) {
                Some(size) if size <= each && whole.saturating_add(size) <= all => {
                    whole += size;
                    Ok(size)
                }
                Some(size) if size <= each => Err(Held::Over),
                _ => Err(Held::Long),
            })
            .collect();
        let cut = || failed("cat-file", "its answer was cut short".into());
        if plan.len() != ids.len() {
            return Err(cut());
        }
        let wanted: Vec<&String> = ids.iter().zip(&plan).filter(|(_, size)| size.is_ok()).map(|(id, _)| id).collect();
        if wanted.is_empty() {
            return Ok(plan.into_iter().filter_map(Result::err).collect());
        }
        let out = ask(["cat-file", "--batch"], wanted).await?;
        // Each answer is a line about the file, its bytes, and a line break.
        let mut rest = out.as_slice();
        let mut next = |size: usize| {
            let head = rest.iter().position(|b| *b == b'\n')?;
            let (held, after) = rest.get(head + 1..)?.split_at_checked(size)?;
            rest = after.get(1..)?;
            Some(Held::Bytes(held.to_vec()))
        };
        plan.into_iter().map(|size| size.map_or_else(Ok, |size| next(size).ok_or_else(cut))).collect()
    }
}
