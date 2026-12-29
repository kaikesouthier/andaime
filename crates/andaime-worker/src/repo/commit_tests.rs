//! What a commit leaves out: dumps, what a build leaves behind, and large files.

use super::*;
use crate::repo::tests::{checkout, commit, local};
use std::path::Path;

#[tokio::test]
async fn a_commit_leaves_crash_dumps_out_and_takes_out_the_ones_an_earlier_one_brought() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    let a = w.ctx.cwd.join("a/T-1");
    // One an earlier commit of the branch took along.
    std::fs::write(a.join("core.7"), left_out::tests::elf(4, 1)).unwrap();
    local::git(&a, &["add", "core.7"]);
    local::git(&a, &["commit", "--quiet", "-m", "everything"]);
    std::fs::create_dir(a.join("panel")).unwrap();
    std::fs::write(a.join("panel/core.63"), left_out::tests::elf(4, 1)).unwrap();
    // A program of the project's, and a file that only has such a name.
    std::fs::write(a.join("tool"), left_out::tests::elf(2, 1)).unwrap();
    std::fs::write(a.join("core.css"), "body {}\n").unwrap();

    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!(done["left_out"], json!(["panel/core.63", "core.7"]), "{done}");
    assert_eq!(done["files"], json!(["core.css", "tool"]), "{done}");
    let files = local::git(&w.remote, &["ls-tree", "-r", "--name-only", "task/T-1"]);
    assert!(files.contains("tool") && files.contains("core.css") && !files.contains("core.7"), "{files}");
    assert!(!files.contains("core.63"), "{files}");
    // The files are still there, and are no uncommitted change.
    assert!(a.join("core.7").is_file() && a.join("panel/core.63").is_file());
    assert_eq!(local::git(&a, &["status", "--porcelain"]).trim(), "");
    let again = w.call(commit("a/T-1", "task/T-1", "more")).await;
    assert_eq!((&again["committed"], &again["left_out"]), (&json!(false), &json!([])), "{again}");
}

/// One review in ten sent work back for such files, and each time all of it was read again.
#[tokio::test]
async fn what_a_build_or_a_test_run_leaves_behind_stays_out() {
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    let a = w.ctx.cwd.join("a/T-1");
    let put = |path: &str, bytes: &[u8]| {
        std::fs::create_dir_all(a.join(path).parent().unwrap()).unwrap();
        std::fs::write(a.join(path), bytes).unwrap();
    };
    let program = [left_out::tests::elf(2, 1), vec![0; 2 << 20]].concat();
    // An earlier commit of the branch took some along.
    put("src/__pycache__/a.cpython-313.pyc", b"x");
    put("agent/target/CACHEDIR.TAG", b"Signature: 8a477f597d28d172789f06886806bc55");
    put("agent/target/debug/app", &program);
    local::git(&a, &["add", "--all"]);
    local::git(&a, &["commit", "--quiet", "-m", "everything"]);
    put("src/a.py", b"print()\n");
    put("src/a.py.orig", b"print(1)\n");
    put("src/__pycache__/b.cpython-313.pyc", b"x");
    put("agent/target/debug/other", &program);
    put("cmd/tool/tool", &program);
    put("tests/sample.elf", &left_out::tests::elf(2, 1));

    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!(done["files"], json!(["src/a.py", "tests/sample.elf"]), "{done}");
    let named = json!([{"path": "cmd/tool/tool", "bytes": program.len(), "built": true}]);
    assert_eq!((&done["too_big"], &done["too_big_count"]), (&named, &json!(1)), "{done}");
    assert_eq!(local::git(&a, &["status", "--porcelain"]).trim(), "", "nothing is left to commit");
    assert!(a.join("agent/target/debug/app").is_file() && a.join("src/a.py.orig").is_file(), "they stay");

    // The project says that it wants two of them.
    put(".gitignore", b"!tool\n!*.orig\n");
    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!(
        done["files"],
        json!([".gitignore", "cmd/tool/tool", "src/a.py", "src/a.py.orig", "tests/sample.elf"]),
        "{done}"
    );
    assert_eq!(done["too_big"], json!([]), "{done}");
}

