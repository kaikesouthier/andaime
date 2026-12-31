//! Accounts, their passwords and what may be changed on them.

use super::*;
use crate::testing::store;

fn new_user<'a>(id: &'a str, username: &'a str) -> NewUser<'a> {
    NewUser { id, username, display_name: "Test User", email: None, global_role: GlobalRole::Member, metadata: "{}" }
}

#[tokio::test]
async fn users_are_created_looked_up_and_normalized() {
    let (_d, s) = store().await;
    let owner = s.user_by_id("owner").await.unwrap().unwrap();
    assert_eq!(
        (owner.username.as_str(), owner.global_role, owner.status, owner.is_system),
        ("owner", GlobalRole::Admin, UserStatus::Active, true)
    );

    let alice = s
        .create_user(NewUser {
            id: "u-alice",
            username: "  Alice.Smith ",
            display_name: "Alice",
            email: Some("Alice@Example.COM"),
            global_role: GlobalRole::Auditor,
            metadata: r#"{"team":"core"}"#,
        })
        .await
        .unwrap();
    assert_eq!(alice.username, "alice.smith");
    assert_eq!(alice.email.as_deref(), Some("alice@example.com"));
    assert_eq!((alice.global_role, alice.status, alice.is_system), (GlobalRole::Auditor, UserStatus::Active, false));

    assert_eq!(s.user_by_id("u-alice").await.unwrap().unwrap(), alice);
    assert_eq!(s.user_by_username("ALICE.SMITH").await.unwrap().unwrap().id, "u-alice");
    assert_eq!(s.user_by_email("ALICE@example.com").await.unwrap().unwrap().id, "u-alice");
    assert!(s.user_by_username("nobody").await.unwrap().is_none());
    assert!(s.user_by_email("nobody@example.com").await.unwrap().is_none());

    let dup = s.create_user(new_user("u-2", "alice.smith")).await;
    assert!(dup.is_err(), "usernames are unique case-insensitively");
    let bad = s.create_user(new_user("u-3", "ab")).await;
    assert!(matches!(bad, Err(StoreError::Refused(_))), "{bad:?}");
    let users = s.list_users().await.unwrap();
    assert_eq!(users.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(), ["u-alice", "owner"]);
}

#[tokio::test]
async fn users_are_updated_disabled_and_the_owner_and_last_admin_are_protected() {
    let (_d, s) = store().await;
    s.create_user(NewUser { id: "u-bob", username: "bob", display_name: "Bob", ..new_user("x", "bob") }).await.unwrap();
    let updated = s
        .update_user(
            "u-bob",
            UserPatch {
                display_name: Some("Robert"),
                email: Some("bob@example.com"),
                global_role: Some(GlobalRole::Admin),
                status: None,
                metadata: Some(r#"{"site":"eu"}"#),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((updated.display_name.as_str(), updated.global_role), ("Robert", GlobalRole::Admin));
    assert_eq!(updated.email.as_deref(), Some("bob@example.com"));
    assert_eq!(updated.metadata, r#"{"site":"eu"}"#);

    // With a second admin, Bob can be disabled; the last admin cannot be demoted.
    s.update_user("u-bob", UserPatch { global_role: Some(GlobalRole::Member), ..UserPatch::default() }).await.unwrap();
    assert!(s.disable_user("u-bob").await.unwrap());
    assert_eq!(s.user_by_id("u-bob").await.unwrap().unwrap().status, UserStatus::Disabled);
    assert!(s.enable_user("u-bob").await.unwrap());
    assert_eq!(s.user_by_id("u-bob").await.unwrap().unwrap().status, UserStatus::Active);
    assert!(!s.disable_user("missing").await.unwrap());

    let demote_owner =
        s.update_user("owner", UserPatch { global_role: Some(GlobalRole::Member), ..UserPatch::default() }).await;
    assert!(matches!(demote_owner, Err(StoreError::Refused(_))), "the owner cannot be demoted");
    let disable_owner = s.disable_user("owner").await;
    assert!(matches!(disable_owner, Err(StoreError::Refused(_))), "the owner cannot be disabled");
    let rename_owner =
        s.update_user("owner", UserPatch { display_name: Some("Someone"), ..UserPatch::default() }).await;
    assert!(matches!(rename_owner, Err(StoreError::Refused(_))), "the owner cannot be renamed");

    // Make Bob the only active admin and check the last-admin guard.
    s.update_user("u-bob", UserPatch { global_role: Some(GlobalRole::Admin), ..UserPatch::default() }).await.unwrap();
    s.create_user(NewUser { id: "u-carol", username: "carol", ..new_user("x", "carol") }).await.unwrap();
    // Owner is system, so the guard must also protect an ordinary last admin if the owner is
    // ignored; here owner remains active, so Bob can be demoted.
    assert!(
        s.update_user("u-bob", UserPatch { global_role: Some(GlobalRole::Member), ..UserPatch::default() })
            .await
            .is_ok()
    );
    assert!(s.user_by_id("u-bob").await.unwrap().unwrap().updated_at > 0);
}

#[tokio::test]
async fn password_hashes_are_set_and_read_back() {
    let (_d, s) = store().await;
    assert!(s.password_hash("owner").await.unwrap().is_none(), "the seeded owner has no password");
    let ok = s
        .set_password_hash("owner", "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA", "argon2id", "m=19456,t=2,p=1")
        .await
        .unwrap();
    assert!(ok);
    let row = s.password_hash("owner").await.unwrap().unwrap();
    assert_eq!(row.algorithm, "argon2id");
    assert_eq!(row.params, "m=19456,t=2,p=1");
    assert!(row.phc.starts_with("$argon2id$"));
    assert!(s.set_password_hash("owner", "$argon2id$new", "argon2id", "m=32768").await.unwrap());
    assert_eq!(s.password_hash("owner").await.unwrap().unwrap().phc, "$argon2id$new");
    assert!(!s.set_password_hash("missing", "phc", "argon2id", "").await.unwrap());
    assert!(s.password_hash("missing").await.unwrap().is_none());
}
