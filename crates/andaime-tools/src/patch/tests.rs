//! All changes of a call are made, or none.

use super::prepare::{PreparedKind, PreparedOp};
use super::write::apply_prepared;
use super::*;
use crate::OutputLimits;
use crate::diff::{LineStats, line_stats};
use crate::testutil::{ctx_in, ctx_with, run, run_err, run_ok};
use std::fs;
use std::path::Path;

fn write(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap()
}

#[tokio::test]
async fn structured_changes_write_edit_move_and_delete_together() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "src/a.py", "x = 1\ny = 2\n");
    write(dir.path(), "old.txt", "gone\n");
    write(dir.path(), "trash.txt", "bye\n");
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok(
        "apply_patch",
        json!({
            "changes": [
                {"op": "write", "path": "docs/new.md", "content": "# Notes\nbody\n"},
                {"op": "edit", "path": "src/a.py", "old_string": "x = 1", "new_string": "x = 10"},
                {"op": "move", "path": "old.txt", "to": "archive/old.txt"},
                {"op": "delete", "path": "trash.txt"}
            ]
        }),
        &ctx,
    )
    .await;
    assert!(!dir.path().join("old.txt").exists());
    assert_eq!(read(dir.path(), "archive/old.txt"), "gone\n");
    assert_eq!(read(dir.path(), "docs/new.md"), "# Notes\nbody\n");
    assert_eq!(read(dir.path(), "src/a.py"), "x = 10\ny = 2\n");
    assert!(!dir.path().join("trash.txt").exists());
    assert!(out.content.starts_with("Applied 4 changes:"), "{}", out.content);
    assert!(out.content.contains("created docs/new.md (+2 -0)"), "{}", out.content);
    assert!(out.content.contains("edited src/a.py (+1 -1)"), "{}", out.content);
    assert!(out.content.contains("moved old.txt -> archive/old.txt (+0 -0)"), "{}", out.content);
    assert!(out.content.contains("deleted trash.txt (+0 -1)"), "{}", out.content);
    assert_eq!(out.metadata["count"], 4);
    assert_eq!(out.metadata["added"], 3);
    assert_eq!(out.metadata["removed"], 2);
}

#[tokio::test]
async fn dry_run_validates_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "f.txt", "one\n");
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok(
        "apply_patch",
        json!({"dry_run": true, "changes": [
            {"op": "write", "path": "new.txt", "content": "two\n"},
            {"op": "edit", "path": "f.txt", "old_string": "one", "new_string": "ONE"}
        ]}),
        &ctx,
    )
    .await;
    assert!(out.content.starts_with("Dry run: would apply 2 changes:"), "{}", out.content);
    assert_eq!(out.metadata["dry_run"], true);
    assert!(!dir.path().exists() || !dir.path().join("new.txt").exists());
    assert_eq!(read(dir.path(), "f.txt"), "one\n");
}

#[tokio::test]
async fn invalid_changes_are_refused_before_anything_is_written() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "f.txt", "one\n");
    let ctx = ctx_in(dir.path(), &["secret"]);
    let msg = run_err(
        "apply_patch",
        json!({"changes": [
            {"op": "write", "path": "ok.txt", "content": "new\n"},
            {"op": "edit", "path": "f.txt", "old_string": "missing", "new_string": "x"}
        ]}),
        &ctx,
    )
    .await;
    assert!(msg.contains("old_string was not found"), "{msg}");
    assert!(!dir.path().join("ok.txt").exists(), "the first file was not written");
    assert_eq!(read(dir.path(), "f.txt"), "one\n");
    for (bad, want) in [
        (json!({"changes": [{"op": "edit", "path": "f.txt", "old_string": "one", "new_string": "one"}]}), "the same"),
        (json!({"changes": [{"op": "write", "path": "f.txt"}]}), "needs `content`"),
        (json!({"changes": [{"op": "delete", "path": "f.txt", "content": "x"}]}), "does not go with"),
        (json!({"changes": [{"op": "move", "path": "f.txt"}]}), "needs `to`"),
        (json!({"changes": []}), "empty"),
        (json!({"changes": [{"op": "write", "path": "secret/x", "content": "x"}]}), "may not access"),
        (
            json!({"changes": [{"op": "write", "path": "f.txt", "content": "a"}, {"op": "delete", "path": "f.txt"}]}),
            "more than once",
        ),
        (json!({"diff": "--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-one\n+ONE\n", "changes": []}), "exactly one"),
        (json!({"content": "x"}), "unknown field"),
    ] {
        let msg = run_err("apply_patch", bad, &ctx).await;
        assert!(msg.contains(want), "missing {want:?} in {msg}");
    }
    assert_eq!(read(dir.path(), "f.txt"), "one\n");
}

