//! Invitations are accepted once, and with all they grant or not at all.

use super::*;
use crate::UserStatus;
use crate::testing::store;

fn invite<'a>(id: &'a str, hash: &'a str, ttl: Duration) -> NewInvitation<'a> {
    NewInvitation {
        id,
        token_hash: hash,
        project_id: Some("linkshort"),
        global_role: None,
        project_role: Some(ProjectRole::Operator),
        email: Some("New.User@Example.com"),
        target_username: Some("NewUser"),
        invited_by: "owner",
        ttl,
    }
}

fn global_invite<'a>(id: &'a str, hash: &'a str, role: GlobalRole) -> NewInvitation<'a> {
    NewInvitation {
        id,
        token_hash: hash,
        project_id: None,
        global_role: Some(role),
        project_role: None,
        email: None,
        target_username: None,
        invited_by: "owner",
        ttl: Duration::from_secs(60),
    }
}

fn project_invite<'a>(id: &'a str, hash: &'a str, project: &'a str, role: ProjectRole) -> NewInvitation<'a> {
    NewInvitation {
        id,
        token_hash: hash,
        project_id: Some(project),
        global_role: None,
        project_role: Some(role),
        email: None,
        target_username: None,
        invited_by: "owner",
        ttl: Duration::from_secs(60),
    }
}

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
async fn an_invitation_is_claimed_once_and_applies_its_grants() {
    let (_d, s) = store().await;
    alice(&s).await;
    let hash = crate::hash_secret("invite-secret");
    let row = s.create_invitation(invite("inv-1", &hash, Duration::from_secs(60))).await.unwrap();
    assert_eq!(row.project_id.as_deref(), Some("linkshort"));
    assert_eq!(row.project_role, Some(ProjectRole::Operator));
    assert_eq!(row.email.as_deref(), Some("new.user@example.com"));
    assert_eq!(row.target_username.as_deref(), Some("newuser"));
    assert_eq!(s.invitation_by_hash(&hash).await.unwrap().unwrap(), row);
    assert_eq!(s.invitation("inv-1").await.unwrap().unwrap().id, "inv-1");

    let accepted = s.accept_invitation(&hash, "u-alice").await.unwrap();
    let InvitationOutcome::Accepted(accepted) = accepted else {
        panic!("expected acceptance, got {accepted:?}");
    };
    assert_eq!(accepted.accepted_by.as_deref(), Some("u-alice"));
    assert!(accepted.accepted_at.is_some());
    assert_eq!(s.project_role("linkshort", "u-alice").await.unwrap(), Some(ProjectRole::Operator));

    assert_eq!(s.accept_invitation(&hash, "u-alice").await.unwrap(), InvitationOutcome::AlreadyAccepted);
    assert!(!s.revoke_invitation("inv-1").await.unwrap(), "accepted invitations cannot be revoked");
    assert_eq!(s.accept_invitation("no-such-hash", "u-alice").await.unwrap(), InvitationOutcome::Unknown);
}

#[tokio::test]
async fn a_global_invitation_grants_its_global_role_and_updates_existing_membership() {
    let (_d, s) = store().await;
    alice(&s).await;
    let hash = crate::hash_secret("global-secret");
    s.create_invitation(NewInvitation {
        id: "inv-g",
        token_hash: &hash,
        project_id: Some("hostforge"),
        global_role: Some(GlobalRole::Auditor),
        project_role: Some(ProjectRole::Viewer),
        email: None,
        target_username: None,
        invited_by: "owner",
        ttl: Duration::from_secs(60),
    })
    .await
    .unwrap();
    assert!(matches!(s.accept_invitation(&hash, "u-alice").await.unwrap(), InvitationOutcome::Accepted(_)));
    let user = s.user_by_id("u-alice").await.unwrap().unwrap();
    assert_eq!(user.global_role, GlobalRole::Auditor);
    assert_eq!(s.project_role("hostforge", "u-alice").await.unwrap(), Some(ProjectRole::Viewer));
    assert_eq!(s.accept_invitation(&hash, "missing-user").await.unwrap(), InvitationOutcome::AlreadyAccepted);
}

#[tokio::test]
async fn accepting_an_invitation_never_lowers_a_global_role() {
    let (_d, s) = store().await;
    s.create_user(NewUser {
        id: "u-admin",
        username: "admin",
        display_name: "Admin",
        email: None,
        global_role: GlobalRole::Admin,
        metadata: "{}",
    })
    .await
    .unwrap();
    let hash = crate::hash_secret("admin-accepts-member");
    s.create_invitation(global_invite("inv-admin-member", &hash, GlobalRole::Member)).await.unwrap();
    assert!(matches!(s.accept_invitation(&hash, "u-admin").await.unwrap(), InvitationOutcome::Accepted(_)));
    assert_eq!(s.user_by_id("u-admin").await.unwrap().unwrap().global_role, GlobalRole::Admin);
}

