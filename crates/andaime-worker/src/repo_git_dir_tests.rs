//! Git's output is read as it comes, within a limit, and a checkout's git directory follows its
//! work tree: never shared, in the folder its agent's sandbox mounts, and named in the `.git`
//! file as the sandbox sees it.

use super::git::MAX_READ;
use super::stream::Read;
use super::*;
use andaime_tools::PathGuard;
use serde_json::json;
use std::io::Write as _;
use std::sync::Arc;

pub(super) fn git(dir: &Path, args: &[&str]) {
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
}

/// A repo tool against a local bare `demo.git`, its data directory, and the workspace.
pub(super) struct World {
    _dir: tempfile::TempDir,
    pub(super) tool: RepoTool,
    pub(super) ws: PathBuf,
    pub(super) data: PathBuf,
}

pub(super) fn world() -> World {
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
    git(&remote, &["clone", "--quiet", "--bare", &src.to_string_lossy(), &remote.join("demo.git").to_string_lossy()]);
    let data = root.join("data");
    let mut tool = RepoTool::new(&data, &ws, "unused").unwrap();
    tool.remote_base = Some(remote.to_string_lossy().into_owned());
    World { _dir: dir, tool, ws, data }
}

impl World {
    pub(super) fn ctx(&self, cwd: &Path) -> ToolCtx {
        std::fs::create_dir_all(cwd).unwrap();
        ToolCtx::new(cwd.to_owned(), Arc::new(PathGuard::new(vec![self.data.clone()])))
    }

    /// As a call that names the sandbox of the agent whose folder is `root` gets it.
    fn sandboxed(&self, root: &Path) -> ToolCtx {
        std::fs::create_dir_all(root).unwrap();
        let guard = PathGuard::new(vec![self.data.clone()]).confined(root, Some("/work"));
        ToolCtx::new(root.to_owned(), Arc::new(guard))
    }

    pub(super) async fn call(&self, ctx: &ToolCtx, input: Value) -> Value {
        let out = self.tool.run(input.clone(), ctx).await;
        assert!(!out.is_error, "{input}: {}", out.content);
        serde_json::from_str(&out.content).unwrap()
    }
}

pub(super) fn checkout(dir: &str, branch: &str) -> Value {
    json!({"action": "checkout", "project": "demo", "dir": dir, "branch": branch, "base": "main"})
}

/// The process's peak private memory, in bytes (Windows: the peak commit charge; Linux: the
/// peak resident set).
#[cfg(any(windows, target_os = "linux"))]
fn peak_memory() -> u64 {
    #[cfg(windows)]
    {
        let script = format!("(Get-Process -Id {}).PeakPagedMemorySize64", std::process::id());
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }
    #[cfg(not(windows))]
    {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let kb: u64 = status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .unwrap();
        kb * 1024
    }
}

/// `commit` runs `git diff --cached --check`, which prints about 14 bytes per 3-byte line of
/// `x \n` (trailing whitespace). Reading all of git's output before cutting it made an agent's
/// 100 MB file cost the worker gigabytes. Here 1 000 000 lines must leave the peak flat.
#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn git_output_is_never_held_whole_in_the_workers_memory() {
    let w = world();
    let ctx = w.ctx(&w.ws);
    w.call(&ctx, checkout("a/T-1", "task/T-1")).await;
    {
        let file = std::fs::File::create(w.ws.join("a/T-1/big.txt")).unwrap();
        let mut file = std::io::BufWriter::new(file);
        for _ in 0..1_000_000 {
            file.write_all(b"x \n").unwrap();
        }
        file.flush().unwrap();
    }
    // Whitespace errors reported again, by the files' own attributes, as an agent could ask.
    std::fs::write(w.ws.join("a/T-1/.gitattributes"), "* whitespace=trailing-space\n").unwrap();
    let before = peak_memory();
    let out = w
        .call(&ctx, json!({"action": "commit", "dir": "a/T-1", "branch": "task/T-1", "message": "big", "author": "a"}))
        .await;
    let after = peak_memory();
    assert_eq!(out["committed"], true, "{out}");
    let grown = after.saturating_sub(before);
    assert!(grown < 24 << 20, "the worker's peak memory grew by {} MiB to keep 16 KiB of git's output", grown >> 20);
}

