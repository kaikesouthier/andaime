//! A failed call says whose fault it is.

use super::*;
use crate::repo::tests::{checkout, corrupt_reflog, local};
use andaime_tools::Tool;
use serde_json::Value;

#[test]
fn a_failed_way_to_the_controller_is_not_the_workers_fault() {
    for text in [
        "git fetch failed: fatal: unable to access 'https://controller:7301/andaime/git/demo.git/'",
        "git fetch failed: error: RPC failed; curl 56 Recv failure: Connection reset by peer",
        "cannot resolve controller.example: failed to lookup address information",
    ] {
        let out = repo_error(text);
        assert_eq!(out.metadata["code"], "network_error", "{text}");
        assert_eq!(out.metadata["worker_fault"], false, "{text}");
    }
    assert_eq!(repo_error("cannot write agents/a: input/output error").metadata["worker_fault"], true);
}

#[tokio::test]
async fn repo_errors_carry_typed_metadata_and_checkout_status_reports_problems() {
    let w = local::world();
    let out = w.tool.run(json!({"action": "verify_checkout", "dir": "agents/a/T-404"}), &w.ctx).await;
    assert!(out.is_error, "{}", out.content);
    assert_eq!(out.metadata["code"], "checkout_missing", "{}", out.content);
    assert_eq!(out.metadata["worker_fault"], false);

    w.call(checkout("agents/a/T-1", "task/T-1")).await;
    corrupt_reflog(&w, "agents/a/T-1");
    let out = w.tool.run(json!({"action": "verify_checkout", "dir": "agents/a/T-1"}), &w.ctx).await;
    assert!(out.is_error && out.content.contains("reflog"), "{}", out.content);
    assert_eq!(out.metadata["code"], "git_unreadable");
    assert_eq!(out.metadata["worker_fault"], true);

    let out = w.tool.run(json!({"action": "checkout_status", "dir": "agents/a/T-1"}), &w.ctx).await;
    assert!(!out.is_error, "{}", out.content);
    let status: Value = serde_json::from_str(&out.content).unwrap();
    assert!(status["problem"].as_str().unwrap().contains("reflog"), "{status}");

    let bad = w.tool.run(json!({"action": "checkout_status", "dir": "../up"}), &w.ctx).await;
    assert!(bad.is_error);
    assert_eq!(bad.metadata["code"], "bad_input", "{}", bad.metadata);
}
