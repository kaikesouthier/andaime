//! What the owner reads of the workers and their updates.

use super::*;

#[test]
fn a_rekey_says_whether_the_worker_switched() {
    let done = rekey_message("w-02", &Rekeyed { switched: true, fingerprint: "ab12".into() });
    assert!(done.contains("now uses a new key") && done.contains("ab12"), "{done}");
    let waiting = rekey_message("w-02", &Rekeyed { switched: false, fingerprint: "cd34".into() });
    assert!(waiting.contains("has not switched yet") && waiting.contains("cd34"), "{waiting}");
}

#[test]
fn the_workers_table_marks_live_and_revoked_workers() {
    let list: WorkerList = serde_json::from_value(json!({
        "enrolled": [
            {"id": "w-01", "name": "a", "state": "offline", "address": null, "revoked": false,
             "capabilities": {"os": "linux", "arch": "x86_64", "cpus": 4, "memory_mb": 8000, "isolation": "vm"}},
            {"id": "w-02", "name": "b", "state": "offline", "address": null, "revoked": true, "capabilities": null}
        ],
        "live": [{"id": "w-01"}]
    }))
    .unwrap();
    let table = workers_table(&list);
    assert!(table.contains("w-01   a                    online"), "{table}");
    assert!(table.contains("4 cores · 8000 MB · vm"), "{table}");
    assert!(table.contains("revoked"), "{table}");
}

#[test]
fn an_update_is_told_change_by_change_as_plain_text() {
    let rollout = |state: &str, ended: Option<i64>, workers: Value| -> Rollout {
        serde_json::from_value(json!({
            "id": "000001", "state": state, "version": "0.2.0", "commit": "7ca4855", "build": 5,
            "sha256": "ab", "started_at": 1, "ended_at": ended, "workers": workers
        }))
        .unwrap()
    };
    let worker = |id: &str, state: &str, text: &str| json!({"id": id, "state": state, "text": text});
    let start = rollout("running", None, json!([worker("a", "waiting", ""), worker("b", "waiting", "")]));
    assert!(rollout_news(None, &start).is_empty());
    let next = rollout("running", None, json!([worker("a", "updating", "Downloading"), worker("b", "waiting", "")]));
    assert_eq!(rollout_news(Some(&start), &next), ["a: Downloading"]);
    assert!(rollout_news(Some(&next), &next).is_empty());
    let failed = json!([worker("a", "failed", "undone:\n\u{1b}[2Jno"), worker("b", "skipped", "Not updated")]);
    let end = rollout("failed", Some(2), failed);
    assert_eq!(
        rollout_news(Some(&next), &end),
        ["a: undone: [2Jno", "b: Not updated", "The update failed. No other worker is updated."]
    );
    let done = rollout("done", Some(2), json!([worker("a", "done", "Runs it")]));
    assert_eq!(rollout_news(None, &done), ["a: Runs it", "The update is done."]);
}