#[tokio::test]
async fn several_edits_of_one_file_are_applied_in_their_order() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "one\ntwo\nthree\n").unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let edit =
        |path: &str, old: &str, new: &str| json!({"op": "edit", "path": path, "old_string": old, "new_string": new});
    let changes = json!({"changes": [
        edit("f.txt", "one", "1"),
        {"op": "write", "path": "new.txt", "content": "a b\n"},
        edit("./f.txt", "1\ntwo", "1\n2"),
        edit("new.txt", "b", "c"),
    ]});
    run_ok("apply_patch", changes, &ctx).await;
    assert_eq!((read(dir.path(), "f.txt"), read(dir.path(), "new.txt")), ("1\n2\nthree\n".into(), "a c\n".into()));
    // One that does not fit leaves the file as it was.
    let changes = json!({"changes": [edit("f.txt", "three", "3"), edit("f.txt", "three", "4")]});
    let msg = run_err("apply_patch", changes, &ctx).await;
    assert!(msg.contains("was not found in f.txt"), "{msg}");
    assert_eq!(read(dir.path(), "f.txt"), "1\n2\nthree\n");
}

#[tokio::test]
async fn unified_diff_updates_creates_deletes_and_renames() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "src/a.txt", "one\ntwo\nthree\n");
    write(dir.path(), "gone.txt", "bye\n");
    write(dir.path(), "old.txt", "moved\n");
    let diff = "\
diff --git a/src/a.txt b/src/a.txt
--- a/src/a.txt
+++ b/src/a.txt
@@ -1,3 +1,3 @@
 one
-two
+TWO
 three
diff --git a/added.txt b/added.txt
new file mode 100644
--- /dev/null
+++ b/added.txt
@@ -0,0 +1,2 @@
+hello
+world
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old.txt b/new.txt
similarity index 100%
rename from old.txt
rename to new.txt
";
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
    assert_eq!(read(dir.path(), "src/a.txt"), "one\nTWO\nthree\n");
    assert_eq!(read(dir.path(), "added.txt"), "hello\nworld\n");
    assert!(!dir.path().join("gone.txt").exists());
    assert!(!dir.path().join("old.txt").exists());
    assert_eq!(read(dir.path(), "new.txt"), "moved\n");
    assert!(out.content.contains("edited src/a.txt (+1 -1)"), "{}", out.content);
    assert!(out.content.contains("created added.txt (+2 -0)"), "{}", out.content);
    assert!(out.content.contains("deleted gone.txt (+0 -1)"), "{}", out.content);
    assert!(out.content.contains("moved old.txt -> new.txt"), "{}", out.content);
}

