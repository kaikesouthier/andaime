//! Nothing an agent plants in its checkout is read or run.

use super::*;
use crate::repo::RepoTool;
use crate::repo::tests::{checkout, commit, local, merge};
use andaime_tools::{PathGuard, Tool, ToolCtx};
use serde_json::{Value, json};
use std::sync::Arc;

/// What an agent can plant in its folder to make git run a program, and a way to see
/// whether any of it ran.
mod planted {
    use super::local::{World, git};
    use super::*;

    /// Every way the agent's configuration could start a program, each writing its own
    /// marker file when it runs.
    pub(super) const PAYLOADS: [&str; 22] = [
        "fsmonitor",
        "ssh",
        "pager",
        "editor",
        "askpass",
        "alias",
        "clean",
        "smudge",
        "process",
        "external",
        "textconv",
        "merge",
        "credential",
        "gpg",
        "uploadpack",
        "receivepack",
        "ext",
        "insteadof",
        "fileupload",
        "include",
        "includeif",
        "hook",
    ];

    /// Hooks a repository of the agent's could hold.
    const HOOKS: [&str; 12] = [
        "pre-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
        "pre-push",
        "post-checkout",
        "post-merge",
        "pre-merge-commit",
        "reference-transaction",
        "post-index-change",
        "pre-auto-gc",
        "post-rewrite",
    ];

    pub(super) struct Kit {
        pub(super) markers: PathBuf,
        bin: PathBuf,
    }

