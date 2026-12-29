//! A folder gets exactly the branch or the commit it was asked for, and keeps what was done in it.

use super::*;
use crate::repo::tests::{checkout, commit, corrupt_reflog, local, merge, sync_readonly};
use andaime_tools::Tool;

#[tokio::test]
async fn a_checkout_come_back_to_starts_from_the_pushed_branch() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.write("a/T-1/a.txt", "one\n");
    w.call(commit("a/T-1", "task/T-1", "one")).await;
    // The agent goes on at another worker, which pushes to the same branch.
    w.call(checkout("b/T-1", "task/T-1")).await;
    w.write("b/T-1/b.txt", "two\n");
    let elsewhere = w.call(commit("b/T-1", "task/T-1", "two")).await;

    // Back here, with a change not committed yet that nothing pushed touches.
    w.write("a/T-1/app.py", "print('not committed')\n");
    let back = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((&back["pushed"], &back["head"]), (&json!("fast_forward"), &elsewhere["commit"]), "{back}");
    let text = |rel: &str| std::fs::read_to_string(w.ctx.cwd.join(rel)).unwrap();
    assert_eq!(text("a/T-1/b.txt"), "two\n");
    assert_eq!(text("a/T-1/app.py"), "print('not committed')\n", "uncommitted work is kept");
    // The next push is a plain one, not a merge of the branch with itself.
    let next = w.call(commit("a/T-1", "task/T-1", "three")).await;
    assert_eq!((&next["committed"], &next["merged_remote"]), (&json!(true), &json!(false)), "{next}");
    let again = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((&again["pushed"], &again["head"]), (&json!("current"), &next["commit"]));
}

#[tokio::test]
async fn a_checkout_with_commits_of_its_own_keeps_them_and_takes_the_pushed_ones() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.call(checkout("b/T-1", "task/T-1")).await;
    w.write("b/T-1/b.txt", "theirs\n");
    w.call(commit("b/T-1", "task/T-1", "theirs")).await;
    // A commit a crash kept from being pushed.
    let a = w.ctx.cwd.join("a/T-1");
    w.write("a/T-1/a.txt", "mine\n");
    local::git(&a, &["add", "a.txt"]);
    local::git(&a, &["commit", "--quiet", "-m", "mine"]);
    let mine = local::git(&a, &["rev-parse", "HEAD"]);

    let back = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!(back["pushed"], "merged", "{back}");
    for kept in [mine.as_str(), "origin/task/T-1"] {
        local::git(&a, &["merge-base", "--is-ancestor", kept, "HEAD"]);
    }
    let pushed = w.call(commit("a/T-1", "task/T-1", "both")).await;
    assert_eq!(pushed["merged_remote"], false, "the push needed no merge of its own: {pushed}");
}

#[tokio::test]
async fn a_checkout_that_cannot_take_the_pushed_commits_is_left_as_it_is() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.call(checkout("b/T-1", "task/T-1")).await;
    w.write("b/T-1/app.py", "print('theirs')\n");
    w.call(commit("b/T-1", "task/T-1", "theirs")).await;
    let a = w.ctx.cwd.join("a/T-1");
    let text = || std::fs::read_to_string(a.join("app.py")).unwrap();
    let head = || local::git(&a, &["rev-parse", "HEAD"]);

    // An uncommitted change to a file the pushed commits change too.
    let start = head();
    w.write("a/T-1/app.py", "print('mine')\n");
    let back = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((back["pushed"].as_str(), head(), text().as_str()), (Some("behind"), start, "print('mine')\n"));

    // The same change committed: the two conflict, and the merge is undone.
    local::git(&a, &["commit", "--quiet", "-am", "mine"]);
    let mine = head();
    let back = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((back["pushed"].as_str(), head(), text().as_str()), (Some("behind"), mine.clone(), "print('mine')\n"));
    assert_eq!(local::git(&a, &["status", "--porcelain", "--untracked-files=no"]), "");

    // With more uncommitted work on top no merge is begun at all.
    w.write("a/T-1/app.py", "print('mine, and more')\n");
    let back = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!((back["pushed"].as_str(), head()), (Some("behind"), mine));
    assert_eq!(text(), "print('mine, and more')\n");
    // Finishing tells the agent, as before.
    let msg = w.fails(commit("a/T-1", "task/T-1", "more")).await;
    assert!(msg.contains("conflicts in: app.py"), "{msg}");
}