#[tokio::test]
async fn unified_diff_is_strict_about_context_and_hunk_headers() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "f.txt", "one\ntwo\nthree\n");
    let ctx = ctx_in(dir.path(), &[]);
    let bad_context = "--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n-one\n+ONE\n+extra\n WRONG\n";
    let msg = run_err("apply_patch", json!({"diff": bad_context}), &ctx).await;
    assert!(msg.contains("does not match") || msg.contains("more context"), "{msg}");
    let bad_count = "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n";
    let msg = run_err("apply_patch", json!({"diff": bad_count}), &ctx).await;
    assert!(msg.contains("hunk ends before its declared line counts"), "{msg}");
    let bad_header = "--- a/f.txt\n+++ b/f.txt\n@@ -1,1 +1,1\n-one\n+ONE\n";
    let msg = run_err("apply_patch", json!({"diff": bad_header}), &ctx).await;
    assert!(msg.contains("hunk header"), "{msg}");
    let garbage = "this is not a diff";
    let msg = run_err("apply_patch", json!({"diff": garbage}), &ctx).await;
    assert!(msg.contains("unrecognized diff line"), "{msg}");
    assert_eq!(read(dir.path(), "f.txt"), "one\ntwo\nthree\n");
}

#[tokio::test]
async fn unified_diff_handles_crlf_and_missing_final_newline() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "win.txt", "a\r\nb\r\n");
    write(dir.path(), "nonl.txt", "x\ny");
    let diff = "\
--- a/win.txt
+++ b/win.txt
@@ -1,2 +1,2 @@
 a
-b
+B
--- a/nonl.txt
+++ b/nonl.txt
@@ -1,2 +1,2 @@
 x
-y
\\ No newline at end of file
+z
\\ No newline at end of file
";
    let ctx = ctx_in(dir.path(), &[]);
    run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
    assert_eq!(read(dir.path(), "win.txt"), "a\r\nB\r\n");
    assert_eq!(read(dir.path(), "nonl.txt"), "x\nz");
}

#[tokio::test]
async fn unified_diff_preserves_each_lines_ending_and_derives_the_final_newline() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "mixed.txt", "a\r\nb\nc\r\n");
    write(dir.path(), "nonl.txt", "x\ny");
    let diff = "\
--- a/mixed.txt
+++ b/mixed.txt
@@ -1,3 +1,3 @@
 a
-b
+B
 c
--- a/nonl.txt
+++ b/nonl.txt
@@ -1,2 +1,1 @@
 x
-y
\\ No newline at end of file
";
    let ctx = ctx_in(dir.path(), &[]);
    run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
    assert_eq!(read(dir.path(), "mixed.txt"), "a\r\nB\nc\r\n");
    assert_eq!(read(dir.path(), "nonl.txt"), "x\n");
}

#[tokio::test]
async fn unified_diff_appending_after_an_unterminated_last_line_keeps_lines_apart() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "context.txt", "abc");
    write(dir.path(), "insert.txt", "abc");
    write(dir.path(), "win.txt", "a\r\nb");
    write(dir.path(), "keep.txt", "abc");
    write(dir.path(), "newline.txt", "abc");
    write(dir.path(), "insert_newline.txt", "abc");
    let diff = "\
--- a/context.txt
+++ b/context.txt
@@ -1 +1,2 @@
 abc
+def
--- a/insert.txt
+++ b/insert.txt
@@ -1,0 +2,1 @@
+def
--- a/win.txt
+++ b/win.txt
@@ -1,2 +1,3 @@
 a
 b
+c
--- a/keep.txt
+++ b/keep.txt
@@ -0,0 +1 @@
+zero
--- a/newline.txt
+++ b/newline.txt
@@ -1 +1,2 @@
 abc
+def
\\ No newline at end of file
--- a/insert_newline.txt
+++ b/insert_newline.txt
@@ -1,0 +2,1 @@
+def
\\ No newline at end of file
";
    let ctx = ctx_in(dir.path(), &[]);
    run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
    assert_eq!(read(dir.path(), "context.txt"), "abc\ndef\n");
    assert_eq!(read(dir.path(), "insert.txt"), "abc\ndef\n");
    assert_eq!(read(dir.path(), "win.txt"), "a\r\nb\r\nc\r\n");
    assert_eq!(read(dir.path(), "keep.txt"), "zero\nabc");
    assert_eq!(read(dir.path(), "newline.txt"), "abc\ndef");
    assert_eq!(read(dir.path(), "insert_newline.txt"), "abc\ndef");
}