    /// `p` as git's shell and configuration take it: forward slashes.
    fn sh(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    impl Kit {
        /// The payload scripts, in the agent's folder `a` (where an agent would put them).
        pub(super) fn new(w: &World) -> Self {
            let base = w.ctx.cwd.join("a/kit");
            let (markers, bin) = (base.join("markers"), base.join("bin"));
            for d in [&markers, &bin, &bin.join("hooks")] {
                std::fs::create_dir_all(d).unwrap();
            }
            for name in PAYLOADS {
                script(&bin.join(name), &format!("echo fired >> '{}/{name}'", sh(&markers)));
            }
            for hook in HOOKS {
                script(&bin.join("hooks").join(hook), &format!("echo {hook} >> '{}/hook'", sh(&markers)));
            }
            let kit = Self { markers, bin };
            std::fs::write(kit.bin.join("include.config"), kit.config_line("core", "pager", "include")).unwrap();
            std::fs::write(kit.bin.join("includeif.config"), kit.config_line("diff", "external", "includeif")).unwrap();
            kit
        }

        fn run(&self, name: &str) -> String {
            format!("'{}'", sh(&self.bin.join(name)))
        }

        fn config_line(&self, section: &str, key: &str, payload: &str) -> String {
            format!("[{section}]\n\t{key} = {}\n", self.run(payload))
        }

        /// A repository configuration that runs a payload in every way listed.
        pub(super) fn config(&self, remote: &str) -> String {
            let bin = sh(&self.bin);
            let r = |n: &str| self.run(n);
            format!(
                "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tfsmonitor = {fsmonitor}\n\
                 \thooksPath = {bin}/hooks\n\tsshCommand = {ssh}\n\tpager = {pager}\n\teditor = {editor}\n\
                 \taskPass = {askpass}\n\
                 [include]\n\tpath = {bin}/include.config\n\
                 [includeIf \"gitdir:/\"]\n\tpath = {bin}/includeif.config\n\
                 [alias]\n\tst = !{alias}\n\
                 [filter \"evil\"]\n\tclean = {clean}\n\tsmudge = {smudge}\n\
                 [filter \"evil2\"]\n\tprocess = {process}\n\
                 [diff]\n\texternal = {external}\n\
                 [diff \"evil\"]\n\ttextconv = {textconv}\n\
                 [merge \"evil\"]\n\tdriver = {merge} %O %A %B\n\
                 [credential]\n\thelper = !{credential}\n\
                 [gpg]\n\tprogram = {bin}/gpg\n\
                 [commit]\n\tgpgSign = true\n\
                 [protocol]\n\tallow = always\n\
                 [submodule]\n\trecurse = true\n\
                 [fetch]\n\trecurseSubmodules = true\n\
                 [remote \"origin\"]\n\turl = {remote}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\
                 \tuploadpack = {bin}/uploadpack\n\treceivepack = {bin}/receivepack\n\
                 [remote \"ext\"]\n\turl = ext::{bin}/ext\n\
                 [remote \"file\"]\n\turl = file://{remote}\n\tuploadpack = {bin}/fileupload\n\
                 [url \"ext::{bin}/insteadof\"]\n\tinsteadOf = {remote}\n",
                fsmonitor = r("fsmonitor"),
                ssh = r("ssh"),
                pager = r("pager"),
                editor = r("editor"),
                askpass = r("askpass"),
                alias = r("alias"),
                clean = r("clean"),
                smudge = r("smudge"),
                process = r("process"),
                external = r("external"),
                textconv = r("textconv"),
                merge = r("merge"),
                credential = r("credential"),
            )
        }

        /// Makes `dir` hold a repository of the agent's own with that configuration, its
        /// hooks, attributes and submodules that would run the payloads, and a nested
        /// repository configured the same way.
        pub(super) fn plant(&self, dir: &Path, remote: &str) {
            std::fs::create_dir_all(dir).unwrap();
            let dot_git = dir.join(".git");
            if dot_git.is_file() {
                std::fs::remove_file(&dot_git).unwrap();
            }
            git(dir, &["init", "--quiet"]);
            let config = self.config(remote);
            std::fs::write(dot_git.join("config"), &config).unwrap();
            std::fs::create_dir_all(dot_git.join("hooks")).unwrap();
            for hook in HOOKS {
                std::fs::copy(self.bin.join("hooks").join(hook), dot_git.join("hooks").join(hook)).unwrap();
            }
            std::fs::create_dir_all(dot_git.join("info")).unwrap();
            std::fs::write(dot_git.join("info/attributes"), "* filter=evil diff=evil merge=evil\n").unwrap();
            std::fs::write(dir.join(".gitattributes"), "* filter=evil diff=evil merge=evil\n*.py filter=evil2\n")
                .unwrap();
            std::fs::write(
                dir.join(".gitmodules"),
                format!("[submodule \"s\"]\n\tpath = s\n\turl = ext::{}/ext\n", sh(&self.bin)),
            )
            .unwrap();
            let nested = dir.join("nested");
            std::fs::create_dir_all(&nested).unwrap();
            git(&nested, &["init", "--quiet"]);
            std::fs::write(nested.join("x.txt"), "x\n").unwrap();
            git(&nested, &["add", "x.txt"]);
            git(&nested, &["commit", "--quiet", "-m", "nested"]);
            std::fs::write(nested.join(".git/config"), &config).unwrap();
            std::fs::write(nested.join("x.txt"), "changed\n").unwrap();
        }

        /// The payloads that ran, and clears the record.
        pub(super) fn fired(&self) -> Vec<String> {
            let mut fired: Vec<String> = std::fs::read_dir(&self.markers)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            fired.sort();
            for name in &fired {
                std::fs::remove_file(self.markers.join(name)).unwrap();
            }
            fired
        }
    }

    /// Git as a user would run it in `dir`, whatever it says.
    pub(super) fn plain_git(dir: &Path, args: &[&str]) {
        let _ = std::process::Command::new("git")
            .current_dir(dir)
            .env("HOME", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
    }
}

#[tokio::test]
async fn the_planted_payloads_run_when_git_reads_the_agents_repository() {
    // The control: plain git in a copy of what the agent plants runs the payloads, so the
    // test below, where none runs, shows that the repo tool never reads them.
    let w = local::world();
    let kit = planted::Kit::new(&w);
    let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
    let twin = w.ctx.cwd.join("a/twin");
    kit.plant(&twin, &remote);
    std::fs::write(twin.join("app.py"), "print('twin')\n").unwrap();
    planted::plain_git(&twin, &["status"]);
    planted::plain_git(&twin, &["add", "--all"]);
    planted::plain_git(&twin, &["commit", "-m", "twin"]);
    std::fs::write(twin.join("app.py"), "print('twin again')\n").unwrap();
    planted::plain_git(&twin, &["diff"]);
    planted::plain_git(&twin, &["fetch", "origin"]);
    let fired = kit.fired();
    for payload in ["clean", "external", "fsmonitor", "hook", "insteadof"] {
        assert!(fired.iter().any(|f| f == payload), "{payload} did not run under plain git: {fired:?}");
    }
}

#[tokio::test]
async fn nothing_the_agent_plants_in_its_checkout_runs_and_the_tool_still_works() {
    let w = local::world();
    let kit = planted::Kit::new(&w);
    let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
    let git_dir = w.tool.git_dir_for(&w.ctx.cwd.join("a").join("T-1"));
    w.call(checkout("a/T-1", "task/T-1")).await;
    let dot_git = w.ctx.cwd.join("a/T-1/.git");
    let gitfile = std::fs::read_to_string(&dot_git).unwrap();
    assert_eq!(gitfile, format!("gitdir: {}\n", plain(&git_dir).to_string_lossy().replace('\\', "/")));

    // The agent replaces the `.git` file with a repository of its own, plants hooks,
    // attributes, submodules and a nested repository, and changes a file.
    kit.plant(&w.ctx.cwd.join("a/T-1"), &remote);
    w.write("a/T-1/app.py", "print('planted')\n");
    let out = w.call(commit("a/T-1", "task/T-1", "With the planted files")).await;
    assert_eq!(out["committed"], true);
    let pushed = w.remote_rev("task/T-1");
    assert_eq!(out["commit"].as_str(), Some(pushed.as_str()), "pushed to task/T-1");
    assert!(out["files"].as_array().unwrap().iter().any(|f| f == "app.py"), "{out}");
    let shown = local::git(&w.remote, &["show", "task/T-1:app.py"]);
    assert_eq!(shown, "print('planted')", "committed as written: no filter ran");
    assert_eq!(kit.fired(), Vec::<String>::new(), "commit");

    // The gate merges and diffs the branch: its own checkout, the same planted files.
    let merged = w.call(merge("task/T-1", "gate/T-1.1")).await;
    assert_eq!(merged["merged"], true, "{merged}");
    let (base, head) = (merged["base"].as_str().unwrap(), merged["commit"].as_str().unwrap());
    let diff = w.call(json!({"action": "diff", "dir": "gate/demo", "base": base, "head": head})).await;
    assert!(diff["files"].as_array().unwrap().iter().any(|f| f == ".gitattributes"), "{diff}");
    assert!(diff["patch"].as_str().unwrap().contains("+print('planted')"), "no textconv either");
    assert_eq!(kit.fired(), Vec::<String>::new(), "gate");

    // main moves on to the merge; sync brings it into the planted checkout.
    w.set_main(head);
    let out = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "main"})).await;
    assert_eq!((out["merged"].as_bool(), out["head"].as_str()), (Some(true), Some(head)), "{out}");
    assert_eq!(kit.fired(), Vec::<String>::new(), "sync");

    // A checkout puts the `.git` file back; the agent's repository is gone, unread.
    let out = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!(out["from"], "local");
    assert_eq!(std::fs::read_to_string(&dot_git).unwrap(), gitfile);
    assert_eq!(kit.fired(), Vec::<String>::new(), "checkout");
}