#[tokio::test]
async fn accepting_an_invitation_never_demotes_the_builtin_owner() {
    let (_d, s) = store().await;
    let hash = crate::hash_secret("owner-accepts-member");
    s.create_invitation(global_invite("inv-owner-member", &hash, GlobalRole::Member)).await.unwrap();
    assert!(matches!(s.accept_invitation(&hash, "owner").await.unwrap(), InvitationOutcome::Accepted(_)));
    let owner = s.user_by_id("owner").await.unwrap().unwrap();
    assert_eq!((owner.global_role, owner.is_system), (GlobalRole::Admin, true));
}

#[tokio::test]
async fn accepting_an_invitation_never_lowers_a_project_role() {
    let (_d, s) = store().await;
    alice(&s).await;
    s.set_member("linkshort", "u-alice", ProjectRole::Owner, "owner").await.unwrap();
    let viewer = crate::hash_secret("owner-accepts-viewer");
    s.create_invitation(project_invite("inv-owner-viewer", &viewer, "linkshort", ProjectRole::Viewer)).await.unwrap();
    assert!(matches!(s.accept_invitation(&viewer, "u-alice").await.unwrap(), InvitationOutcome::Accepted(_)));
    assert_eq!(s.project_role("linkshort", "u-alice").await.unwrap(), Some(ProjectRole::Owner));

    s.set_member("linkshort", "u-alice", ProjectRole::Viewer, "owner").await.unwrap();
    let operator = crate::hash_secret("viewer-accepts-operator");
    s.create_invitation(project_invite("inv-viewer-operator", &operator, "linkshort", ProjectRole::Operator))
        .await
        .unwrap();
    assert!(matches!(s.accept_invitation(&operator, "u-alice").await.unwrap(), InvitationOutcome::Accepted(_)));
    assert_eq!(s.project_role("linkshort", "u-alice").await.unwrap(), Some(ProjectRole::Operator));

    s.set_member("linkshort", "u-alice", ProjectRole::Auditor, "owner").await.unwrap();
    let viewer = crate::hash_secret("auditor-accepts-viewer");
    s.create_invitation(project_invite("inv-auditor-viewer", &viewer, "linkshort", ProjectRole::Viewer)).await.unwrap();
    assert!(matches!(s.accept_invitation(&viewer, "u-alice").await.unwrap(), InvitationOutcome::Accepted(_)));
    assert_eq!(s.project_role("linkshort", "u-alice").await.unwrap(), Some(ProjectRole::Auditor));
}

#[tokio::test]
async fn accepting_a_developer_or_operator_invitation_keeps_an_auditors_grants() {
    let (_d, s) = store().await;
    alice(&s).await;
    for (n, role) in [(0, ProjectRole::Developer), (1, ProjectRole::Operator)] {
        s.set_member("linkshort", "u-alice", ProjectRole::Auditor, "owner").await.unwrap();
        let hash = crate::hash_secret(&format!("auditor-accepts-{n}"));
        let id = format!("inv-auditor-{n}");
        s.create_invitation(project_invite(&id, &hash, "linkshort", role)).await.unwrap();
        assert!(matches!(s.accept_invitation(&hash, "u-alice").await.unwrap(), InvitationOutcome::Accepted(_)));
        assert_eq!(
            s.project_role("linkshort", "u-alice").await.unwrap(),
            Some(ProjectRole::Auditor),
            "accepting {role} must not lower an Auditor's grants"
        );
    }
    // A role whose grants cover the current one is a raise: Owner grants all an Auditor has.
    let owner = crate::hash_secret("auditor-accepts-owner");
    s.create_invitation(project_invite("inv-auditor-owner", &owner, "linkshort", ProjectRole::Owner)).await.unwrap();
    assert!(matches!(s.accept_invitation(&owner, "u-alice").await.unwrap(), InvitationOutcome::Accepted(_)));
    assert_eq!(s.project_role("linkshort", "u-alice").await.unwrap(), Some(ProjectRole::Owner));
}

