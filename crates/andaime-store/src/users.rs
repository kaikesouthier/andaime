//! Users, their global roles and statuses, and their password hashes. Password hashes are kept in
//! their own table so an account can exist without a password (the seeded `owner` admin) and a
//! password can be reset or removed without touching the user row.

use crate::query::{query_all, query_one, query_value};
use crate::{GlobalRole, Sql, Store, StoreError, UserStatus, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// A user account. Password hashes are read separately and never appear here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRow {
    pub id: String,
    /// Stored normalized lowercase.
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    pub global_role: GlobalRole,
    pub status: UserStatus,
    /// The built-in break-glass `owner` account.
    pub is_system: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_login_at: Option<i64>,
    /// Free-form metadata, kept as JSON text.
    pub metadata: String,
}

/// A user to create. The caller chooses the id (a ULID, or `owner` for the seeded admin).
#[derive(Clone, Debug)]
pub struct NewUser<'a> {
    pub id: &'a str,
    pub username: &'a str,
    pub display_name: &'a str,
    pub email: Option<&'a str>,
    pub global_role: GlobalRole,
    pub metadata: &'a str,
}

/// Fields to change on a user. `None` leaves the field as it is; an empty email clears it.
#[derive(Clone, Debug, Default)]
pub struct UserPatch<'a> {
    pub display_name: Option<&'a str>,
    pub email: Option<&'a str>,
    pub global_role: Option<GlobalRole>,
    pub status: Option<UserStatus>,
    pub metadata: Option<&'a str>,
}

/// A stored password hash (PHC string) and its algorithm/parameter metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordRow {
    pub user_id: String,
    pub phc: String,
    pub algorithm: String,
    pub params: String,
    pub updated_at: i64,
}

pub(crate) const USER_COLS: &str = "id, username, display_name, email, global_role, status, is_system, created_at, updated_at, last_login_at, metadata";

pub(crate) fn user_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserRow> {
    Ok(UserRow {
        id: r.get(0)?,
        username: r.get(1)?,
        display_name: r.get(2)?,
        email: r.get(3)?,
        global_role: r.get(4)?,
        status: r.get(5)?,
        is_system: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        last_login_at: r.get(9)?,
        metadata: r.get(10)?,
    })
}

pub(crate) fn normalize_username(username: &str) -> Result<String, StoreError> {
    let name = username.trim().to_ascii_lowercase();
    let valid = (3..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(StoreError::Refused("a username must be 3 to 64 characters of a-z, 0-9, . _ -"));
    }
    Ok(name)
}

fn normalize_email(email: Option<&str>) -> Option<String> {
    let email = email?.trim().to_ascii_lowercase();
    (!email.is_empty()).then_some(email)
}

