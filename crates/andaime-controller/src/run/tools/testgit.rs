//! A real project repository for the tests of how tasks end and land: the controller's bare one,
//! and a work tree of it that plays the agents' and the workers' checkouts. What they would push
//! is set as a branch directly, which is much faster than a push.

use crate::git::Repos;
use crate::run::plan::testkit::Kit;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

pub(in crate::run) struct TestGit {
    _dir: tempfile::TempDir,
    work: PathBuf,
    repos: Arc<Repos>,
}

impl TestGit {
    /// The repository of the kit's project, with `src/a.rs` on main.
    pub(in crate::run) async fn new(kit: &Kit) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bare = kit.ctx.repos.init("demo").await.unwrap();
        let start = Self { work: dir.path().join("start"), repos: Arc::clone(&kit.ctx.repos), _dir: dir };
        std::fs::create_dir_all(&start.work).unwrap();
        start.git(&["init", "--quiet"]);
        start.write("src/a.rs", "x = 1\n");
        start.commit("base");
        start.repos.import("demo", &start.work).await.unwrap();
        start.beside(&bare)
    }

    /// The repository of the kit's project as its main is now.
    pub(in crate::run) async fn there(kit: &Kit) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bare = kit.ctx.repos.init("demo").await.unwrap();
        let start = Self { work: dir.path().join("start"), repos: Arc::clone(&kit.ctx.repos), _dir: dir };
        std::fs::create_dir_all(&start.work).unwrap();
        start.beside(&bare)
    }

    fn beside(self, bare: &std::path::Path) -> Self {
        let work = self.work.with_file_name("work");
        let (git_dir, at) = (format!("--git-dir={}", bare.display()), work.to_str().unwrap());
        self.git(&[&git_dir, "worktree", "add", "--quiet", "--detach", at, "main"]);
        Self { work, ..self }
    }

    fn try_git(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new("git")
            .current_dir(&self.work)
            .env("HOME", self.work.parent().unwrap())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .args(["-c", "init.defaultBranch=main", "-c", "core.autocrlf=false"])
            .args(args)
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_owned();
        if out.status.success() { Ok(text(&out.stdout)) } else { Err(text(&out.stderr)) }
    }

    pub(in crate::run) fn git(&self, args: &[&str]) -> String {
        self.try_git(args).unwrap_or_else(|e| panic!("git {args:?}: {e}"))
    }

    fn write(&self, file: &str, content: &str) {
        let path = self.work.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// The commit `branch` has.
    pub(in crate::run) fn rev(&self, branch: &str) -> Option<String> {
        self.try_git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).ok()
    }

    pub(in crate::run) fn push(&self, commit: &str, branch: &str) {
        self.git(&["update-ref", &format!("refs/heads/{branch}"), commit]);
    }

    /// Commits `file` on top of `base` and pushes it as `branch`. Returns the commit.
    pub(in crate::run) fn commit_on(&self, base: &str, branch: &str, file: &str, content: &str) -> String {
        self.commit_all_on(base, branch, &[(file, content)])
    }

    /// Commits these files, by their paths, on top of `base` and pushes them as `branch`.
    pub(in crate::run) fn commit_all_on(&self, base: &str, branch: &str, files: &[(&str, &str)]) -> String {
        self.git(&["checkout", "--quiet", "--force", "--detach", base]);
        for (file, content) in files {
            self.write(file, content);
        }
        let commit = self.commit(&format!("write {}", files.first().map_or("nothing", |(file, _)| file)));
        self.push(&commit, branch);
        commit
    }

    /// Merges `branch` into `into` and pushes the merge as `to`, like the worker's `repo merge`.
    /// Returns the base, the head and the merge, or the files in conflict.
    pub(in crate::run) fn merge(&self, branch: &str, into: &str, to: &str) -> Result<[String; 3], Vec<String>> {
        let base = self.rev(into).unwrap();
        let head = self.rev(branch).unwrap();
        self.git(&["checkout", "--quiet", "--force", "--detach", &base]);
        if self.try_git(&["merge-base", "--is-ancestor", &head, &base]).is_ok() {
            return Ok([base.clone(), head, base]);
        }
        if self.try_git(&["merge", "--quiet", "--no-ff", "-m", &format!("Merge {branch}"), &head]).is_err() {
            let files = self.git(&["diff", "--name-only", "--diff-filter=U"]);
            self.git(&["merge", "--abort"]);
            return Err(files.lines().map(str::to_owned).collect());
        }
        let commit = self.git(&["rev-parse", "HEAD"]);
        self.push(&commit, to);
        Ok([base, head, commit])
    }

    /// Moves main to `commit`, which was pushed before; no push may do that.
    pub(in crate::run) async fn move_main(&self, commit: &str) {
        assert!(self.repos.move_main("demo", commit, &self.rev("main").unwrap()).await.unwrap());
    }

    /// Moves main as a gate landing does: by a merge of a branch that adds `file`.
    pub(in crate::run) async fn land(&self, file: &str, content: &str) -> String {
        let main = self.rev("main").unwrap();
        self.commit_on(&main, "gate/side", file, content);
        let [_, _, commit] = self.merge("gate/side", "main", "gate/landing").unwrap();
        self.move_main(&commit).await;
        commit
    }

    pub(in crate::run) fn files(&self, commit: &str) -> Vec<String> {
        self.git(&["ls-tree", "-r", "--name-only", commit]).lines().map(str::to_owned).collect()
    }
}