#[tokio::test]
async fn unified_diff_no_newline_marker_after_a_removed_line_keeps_the_new_final_newline() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "replaced.txt", "a\nb");
    let diff = "\
--- a/replaced.txt
+++ b/replaced.txt
@@ -2 +2,2 @@
-b
\\ No newline at end of file
+B
+C
";
    let ctx = ctx_in(dir.path(), &[]);
    run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
    assert_eq!(read(dir.path(), "replaced.txt"), "a\nB\nC\n");
}

#[tokio::test]
async fn write_refuses_read_only_files_like_the_other_operations() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "ro.txt", "keep\n");
    let path = dir.path().join("ro.txt");
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let msg =
        run_err("apply_patch", json!({"changes": [{"op": "write", "path": "ro.txt", "content": "new\n"}]}), &ctx).await;
    assert!(msg.contains("is read-only"), "{msg}");
    assert_eq!(read(dir.path(), "ro.txt"), "keep\n");
    make_writable(&path);
}

/// Lets the temporary directory clean up on every platform.
#[expect(clippy::permissions_set_readonly_false, reason = "a test file, made writable again to be deleted")]
fn make_writable(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
}

#[tokio::test]
async fn unified_diff_inserts_at_the_start_and_handles_empty_context_lines() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "f.txt", "one\ntwo\n");
    let diff = "--- a/f.txt\n+++ b/f.txt\n@@ -0,0 +1 @@\n+zero\n@@ -1,3 +2,4 @@\n one\n \n+extra\n two\n";
    // The file has no blank second line: strict matching refuses it.
    let ctx = ctx_in(dir.path(), &[]);
    let msg = run_err("apply_patch", json!({"diff": diff}), &ctx).await;
    assert!(msg.contains("does not match"), "{msg}");
    write(dir.path(), "f.txt", "one\n\ntwo\n");
    run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
    assert_eq!(read(dir.path(), "f.txt"), "zero\none\n\nextra\ntwo\n");
}

#[tokio::test]
async fn a_failed_apply_rolls_back_files_already_changed() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "keep.txt", "original\n");
    write(dir.path(), "blocker", "not a directory\n");
    let ctx = ctx_in(dir.path(), &[]);
    let guard = Arc::clone(&ctx.guard);
    let good = PreparedOp {
        kind: PreparedKind::Write,
        path: ctx.cwd.join("keep.txt"),
        shown: "keep.txt".into(),
        target: None,
        bytes: b"changed\n".to_vec(),
        original: Some(b"original\n".to_vec()),
        permissions: Some(fs::metadata(dir.path().join("keep.txt")).unwrap().permissions()),
        existed: true,
        stats: LineStats { added: 1, removed: 1 },
    };
    let bad = PreparedOp {
        kind: PreparedKind::Write,
        path: ctx.cwd.join("blocker").join("child.txt"),
        shown: "blocker/child.txt".into(),
        target: None,
        bytes: b"x".to_vec(),
        original: None,
        permissions: None,
        existed: false,
        stats: LineStats { added: 1, removed: 0 },
    };
    let err = apply_prepared(&guard, &[good, bad]).unwrap_err();
    assert!(err.contains("rolled back"), "{err}");
    assert_eq!(read(dir.path(), "keep.txt"), "original\n");
}

#[tokio::test]
async fn a_failed_delete_or_create_restores_earlier_changes_in_a_real_call() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "gone.txt", "gone\n");
    write(dir.path(), "blocker", "file\n");
    let ctx = ctx_in(dir.path(), &[]);
    let msg = run_err(
        "apply_patch",
        json!({"changes": [
            {"op": "delete", "path": "gone.txt"},
            {"op": "write", "path": "blocker/child.txt", "content": "x"}
        ]}),
        &ctx,
    )
    .await;
    assert!(msg.contains("blocker/child.txt") || msg.contains("not a directory"), "{msg}");
    assert_eq!(read(dir.path(), "gone.txt"), "gone\n");
}

