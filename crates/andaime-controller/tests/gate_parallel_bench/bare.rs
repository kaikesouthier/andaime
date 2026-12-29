//! The controller's own repository, written to as a worker would.

use andaime_controller::git::MAIN;
use std::path::{Path, PathBuf};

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
    fn git(&self, args: &[&str]) -> String {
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

    pub(super) fn commit_src_file(&self, branch: &str, parent: &str, name: &str, text: &str) -> String {
        let blob = self.git_with_input(&["hash-object", "-w", "--stdin"], text);
        let out = std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["ls-tree", &format!("{parent}:src")])
            .output()
            .unwrap();
        let mut src_entries: Vec<String> = if out.status.success() {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.ends_with(&format!("\t{name}")))
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        src_entries.push(format!("100644 blob {blob}\t{name}"));
        let src_tree = self.git_with_input(&["mktree"], &format!("{}\n", src_entries.join("\n")));
        let listing = self.git(&["ls-tree", parent]);
        let mut root: Vec<String> = listing.lines().filter(|l| !l.ends_with("\tsrc")).map(str::to_owned).collect();
        root.push(format!("040000 tree {src_tree}\tsrc"));
        let tree = self.git_with_input(&["mktree"], &format!("{}\n", root.join("\n")));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", &format!("{branch}: {name}")]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// Merges `branch` into `into` (main or a previous batch step branch) and pushes
    /// `gate_branch`, exactly like the worker's repo merge for disjoint files.
    pub(super) fn merge_into(&self, branch: &str, into: &str, gate_branch: &str) -> (String, String) {
        let base = if into == MAIN { self.rev("refs/heads/main") } else { self.rev(&format!("refs/heads/{into}")) };
        if branch == MAIN {
            self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &base]);
            return (base.clone(), base);
        }
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.git(&["merge-tree", "--write-tree", &base, &task]);
        let tree = tree.lines().next().unwrap().to_owned();
        let c = self.git(&["commit-tree", &tree, "-p", &base, "-p", &task, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (base, c)
    }
}