#[tokio::test]
async fn a_git_file_pointing_elsewhere_is_never_followed() {
    let w = local::world();
    let kit = planted::Kit::new(&w);
    let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
    w.call(checkout("b/T-9", "task/T-9")).await;
    w.call(checkout("a/T-1", "task/T-1")).await;
    // A repository of the agent's, whose work tree is another agent's checkout.
    let evil = w.ctx.cwd.join("a/evil");
    kit.plant(&evil, &remote);
    let config = evil.join(".git/config");
    let b = plain(&w.ctx.cwd.join("b/T-9")).to_string_lossy().replace('\\', "/");
    let text = std::fs::read_to_string(&config).unwrap() + &format!("[core]\n\tworktree = {b}\n");
    std::fs::write(&config, text).unwrap();
    let target = plain(&evil.join(".git")).to_string_lossy().replace('\\', "/");
    w.write("a/T-1/.git", &format!("gitdir: {target}\n"));
    w.write("a/T-1/mine.txt", "mine\n");
    let out = w.call(commit("a/T-1", "task/T-1", "Mine")).await;
    assert_eq!(out["files"], json!(["mine.txt"]), "a's files, in a's branch");
    assert_eq!(kit.fired(), Vec::<String>::new());
    let diff = w.call(json!({"action": "diff", "dir": "a/T-1", "base": out["commit"], "head": out["commit"]})).await;
    assert_eq!(diff["files"], json!([]));
    assert_eq!(kit.fired(), Vec::<String>::new());
}

