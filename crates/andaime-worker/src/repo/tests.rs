//! The tool against a repository on this machine, which the tests of its parts share, and its input.

use super::*;
use andaime_tools::PathGuard;
use std::sync::Arc;

#[test]
fn bad_input_is_an_error_output() {
    let action: Result<Action, _> = serde_json::from_value(json!({"action": "push", "dir": "x"}));
    assert!(action.is_err());
    let action: Result<Action, _> =
        serde_json::from_value(json!({"action": "sync", "dir": "x", "base": "main", "extra": 1}));
    assert!(action.is_err(), "unknown fields are refused");
}

/// The repo tool against a local bare repository `demo.git` whose main has `app.py`.
pub(super) mod local {
    use super::*;

    pub(in super::super) struct World {
        pub(in super::super) _dir: tempfile::TempDir,
        pub(in super::super) tool: RepoTool,
        pub(in super::super) ctx: ToolCtx,
        pub(in super::super) remote: PathBuf,
    }

    pub(in super::super) fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("HOME", dir)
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

    pub(in super::super) fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = plain(&std::fs::canonicalize(dir.path()).unwrap());
        let (src, remote, ws) = (root.join("src"), root.join("remote"), root.join("ws"));
        for d in [&src, &remote, &ws] {
            std::fs::create_dir_all(d).unwrap();
        }
        git(&src, &["init", "--quiet"]);
        std::fs::write(src.join("app.py"), "print('hi')\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "--quiet", "-m", "first"]);
        let bare = remote.join("demo.git");
        git(&remote, &["clone", "--quiet", "--bare", &src.to_string_lossy(), &bare.to_string_lossy()]);
        let mut tool = RepoTool::new(&root.join("data"), &ws, "unused").unwrap();
        tool.remote_base = Some(remote.to_string_lossy().into_owned());
        let ctx = ToolCtx::new(ws, Arc::new(PathGuard::new(vec![])));
        World { _dir: dir, tool, ctx, remote: bare }
    }

    impl World {
        pub(in super::super) async fn call(&self, input: Value) -> Value {
            let out = self.tool.run(input.clone(), &self.ctx).await;
            assert!(!out.is_error, "{input}: {}", out.content);
            serde_json::from_str(&out.content).unwrap()
        }

        pub(in super::super) async fn fails(&self, input: Value) -> String {
            let out = self.tool.run(input, &self.ctx).await;
            assert!(out.is_error, "should fail: {}", out.content);
            out.content
        }

        pub(in super::super) fn write(&self, rel: &str, text: &str) {
            std::fs::write(self.ctx.cwd.join(rel), text).unwrap();
        }

        pub(in super::super) fn remote_rev(&self, branch: &str) -> String {
            git(&self.remote, &["rev-parse", branch])
        }

        pub(in super::super) fn set_main(&self, commit: &str) {
            git(&self.remote, &["update-ref", "refs/heads/main", commit]);
        }
    }
}

pub(super) fn checkout(dir: &str, branch: &str) -> Value {
    json!({"action": "checkout", "project": "demo", "dir": dir, "branch": branch, "base": "main"})
}

pub(super) fn commit(dir: &str, branch: &str, message: &str) -> Value {
    json!({"action": "commit", "dir": dir, "branch": branch, "message": message, "author": "builder-01"})
}

pub(super) fn merge(branch: &str, gate: &str) -> Value {
    json!({"action": "merge", "project": "demo", "dir": "gate/demo", "branch": branch, "into": "main",
           "gate_branch": gate, "message": format!("Merge {branch}")})
}

#[tokio::test]
async fn a_task_branch_is_checked_out_committed_and_pushed() {
    let w = local::world();
    let main = w.remote_rev("main");
    let out = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((out["from"].as_str(), out["head"].as_str()), (Some("base"), Some(main.as_str())));
    w.write("a/T-1/app.py", "print('hello')\n");
    w.write("a/T-1/new.py", "x = 1\n");
    w.write("a/T-1/n\u{e3}o 1.txt", "a name as it is, not as git quotes it\n");
    let out = w.call(commit("a/T-1", "task/T-1", "Say hello")).await;
    assert_eq!(out["files"], json!(["app.py", "new.py", "n\u{e3}o 1.txt"]));
    assert_eq!(out["committed"], true);
    assert_eq!(w.remote_rev("task/T-1"), out["commit"].as_str().unwrap());
    let again = w.call(commit("a/T-1", "task/T-1", "nothing")).await;
    assert_eq!((again["committed"].as_bool(), &again["commit"]), (Some(false), &out["commit"]));

    // A commit made but not pushed (a crash in between) survives the next checkout.
    w.write("a/T-1/app.py", "print('unpushed')\n");
    local::git(&w.ctx.cwd.join("a/T-1"), &["commit", "--quiet", "-am", "local only"]);
    let local_head = local::git(&w.ctx.cwd.join("a/T-1"), &["rev-parse", "HEAD"]);
    let out = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((out["from"].as_str(), out["head"].as_str()), (Some("local"), Some(local_head.as_str())));
    // Another agent taking the task over starts from what was pushed.
    let out = w.call(checkout("b/T-1", "task/T-1")).await;
    assert_eq!(out["from"], "pushed");
}

/// Replaces a checkout's reflog file with a folder (the live corruption: `logs/HEAD` is not a
/// file), which the structural layout check must refuse.
pub(super) fn corrupt_reflog(w: &local::World, rel: &str) {
    let git = w.tool.git_dir_for(&w.ctx.cwd.join(rel));
    let head = git.join("logs").join("HEAD");
    let _ = std::fs::remove_file(&head);
    let _ = std::fs::remove_dir_all(&head);
    std::fs::create_dir_all(&head).unwrap();
}

pub(super) fn sync_readonly(dir: &str, project: &str, commit: &str) -> Value {
    json!({"action": "sync_readonly", "project": project, "dir": dir, "commit": commit})
}