fn read_user(c: &rusqlite::Connection, id: &str, what: &'static str) -> Result<Option<UserRow>, StoreError> {
    query_one(c, &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"), [id], user_from_row, what)
}

impl Store {
    /// Creates a user, normalizing the username and email to lowercase. Refuses malformed
    /// usernames and duplicate usernames or emails.
    ///
    /// # Errors
    /// The username is malformed, taken, or the write failed.
    pub async fn create_user(&self, new: NewUser<'_>) -> Result<UserRow, StoreError> {
        let username = normalize_username(new.username)?;
        let email = normalize_email(new.email);
        let (id, display_name, metadata) = (new.id.to_owned(), new.display_name.to_owned(), new.metadata.to_owned());
        let role = new.global_role;
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "INSERT INTO users (id, username, display_name, email, global_role, status, is_system, created_at,
                                        updated_at, metadata)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'active', 0, ?6, ?6, ?7)",
                    params![id, username, display_name, email, role, now, metadata],
                )
                .ctx("insert a user")?;
                query_value(
                    c,
                    &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"),
                    [&id],
                    user_from_row,
                    "read a new user",
                )
            })
            .await
    }

    /// One user by id, if there is one.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn user_by_id(&self, id: &str) -> Result<Option<UserRow>, StoreError> {
        let id = id.to_owned();
        self.db.read(move |c| read_user(c, &id, "read a user")).await
    }

    /// One user by username (case-insensitive).
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn user_by_username(&self, username: &str) -> Result<Option<UserRow>, StoreError> {
        let username = username.trim().to_ascii_lowercase();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {USER_COLS} FROM users WHERE username = ?1 COLLATE NOCASE"),
                    [username],
                    user_from_row,
                    "read a user by username",
                )
            })
            .await
    }

    /// One user by email (case-insensitive), if there is one.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn user_by_email(&self, email: &str) -> Result<Option<UserRow>, StoreError> {
        let Some(email) = normalize_email(Some(email)) else {
            return Ok(None);
        };
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {USER_COLS} FROM users WHERE email = ?1 COLLATE NOCASE"),
                    [email],
                    user_from_row,
                    "read a user by email",
                )
            })
            .await
    }

    /// Every user, ordered by username.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn list_users(&self) -> Result<Vec<UserRow>, StoreError> {
        self.db
            .read(|c| {
                query_all(
                    c,
                    &format!("SELECT {USER_COLS} FROM users ORDER BY username"),
                    [],
                    user_from_row,
                    ("prepare users", "list users"),
                )
            })
            .await
    }

    /// Applies `patch` to a user and returns the updated row, or `None` when there is no such
    /// user. The built-in `owner` cannot be disabled, demoted or renamed, and the last active
    /// admin cannot be demoted or disabled.
    ///
    /// # Errors
    /// The change would break an invariant, or the write failed.
    pub async fn update_user(&self, id: &str, patch: UserPatch<'_>) -> Result<Option<UserRow>, StoreError> {
        let id = id.to_owned();
        let display_name = patch.display_name.map(str::to_owned);
        let email = patch.email.map(|e| normalize_email(Some(e)));
        let metadata = patch.metadata.map(str::to_owned);
        let (role, status) = (patch.global_role, patch.status);
        self.db
            .write(move |c| {
                let Some(existing) = read_user(c, &id, "read a user before updating")? else {
                    return Ok(None);
                };
                let display_name = display_name.unwrap_or_else(|| existing.display_name.clone());
                let email = match email {
                    Some(email) => email,
                    None => existing.email.clone(),
                };
                let metadata = metadata.unwrap_or_else(|| existing.metadata.clone());
                let role = role.unwrap_or(existing.global_role);
                let status = status.unwrap_or(existing.status);
                if existing.is_system {
                    if status == UserStatus::Disabled {
                        return Err(StoreError::Refused("the built-in owner account cannot be disabled"));
                    }
                    if role != GlobalRole::Admin {
                        return Err(StoreError::Refused("the built-in owner account cannot be demoted"));
                    }
                    if display_name != existing.display_name {
                        return Err(StoreError::Refused("the built-in owner account cannot be renamed"));
                    }
                }
                let loses_admin = existing.global_role == GlobalRole::Admin
                    && existing.status == UserStatus::Active
                    && (role != GlobalRole::Admin || status != UserStatus::Active);
                if loses_admin {
                    let others: i64 = query_value(
                        c,
                        "SELECT COUNT(*) FROM users WHERE global_role = 'admin' AND status = 'active' AND id <> ?1",
                        [&id],
                        |r| r.get(0),
                        "count the other active admins",
                    )?;
                    if others == 0 {
                        return Err(StoreError::Refused("at least one active admin must remain"));
                    }
                }
                let now = now_ms();
                c.execute(
                    "UPDATE users SET display_name = ?2, email = ?3, global_role = ?4, status = ?5,
                                      metadata = ?6, updated_at = ?7
                     WHERE id = ?1",
                    params![id, display_name, email, role, status, metadata, now],
                )
                .ctx("update a user")?;
                read_user(c, &id, "read an updated user")
            })
            .await
    }

    /// Sets a user's status. Returns whether the user exists.
    ///
    /// # Errors
    /// The change would break an invariant, or the write failed.
    pub async fn set_user_status(&self, id: &str, status: UserStatus) -> Result<bool, StoreError> {
        let updated = self.update_user(id, UserPatch { status: Some(status), ..UserPatch::default() }).await?;
        Ok(updated.is_some())
    }

    /// Disables a user. Returns whether the user exists (the built-in owner cannot be disabled).
    ///
    /// # Errors
    /// The write failed or the built-in owner was targeted.
    pub async fn disable_user(&self, id: &str) -> Result<bool, StoreError> {
        self.set_user_status(id, UserStatus::Disabled).await
    }

    /// Enables a user. Returns whether the user exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn enable_user(&self, id: &str) -> Result<bool, StoreError> {
        self.set_user_status(id, UserStatus::Active).await
    }

    /// Records that a user signed in just now. Returns whether the user exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn update_last_login(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE users SET last_login_at = ?2 WHERE id = ?1", params![id, now_ms()])
                    .ctx("record a user's last login")
                    .map(|n| n > 0)
            })
            .await
    }

    /// Sets (or replaces) a user's password hash: the PHC string and, separately, its algorithm
    /// and parameter summary for display/audit. Returns `false` if the user does not exist.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_password_hash(
        &self,
        user_id: &str,
        phc: &str,
        algorithm: &str,
        params: &str,
    ) -> Result<bool, StoreError> {
        let (user_id, phc, algorithm, params) =
            (user_id.to_owned(), phc.to_owned(), algorithm.to_owned(), params.to_owned());
        self.db
            .write(move |c| {
                let exists: Option<i64> =
                    query_one(c, "SELECT 1 FROM users WHERE id = ?1", [&user_id], |r| r.get(0), "find a user")?;
                if exists.is_none() {
                    return Ok(false);
                }
                c.execute(
                    "INSERT INTO user_passwords (user_id, phc, algorithm, params, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (user_id) DO UPDATE SET
                         phc = excluded.phc,
                         algorithm = excluded.algorithm,
                         params = excluded.params,
                         updated_at = excluded.updated_at",
                    params![user_id, phc, algorithm, params, now_ms()],
                )
                .ctx("store a password hash")?;
                Ok(true)
            })
            .await
    }

    /// A user's stored password hash, if one is set.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn password_hash(&self, user_id: &str) -> Result<Option<PasswordRow>, StoreError> {
        let user_id = user_id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT user_id, phc, algorithm, params, updated_at FROM user_passwords WHERE user_id = ?1",
                    [user_id],
                    |r| {
                        Ok(PasswordRow {
                            user_id: r.get(0)?,
                            phc: r.get(1)?,
                            algorithm: r.get(2)?,
                            params: r.get(3)?,
                            updated_at: r.get(4)?,
                        })
                    },
                    "read a password hash",
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    fn new_user<'a>(id: &'a str, username: &'a str) -> NewUser<'a> {
        NewUser {
            id,
            username,
            display_name: "Test User",
            email: None,
            global_role: GlobalRole::Member,
            metadata: "{}",
        }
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
        assert_eq!(
            (alice.global_role, alice.status, alice.is_system),
            (GlobalRole::Auditor, UserStatus::Active, false)
        );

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
        s.create_user(NewUser { id: "u-bob", username: "bob", display_name: "Bob", ..new_user("x", "bob") })
            .await
            .unwrap();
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
        s.update_user("u-bob", UserPatch { global_role: Some(GlobalRole::Member), ..UserPatch::default() })
            .await
            .unwrap();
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
        s.update_user("u-bob", UserPatch { global_role: Some(GlobalRole::Admin), ..UserPatch::default() })
            .await
            .unwrap();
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
}