#[tokio::test]
async fn git_is_stopped_once_its_output_passes_the_limit_or_is_no_longer_read() {
    let w = world();
    let ctx = w.ctx(&w.ws);
    std::fs::write(w.ws.join("a.txt"), "").unwrap();
    std::fs::write(w.ws.join("b.txt"), "line\n".repeat(200_000)).unwrap();
    let git = Git::new(&w.tool, &ctx).await.unwrap();
    let diff = || {
        let mut cmd = git.command(&w.ws, "");
        cmd.args(["diff", "--no-index", "--no-color", "a.txt", "b.txt"]);
        cmd
    };
    let err = git.exec_reading(diff(), 1000, Read::All { limit: 64 << 10 }).await.err().unwrap();
    assert!(err.contains("more than 65536 bytes"), "{err}");
    // A command that only reads: its start is the answer.
    let out = git.exec_reading(diff(), 1000, Read::Head).await.unwrap();
    assert!(out.ok && out.stdout.ends_with("\n[cut]") && out.stdout.len() < 1100, "{}", out.stdout);
    // Within the limit, the whole run, cut to what is kept.
    let out = git.exec_reading(diff(), 1000, Read::All { limit: MAX_READ }).await.unwrap();
    assert!(!out.ok, "`diff --no-index` exits 1 when the files differ");
    assert!(out.stdout.starts_with("diff --git") && out.stdout.ends_with("\n[cut]"), "{}", out.stdout);
}

/// The work tree is `<cwd>/<dir>`; its git directory must follow the whole path, not `dir`.
/// Two checkouts named `T-1` under different folders (agents `a` and `b`, as a call with `cwd`
/// set to the agent's folder gives) must not share one, and a's must be in what a's sandbox
/// mounts.
#[tokio::test]
async fn the_git_directory_follows_the_work_tree_not_the_name_relative_to_cwd() {
    let w = world();
    let (a, b) = (w.ctx(&w.ws.join("agents/a")), w.ctx(&w.ws.join("agents/b")));
    w.call(&a, checkout("T-1", "task/T-1")).await;
    w.call(&b, checkout("T-1", "task/T-2")).await;
    let gitfile_a = std::fs::read_to_string(w.ws.join("agents/a/T-1/.git")).unwrap();
    let gitfile_b = std::fs::read_to_string(w.ws.join("agents/b/T-1/.git")).unwrap();
    assert_ne!(gitfile_a, gitfile_b, "two work trees, one git directory");
    let mounted = plain(&agent_git_dirs(&w.data, "a")).to_string_lossy().replace('\\', "/");
    assert!(gitfile_a.contains(&mounted), "{gitfile_a:?} is not in what a's sandbox mounts ({mounted})");
    // And the same checkout reached from the workspace is the same git directory.
    let out = w.call(&w.ctx(&w.ws), checkout("agents/a/T-1", "task/T-1")).await;
    assert_eq!(out["from"], "local", "{out}");
}

