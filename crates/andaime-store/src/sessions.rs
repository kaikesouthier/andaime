//! Panel sign-ins. Only a hash of each session cookie is stored.
//!
//! Sessions belong to a user (`panel_sessions.user_id`); the legacy single-owner methods map to
//! the built-in `owner` account. A session is valid while it is unexpired, unrevoked, its user is
//! active, and its idle timeout (when one is given and the session has been touched) has not
//! passed.

use crate::query::{query_all, query_one};
use crate::users::{USER_COLS, user_from_row};
use crate::{Sql, Store, StoreError, UserRow, UserStatus, hash_secret, ms, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// One stored session, without the cookie itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    /// SHA-256 hash of the session cookie (the primary key; never the raw cookie).
    pub id_hash: String,
    pub user_id: String,
    pub created_at: i64,
    pub expires_at: i64,
    /// The legacy sign-in method column (`token`, `password`, …).
    pub method: String,
    /// How this session authenticated (`token`, `password`, `invitation`).
    pub auth_level: String,
    /// Last time the session was seen; 0 means "not tracked yet".
    pub last_seen_at: i64,
    pub revoked_at: Option<i64>,
    pub label: String,
    pub request_id: Option<String>,
    pub user_agent: String,
}

/// A validated session together with its active user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPrincipal {
    pub session: SessionRow,
    pub user: UserRow,
}

/// A session to create with all metadata fields.
#[derive(Clone, Debug)]
pub struct NewSession<'a> {
    pub user_id: &'a str,
    pub cookie: &'a str,
    pub ttl: Duration,
    pub method: &'a str,
    pub auth_level: &'a str,
    pub label: &'a str,
    pub request_id: Option<&'a str>,
    pub user_agent: &'a str,
}

/// A live session (`?1`) not seen since `?3`, or never, at `?2`.
const TOUCH_DUE: &str =
    "id_hash = ?1 AND revoked_at IS NULL AND expires_at > ?2 AND (last_seen_at = 0 OR last_seen_at <= ?3)";
const SESSION_COLS: &str = "id_hash, user_id, created_at, expires_at, method, auth_level, last_seen_at, \
                            revoked_at, label, request_id, user_agent";

fn session_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id_hash: r.get(0)?,
        user_id: r.get(1)?,
        created_at: r.get(2)?,
        expires_at: r.get(3)?,
        method: r.get(4)?,
        auth_level: r.get(5)?,
        last_seen_at: r.get(6)?,
        revoked_at: r.get(7)?,
        label: r.get(8)?,
        request_id: r.get(9)?,
        user_agent: r.get(10)?,
    })
}

impl Store {
    /// Records a new session for `user_id` with the given method and auth level, and drops
    /// expired rows.
    ///
    /// # Errors
    /// The write failed.
    pub async fn create_session_for_user(
        &self,
        user_id: &str,
        cookie: &str,
        ttl: Duration,
        method: &str,
        auth_level: &str,
    ) -> Result<(), StoreError> {
        self.create_session_record(NewSession {
            user_id,
            cookie,
            ttl,
            method,
            auth_level,
            label: "",
            request_id: None,
            user_agent: "",
        })
        .await
    }