#[tokio::test]
async fn checkout_and_merge_answers_carry_tree_and_clean() {
    let w = local::world();
    let main = w.remote_rev("main");
    let main_tree = local::git(&w.remote, &["rev-parse", "main^{tree}"]);
    let out = w.call(checkout("a/T-1", "task/T-1")).await;
    assert_eq!(
        (out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool()),
        (Some(main.as_str()), Some(main_tree.as_str()), Some(true))
    );
    w.write("a/T-1/app.py", "print('one')\n");
    let out = w.call(commit("a/T-1", "task/T-1", "one")).await;
    let commit = out["commit"].as_str().unwrap().to_owned();
    let tree = local::git(&w.remote, &["rev-parse", &format!("{commit}^{{tree}}")]);
    assert_eq!((out["tree"].as_str(), out["clean"].as_bool()), (Some(tree.as_str()), Some(true)));
    let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
    let merged = out["commit"].as_str().unwrap().to_owned();
    let merged_tree = local::git(&w.remote, &["rev-parse", &format!("{merged}^{{tree}}")]);
    assert_eq!((out["tree"].as_str(), out["clean"].as_bool()), (Some(merged_tree.as_str()), Some(true)));
    w.set_main(&merged);
    let out = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "main"})).await;
    assert_eq!(
        (out["merged"].as_bool(), out["tree"].as_str(), out["clean"].as_bool()),
        (Some(true), Some(merged_tree.as_str()), Some(true))
    );
    assert_eq!(out["head"], merged);
}

#[tokio::test]
async fn checkout_commit_materializes_an_exact_clean_tree() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.write("a/T-1/.gitignore", "*.log\n");
    w.write("a/T-1/app.py", "print('one')\n");
    let out = w.call(commit("a/T-1", "task/T-1", "one")).await;
    let commit = out["commit"].as_str().unwrap().to_owned();
    let tree = local::git(&w.remote, &["rev-parse", &format!("{commit}^{{tree}}")]);
    let dir = "preflight/demo/T-001/abc";
    let input = json!({"action": "checkout_commit", "project": "demo", "dir": dir, "commit": commit});
    let out = w.call(input.clone()).await;
    assert_eq!(
        (out["dir"].as_str(), out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool()),
        (Some(dir), Some(commit.as_str()), Some(tree.as_str()), Some(true))
    );
    // Any tracked, untracked or ignored file makes it dirty; a second call restores it clean.
    w.write(&format!("{dir}/app.py"), "dirty\n");
    w.write(&format!("{dir}/untracked.txt"), "x\n");
    w.write(&format!("{dir}/ignored.log"), "y\n");
    let dirty = w.call(json!({"action": "verify_checkout", "dir": dir})).await;
    assert_eq!(dirty["clean"], false, "verify reports dirt: {dirty}");
    let out = w.call(input).await;
    assert_eq!(
        (out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool()),
        (Some(commit.as_str()), Some(tree.as_str()), Some(true))
    );
    assert!(!w.ctx.cwd.join(dir).join("untracked.txt").exists());
    assert!(!w.ctx.cwd.join(dir).join("ignored.log").exists());
    assert_eq!(std::fs::read_to_string(w.ctx.cwd.join(dir).join("app.py")).unwrap(), "print('one')\n");
}

#[tokio::test]
async fn checkout_commit_refuses_a_missing_commit_and_bad_names() {
    let w = local::world();
    let missing = "0".repeat(40);
    let missing_input = json!({"action": "checkout_commit", "project": "demo", "dir": "x/T-1", "commit": missing});
    let msg = w.fails(missing_input).await;
    assert!(msg.contains("is not in the repository"), "{msg}");
    let msg = w.fails(json!({"action": "checkout_commit", "project": "demo", "dir": "../x", "commit": missing})).await;
    assert!(msg.contains("relative folder"), "{msg}");
    let msg =
        w.fails(json!({"action": "checkout_commit", "project": "bad name", "dir": "x/T-2", "commit": missing})).await;
    assert!(msg.contains("not a project name"), "{msg}");
    let msg = w.fails(json!({"action": "checkout_commit", "project": "demo", "dir": "x/T-3", "commit": "HEAD"})).await;
    assert!(msg.contains("not a commit hash"), "{msg}");
}