#[tokio::test]
async fn moves_refuse_an_existing_destination_and_delete_refuses_directories() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "a\n");
    write(dir.path(), "b.txt", "b\n");
    fs::create_dir(dir.path().join("sub")).unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let msg = run_err("apply_patch", json!({"changes": [{"op": "move", "path": "a.txt", "to": "b.txt"}]}), &ctx).await;
    assert!(msg.contains("already exists"), "{msg}");
    let msg = run_err("apply_patch", json!({"changes": [{"op": "delete", "path": "sub"}]}), &ctx).await;
    assert!(msg.contains("is a directory"), "{msg}");
    assert_eq!(read(dir.path(), "a.txt"), "a\n");
    assert_eq!(read(dir.path(), "b.txt"), "b\n");
}

#[tokio::test]
async fn input_over_the_size_limit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let big = "x".repeat(MAX_PATCH_BYTES + 1);
    let out = run("apply_patch", json!({"changes": [{"op": "write", "path": "f", "content": big}]}), &ctx).await;
    assert!(out.is_error && out.content.contains("larger than"), "{}", out.content);
}

#[test]
fn patch_target_paths_reads_structured_changes_and_diffs() {
    let paths = patch_target_paths(&json!({"changes": [
        {"op": "write", "path": "src/a.rs", "content": "x"},
        {"op": "move", "path": "old/name.rs", "to": "new/name.rs"},
        {"op": "delete", "path": "gone.txt"}
    ]}))
    .unwrap();
    assert_eq!(paths, ["src/a.rs", "old/name.rs", "new/name.rs", "gone.txt"]);
    let diff = "diff --git a/old.txt b/new.txt\nrename from old.txt\nrename to new.txt\n";
    assert_eq!(patch_target_paths(&json!({"diff": diff})).unwrap(), ["old.txt", "new.txt"]);
    let diff = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hi\n--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n";
    assert_eq!(patch_target_paths(&json!({"diff": diff})).unwrap(), ["new.txt", "gone.txt"]);
    let err = patch_target_paths(&json!({"changes": []})).unwrap_err();
    assert!(err.contains("empty"), "{err}");
    let err = patch_target_paths(&json!({"changes": [{"op": "write", "path": "x"}]})).unwrap_err();
    assert!(err.contains("content"), "{err}");
    assert!(patch_target_paths(&json!({"changes": [], "diff": "x"})).is_err());
    assert!(patch_target_paths(&json!({"diff": "nonsense"})).is_err());
}

#[tokio::test]
async fn line_stats_large_write_and_crlf_edit_report_counts() {
    let stats = line_stats(Some("a\r\nb\r\n"), Some("a\r\nc\r\nd\r\n"));
    assert_eq!(stats, LineStats { added: 2, removed: 1 });
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "f", "a\r\nb\r\n");
    let ctx = ctx_in(dir.path(), &[]);
    let out = run(
        "apply_patch",
        json!({"changes": [{"op": "edit", "path": "f", "old_string": "b", "new_string": "B"}]}),
        &ctx,
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.metadata["files"][0]["added"], 1);
    assert_eq!(out.metadata["files"][0]["removed"], 1);
}

#[tokio::test]
async fn a_tight_output_limit_still_cuts_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_with(dir.path(), OutputLimits { max_bytes: 60, ..OutputLimits::default() });
    let out = run(
        "apply_patch",
        json!({"dry_run": true, "changes": [{"op": "write", "path": "a-very-long-name.txt", "content": "x"}]}),
        &ctx,
    )
    .await;
    assert!(out.truncated && out.content.len() <= 60, "{}", out.content);
}
