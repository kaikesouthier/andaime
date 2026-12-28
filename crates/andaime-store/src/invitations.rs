//! Invitations: single-use, expiring tokens that grant a global role and/or one project role.
//! Only the SHA-256 hash of the invite secret is stored; accepting claims the row atomically and
//! applies its grants in the same write.

use crate::query::{query_all, query_one, query_value};
use crate::{GlobalRole, ProjectRole, Sql, Store, StoreError, ms, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// An invitation without its secret or secret hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitationRow {
    pub id: String,
    pub project_id: Option<String>,
    pub global_role: Option<GlobalRole>,
    pub project_role: Option<ProjectRole>,
    pub email: Option<String>,
    pub target_username: Option<String>,
    pub invited_by: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub accepted_at: Option<i64>,
    pub accepted_by: Option<String>,
    pub revoked_at: Option<i64>,
}

/// An invitation to store. The caller generates the id and the secret, and passes its hash.
#[derive(Clone, Debug)]
pub struct NewInvitation<'a> {
    pub id: &'a str,
    pub token_hash: &'a str,
    pub project_id: Option<&'a str>,
    pub global_role: Option<GlobalRole>,
    pub project_role: Option<ProjectRole>,
    pub email: Option<&'a str>,
    pub target_username: Option<&'a str>,
    pub invited_by: &'a str,
    pub ttl: Duration,
}

/// What accepting an invitation came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvitationOutcome {
    /// The invitation was claimed and its grants applied to the user.
    Accepted(InvitationRow),
    Unknown,
    Expired,
    Revoked,
    AlreadyAccepted,
    /// The accepting user does not exist in `users`.
    UnknownUser,
}

const INVITATION_COLS: &str = "id, project_id, global_role, project_role, email, target_username, invited_by, \
                                created_at, expires_at, accepted_at, accepted_by, revoked_at";

fn invitation_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<InvitationRow> {
    Ok(InvitationRow {
        id: r.get(0)?,
        project_id: r.get(1)?,
        global_role: r.get(2)?,
        project_role: r.get(3)?,
        email: r.get(4)?,
        target_username: r.get(5)?,
        invited_by: r.get(6)?,
        created_at: r.get(7)?,
        expires_at: r.get(8)?,
        accepted_at: r.get(9)?,
        accepted_by: r.get(10)?,
        revoked_at: r.get(11)?,
    })
}

fn normalize_optional(value: Option<&str>, lowercase: bool) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    Some(if lowercase { value.to_ascii_lowercase() } else { value.to_owned() })
}

fn read_invitation_by_hash(
    c: &rusqlite::Connection,
    token_hash: &str,
    what: &'static str,
) -> Result<Option<InvitationRow>, StoreError> {
    query_one(
        c,
        &format!("SELECT {INVITATION_COLS} FROM invitations WHERE token_hash = ?1"),
        [token_hash],
        invitation_from_row,
        what,
    )
}