#[tokio::test]
async fn a_sandboxed_checkout_shows_its_git_directory_as_the_container_sees_it() {
    let w = world();
    let root = w.ws.join("agents/a");
    w.call(&w.sandboxed(&root), checkout("T-1", "task/T-1")).await;
    let gitfile = std::fs::read_to_string(root.join("T-1/.git")).unwrap();
    let name = git_dir_name(&root.join("T-1"));
    assert_eq!(gitfile, format!("gitdir: /run/andaime-git/{name}\n"), "no path of the worker's");
    assert!(agent_git_dirs(&w.data, "a").join(&name).is_dir(), "where the sandbox mounts /run/andaime-git from");
    // The worker's own calls keep working on it, and an unsandboxed checkout names the host path.
    let out = w
        .call(&w.sandboxed(&root), json!({"action": "commit", "dir": "T-1", "branch": "task/T-1", "message": "m"}))
        .await;
    assert_eq!(out["committed"], false, "{out}");
    w.call(&w.ctx(&w.ws), checkout("agents/a/T-1", "task/T-1")).await;
    let gitfile = std::fs::read_to_string(root.join("T-1/.git")).unwrap();
    assert!(gitfile.contains(&plain(&w.data).to_string_lossy().replace('\\', "/")), "{gitfile}");
}

/// Only the worker's git writes a checkout's git directory, so anything in it that git never
/// writes there (a filter, an include, another URL, a work tree, `commondir`) came through some
/// other hole: the checkout is refused, never read.
#[tokio::test]
async fn a_git_directory_holding_what_the_worker_never_writes_is_refused() {
    let w = world();
    let ctx = w.ctx(&w.ws);
    w.call(&ctx, checkout("a/T-1", "task/T-1")).await;
    let git_dir = w.tool.git_dir_for(&w.ws.join("a").join("T-1"));
    let config = git_dir.join("config");
    let written = std::fs::read_to_string(&config).unwrap();
    let commit = json!({"action": "commit", "dir": "a/T-1", "branch": "task/T-1", "message": "m"});
    for (planted, key) in [
        ("[filter \"x\"]\n\tclean = touch ran\n", "filter.x.clean"),
        ("[include]\n\tpath = elsewhere.config\n", "include.path"),
        ("[remote \"origin\"]\n\turl = https://elsewhere.invalid/demo.git\n", "remote.origin.url"),
        ("[core]\n\tworktree = /\n", "core.worktree"),
    ] {
        std::fs::write(&config, format!("{written}{planted}")).unwrap();
        let out = w.tool.run(commit.clone(), &ctx).await;
        assert!(out.is_error && out.content.contains(&format!("sets `{key}`")), "{key}: {}", out.content);
    }
    std::fs::write(&config, &written).unwrap();
    std::fs::write(git_dir.join("commondir"), "../elsewhere\n").unwrap();
    let out = w.tool.run(commit.clone(), &ctx).await;
    assert!(out.is_error && out.content.contains("holds `commondir`"), "{}", out.content);
    std::fs::remove_file(git_dir.join("commondir")).unwrap();
    assert_eq!(w.call(&ctx, commit).await["committed"], false, "what git wrote is accepted");
    // The folder where agents' checkouts are held is the worker's.
    let out = w.tool.run(checkout(".andaime-held/x", "task/T-1"), &ctx).await;
    assert!(out.is_error && out.content.contains("held checkouts"), "{}", out.content);
}

/// A checkout still held when the worker stopped (moved out of the agent's folder, never moved
/// back) goes back at the next call on it, its files as they were.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_checkout_held_when_the_worker_stopped_goes_back_at_the_next_call() {
    let w = world();
    let root = w.ws.join("agents/a");
    let ctx = w.sandboxed(&root);
    w.call(&ctx, checkout("T-1", "task/T-1")).await;
    let work = root.join("T-1");
    std::fs::write(work.join("app.py"), "print('kept')\n").unwrap();
    let held = w.ws.join(hold::HELD).join(work_tree_hash(&work));
    std::fs::rename(&work, &held).unwrap();
    let out = w.call(&ctx, json!({"action": "commit", "dir": "T-1", "branch": "task/T-1", "message": "m"})).await;
    assert_eq!(out["committed"], true, "{out}");
    assert_eq!(std::fs::read_to_string(work.join("app.py")).unwrap(), "print('kept')\n");
    assert!(!held.exists(), "nothing is left held after the call");
}
