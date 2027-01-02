//! What is still needed is named, and nothing else.

use crate::testing::store;
use crate::{AttemptCarry, NewTask, TaskData};

fn task(key: &str) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: key.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    }
}

#[tokio::test]
async fn an_attempts_folders_are_needed_while_it_is_at_work() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a")]).await.unwrap().unwrap();
    let gate = s.gate_enter(run, "T-001").await.unwrap();
    assert!(!s.checkouts_in_use().await.unwrap().needs("gate-attempts/p/1.1.a"));
    let no = s.gate_attempt_next_no(gate).await.unwrap();
    let own = format!("gate-attempts/p/{gate}.{no}.a");
    let a = s
        .claim_gate_attempt(gate, no, 0, "w-01", &own, "gate/b", "fp", "", AttemptCarry::default())
        .await
        .unwrap()
        .unwrap();
    let used = s.checkouts_in_use().await.unwrap();
    assert!(used.needs(&own));
    assert!(
        used.needs(&format!("gate-audit/p/{gate}.{no}")) && used.needs(&format!("gate-baselines/p/{gate}.{no}.0.x"))
    );
    assert!(!used.needs(&format!("gate-audit/p/{gate}.{}", no + 1)), "another attempt's");
    assert!(!used.needs(&format!("gate-audit/p/{gate}1.{no}")), "another entry's");
    assert!(!used.needs(&format!("gate-attempts/p/{gate}.{no}.b")), "one that was made before, for the same attempt");
    assert!(s.attempt_ready(a.id, &[], None, None, None, &crate::AttemptTimings::default()).await.unwrap());
    let used = s.checkouts_in_use().await.unwrap();
    assert!(!used.needs(&own) && !used.needs(&format!("gate-audit/p/{gate}.{no}")));
}

#[tokio::test]
async fn what_a_run_wrote_down_to_go_on_in_is_needed() {
    let (_d, s) = store().await;
    let main = r#"{"commit":"c","dir":"gate-main/p/1.0.abc","worker":"w-01"}"#;
    s.set_meta("main_check.1", main).await.unwrap();
    s.set_meta("critic.p", r#"{"places":[["w-01","preflight/p/critic/c0ffee-1"]],"said":"\"gate-main/p/1.0.def\""}"#)
        .await
        .unwrap();
    s.set_meta("gate.dir_clean.1", r#"[{"worker":"w-01","dir":"preflight/p/T-1/c-2","at":1}]"#).await.unwrap();
    s.set_meta("exec:plan.1", "gate-main/p/1.0.old").await.unwrap();
    let used = s.checkouts_in_use().await.unwrap();
    for dir in ["gate-main/p/1.0.abc", "preflight/p/critic/c0ffee-1", "gate-main/p/1.0.def"] {
        assert!(used.needs(dir), "{dir}");
    }
    for dir in ["preflight/p/T-1/c-2", "gate-main/p/1.0.old", "gate-main/p/1.0.ab", "gate-main", ""] {
        assert!(!used.needs(dir), "{dir}");
    }
}
