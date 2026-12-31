//! What is committed is pushed, and what cannot be merged is named.

use super::*;
use crate::repo::tests::{checkout, commit, local, merge};

#[tokio::test]
async fn bad_commits_are_refused() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    assert!(w.fails(commit("a/T-1", "main", "x")).await.contains("never committed to main"));
    assert!(w.fails(commit("a/T-1", "task/T-2", "x")).await.contains("not `task/T-2`"));
    w.write("a/T-1/app.py", "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n");
    assert!(w.fails(commit("a/T-1", "task/T-1", "x")).await.contains("conflict markers"));
    assert!(w.fails(json!({"action": "sync", "dir": "../x", "base": "main"})).await.contains("relative folder"));
    let missing = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "task/T-404"})).await;
    assert_eq!(
        (missing["merged"].as_bool(), missing["missing"].as_bool()),
        (Some(false), Some(true)),
        "a branch not pushed yet is a no-op, not an error"
    );
}

#[tokio::test]
async fn commit_merges_a_task_branch_moved_by_another_checkout_and_pushes() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.call(checkout("b/T-1", "task/T-1")).await;
    w.write("a/T-1/a.txt", "a\n");
    let first = w.call(commit("a/T-1", "task/T-1", "a")).await;
    w.write("b/T-1/b.txt", "b\n");
    let second = w.call(commit("b/T-1", "task/T-1", "b")).await;
    assert_eq!(second["merged_remote"], true, "{second}");
    assert_eq!(w.remote_rev("task/T-1"), second["commit"].as_str().unwrap());
    let files = local::git(&w.remote, &["ls-tree", "-r", "--name-only", "task/T-1"]);
    assert!(files.contains("a.txt") && files.contains("b.txt"), "{files}");
    // The first push was fast-forward and did not merge anything.
    assert_eq!(first["merged_remote"], false);
}

#[tokio::test]
async fn commit_leaves_conflicts_for_the_agent_when_the_moved_task_branch_overlaps() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.call(checkout("b/T-1", "task/T-1")).await;
    w.write("a/T-1/app.py", "print('from a')\n");
    let first = w.call(commit("a/T-1", "task/T-1", "a")).await;
    w.write("b/T-1/app.py", "print('from b')\n");
    let msg = w.fails(commit("b/T-1", "task/T-1", "b")).await;
    assert!(msg.contains("moved on") && msg.contains("conflicts in: app.py"), "{msg}");
    assert_eq!(w.remote_rev("task/T-1"), first["commit"].as_str().unwrap(), "nothing conflicting was pushed");
}

