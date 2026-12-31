//! Invitations: single-use, expiring tokens that grant a global role and/or one project role.
//! Only the SHA-256 hash of the invite secret is stored; accepting claims the row atomically and
//! applies its grants in the same write.

use crate::query::{query_all, query_one, query_value};
use crate::users::{Account, write_password};
use crate::{GlobalRole, NewPassword, NewUser, ProjectRole, Sql, Store, StoreError, ms, now_ms};
use rusqlite::{Connection, params};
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

/// The invitation with this token if it can be accepted at `now`, or why not.
fn pending(c: &Connection, token_hash: &str, now: i64) -> Result<Result<InvitationRow, InvitationOutcome>, StoreError> {
    let Some(invitation) = read_invitation_by_hash(c, token_hash, "read an invitation to accept")? else {
        return Ok(Err(InvitationOutcome::Unknown));
    };
    Ok(if invitation.accepted_at.is_some() {
        Err(InvitationOutcome::AlreadyAccepted)
    } else if invitation.revoked_at.is_some() {
        Err(InvitationOutcome::Revoked)
    } else if invitation.expires_at <= now {
        Err(InvitationOutcome::Expired)
    } else {
        Ok(invitation)
    })
}

/// The order in which accepting an invitation grants global roles: a lower role never replaces a
/// higher one.
fn global_rank(role: GlobalRole) -> u8 {
    match role {
        GlobalRole::Member => 0,
        GlobalRole::Auditor => 1,
        GlobalRole::Admin => 2,
    }
}

/// Marks a [`pending`] invitation as accepted by `user`, and gives them what it grants. A grant
/// never lowers what the user already holds: a global role is set only when the invited one
/// outranks the current one (and never for the built-in owner account), and an existing project
/// membership is raised only to a role that grants everything the current one does (an Auditor
/// accepting a Developer or Operator invitation stays an Auditor).
fn claim(c: &Connection, invitation: &InvitationRow, user: &str, now: i64) -> Result<InvitationRow, StoreError> {
    c.execute(
        "UPDATE invitations SET accepted_at = ?2, accepted_by = ?3 WHERE id = ?1",
        params![invitation.id, now, user],
    )
    .ctx("claim an invitation")?;
    if let Some(role) = invitation.global_role {
        let current: Option<(GlobalRole, bool)> = query_one(
            c,
            "SELECT global_role, is_system FROM users WHERE id = ?1",
            [user],
            |r| Ok((r.get(0)?, r.get(1)?)),
            "read the accepting user's global role",
        )?;
        if let Some((current, is_system)) = current
            && !is_system
            && global_rank(role) > global_rank(current)
        {
            c.execute("UPDATE users SET global_role = ?2, updated_at = ?3 WHERE id = ?1", params![user, role, now])
                .ctx("apply an invitation's global role")?;
        }
    }
    if let (Some(project_id), Some(role)) = (&invitation.project_id, invitation.project_role) {
        let existing: Option<ProjectRole> = query_one(
            c,
            "SELECT role FROM project_members WHERE project_id = ?1 AND user_id = ?2",
            params![project_id, user],
            |r| r.get(0),
            "read an existing project membership",
        )?;
        if let Some(current) = existing {
            if role != current && role.covers(current) {
                c.execute(
                    "UPDATE project_members SET role = ?3, updated_at = ?4 WHERE project_id = ?1 AND user_id = ?2",
                    params![project_id, user, role, now],
                )
                .ctx("raise a project membership")?;
            }
        } else {
            c.execute(
                "INSERT INTO project_members (project_id, user_id, role, invited_by, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![project_id, user, role, invitation.invited_by, now],
            )
            .ctx("apply an invitation's project membership")?;
        }
    }
    query_one(
        c,
        &format!("SELECT {INVITATION_COLS} FROM invitations WHERE id = ?1"),
        [&invitation.id],
        invitation_from_row,
        "read an accepted invitation",
    )?
    .ok_or(StoreError::Refused("the accepted invitation could not be read back"))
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
                let invitation = match pending(c, &token_hash, now)? {
                    Ok(invitation) => invitation,
                    Err(why) => return Ok(why),
                };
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
                claim(c, &invitation, &accepted_by, now).map(InvitationOutcome::Accepted)
            })
            .await
    }

    /// Accepts an invitation with a new account, in one write: there is the account with its password and all that the
    /// invitation grants, or nothing at all, and the name is free as before.
    ///
    /// # Errors
    /// The username is malformed or taken, the address is taken, or the write failed.
    pub async fn accept_invitation_as_new(
        &self,
        token_hash: &str,
        new: NewUser<'_>,
        password: NewPassword<'_>,
    ) -> Result<InvitationOutcome, StoreError> {
        let (token_hash, account) = (token_hash.to_owned(), Account::of(&new)?);
        let (phc, algorithm, params) =
            (password.phc.to_owned(), password.algorithm.to_owned(), password.params.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let invitation = match pending(c, &token_hash, now)? {
                    Ok(invitation) => invitation,
                    Err(why) => return Ok(why),
                };
                account.insert(c)?;
                write_password(c, &account.id, &phc, &algorithm, &params)?;
                claim(c, &invitation, &account.id, now).map(InvitationOutcome::Accepted)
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
#[path = "invitations_tests.rs"]
mod tests;