#[tokio::test]
async fn a_dump_that_main_has_stays() {
    let w = local::world();
    w.call(checkout("b/T-2", "task/T-2")).await;
    let b = w.ctx.cwd.join("b/T-2");
    std::fs::write(b.join("sample.dump"), left_out::tests::elf(4, 1)).unwrap();
    local::git(&b, &["add", "sample.dump"]);
    local::git(&b, &["commit", "--quiet", "-m", "a dump to test the reader with"]);
    w.set_main(&{
        local::git(&b, &["push", "--quiet", "origin", "HEAD:refs/heads/task/T-2"]);
        local::git(&b, &["rev-parse", "HEAD"])
    });
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.write("a/T-1/a.txt", "a\n");
    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!((&done["left_out"], &done["files"]), (&json!([]), &json!(["a.txt"])), "{done}");
}

/// Makes `path` a file of `bytes` bytes, which take no room on most disks.
fn sized(path: &Path, bytes: u64) {
    std::fs::File::create(path).unwrap().set_len(bytes).unwrap();
}

#[tokio::test]
async fn a_commit_leaves_large_files_out_names_them_and_takes_the_small_ones() {
    const OVER: u64 = left_out::MAX_FILE_BYTES + 1;
    let w = local::world();
    w.call(checkout("a/T-1", "task/T-1")).await;
    let a = w.ctx.cwd.join("a/T-1");
    // All that changed is too large.
    std::fs::create_dir(a.join("db")).unwrap();
    sized(&a.join("db/scan [1].db"), OVER);
    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    let named = json!([{"path": "db/scan [1].db", "bytes": OVER}]);
    assert_eq!((&done["committed"], &done["files"], &done["too_big"]), (&json!(false), &json!([]), &named));
    assert_eq!((&done["too_big_count"], &done["max_file_bytes"]), (&json!(1), &json!(20 << 20)));

    // The largest that may go in does, and the other is named again. It is no uncommitted
    // change, so the checkout can be cleared away.
    sized(&a.join("fits.bin"), OVER - 1);
    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!((&done["files"], &done["too_big"], &done["left_out"]), (&json!(["fits.bin"]), &named, &json!([])));
    assert!(a.join("db/scan [1].db").is_file());
    assert_eq!(local::git(&a, &["status", "--porcelain"]), "");

    // A small sample in its place goes in.
    w.write("a/T-1/db/scan [1].db", "a sample\n");
    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!((&done["files"], &done["too_big"]), (&json!(["db/scan [1].db", "fits.bin"]), &json!([])), "{done}");
}

#[tokio::test]
async fn a_large_file_that_git_has_is_left_as_it_is_there_once_it_changes() {
    const OVER: u64 = left_out::MAX_FILE_BYTES + 1;
    let w = local::world();
    w.call(checkout("b/T-2", "task/T-2")).await;
    let b = w.ctx.cwd.join("b/T-2");
    sized(&b.join("data.bin"), OVER);
    local::git(&b, &["add", "."]);
    local::git(&b, &["commit", "--quiet", "-m", "data the project has"]);
    local::git(&b, &["push", "--quiet", "origin", "HEAD:refs/heads/main"]);
    w.call(checkout("a/T-1", "task/T-1")).await;
    w.write("a/T-1/a.txt", "a\n");
    let done = w.call(commit("a/T-1", "task/T-1", "work")).await;
    assert_eq!((&done["files"], &done["too_big"], &done["clean"]), (&json!(["a.txt"]), &json!([]), &json!(true)));

    sized(&w.ctx.cwd.join("a/T-1/data.bin"), OVER + 1);
    // One that grew too large.
    sized(&w.ctx.cwd.join("a/T-1/a.txt"), OVER);
    // One that the project says it wants, which outweighs what the checkout ignores.
    w.write("a/T-1/.gitignore", "*.db\n!wanted.db\n");
    sized(&w.ctx.cwd.join("a/T-1/wanted.db"), OVER + 2);
    let done = w.call(commit("a/T-1", "task/T-1", "more")).await;
    let named = json!([{"path": "wanted.db", "bytes": OVER + 2}, {"path": "data.bin", "bytes": OVER + 1},
                       {"path": "a.txt", "bytes": OVER}]);
    assert_eq!((&done["files"], &done["too_big"]), (&json!([".gitignore", "a.txt"]), &named), "{done}");
    assert_eq!(local::git(&w.remote, &["show", "task/T-1:a.txt"]), "a");
    // Back as it was, there is nothing to name.
    sized(&w.ctx.cwd.join("a/T-1/data.bin"), OVER);
    w.write("a/T-1/a.txt", "a\n");
    std::fs::remove_file(w.ctx.cwd.join("a/T-1/wanted.db")).unwrap();
    let done = w.call(commit("a/T-1", "task/T-1", "more")).await;
    assert_eq!((&done["committed"], &done["too_big"], &done["clean"]), (&json!(false), &json!([]), &json!(true)));
}