impl Store {
    /// Stores a new invitation. Only `token_hash` is kept; the raw invite secret never enters the
    /// database.
    ///
    /// # Errors
    /// The id or token hash is taken, or the write failed.
    pub async fn create_invitation(&self, new: NewInvitation<'_>) -> Result<InvitationRow, StoreError> {
        let (id, token_hash, invited_by) = (new.id.to_owned(), new.token_hash.to_owned(), new.invited_by.to_owned());
        let project_id = normalize_optional(new.project_id, false);
        let email = normalize_optional(new.email, true);
        let target_username = normalize_optional(new.target_username, true);
        let (global_role, project_role) = (new.global_role, new.project_role);
        let ttl = ms(new.ttl);
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "INSERT INTO invitations (id, token_hash, project_id, global_role, project_role, email,
                                              target_username, invited_by, created_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        id,
                        token_hash,
                        project_id,
                        global_role,
                        project_role,
                        email,
                        target_username,
                        invited_by,
                        now,
                        now.saturating_add(ttl)
                    ],
                )
                .ctx("insert an invitation")?;
                query_value(
                    c,
                    &format!("SELECT {INVITATION_COLS} FROM invitations WHERE id = ?1"),
                    [&id],
                    invitation_from_row,
                    "read a new invitation",
                )
            })
            .await
    }

    /// An invitation by the hash of its secret or by its id.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn invitation_by_hash(&self, token_hash: &str) -> Result<Option<InvitationRow>, StoreError> {
        let token_hash = token_hash.to_owned();
        self.db.read(move |c| read_invitation_by_hash(c, &token_hash, "read an invitation by hash")).await
    }

    /// An invitation by id.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn invitation(&self, id: &str) -> Result<Option<InvitationRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {INVITATION_COLS} FROM invitations WHERE id = ?1"),
                    [id],
                    invitation_from_row,
                    "read an invitation",
                )
            })
            .await
    }

    /// Lists invitations, newest first. `project_id` filters to one project's invitations; `None`
    /// lists every invitation (including global account invites).
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn list_invitations(&self, project_id: Option<&str>) -> Result<Vec<InvitationRow>, StoreError> {
        let project_id = project_id.map(str::to_owned);
        self.db
            .read(move |c| {
                if let Some(project_id) = project_id {
                    query_all(
                        c,
                        &format!(
                            "SELECT {INVITATION_COLS} FROM invitations WHERE project_id = ?1
                             ORDER BY created_at DESC, id"
                        ),
                        [project_id],
                        invitation_from_row,
                        ("prepare project invitations", "list invitations"),
                    )
                } else {
                    query_all(
                        c,
                        &format!("SELECT {INVITATION_COLS} FROM invitations ORDER BY created_at DESC, id"),
                        [],
                        invitation_from_row,
                        ("prepare invitations", "list invitations"),
                    )
                }
            })
            .await
    }

    /// Accepts an invitation for `accepted_by` in one write: checks that it is pending, unexpired
    /// and unrevoked, marks it accepted once, and applies its global and/or project grant. A
    /// second acceptance returns [`InvitationOutcome::AlreadyAccepted`].
    ///
    /// # Errors
    /// The write failed or the accepted user does not exist.
    pub async fn accept_invitation(
        &self,
        token_hash: &str,
        accepted_by: &str,
    ) -> Result<InvitationOutcome, StoreError> {
        let (token_hash, accepted_by) = (token_hash.to_owned(), accepted_by.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let Some(invitation) = read_invitation_by_hash(c, &token_hash, "read an invitation to accept")? else {
                    return Ok(InvitationOutcome::Unknown);
                };
                if invitation.accepted_at.is_some() {
                    return Ok(InvitationOutcome::AlreadyAccepted);
                }
                if invitation.revoked_at.is_some() {
                    return Ok(InvitationOutcome::Revoked);
                }
                if invitation.expires_at <= now {
                    return Ok(InvitationOutcome::Expired);
                }
                let user: Option<i64> = query_one(
                    c,
                    "SELECT 1 FROM users WHERE id = ?1",
                    [&accepted_by],
                    |r| r.get(0),
                    "find the accepting user",
                )?;
                if user.is_none() {
                    return Ok(InvitationOutcome::UnknownUser);
                }
                let changed = c
                    .execute(
                        "UPDATE invitations SET accepted_at = ?2, accepted_by = ?3
                         WHERE id = ?1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > ?2",
                        params![invitation.id, now, accepted_by],
                    )
                    .ctx("claim an invitation")?;
                if changed == 0 {
                    return Ok(InvitationOutcome::AlreadyAccepted);
                }
                if let Some(role) = invitation.global_role {
                    c.execute(
                        "UPDATE users SET global_role = ?2, updated_at = ?3 WHERE id = ?1",
                        params![accepted_by, role, now],
                    )
                    .ctx("apply an invitation's global role")?;
                }
                if let (Some(project_id), Some(role)) = (&invitation.project_id, invitation.project_role) {
                    c.execute(
                        "INSERT INTO project_members (project_id, user_id, role, invited_by, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                         ON CONFLICT (project_id, user_id) DO UPDATE SET
                             role = excluded.role,
                             updated_at = excluded.updated_at",
                        params![project_id, accepted_by, role, invitation.invited_by, now],
                    )
                    .ctx("apply an invitation's project membership")?;
                }
                let accepted = query_one(
                    c,
                    &format!("SELECT {INVITATION_COLS} FROM invitations WHERE id = ?1"),
                    [&invitation.id],
                    invitation_from_row,
                    "read an accepted invitation",
                )?
                .ok_or(StoreError::Refused("the accepted invitation could not be read back"))?;
                Ok(InvitationOutcome::Accepted(accepted))
            })
            .await
    }

    /// Revokes a pending invitation. Returns `false` when it is unknown, already accepted or
    /// already revoked.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_invitation(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE invitations SET revoked_at = ?2
                     WHERE id = ?1 AND accepted_at IS NULL AND revoked_at IS NULL",
                    params![id, now_ms()],
                )
                .ctx("revoke an invitation")
                .map(|n| n > 0)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{NewUser, UserStatus};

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
}
