use super::*;
use crate::testutil::{ctx_in, ctx_with, run_err, run_ok};

/// A small project: two sources, an ignored build directory, a hidden file, a binary file.
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for d in ["src", "target", "data"] {
        std::fs::create_dir(root.join(d)).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {\n    helper();\n}\n\nfn helper() {}\n").unwrap();
    std::fs::write(root.join("src/lib.rs"), "// Helper functions\npub fn util() {}\n").unwrap();
    std::fs::write(root.join("target/gen.rs"), "fn helper() {}\n").unwrap();
    std::fs::write(root.join(".hidden.rs"), "fn helper() {}\n").unwrap();
    std::fs::write(root.join("data/secret.rs"), "fn helper() {}\n").unwrap();
    std::fs::write(root.join("blob.bin"), b"helper\0\x01\x02").unwrap();
    dir
}

#[tokio::test]
async fn files_mode_lists_matching_files_and_skips_ignored_hidden_binary_and_forbidden_ones() {
    let dir = project();
    let ctx = ctx_in(dir.path(), &["data"]);
    let out = run_ok("grep", json!({"pattern": "helper"}), &ctx).await;
    assert_eq!(out.content, "src/main.rs");
    assert_eq!(out.metadata["files"], 1);
    assert!(!out.truncated);
    let out = run_ok("grep", json!({"pattern": "helper", "case_insensitive": true}), &ctx).await;
    assert_eq!(out.content, "src/lib.rs\nsrc/main.rs");
}

#[tokio::test]
async fn content_mode_shows_numbered_lines_with_context() {
    let dir = project();
    let ctx = ctx_in(dir.path(), &["data"]);
    let out = run_ok("grep", json!({"pattern": "helper", "mode": "content"}), &ctx).await;
    assert_eq!(out.content, "src/main.rs:2:    helper();\nsrc/main.rs:5:fn helper() {}");
    assert_eq!(out.metadata["matches"], 2);
    // Adjacent groups run together, as in ripgrep.
    let out = run_ok("grep", json!({"pattern": "helper", "mode": "content", "context": 1}), &ctx).await;
    assert_eq!(
        out.content,
        "src/main.rs-1-fn main() {\nsrc/main.rs:2:    helper();\nsrc/main.rs-3-}\nsrc/main.rs-4-\nsrc/main.rs:5:fn helper() {}"
    );
}

#[tokio::test]
async fn groups_apart_and_files_are_separated_when_context_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let lines: String =
        (1..=10).map(|i| if i == 1 || i == 10 { "hit\n".to_owned() } else { format!("{i}\n") }).collect();
    std::fs::write(dir.path().join("a.txt"), &lines).unwrap();
    std::fs::write(dir.path().join("b.txt"), "hit\n").unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok("grep", json!({"pattern": "hit", "mode": "content", "context": 1}), &ctx).await;
    assert_eq!(out.content, "a.txt:1:hit\na.txt-2-2\n--\na.txt-9-9\na.txt:10:hit\n--\nb.txt:1:hit");
    let out = run_ok("grep", json!({"pattern": "hit", "mode": "content"}), &ctx).await;
    assert_eq!(out.content, "a.txt:1:hit\na.txt:10:hit\nb.txt:1:hit", "no separators without context");
}

#[tokio::test]
async fn count_mode_counts_per_file() {
    let dir = project();
    let ctx = ctx_in(dir.path(), &["data"]);
    let out = run_ok("grep", json!({"pattern": "fn", "mode": "count"}), &ctx).await;
    assert_eq!(out.content, "src/lib.rs:1\nsrc/main.rs:2");
    assert_eq!(out.metadata["matches"], 3);
}

#[tokio::test]
async fn a_folder_named_in_brackets_can_be_searched() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("app/[vmid]");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("route.ts"), "export\n").unwrap();
    std::fs::write(dir.path().join("app/other.ts"), "export\n").unwrap();
    let ctx = ctx_in(dir.path(), &[]);
    let out = run_ok("grep", json!({"pattern": "export", "glob": "app/[vmid]/*.ts"}), &ctx).await;
    assert!(out.content.contains("app/[vmid]/route.ts") && !out.content.contains("other.ts"), "{}", out.content);
}