#[tokio::test]
async fn the_gate_merges_or_lists_conflicts_and_sync_resolves_them() {
    let w = local::world();
    let main = w.remote_rev("main");
    for (dir, branch, text) in [("a/T-1", "task/T-1", "print('one')\n"), ("b/T-2", "task/T-2", "print('two')\n")] {
        w.call(checkout(dir, branch)).await;
        w.write(&format!("{dir}/app.py"), text);
        w.write(&format!("{dir}/n\u{e3}o.txt"), text);
        w.call(commit(dir, branch, branch)).await;
    }
    let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
    assert_eq!((out["merged"].as_bool(), out["base"].as_str()), (Some(true), Some(main.as_str())));
    let merged = out["commit"].as_str().unwrap().to_owned();
    assert_eq!(w.remote_rev("gate/T-1.1"), merged);
    w.set_main(&merged);

    // T-2 changed the same line: the gate lists the conflict and pushes nothing.
    let out = w.call(merge("task/T-2", "gate/T-2.1")).await;
    assert_eq!((out["merged"].as_bool(), &out["conflicts"]), (Some(false), &json!(["app.py", "n\u{e3}o.txt"])));
    // Sync leaves the merge in progress in the agent's checkout; resolving it and committing
    // concludes it, and then the gate merges cleanly.
    let out = w.call(json!({"action": "sync", "dir": "b/T-2", "base": "main"})).await;
    assert_eq!(out["conflicts"], json!(["app.py", "n\u{e3}o.txt"]));
    // Work with a conflict in it is not saved, and trying to leaves the conflicts open.
    assert!(w.fails(commit("b/T-2", "task/T-2", "Checkpoint")).await.contains("conflict markers"));
    // Asked again before that, as after a restart, it names what is still open.
    for base in ["task/T-2", "main"] {
        let again = w.call(json!({"action": "sync", "dir": "b/T-2", "base": base})).await;
        assert_eq!((&again["merged"], &again["conflicts"]), (&json!(false), &out["conflicts"]), "{base}: {again}");
    }
    w.write("b/T-2/app.py", "print('one and two')\n");
    w.write("b/T-2/n\u{e3}o.txt", "both\n");
    // All settled and not committed yet: its own branch has nothing new, whatever Git says to a second merge.
    local::git(&w.ctx.cwd.join("b/T-2"), &["add", "--all"]);
    let own = w.call(json!({"action": "sync", "dir": "b/T-2", "base": "task/T-2"})).await;
    assert_eq!((&own["merged"], &own["clean"]), (&json!(true), &json!(false)), "{own}");
    let out = w.call(commit("b/T-2", "task/T-2", "Merge main")).await;
    assert_eq!(out["committed"], true);
    let out = w.call(merge("task/T-2", "gate/T-2.1")).await;
    assert_eq!((out["merged"].as_bool(), out["base"].as_str()), (Some(true), Some(merged.as_str())));
    // A clean sync reports no conflicts.
    let out = w.call(json!({"action": "sync", "dir": "a/T-1", "base": "main"})).await;
    assert_eq!(out["merged"], true);
}

#[tokio::test]
async fn the_gate_diff_shows_what_a_merge_changes_within_a_size() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.write("a/T-1/app.py", "print('one')\n");
    w.write("a/T-1/big.txt", &"\"quoted\"\n".repeat(20_000));
    w.write("a/T-1/n\u{e3}o.txt", "no\n");
    w.call(commit("a/T-1", "task/T-1", "one")).await;
    let merged = w.call(merge("task/T-1", "gate/T-1.1")).await;
    let (base, head) = (merged["base"].as_str().unwrap(), merged["commit"].as_str().unwrap());
    let diff = |max: usize| json!({"action": "diff", "dir": "gate/demo", "base": base, "head": head, "max_bytes": max});
    let out = w.call(diff(1_000_000)).await;
    assert_eq!(out["files"], json!(["app.py", "big.txt", "n\u{e3}o.txt"]));
    assert!(out["stat"].as_str().unwrap().contains("3 files changed"));
    assert!(out["patch"].as_str().unwrap().contains("+print('one')"));
    assert_eq!(out["truncated"], true);
    assert!(out.to_string().len() <= MAX_DIFF_ANSWER, "the answer fits the worker's output limit");
    let out = w.call(diff(300)).await;
    assert!(out["patch"].as_str().unwrap().len() <= 300);
    let small = w.call(json!({"action": "diff", "dir": "gate/demo", "base": base, "head": base})).await;
    assert_eq!((&small["files"], &small["truncated"]), (&json!([]), &json!(false)));
    for bad in ["--output=x", "HEAD~1", "abc"] {
        let input = json!({"action": "diff", "dir": "gate/demo", "base": bad, "head": head});
        assert!(w.fails(input).await.contains("not a commit"), "{bad}");
    }
}

