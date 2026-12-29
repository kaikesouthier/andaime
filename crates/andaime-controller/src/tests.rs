use super::*;
use crate::startup::colon_hex;
use crate::upkeep::{Keep, prune_once};

#[test]
fn systemd_gives_the_controller_time_to_stop() {
    let unit = include_str!("../../../deploy/andaime-controller.service");
    let secs = unit.lines().find_map(|l| l.trim().strip_prefix("TimeoutStopSec=")).unwrap();
    let allowed = Duration::from_secs(secs.parse().unwrap());
    // The rest is for the store's last writes and its close.
    assert!(LONGEST_STOP + Duration::from_secs(10) <= allowed, "{LONGEST_STOP:?} does not fit in {allowed:?}");
}

/// Outputs are only dropped when the owner chose how long to keep them.
#[tokio::test]
async fn outputs_are_kept_unless_the_owner_chose_a_limit() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let token = andaime_store::NewToken { id: "t", secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(60) };
    store.create_token(token).await.unwrap();
    let worker = andaime_store::Enrollment {
        token_id: "t".into(),
        secret: "s".into(),
        name: "vm-1".into(),
        capabilities: serde_json::json!({}),
    };
    store.enroll_worker(worker, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
    let worker_id = store.list_workers().await.unwrap().remove(0).id;
    let call = andaime_store::NewExec {
        id: Some("call".into()),
        worker_id,
        tool: "read".into(),
        input: serde_json::json!({}),
        cwd: None,
        timeout_secs: 1,
        requested_by: "owner".into(),
    };
    store.create_exec(call).await.unwrap();
    assert!(store.finish_exec("call", &andaime_core::ToolOutput::error("no such file"), 1).await.unwrap());
    tokio::time::sleep(Duration::from_millis(5)).await;

    let output = async || store.exec("call").await.unwrap().unwrap().output;
    let keep = Keep { history: 30, output: None, messages: Some(0) };
    prune_once(&store, keep).await;
    assert!(output().await.is_some(), "the default keeps it, and the agents' messages are another choice");
    prune_once(&store, Keep { output: Some(0), messages: None, ..keep }).await;
    assert!(output().await.is_none());
}

#[test]
fn fingerprints_print_as_browsers_show_them() {
    assert_eq!(colon_hex("ab12cd"), "AB:12:CD");
    assert_eq!(colon_hex(""), "");
}

#[test]
fn the_owner_token_is_made_once_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let first = owner_token(dir.path()).unwrap();
    assert!(first.len() > 64);
    assert_eq!(owner_token(dir.path()).unwrap(), first);
}