    /// Like [`Store::create_session_for_user`], with an optional device label, request id and user
    /// agent recorded on the session.
    ///
    /// # Errors
    /// The write failed.
    pub async fn create_session_record(&self, new: NewSession<'_>) -> Result<(), StoreError> {
        let hash = hash_secret(new.cookie);
        let (user_id, method, auth_level, label, user_agent) = (
            new.user_id.to_owned(),
            new.method.to_owned(),
            new.auth_level.to_owned(),
            new.label.to_owned(),
            new.user_agent.to_owned(),
        );
        let request_id = new.request_id.map(str::to_owned);
        let ttl = ms(new.ttl);
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute("DELETE FROM panel_sessions WHERE expires_at <= ?1", [now]).ctx("expire sessions")?;
                c.execute(
                    "INSERT INTO panel_sessions (id_hash, user_id, created_at, expires_at, method, auth_level,
                                                 last_seen_at, label, request_id, user_agent)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9)",
                    params![
                        hash,
                        user_id,
                        now,
                        now.saturating_add(ttl),
                        method,
                        auth_level,
                        label,
                        request_id,
                        user_agent
                    ],
                )
                .ctx("insert a session")
                .map(drop)
            })
            .await
    }

    /// Records a legacy session for the built-in `owner` user, valid for `ttl`, and drops expired
    /// ones. Kept for the existing single-owner callers.
    ///
    /// # Errors
    /// The write failed.
    pub async fn create_session(&self, cookie: &str, ttl: Duration, method: &str) -> Result<(), StoreError> {
        let auth_level = if method == "token" { "token" } else { "password" };
        self.create_session_for_user("owner", cookie, ttl, method, auth_level).await
    }

    /// A stored session row by cookie hash, regardless of expiry or revocation.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn get_session(&self, cookie: &str) -> Result<Option<SessionRow>, StoreError> {
        let hash = hash_secret(cookie);
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {SESSION_COLS} FROM panel_sessions WHERE id_hash = ?1"),
                    [hash],
                    session_from_row,
                    "read a session",
                )
            })
            .await
    }

    /// The sign-in method of a live session, or `None`. Legacy single-owner lookup: it checks
    /// expiry, revocation and that the session's user is active, but applies no idle timeout.
    ///
    /// # Errors
    /// The read failed.
    pub async fn session(&self, cookie: &str) -> Result<Option<String>, StoreError> {
        let hash = hash_secret(cookie);
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT s.method FROM panel_sessions s
                     JOIN users u ON u.id = s.user_id AND u.status = 'active'
                     WHERE s.id_hash = ?1 AND s.expires_at > ?2 AND s.revoked_at IS NULL",
                    params![hash, now_ms()],
                    |r| r.get(0),
                    "read a session",
                )
            })
            .await
    }

    /// Validates a session cookie and returns the session and its active user. Checks absolute
    /// expiry, revocation, the user's status, and (when `idle` is a non-zero duration and the
    /// session has been touched) the idle deadline.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn validate_session(
        &self,
        cookie: &str,
        idle: Option<Duration>,
    ) -> Result<Option<SessionPrincipal>, StoreError> {
        let hash = hash_secret(cookie);
        let idle_ms = idle.map(ms).filter(|ms| *ms > 0);
        self.db
            .read(move |c| {
                let now = now_ms();
                let Some(session) = query_one(
                    c,
                    &format!("SELECT {SESSION_COLS} FROM panel_sessions WHERE id_hash = ?1"),
                    [&hash],
                    session_from_row,
                    "read a session to validate",
                )?
                else {
                    return Ok(None);
                };
                if session.expires_at <= now || session.revoked_at.is_some() {
                    return Ok(None);
                }
                if let Some(idle_ms) = idle_ms
                    && session.last_seen_at > 0
                    && session.last_seen_at.saturating_add(idle_ms) <= now
                {
                    return Ok(None);
                }
                let Some(user) = query_one(
                    c,
                    &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"),
                    [&session.user_id],
                    user_from_row,
                    "read a session's user",
                )?
                else {
                    return Ok(None);
                };
                if user.status != UserStatus::Active {
                    return Ok(None);
                }
                Ok(Some(SessionPrincipal { session, user }))
            })
            .await
    }

    /// Updates a live session's `last_seen_at`, at most once per `min_interval`. A session with
    /// `last_seen_at = 0` (created before tracking or just created) is always touched. Returns
    /// whether the timestamp changed. Every request of a signed-in panel comes through here, so
    /// one that has nothing to change only reads.
    ///
    /// # Errors
    /// The read or the write failed.
    pub async fn touch_session(&self, cookie: &str, min_interval: Duration) -> Result<bool, StoreError> {
        let hash = hash_secret(cookie);
        let now = now_ms();
        let threshold = now.saturating_sub(ms(min_interval));
        let id = hash.clone();
        let due = self
            .db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT 1 FROM panel_sessions WHERE {TOUCH_DUE}"),
                    params![id, now, threshold],
                    |_| Ok(()),
                    "look at a session",
                )
            })
            .await?;
        if due.is_none() {
            return Ok(false);
        }
        self.db
            .write(move |c| {
                c.execute(
                    &format!("UPDATE panel_sessions SET last_seen_at = ?2 WHERE {TOUCH_DUE}"),
                    params![hash, now, threshold],
                )
                .ctx("touch a session")
                .map(|n| n > 0)
            })
            .await
    }

    /// Revokes a session by its stored id hash. The row is kept with `revoked_at` set. Returns
    /// whether it was live.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_session_id(&self, id_hash: &str) -> Result<bool, StoreError> {
        let id_hash = id_hash.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE panel_sessions SET revoked_at = ?2 WHERE id_hash = ?1 AND revoked_at IS NULL",
                    params![id_hash, now_ms()],
                )
                .ctx("revoke a session")
                .map(|n| n > 0)
            })
            .await
    }

    /// Revokes a session by its cookie. Returns whether it was live.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_session(&self, cookie: &str) -> Result<bool, StoreError> {
        self.revoke_session_id(&hash_secret(cookie)).await
    }

    /// A user's live sessions (unrevoked and unexpired), newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn list_user_sessions(&self, user_id: &str) -> Result<Vec<SessionRow>, StoreError> {
        let user_id = user_id.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {SESSION_COLS} FROM panel_sessions
                         WHERE user_id = ?1 AND revoked_at IS NULL AND expires_at > ?2
                         ORDER BY created_at DESC, id_hash"
                    ),
                    params![user_id, now_ms()],
                    session_from_row,
                    ("prepare user sessions", "list user sessions"),
                )
            })
            .await
    }

    /// Revokes every live session of a user. Returns how many rows were revoked.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_user_sessions(&self, user_id: &str) -> Result<usize, StoreError> {
        let user_id = user_id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE panel_sessions SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL",
                    params![user_id, now_ms()],
                )
                .ctx("revoke a user's sessions")
            })
            .await
    }

    /// Revokes every session of a user except the one with `keep_cookie` (for example the
    /// current session on a password change). Returns how many rows were revoked.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_user_sessions_except(&self, user_id: &str, keep_cookie: &str) -> Result<usize, StoreError> {
        let (user_id, keep_hash) = (user_id.to_owned(), hash_secret(keep_cookie));
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE panel_sessions SET revoked_at = ?3
                     WHERE user_id = ?1 AND id_hash <> ?2 AND revoked_at IS NULL",
                    params![user_id, keep_hash, now_ms()],
                )
                .ctx("revoke a user's other sessions")
            })
            .await
    }

    /// Deletes a session row by cookie (logout for legacy callers).
    ///
    /// # Errors
    /// The write failed.
    pub async fn delete_session(&self, cookie: &str) -> Result<(), StoreError> {
        let hash = hash_secret(cookie);
        self.db
            .write(move |c| {
                c.execute("DELETE FROM panel_sessions WHERE id_hash = ?1", [hash]).ctx("delete a session").map(drop)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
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
            listed.iter().any(|r| r.label == "Laptop"
                && r.user_agent == "test-agent"
                && r.request_id.as_deref() == Some("req-9"))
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
            c.execute(
                "UPDATE panel_sessions SET last_seen_at = ?2 WHERE id_hash = ?1",
                params![hash, now_ms() - 10_000],
            )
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
}