#[tokio::test]
async fn path_and_glob_narrow_the_search() {
    let dir = project();
    std::fs::write(dir.path().join("src/notes.md"), "fn in prose\n").unwrap();
    let ctx = ctx_in(dir.path(), &["data"]);
    let out = run_ok("grep", json!({"pattern": "fn", "glob": "*.md"}), &ctx).await;
    assert_eq!(out.content, "src/notes.md");
    let out = run_ok("grep", json!({"pattern": "fn", "path": "src/lib.rs", "mode": "content"}), &ctx).await;
    assert_eq!(out.content, "src/lib.rs:2:pub fn util() {}");
    let out = run_ok("grep", json!({"pattern": "fn", "path": "target"}), &ctx).await;
    assert_eq!(out.content, "target/gen.rs", "an ignored directory can still be searched by name");
    let msg = run_err("grep", json!({"pattern": "fn", "path": "data"}), &ctx).await;
    assert!(msg.contains("may not access"), "{msg}");
}

#[tokio::test]
async fn results_are_capped() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..5 {
        std::fs::write(dir.path().join(format!("f{i}.txt")), "x\nx\n").unwrap();
    }
    let ctx = ctx_with(dir.path(), OutputLimits { max_matches: 3, ..OutputLimits::default() });
    let out = run_ok("grep", json!({"pattern": "x"}), &ctx).await;
    assert!(out.truncated);
    assert_eq!(out.content, "f0.txt\nf1.txt\nf2.txt\n[results capped at 3 files; narrow the pattern, path or glob]");
    let out = run_ok("grep", json!({"pattern": "x", "limit": 1}), &ctx).await;
    assert_eq!(out.content, "f0.txt\n[results capped at 1 files; narrow the pattern, path or glob]");
    let out = run_ok("grep", json!({"pattern": "x", "mode": "content"}), &ctx).await;
    assert!(out.truncated);
    assert_eq!(
        out.content,
        "f0.txt:1:x\nf0.txt:2:x\nf1.txt:1:x\n[results capped at 3 matching lines; narrow the pattern, path or glob]"
    );
    let ctx = ctx_with(dir.path(), OutputLimits { max_bytes: 230, ..OutputLimits::default() });
    let out = run_ok("grep", json!({"pattern": "x", "mode": "content"}), &ctx).await;
    assert!(out.truncated && out.content.len() <= 230, "{}", out.content);
    assert!(out.content.ends_with("[output limit reached; narrow the pattern, path or glob]"), "{}", out.content);
}

#[tokio::test]
async fn no_matches_and_bad_input() {
    let dir = project();
    let ctx = ctx_in(dir.path(), &["data"]);
    let out = run_ok("grep", json!({"pattern": "nothing-like-this"}), &ctx).await;
    assert_eq!(out.content, "No matches for `nothing-like-this` under the working directory.");
    assert_eq!(out.metadata["files"], 0);
    let msg = run_err("grep", json!({"pattern": "fn (?!main)"}), &ctx).await;
    assert!(msg.starts_with("invalid regular expression"), "{msg}");
    std::fs::write(dir.path().join("call.txt"), "do_it(now\n").unwrap();
    let out = run_ok("grep", json!({"pattern": "do_it(", "include": "*.txt"}), &ctx).await;
    assert!(out.content.starts_with("call.txt") && out.content.contains("as plain text"), "{}", out.content);
    let msg = run_err("grep", json!({"pattern": "fn", "glob": "{a"}), &ctx).await;
    assert!(msg.starts_with("invalid glob `{a`"), "{msg}");
    let msg = run_err("grep", json!({"pattern": "fn", "mode": "lines"}), &ctx).await;
    assert!(msg.contains("unknown variant `lines`"), "{msg}");
    let msg = run_err("grep", json!({"pattern": "fn", "path": "missing"}), &ctx).await;
    assert_eq!(msg, "missing does not exist");
}