fn remote_has(w: &local::World, r: &str) -> bool {
    std::process::Command::new("git")
        .current_dir(&w.remote)
        .args(["rev-parse", "--quiet", "--verify", r])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn merge_reports_a_no_op_when_the_task_branch_is_already_in_main() {
    let w = local::world();
    let main = w.remote_rev("main");
    let main_tree = local::git(&w.remote, &["rev-parse", "main^{tree}"]);
    // Zero-commit branch: the commit pushes the branch unchanged at main.
    w.call(checkout("a/T-1", "task/T-1")).await;
    let committed = w.call(commit("a/T-1", "task/T-1", "nothing")).await;
    assert_eq!(committed["committed"], false);
    assert_eq!(w.remote_rev("task/T-1"), main);
    let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
    assert_eq!((out["merged"].as_bool(), out["no_op"].as_bool()), (Some(true), Some(true)), "{out}");
    assert_eq!(
        (out["base"].as_str(), out["head"].as_str(), out["commit"].as_str()),
        (Some(main.as_str()), Some(main.as_str()), Some(main.as_str()))
    );
    assert_eq!((out["tree"].as_str(), out["clean"].as_bool()), (Some(main_tree.as_str()), Some(true)));
    assert!(!remote_has(&w, "refs/heads/gate/T-1.1"), "a no-op merges nothing and pushes no gate branch");

    // Already merged: main moved to the merge commit, so the branch tip is an ancestor of main.
    w.call(checkout("b/T-2", "task/T-2")).await;
    w.write("b/T-2/app.py", "print('two')\n");
    let committed = w.call(commit("b/T-2", "task/T-2", "two")).await;
    let task_head = committed["commit"].as_str().unwrap().to_owned();
    let merged = w.call(merge("task/T-2", "gate/T-2.1")).await;
    assert_eq!((merged["merged"].as_bool(), merged["no_op"].as_bool()), (Some(true), Some(false)), "{merged}");
    w.set_main(merged["commit"].as_str().unwrap());
    let new_main = w.remote_rev("main");
    let out = w.call(merge("task/T-2", "gate/T-2.2")).await;
    assert_eq!((out["merged"].as_bool(), out["no_op"].as_bool()), (Some(true), Some(true)), "{out}");
    assert_eq!(
        (out["base"].as_str(), out["head"].as_str(), out["commit"].as_str(), out["clean"].as_bool()),
        (Some(new_main.as_str()), Some(task_head.as_str()), Some(new_main.as_str()), Some(true))
    );
    assert!(!remote_has(&w, "refs/heads/gate/T-2.2"), "a no-op pushes no gate branch");
}

#[tokio::test]
async fn merge_creates_a_two_parent_commit_and_reports_the_task_head() {
    let w = local::world();
    let main = w.remote_rev("main");
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.write("a/T-1/app.py", "print('one')\n");
    let committed = w.call(commit("a/T-1", "task/T-1", "one")).await;
    let head = committed["commit"].as_str().unwrap().to_owned();
    let out = w.call(merge("task/T-1", "gate/T-1.1")).await;
    assert_eq!((out["merged"].as_bool(), out["no_op"].as_bool()), (Some(true), Some(false)), "{out}");
    assert_eq!(out["head"].as_str(), Some(head.as_str()));
    let merged = out["commit"].as_str().unwrap();
    let listed = local::git(&w.remote, &["rev-list", "--parents", "-n", "1", merged]);
    let parts: Vec<&str> = listed.split_whitespace().collect();
    assert_eq!(parts, [merged, main.as_str(), head.as_str()], "a real merge has parents [base, head]");
    assert_eq!(w.remote_rev("gate/T-1.1"), merged);
}

#[tokio::test]
async fn merge_names_a_missing_task_branch_distinctly() {
    let w = local::world();
    let msg = w.fails(merge("task/T-404", "gate/T-404.1")).await;
    assert!(msg.contains("the task branch task/T-404 is not in the repository"), "{msg}");
}

/// The notes the machine lays for one agent were on main once: every other piece of work conflicted in them.
#[tokio::test]
async fn what_the_machine_laid_for_an_agent_leaves_main_and_conflicts_with_nobody() {
    let w = local::world();
    let notes = |dir: &str, text: &str| {
        std::fs::create_dir_all(w.ctx.cwd.join(dir).join(".andaime")).unwrap();
        w.write(&format!("{dir}/.andaime/notes.md"), text);
    };
    let by_hand = |dir: &str, message: &str| {
        let work = w.ctx.cwd.join(dir);
        local::git(&work, &["add", "--all", "--force"]);
        local::git(&work, &["commit", "--quiet", "--no-verify", "-m", message]);
        local::git(&work, &["rev-parse", "HEAD"]).trim().to_owned()
    };
    // Both branches come from a main that has them, and one that has others lands.
    w.call(checkout("a/T-0", "task/T-0")).await;
    notes("a/T-0", "for T-0\n");
    let first = by_hand("a/T-0", "first");
    local::git(&w.ctx.cwd.join("a/T-0"), &["push", "--quiet", "origin", "HEAD:refs/heads/task/T-0"]);
    w.set_main(&first);
    for (dir, branch, file) in [("a/T-1", "task/T-1", "T-1.txt"), ("b/T-2", "task/T-2", "T-2.txt")] {
        w.call(checkout(dir, branch)).await;
        notes(dir, branch);
        w.write(&format!("{dir}/{file}"), "mine\n");
        by_hand(dir, "by an older worker");
        local::git(&w.ctx.cwd.join(dir), &["push", "--quiet", "origin", &format!("HEAD:refs/heads/{branch}")]);
    }
    let landed = w.call(merge("task/T-1", "gate/T-1.1")).await;
    assert_eq!(landed["merged"], true, "{landed}");
    w.set_main(landed["commit"].as_str().unwrap());

    // The gate merges the other one all the same, and an agent has nothing to solve.
    let out = w.call(merge("task/T-2", "gate/T-2.1")).await;
    assert_eq!((&out["merged"], &out["conflicts"]), (&json!(true), &json!([])), "{out}");
    let out = w.call(json!({"action": "sync", "dir": "b/T-2", "base": "main"})).await;
    assert_eq!(out["merged"], true, "{out}");
    notes("b/T-2", "laid again\n");
    w.write("b/T-2/more.txt", "more\n");
    w.call(commit("b/T-2", "task/T-2", "more")).await;
    assert_eq!(local::git(&w.ctx.cwd.join("b/T-2"), &["status", "--porcelain"]).trim(), "");
    let files = local::git(&w.remote, &["ls-tree", "-r", "--name-only", "task/T-2"]);
    assert!(files.contains("T-2.txt") && files.contains("more.txt") && !files.contains(".andaime"), "{files}");
    assert_eq!(std::fs::read_to_string(w.ctx.cwd.join("b/T-2/.andaime/notes.md")).unwrap(), "laid again\n", "it stays");

    // A merge that waited for its agent since before ends as well, whatever these files hold.
    let out = w.call(merge("task/T-2", "gate/T-2.2")).await;
    // Main has them still. Nobody who reads the change hears that it deletes them.
    let (base, head) = (out["base"].as_str().unwrap(), out["commit"].as_str().unwrap());
    let diff = w.call(json!({"action": "diff", "dir": "gate/demo", "base": base, "head": head})).await;
    assert_eq!(diff["files"], json!(["T-2.txt", "more.txt"]));
    let told = diff.to_string();
    assert!(told.contains("2 files changed") && told.contains("+mine") && !told.contains(".andaime"), "{told}");
    w.set_main(head);
    let files = local::git(&w.remote, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(!files.contains(".andaime"), "{files}");
}

#[tokio::test]
async fn a_conflict_in_them_that_waits_for_its_agent_already_is_over_at_the_next_commit() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    let work = w.ctx.cwd.join("a/T-1");
    let put = |text: &str| {
        std::fs::create_dir_all(work.join(".andaime")).unwrap();
        w.write("a/T-1/.andaime/notes.md", text);
        local::git(&work, &["add", "--all", "--force"]);
        local::git(&work, &["commit", "--quiet", "--no-verify", "-m", text]);
    };
    put("mine");
    local::git(&work, &["checkout", "--quiet", "--no-track", "-b", "other", "origin/main"]);
    put("theirs");
    local::git(&work, &["checkout", "--quiet", "task/T-1"]);
    let merge = std::process::Command::new("git").args(["merge", "other"]).current_dir(&work).output().unwrap();
    assert!(!merge.status.success());
    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!((&done["committed"], &done["files"]), (&json!(true), &json!([])), "{done}");
    assert_eq!(local::git(&work, &["status", "--porcelain"]).trim(), "");
}