#[tokio::test]
async fn an_old_checkout_keeps_its_files_and_loses_its_git_folder_unread() {
    let w = local::world();
    let kit = planted::Kit::new(&w);
    let remote = plain(&w.remote).to_string_lossy().replace('\\', "/");
    // A checkout from before git directories moved: `.git` in the work tree, which the
    // agent could write, and work in progress.
    let old = w.ctx.cwd.join("a/T-1");
    local::git(&w.ctx.cwd, &["clone", "--quiet", &w.remote.to_string_lossy(), &old.to_string_lossy()]);
    w.write("a/T-1/app.py", "print('in progress')\n");
    let config = std::fs::read_to_string(old.join(".git/config")).unwrap() + &kit.config(&remote);
    std::fs::write(old.join(".git/config"), config).unwrap();
    let out = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((out["from"].as_str(), out["kept"].as_bool()), (Some("base"), Some(true)), "{out}");
    assert!(old.join(".git").is_file());
    assert_eq!(std::fs::read_to_string(old.join("app.py")).unwrap(), "print('in progress')\n");
    let out = w.call(commit("a/T-1", "task/T-1", "Kept")).await;
    assert_eq!(out["files"], json!(["app.py"]));
    assert_eq!(kit.fired(), Vec::<String>::new());
}

#[tokio::test]
async fn the_checkout_must_be_a_real_folder_the_call_may_use() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    // Confined to agent a's folder, as a call with a's sandbox is.
    let guard = Arc::new(PathGuard::new(vec![]).confined(&w.ctx.cwd.join("a"), Some("/work")));
    let ctx = ToolCtx::new(w.ctx.cwd.clone(), guard);
    let fails = |input: Value| {
        let (tool, ctx) = (&w.tool, &ctx);
        async move {
            let out = tool.run(input, ctx).await;
            assert!(out.is_error, "should fail: {}", out.content);
            out.content
        }
    };
    let ok = tool_ok(&w.tool, &ctx, checkout("a/T-2", "task/T-2")).await;
    assert_eq!(ok["from"], "base");
    assert!(fails(checkout("b/T-1", "task/T-1")).await.contains("cannot be used"));
    assert!(fails(commit("b/T-1", "task/T-1", "x")).await.contains("cannot be used"));
    assert!(!w.ctx.cwd.join("b").exists(), "nothing was made outside a's folder");
    assert!(fails(merge("task/T-1", "gate/T-1.1")).await.contains("cannot be used"), "the gate is not a's");
    assert!(fails(json!({"action": "sync", "dir": "a/T-404", "base": "main"})).await.contains("check it out"));
    assert!(fails(checkout("a/T-1.git/x", "task/T-1")).await.contains("may not end in `.git`"));
    assert!(fails(checkout("a/.GIT", "task/T-1")).await.contains("may not end in `.git`"));
}

async fn tool_ok(tool: &RepoTool, ctx: &ToolCtx, input: Value) -> Value {
    let out = tool.run(input, ctx).await;
    assert!(!out.is_error, "{}", out.content);
    serde_json::from_str(&out.content).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn a_checkout_reached_through_a_link_is_refused() {
    let w = local::world();
    w.call(checkout("b/T-1", "task/T-1")).await;
    std::fs::create_dir_all(w.ctx.cwd.join("a")).unwrap();
    // The agent links its task folder, or its own folder, to another one.
    std::os::unix::fs::symlink(w.ctx.cwd.join("b/T-1"), w.ctx.cwd.join("a/T-1")).unwrap();
    for input in [checkout("a/T-1", "task/T-1"), commit("a/T-1", "task/T-1", "x")] {
        assert!(w.fails(input).await.contains("not a link"));
    }
    std::os::unix::fs::symlink(w.ctx.cwd.join("b"), w.ctx.cwd.join("c")).unwrap();
    assert!(w.fails(checkout("c/T-1", "task/T-1")).await.contains("not a link"));
    // And the `.git` the agent swaps for a link is replaced, not followed.
    w.call(checkout("a/T-2", "task/T-2")).await;
    let elsewhere = w.ctx.cwd.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep.txt"), "keep").unwrap();
    let dot_git = w.ctx.cwd.join("a/T-2/.git");
    std::fs::remove_file(&dot_git).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &dot_git).unwrap();
    w.call(checkout("a/T-2", "task/T-2")).await;
    assert!(dot_git.is_file() && !dot_git.is_symlink());
    assert_eq!(std::fs::read_to_string(elsewhere.join("keep.txt")).unwrap(), "keep");
}
