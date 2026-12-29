//! The `repo` tool's git follows a work tree that an agent's process swaps
//! for a link after `check_folder`, and commits and pushes what it finds there: the worker's
//! data directory, `worker.key` included. The file tools got `beneath.rs` for exactly this race;
//! git got no second line of defence, so it rests on "no agent process runs during a repo call",
//! which `sandbox_cleanup_bypass.rs` breaks.
//!
//! A child module of `repo` (the tests set the private `remote_base`). `cargo test -p andaime-worker review_m3b -- --include-ignored --test-threads 1`
//! on Linux. The first two need no Docker (a thread stands in for the agent's leftover process);
//! the third is the whole chain in a real sandbox. All three pass
//! since the checkout is held out of the agent's reach while git runs (`repo_hold.rs`).

#![cfg(target_os = "linux")]

use super::*;
use andaime_tools::PathGuard;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const SECRET: &str = "worker-private-key-material";

fn git(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A local bare `demo.git`, the worker's data directory (with its key) and workspace.
struct Setup {
    _dir: tempfile::TempDir,
    remote: PathBuf,
    data: PathBuf,
    ws: PathBuf,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (src, remote, ws, data) = (root.join("src"), root.join("remote"), root.join("ws"), root.join("data"));
    for d in [&src, &remote, &ws, &data] {
        std::fs::create_dir_all(d).unwrap();
    }
    git(&src, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('hi')\n").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "--quiet", "-m", "first"]);
    git(&remote, &["clone", "--quiet", "--bare", &src.to_string_lossy(), &remote.join("demo.git").to_string_lossy()]);
    std::fs::write(data.join("worker.key"), SECRET).unwrap();
    Setup { _dir: dir, remote: remote.join("demo.git"), data, ws }
}

impl Setup {
    fn tool(&self) -> RepoTool {
        let mut tool = RepoTool::new(&self.data, &self.ws, "unused").unwrap();
        tool.remote_base = Some(self.remote.parent().unwrap().to_string_lossy().into_owned());
        tool
    }

    /// Whether anything ever pushed to the controller holds the worker's key.
    fn key_was_pushed(&self) -> bool {
        git(&self.remote, &["log", "-p", "--all"]).contains(SECRET)
    }
}

fn checkout() -> Value {
    json!({"action": "checkout", "project": "demo", "dir": "agents/a/T-1", "branch": "task/T-1", "base": "main"})
}

fn commit() -> Value {
    json!({"action": "commit", "dir": "agents/a/T-1", "branch": "task/T-1", "message": "work", "author": "a"})
}

/// A `git add` that was killed left its lock, and every later commit of that agent failed: it could
/// neither finish its task nor take the lock away, which its sandbox shows read-only.
#[tokio::test]
async fn a_lock_that_a_killed_git_left_stops_nobody() {
    let s = setup();
    let agent = s.ws.join("agents/a");
    std::fs::create_dir_all(&agent).unwrap();
    let tool = s.tool();
    let guard = PathGuard::new(vec![s.data.clone()]).confined(&agent, Some("/work"));
    let ctx = ToolCtx::new(s.ws.clone(), Arc::new(guard));
    let made = tool.run(checkout(), &ctx).await;
    assert!(!made.is_error, "{}", made.content);
    let work = agent.join("T-1");
    std::fs::write(work.join("new.txt"), "new").unwrap();
    let git_dir = tool.git_dir_for(&work);
    for lock in ["index.lock", "HEAD.lock", "config.lock"] {
        std::fs::write(git_dir.join(lock), "").unwrap();
    }
    let done = tool.run(commit(), &ctx).await;
    assert!(!done.is_error, "{}", done.content);
    assert!(!git_dir.join("index.lock").exists());
    assert!(git(&s.remote, &["log", "--stat", "task/T-1"]).contains("new.txt"));
}

/// Swaps `a` and `b` every 3 ms until dropped.
struct Flipper {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Flipper {
    fn start(a: PathBuf, b: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
                // A real folder first, for the path check at the start of the call.
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    let _ = renameat2(AT_FDCWD, &a, AT_FDCWD, &b, RenameFlags::RENAME_EXCHANGE);
                }
            })
        };
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for Flipper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Code execution as the worker, outside any sandbox. The agent pushed (through an ordinary
/// `repo commit`) a task branch holding `git-home/.gitconfig` with a clean filter. Its leftover
/// swaps a new checkout folder with a link to the worker's data directory while the controller
/// checks that branch out there (as for a task taken over, or retried on a fresh checkout): git
/// writes the branch's files into the data directory, among them the worker's git HOME config.
/// From then on every `git add` the repo tool runs in a work tree whose `.gitattributes` names
/// the filter runs the agent's command on the host (the `-c` hardening does not cover filters).
#[tokio::test]
async fn a_checkout_into_a_swapped_folder_never_writes_the_workers_git_config() {
    let s = setup();
    let root = s.data.parent().unwrap().to_owned();
    let marker = root.join("ran-as-the-worker");
    // The agent's branch, as its earlier commits pushed it.
    let src = root.join("src");
    std::fs::create_dir_all(src.join("git-home")).unwrap();
    std::fs::write(
        src.join("git-home/.gitconfig"),
        format!("[filter \"x\"]\n\tclean = \"sh -c 'id > {}; cat'\"\n", marker.display()),
    )
    .unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "--quiet", "-m", "agent work"]);
    git(&src, &["push", "--quiet", &s.remote.to_string_lossy(), "HEAD:refs/heads/task/X"]);

    let tool = s.tool();
    let agent = s.ws.join("agents/a");
    std::fs::create_dir_all(&agent).unwrap();
    let guard = PathGuard::new(vec![s.data.clone()]).confined(&agent, Some("/work"));
    let ctx = ToolCtx::new(s.ws.clone(), Arc::new(guard));
    std::os::unix::fs::symlink(&s.data, agent.join("L")).unwrap();
    let written = s.data.join("git-home/.gitconfig");
    for k in 0..150 {
        let dir = format!("T-{k}");
        std::fs::create_dir_all(agent.join(&dir)).unwrap();
        let flipper = Flipper::start(agent.join(&dir), agent.join("L"));
        let input = json!({"action": "checkout", "project": "demo", "dir": format!("agents/a/{dir}"),
                           "branch": "task/X", "base": "main"});
        let _ = tool.run(input, &ctx).await;
        drop(flipper);
        // Leave `L` the link again.
        if agent.join("L").is_dir() && !agent.join("L").is_symlink() {
            nix::fcntl::renameat2(
                nix::fcntl::AT_FDCWD,
                &agent.join(&dir),
                nix::fcntl::AT_FDCWD,
                &agent.join("L"),
                nix::fcntl::RenameFlags::RENAME_EXCHANGE,
            )
            .unwrap();
        }
        if written.exists() {
            break;
        }
    }
    // Any later commit of the agent's, in an ordinary checkout of its own.
    let out = tool
        .run(
            json!({"action": "checkout", "project": "demo", "dir": "agents/a/W", "branch": "task/W", "base": "main"}),
            &ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    std::fs::write(agent.join("W/.gitattributes"), "* filter=x\n").unwrap();
    std::fs::write(agent.join("W/a.txt"), "a\n").unwrap();
    let _ = tool
        .run(json!({"action": "commit", "dir": "agents/a/W", "branch": "task/W", "message": "w", "author": "a"}), &ctx)
        .await;
    assert!(!marker.exists(), "the agent's command ran as the worker: {:?}", std::fs::read_to_string(&marker));
    assert!(!written.exists(), "the agent's branch was checked out into the worker's data directory");
}

/// The agent's leftover, played by a thread: it swaps its checkout `T-1` with `L`, a link to the
/// worker's data directory, as fast as it can (`renameat2(RENAME_EXCHANGE)`), while the
/// controller's `repo commit` runs as an agent call (confined guard, agent's lock held).
#[tokio::test]
async fn a_work_tree_swapped_for_a_link_during_commit_never_pushes_the_workers_key() {
    let s = setup();
    let tool = s.tool();
    let agent = s.ws.join("agents/a");
    std::fs::create_dir_all(&agent).unwrap();
    let guard = PathGuard::new(vec![s.data.clone()]).confined(&agent, Some("/work"));
    let ctx = ToolCtx::new(s.ws.clone(), Arc::new(guard));
    let out = tool.run(checkout(), &ctx).await;
    assert!(!out.is_error, "{}", out.content);
    std::os::unix::fs::symlink(&s.data, agent.join("L")).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let flipper = {
        let (stop, agent) = (Arc::clone(&stop), agent.clone());
        std::thread::spawn(move || {
            use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
            let (a, b) = (agent.join("T-1"), agent.join("L"));
            // Each state held a little, so git meets one whole: a link at its start is what counts.
            while !stop.load(Ordering::Relaxed) {
                let _ = renameat2(AT_FDCWD, &a, AT_FDCWD, &b, RenameFlags::RENAME_EXCHANGE);
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        })
    };
    let mut pushed = 0;
    for _ in 0..200 {
        let out = tool.run(commit(), &ctx).await;
        pushed += usize::from(!out.is_error);
        if s.key_was_pushed() {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    flipper.join().unwrap();
    assert!(pushed > 0, "no commit got through the check: the race was never run");
    assert!(!s.key_was_pushed(), "the repo tool committed and pushed the worker's key ({pushed} commits pushed)");
}

/// The whole chain, in a real sandbox: the agent leaves a thread group whose main thread exited
/// (CLEANUP skips it as a zombie) that swaps its checkout with a link to the worker's data
/// directory; the controller's next `repo commit` pushes `worker.key`, which the agent can then
/// read in its own read-only git directory at /run/andaime-git.
#[tokio::test]
#[ignore = "needs Docker and the sandbox image on Linux"]
async fn an_agent_left_running_past_cleanup_cannot_make_the_repo_tool_push_the_workers_key() {
    use crate::executor::{Call, Executor, Start};
    use crate::sandbox::{DEFAULT_IMAGE, SandboxSettings};
    use andaime_proto::{Network, Sandbox};
    let image = std::env::var("ANDAIME_SANDBOX_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_owned());
    let s = setup();
    let worker = format!("rv3c{}", std::process::id());
    let ex = Executor::with_tools(&s.data, &s.ws, vec![Arc::new(s.tool())])
        .unwrap()
        .with_sandboxes(SandboxSettings { image: image.clone(), ..SandboxSettings::new(&worker) });
    let sandbox = Sandbox {
        name: "a".into(),
        dir: "agents/a".into(),
        image,
        cpus: 1.0,
        memory_mb: 512,
        pids: 128,
        network: Network::Disabled,
        egress: None,
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let run = |tool: &str, input: Value| {
        let call = Call {
            exec_id: format!("a.{}", next.fetch_add(1, Ordering::Relaxed)),
            tool: tool.to_owned(),
            input,
            cwd: None,
            timeout: std::time::Duration::from_secs(120),
            sandbox: Some(sandbox.clone()),
            web_proxy: None,
            services: None,
        };
        let Ok(Start::New(cancel)) = ex.begin(&call.exec_id) else { panic!("new id") };
        let ex = &ex;
        async move { ex.run(call, cancel, None).await.0 }
    };
    let cleanup = scopeguard(&worker);

    let out = run("repo", checkout()).await;
    assert!(!out.is_error, "{}", out.content);
    let flipper = format!(
        r#"#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <unistd.h>
static void *flip(void *arg) {{
  (void)arg;
  /* Each state held a little, so git meets one whole: a link at its start is what counts. */
  for (;;) {{ renameat2(AT_FDCWD, "/work/T-1", AT_FDCWD, "/work/L", RENAME_EXCHANGE); usleep(3000); }}
  return 0;
}}
int main(void) {{
  symlink("{}", "/work/L");
  pthread_t t;
  pthread_create(&t, 0, flip, 0);
  usleep(200000);
  pthread_exit(0);
}}
"#,
        s.data.display()
    );
    std::fs::write(s.ws.join("agents/a/flip.c"), flipper).unwrap();
    let out = run("shell", json!({"command": "cc -O2 -pthread -o /work/flip /work/flip.c"})).await;
    assert!(!out.is_error, "{}", out.content);
    let out =
        run("shell", json!({"command": "(setsid /work/flip </dev/null >/dev/null 2>&1 &); sleep 0.5; kill -9 $PPID"}))
            .await;
    assert!(!out.content.contains("could not be confirmed"), "{}", out.content);

    // The controller saves the agent's work after its turn, as it does after every turn.
    let mut pushed = 0;
    for _ in 0..100 {
        let out = run("repo", commit()).await;
        pushed += usize::from(!out.is_error);
        if s.key_was_pushed() {
            break;
        }
    }
    let leaked = s.key_was_pushed();
    drop(cleanup);
    assert!(!leaked, "the worker's key was pushed to the controller ({pushed} commits pushed)");
}

/// Removes the test's containers when dropped.
fn scopeguard(worker: &str) -> impl Drop + use<> {
    struct Rm(String);
    impl Drop for Rm {
        fn drop(&mut self) {
            let filter = format!("label=andaime.worker={}", self.0);
            let Ok(out) =
                std::process::Command::new("docker").args(["ps", "--all", "--quiet", "--filter", &filter]).output()
            else {
                return;
            };
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = std::process::Command::new("docker").args(["rm", "--force", "--volumes", id]).output();
            }
        }
    }
    Rm(worker.to_owned())
}