#[tokio::test]
async fn expired_revoked_and_unknown_user_invitations_are_refused() {
    let (_d, s) = store().await;
    alice(&s).await;
    let expired = crate::hash_secret("expired");
    s.create_invitation(invite("inv-exp", &expired, Duration::ZERO)).await.unwrap();
    assert_eq!(s.accept_invitation(&expired, "u-alice").await.unwrap(), InvitationOutcome::Expired);

    let revoked = crate::hash_secret("revoked");
    s.create_invitation(invite("inv-rev", &revoked, Duration::from_secs(60))).await.unwrap();
    assert!(s.revoke_invitation("inv-rev").await.unwrap());
    assert!(!s.revoke_invitation("inv-rev").await.unwrap());
    assert_eq!(s.accept_invitation(&revoked, "u-alice").await.unwrap(), InvitationOutcome::Revoked);

    let missing_user = crate::hash_secret("missing-user");
    s.create_invitation(invite("inv-mu", &missing_user, Duration::from_secs(60))).await.unwrap();
    assert_eq!(s.accept_invitation(&missing_user, "nobody").await.unwrap(), InvitationOutcome::UnknownUser);
    assert!(matches!(s.accept_invitation(&missing_user, "u-alice").await.unwrap(), InvitationOutcome::Accepted(_)));

    let listed = s.list_invitations(Some("linkshort")).await.unwrap();
    assert_eq!(listed.len(), 3);
    assert!(s.list_invitations(Some("other")).await.unwrap().is_empty());
    assert_eq!(s.list_invitations(None).await.unwrap().len(), 3);
    let dup = s.create_invitation(invite("inv-dup", &expired, Duration::from_secs(60))).await;
    assert!(dup.is_err(), "invitation token hashes are unique");
}

#[tokio::test]
async fn a_new_account_comes_with_its_invitation_or_not_at_all() {
    fn newcomer<'a>(id: &'a str, username: &'a str) -> NewUser<'a> {
        NewUser { id, username, display_name: "Bob", email: None, global_role: GlobalRole::Member, metadata: "{}" }
    }
    let password = || NewPassword { phc: "$argon2id$x", algorithm: "argon2id", params: "m=1" };
    let (_d, s) = store().await;
    alice(&s).await;
    let gone = crate::hash_secret("gone");
    s.create_invitation(invite("inv-gone", &gone, Duration::ZERO)).await.unwrap();
    let late = s.accept_invitation_as_new(&gone, newcomer("u-bob", "bob"), password()).await.unwrap();
    assert_eq!(late, InvitationOutcome::Expired);
    assert_eq!(s.user_by_username("bob").await.unwrap(), None, "the name is free");

    let hash = crate::hash_secret("open");
    s.create_invitation(invite("inv-open", &hash, Duration::from_secs(60))).await.unwrap();
    let taken = s.accept_invitation_as_new(&hash, newcomer("u-two", "Alice"), password()).await;
    assert!(taken.is_err(), "{taken:?}");
    // The store fails after the account is made: its password cannot be written.
    s.db.write(|c| {
        c.execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON user_passwords BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .ctx("break the passwords")
    })
    .await
    .unwrap();
    s.accept_invitation_as_new(&hash, newcomer("u-bob", "bob"), password()).await.unwrap_err();
    assert_eq!(s.user_by_username("bob").await.unwrap(), None, "no half account is left");
    assert_eq!(s.invitation("inv-open").await.unwrap().unwrap().accepted_at, None, "it can be used again");
    s.db.write(|c| c.execute_batch("DROP TRIGGER full").ctx("mend them")).await.unwrap();

    let done = s.accept_invitation_as_new(&hash, newcomer("u-bob", "bob"), password()).await.unwrap();
    assert!(matches!(done, InvitationOutcome::Accepted(_)), "{done:?}");
    assert_eq!(s.password_hash("u-bob").await.unwrap().unwrap().phc, "$argon2id$x");
    assert_eq!(s.project_role("linkshort", "u-bob").await.unwrap(), Some(ProjectRole::Operator));
}

#[tokio::test]
async fn concurrent_acceptance_has_one_winner() {
    let (_d, s) = store().await;
    alice(&s).await;
    let hash = crate::hash_secret("race-secret");
    s.create_invitation(invite("inv-race", &hash, Duration::from_secs(60))).await.unwrap();
    let tasks: Vec<_> = (0..12)
        .map(|_| {
            let s = s.clone();
            let hash = hash.clone();
            tokio::spawn(async move { s.accept_invitation(&hash, "u-alice").await })
        })
        .collect();
    let mut accepted = 0;
    for task in tasks {
        if matches!(task.await.unwrap().unwrap(), InvitationOutcome::Accepted(_)) {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 1, "an invitation is single-use under concurrency");
    assert_eq!(s.user_by_id("u-alice").await.unwrap().unwrap().status, UserStatus::Active);
}