#[tokio::test]
async fn verify_checkout_refuses_wrong_head_wrong_tree_and_reports_dirt() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.write("a/T-1/.gitignore", "*.log\n");
    w.write("a/T-1/app.py", "print('one')\n");
    let out = w.call(commit("a/T-1", "task/T-1", "one")).await;
    let commit = out["commit"].as_str().unwrap().to_owned();
    let tree = local::git(&w.remote, &["rev-parse", &format!("{commit}^{{tree}}")]);
    // A missing directory is an error and verify never creates it.
    let msg = w.fails(json!({"action": "verify_checkout", "dir": "missing/T-1"})).await;
    assert!(msg.contains("not a checkout") || msg.contains("no git directory"), "{msg}");
    assert!(!w.ctx.cwd.join("missing/T-1").exists());

    let dir = "clean/T-1";
    let materialize = json!({"action": "checkout_commit", "project": "demo", "dir": dir, "commit": commit});
    w.call(materialize.clone()).await;
    let ok = w.call(json!({"action": "verify_checkout", "dir": dir, "commit": commit, "tree": tree})).await;
    assert_eq!(
        (ok["head"].as_str(), ok["tree"].as_str(), ok["clean"].as_bool()),
        (Some(commit.as_str()), Some(tree.as_str()), Some(true))
    );
    for (file, text) in [("app.py", "changed\n"), ("new.txt", "x\n"), ("x.log", "y\n")] {
        w.call(materialize.clone()).await;
        w.write(&format!("{dir}/{file}"), text);
        let out = w.call(json!({"action": "verify_checkout", "dir": dir, "commit": commit, "tree": tree})).await;
        assert_eq!(out["clean"], false, "{file} must make the checkout dirty: {out}");
    }
    let wrong_commit = "f".repeat(40);
    let msg = w.fails(json!({"action": "verify_checkout", "dir": dir, "commit": wrong_commit})).await;
    assert!(msg.contains("not"), "{msg}");
    let wrong_tree = "e".repeat(40);
    let msg = w.fails(json!({"action": "verify_checkout", "dir": dir, "tree": wrong_tree})).await;
    assert!(msg.contains("not"), "{msg}");
}

#[tokio::test]
async fn readonly_sync_resets_dirty_or_corrupt_checkouts_and_refuses_other_shapes() {
    let w = local::world();
    let main = w.remote_rev("main");
    let tree = local::git(&w.remote, &["rev-parse", &format!("{main}^{{tree}}")]);
    let dir = "masters/demo/main";
    let out = w.call(sync_readonly(dir, "demo", &main)).await;
    assert_eq!(
        (out["head"].as_str(), out["tree"].as_str(), out["clean"].as_bool(), out["rebuilt"].as_bool()),
        (Some(main.as_str()), Some(tree.as_str()), Some(true), Some(false)),
        "{out}"
    );
    // A dirty tree with tracked edits and untracked files is reset and cleaned.
    w.write("masters/demo/main/app.py", "print('dirty')\n");
    w.write("masters/demo/main/junk.txt", "left behind\n");
    let out = w.call(sync_readonly(dir, "demo", &main)).await;
    assert_eq!((out["clean"].as_bool(), out["rebuilt"].as_bool()), (Some(true), Some(false)), "{out}");
    assert_eq!(std::fs::read_to_string(w.ctx.cwd.join(dir).join("app.py")).unwrap(), "print('hi')\n");
    assert!(!w.ctx.cwd.join(dir).join("junk.txt").exists(), "clean -ffdx removes untracked files");

    // A corrupt git directory (broken reflog) is detected and rebuilt from scratch.
    corrupt_reflog(&w, dir);
    let status = w.call(json!({"action": "checkout_status", "dir": dir})).await;
    assert!(status["problem"].as_str().is_some_and(|p| p.contains("reflog")), "{status}");
    let out = w.call(sync_readonly(dir, "demo", &main)).await;
    assert_eq!(
        (out["head"].as_str(), out["clean"].as_bool(), out["rebuilt"].as_bool()),
        (Some(main.as_str()), Some(true), Some(true)),
        "{out}"
    );

    // Only masters/<project>/<name> may use this path; agent worktrees and gate roots never.
    w.call(checkout("agents/a/T-1", "task/T-1")).await;
    for (project, bad) in [
        ("demo", "agents/a/T-1"),
        ("demo", "gate/demo"),
        ("demo", "masters/other/main"),
        ("demo", "masters/demo"),
        ("demo", "masters/demo/.hidden"),
        ("other", "masters/demo/main"),
    ] {
        let out = w.tool.run(sync_readonly(bad, project, &main), &w.ctx).await;
        assert!(out.is_error, "{bad}: {}", out.content);
        assert_eq!(out.metadata["code"], "bad_input", "{bad}: {} / {}", out.content, out.metadata);
    }
    // A link on the way is refused, like every worker checkout.
    #[cfg(unix)]
    {
        let link = w.ctx.cwd.join("masters/linkproj");
        std::os::unix::fs::symlink(w.ctx.cwd.join("masters/demo"), &link).unwrap();
        let out = w.tool.run(sync_readonly("masters/linkproj/main", "linkproj", &main), &w.ctx).await;
        assert!(out.is_error && out.content.contains("link"), "{}", out.content);
    }
    // A commit not in the repository is an error, not a silent checkout.
    let missing = "0".repeat(40);
    let out = w.tool.run(sync_readonly(dir, "demo", &missing), &w.ctx).await;
    assert!(out.is_error && out.content.contains("not in the repository"), "{}", out.content);
}
