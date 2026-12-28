//! An audit finding: `edit` with `replace_all` caps its input (32 MiB) but not its output. One call
//! multiplies the file by `len(new_string)`: a 32 MiB file of one byte repeated and a 1 MiB
//! `new_string` ask for 32 TiB in memory, and the worker process dies on the allocation.
//! This test stays small and safe: 256 KiB in, a 64 MiB file out (twice the edit limit).
//! A regression test: the edit is refused and the file is left as it was.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use andaime_tools::{PathGuard, Registry, ToolCtx};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn replace_all_cannot_write_past_the_edit_limit() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("f.txt"), "a".repeat(256 * 1024)).unwrap();
    let ctx = ToolCtx::new(work.clone(), Arc::new(PathGuard::new(vec![dir.path().join("data")])));
    let out = Registry::standard()
        .run(
            "edit",
            json!({"path": "f.txt", "old_string": "a", "new_string": "b".repeat(256), "replace_all": true}),
            &ctx,
        )
        .await;
    let size = std::fs::metadata(work.join("f.txt")).unwrap().len();
    assert!(out.is_error, "the edit is refused");
    assert_eq!(size, 256 * 1024, "the file is unchanged");
}
