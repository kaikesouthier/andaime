use super::*;
use testing::store;

#[tokio::test]
async fn meta_survives_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("andaime.db");
    {
        let s = Store::open(&path).await.unwrap();
        s.set_meta("k", "v").await.unwrap();
        s.set_meta("k", "w").await.unwrap();
        s.close().await;
    }
    let s = Store::open(&path).await.unwrap();
    assert_eq!(s.meta("k").await.unwrap().as_deref(), Some("w"));
    assert_eq!(s.meta("other").await.unwrap(), None);
}

#[tokio::test]
async fn writes_after_close_fail_and_reads_still_work() {
    let (_d, s) = store().await;
    s.set_meta("k", "v").await.unwrap();
    s.close().await;
    assert!(matches!(s.set_meta("k", "w").await, Err(StoreError::Closed)));
    assert_eq!(s.meta("k").await.unwrap().as_deref(), Some("v"));
}

#[tokio::test]
async fn many_concurrent_writes_all_commit() {
    let (_d, s) = store().await;
    let writes: Vec<_> = (0..500)
        .map(|i| {
            let s = s.clone();
            tokio::spawn(async move { s.set_meta(&format!("k{i}"), &i.to_string()).await })
        })
        .collect();
    for w in writes {
        w.await.unwrap().unwrap();
    }
    for i in [0, 250, 499] {
        assert_eq!(s.meta(&format!("k{i}")).await.unwrap(), Some(i.to_string()));
    }
}

#[tokio::test]
async fn a_failing_write_does_not_spoil_its_batch() {
    let (_d, s) = store().await;
    let bad = s.db.write(|c| {
        c.execute("INSERT INTO meta (key, value) VALUES ('a', '1')", []).ctx("insert")?;
        c.execute("INSERT INTO nowhere VALUES (1)", []).ctx("insert into a missing table").map(drop)
    });
    let (bad, good) = tokio::join!(bad, s.set_meta("b", "2"));
    assert!(matches!(bad, Err(StoreError::Sqlite { what: "insert into a missing table", .. })));
    good.unwrap();
    assert_eq!(s.meta("a").await.unwrap(), None, "the failed job is rolled back as a whole");
    assert_eq!(s.meta("b").await.unwrap().as_deref(), Some("2"));
}

#[test]
fn text_enums_round_trip_through_text_and_serde() {
    for state in [ExecState::Queued, ExecState::Sent, ExecState::Done, ExecState::Failed] {
        assert_eq!(state.as_str().parse::<ExecState>().unwrap(), state);
        assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
    }
    for state in [WorkerState::Online, WorkerState::Offline, WorkerState::Draining, WorkerState::Drained] {
        assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
    }
    for origin in [AgentOrigin::Configured, AgentOrigin::Extra, AgentOrigin::Owner] {
        assert_eq!(origin.as_str().parse::<AgentOrigin>().unwrap(), origin);
        assert_eq!(serde_json::to_value(origin).unwrap(), origin.as_str());
    }
    assert!("nope".parse::<Level>().is_err());
    assert!("pool".parse::<AgentOrigin>().is_err());
}

#[test]
fn role_and_audit_enums_round_trip_and_reject_unknown_text() {
    for role in GlobalRole::ALL {
        assert_eq!(role.as_str().parse::<GlobalRole>().unwrap(), role);
        assert_eq!(serde_json::to_value(role).unwrap(), role.as_str());
    }
    for role in ProjectRole::ALL {
        assert_eq!(role.as_str().parse::<ProjectRole>().unwrap(), role);
        assert_eq!(serde_json::to_value(role).unwrap(), role.as_str());
    }
    for state in [ProjectState::Active, ProjectState::Paused, ProjectState::Archived] {
        assert_eq!(state.as_str().parse::<ProjectState>().unwrap(), state);
    }
    for status in [UserStatus::Active, UserStatus::Invited, UserStatus::Disabled] {
        assert_eq!(status.as_str().parse::<UserStatus>().unwrap(), status);
    }
    for kind in [AuditActorKind::User, AuditActorKind::System, AuditActorKind::Anonymous] {
        assert_eq!(kind.as_str().parse::<AuditActorKind>().unwrap(), kind);
    }
    for outcome in [AuditOutcome::Ok, AuditOutcome::Denied, AuditOutcome::Failed] {
        assert_eq!(outcome.as_str().parse::<AuditOutcome>().unwrap(), outcome);
    }
    assert!("superuser".parse::<GlobalRole>().is_err());
    assert!("maintainer".parse::<ProjectRole>().is_err());
}

#[test]
fn constant_time_equality_is_equality() {
    assert!(eq_constant_time("abc", "abc"));
    assert!(!eq_constant_time("abc", "abd"));
    assert!(!eq_constant_time("abc", "abcd"));
}
