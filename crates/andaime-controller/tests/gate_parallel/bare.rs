//! The controller's own repository, written to as a worker would.

use andaime_controller::git::MAIN;
use std::path::{Path, PathBuf};

// ---- git on the controller's bare repository ------------------------------------------------------

pub(super) fn git(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[derive(Clone)]
pub(super) struct Bare {
    pub(super) path: PathBuf,
    pub(super) home: PathBuf,
}

impl Bare {
    pub(super) fn git(&self, args: &[&str]) -> String {
        git(&self.path, &self.home, args)
    }

    pub(super) fn rev(&self, r: &str) -> String {
        self.git(&["rev-parse", r])
    }

    fn git_with_input(&self, args: &[&str], input: &str) -> String {
        use std::io::Write as _;
        let mut child = std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    pub(super) fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", message]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// A new commit on top of `parent` with `file` set to `text`, put on `branch`.
    pub(super) fn commit_file(&self, branch: &str, parent: &str, file: &str, text: &str) -> String {
        let blob = self.git_with_input(&["hash-object", "-w", "--stdin"], text);
        let listing = self.git(&["ls-tree", parent]);
        let mut entries: Vec<String> =
            listing.lines().filter(|l| !l.ends_with(&format!("\t{file}"))).map(str::to_owned).collect();
        entries.push(format!("100644 blob {blob}\t{file}"));
        let tree = self.git_with_input(&["mktree"], &format!("{}\n", entries.join("\n")));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", &format!("{branch}: {file}")]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// What the worker's merge does for disjoint files: `branch` merged into `into` (main or a
    /// previous batch step branch), pushed as `gate_branch`. Main merged into itself changes
    /// nothing: the clean tree of main.
    pub(super) fn merge_into(&self, branch: &str, into: &str, gate_branch: &str) -> (String, String) {
        let main = if into == MAIN { self.rev("refs/heads/main") } else { self.rev(&format!("refs/heads/{into}")) };
        if branch == MAIN {
            self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &main]);
            return (main.clone(), main);
        }
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.git(&["merge-tree", "--write-tree", &main, &task]);
        let tree = tree.lines().next().unwrap().to_owned();
        let c = self.git(&["commit-tree", &tree, "-p", &main, "-p", &task, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (main, c)
    }

    pub(super) fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        self.merge_into(branch, MAIN, gate_branch)
    }

    pub(super) fn has_file(&self, commit: &str, file: &str) -> bool {
        self.git(&["ls-tree", "--name-only", commit]).lines().any(|name| name == file)
    }

    pub(super) fn contains(&self, ancestor: &str, commit: &str) -> bool {
        std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["merge-base", "--is-ancestor", ancestor, commit])
            .status()
            .unwrap()
            .success()
    }
}
