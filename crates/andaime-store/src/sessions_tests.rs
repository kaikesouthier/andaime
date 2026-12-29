use super::*;
use crate::testing::store;
use crate::{GlobalRole, NewUser};

async fn alice(s: &Store) {
    s.create_user(NewUser {
        id: "u-alice",
        username: "alice",
        display_name: "Alice",
        email: None,
        global_role: GlobalRole::Member,
        metadata: "{}",
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_session_lives_until_deleted_or_expired() {
    let (_d, s) = store().await;
    s.create_session("cookie", Duration::from_secs(60), "token").await.unwrap();
    s.create_session("short", Duration::ZERO, "token").await.unwrap();
    assert_eq!(s.session("cookie").await.unwrap().as_deref(), Some("token"));
    assert_eq!(s.session("short").await.unwrap(), None);
    assert_eq!(s.session("other").await.unwrap(), None);
    let row = s.get_session("cookie").await.unwrap().unwrap();
    assert_eq!((row.user_id.as_str(), row.auth_level.as_str()), ("owner", "token"));
    s.delete_session("cookie").await.unwrap();
    assert_eq!(s.session("cookie").await.unwrap(), None);
}

#[tokio::test]
async fn legacy_sessions_map_to_the_owner_and_validate_as_the_owner_admin() {
    let (_d, s) = store().await;
    s.create_session("legacy", Duration::from_secs(60), "token").await.unwrap();
    assert_eq!(s.session("legacy").await.unwrap().as_deref(), Some("token"));
    let who = s.validate_session("legacy", Some(Duration::from_secs(3600))).await.unwrap().unwrap();
    assert_eq!(who.session.user_id, "owner");
    assert_eq!(who.user.id, "owner");
    assert_eq!(who.user.global_role, GlobalRole::Admin);
    assert_eq!(who.session.auth_level, "token");
}

#[tokio::test]
async fn user_sessions_validate_expire_idle_revoke_and_list() {
    let (_d, s) = store().await;
    alice(&s).await;
    s.create_session_for_user("u-alice", "c1", Duration::from_secs(60), "password", "password").await.unwrap();
    s.create_session_record(NewSession {
        user_id: "u-alice",
        cookie: "c2",
        ttl: Duration::from_secs(60),
        method: "password",
        auth_level: "password",
        label: "Laptop",
        request_id: Some("req-9"),
        user_agent: "test-agent",
    })
    .await
    .unwrap();
    let who = s.validate_session("c1", None).await.unwrap().unwrap();
    assert_eq!((who.user.id.as_str(), who.session.method.as_str()), ("u-alice", "password"));
    let listed = s.list_user_sessions("u-alice").await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .any(|r| r.label == "Laptop" && r.user_agent == "test-agent" && r.request_id.as_deref() == Some("req-9"))
    );

    // An untouched session (last_seen_at = 0) is not idled out immediately.
    assert!(s.validate_session("c1", Some(Duration::from_millis(1))).await.unwrap().is_some());
    // A touch starts the idle clock; touching again within the interval is throttled.
    assert!(s.touch_session("c1", Duration::from_secs(300)).await.unwrap());
    assert!(!s.touch_session("c1", Duration::from_secs(300)).await.unwrap());
    let last_seen = s.get_session("c1").await.unwrap().unwrap().last_seen_at;
    assert!(last_seen > 0);
    // Backdate it to make the idle deadline pass.
    let hash = hash_secret("c1");
    s.db.write(move |c| {
        c.execute("UPDATE panel_sessions SET last_seen_at = ?2 WHERE id_hash = ?1", params![hash, now_ms() - 10_000])
            .ctx("backdate a session")?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(s.validate_session("c1", Some(Duration::from_secs(5))).await.unwrap().is_none(), "idle expired");
    assert!(s.validate_session("c1", None).await.unwrap().is_some(), "no idle timeout when none is given");

    // Revoking one session leaves the other live.
    assert!(s.revoke_session("c1").await.unwrap());
    assert!(!s.revoke_session("c1").await.unwrap());
    assert!(s.session("c1").await.unwrap().is_none());
    assert!(s.validate_session("c1", None).await.unwrap().is_none());
    assert!(s.validate_session("c2", None).await.unwrap().is_some());
    assert_eq!(s.list_user_sessions("u-alice").await.unwrap().len(), 1);

    // Expired sessions are refused.
    let hash2 = hash_secret("c2");
    s.db.write(move |c| {
        c.execute("UPDATE panel_sessions SET expires_at = ?2 WHERE id_hash = ?1", params![hash2, now_ms() - 1])
            .ctx("expire a session")?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(s.validate_session("c2", None).await.unwrap().is_none());

    // Revoke-all and revoke-others.
    s.create_session_for_user("u-alice", "c3", Duration::from_secs(60), "password", "password").await.unwrap();
    s.create_session_for_user("u-alice", "c4", Duration::from_secs(60), "password", "password").await.unwrap();
    assert_eq!(s.revoke_user_sessions_except("u-alice", "c3").await.unwrap(), 1);
    assert!(s.validate_session("c3", None).await.unwrap().is_some());
    assert!(s.validate_session("c4", None).await.unwrap().is_none());
    assert_eq!(s.revoke_user_sessions("u-alice").await.unwrap(), 1);
    assert!(s.validate_session("c3", None).await.unwrap().is_none());
}

#[tokio::test]
async fn a_disabled_user_cannot_use_an_existing_session() {
    let (_d, s) = store().await;
    alice(&s).await;
    s.create_session_for_user("u-alice", "c1", Duration::from_secs(60), "password", "password").await.unwrap();
    assert!(s.validate_session("c1", None).await.unwrap().is_some());
    s.disable_user("u-alice").await.unwrap();
    assert!(s.validate_session("c1", None).await.unwrap().is_none());
    assert!(s.session("c1").await.unwrap().is_none());
    assert!(s.get_session("c1").await.unwrap().is_some(), "the row is still there for listing/audit");
    s.enable_user("u-alice").await.unwrap();
    assert!(s.validate_session("c1", None).await.unwrap().is_some());
}

/// Nearly every request finds its session touched a moment ago: that must not cost a write. A
/// store that takes no writes any more shows which it was.
#[tokio::test]
async fn a_session_seen_a_moment_ago_is_not_written_again() {
    let (_d, s) = store().await;
    s.create_session("cookie", Duration::from_secs(3600), "token").await.unwrap();
    let every = Duration::from_secs(300);
    assert!(s.touch_session("cookie", every).await.unwrap());
    s.close().await;
    assert!(!s.touch_session("cookie", every).await.unwrap(), "nothing to write");
    assert!(!s.touch_session("unknown", every).await.unwrap());
    assert!(matches!(s.touch_session("cookie", Duration::ZERO).await, Err(StoreError::Closed)), "due: a write");
}
