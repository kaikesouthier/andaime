//! Enrollment tokens, and enrolling a worker with one.

use crate::query::{query_all, query_one, query_value};
use crate::{Sql, Store, StoreError, eq_constant_time, hash_secret, ms, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// A token as listed: everything but the secret, which is kept only as a hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRow {
    pub id: String,
    pub label: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub max_uses: u32,
    pub uses: u32,
    pub revoked: bool,
}

/// A token to store. The caller makes the id and the secret.
#[derive(Clone, Debug)]
pub struct NewToken<'a> {
    pub id: &'a str,
    pub secret: &'a str,
    pub label: &'a str,
    pub max_uses: u32,
    pub ttl: Duration,
}

/// Why a token was not accepted. The worker is told only that it was refused; the reason goes
/// to the log and the events list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenProblem {
    Unknown,
    WrongSecret,
    Expired,
    UsedUp,
    Revoked,
}

impl TokenProblem {
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Unknown => "unknown token",
            Self::WrongSecret => "wrong secret",
            Self::Expired => "expired token",
            Self::UsedUp => "token used up",
            Self::Revoked => "revoked token",
        }
    }
}

/// A worker asking to enroll.
#[derive(Clone, Debug)]
pub struct Enrollment {
    pub token_id: String,
    pub secret: String,
    pub name: String,
    pub capabilities: Value,
}

/// What enrolling came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnrollOutcome {
    Enrolled { worker_id: String, cert_pem: String },
    Refused(TokenProblem),
}

impl Store {
    /// Stores a new token; only the secret's hash is kept.
    ///
    /// # Errors
    /// The id is taken, or the write failed.
    pub async fn create_token(&self, new: NewToken<'_>) -> Result<TokenRow, StoreError> {
        let now = now_ms();
        let row = TokenRow {
            id: new.id.to_owned(),
            label: new.label.to_owned(),
            created_at: now,
            expires_at: now.saturating_add(ms(new.ttl)),
            max_uses: new.max_uses,
            uses: 0,
            revoked: false,
        };
        let hash = hash_secret(new.secret);
        let r = row.clone();
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO enroll_tokens (id, secret_hash, label, created_at, expires_at, max_uses)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![r.id, hash, r.label, r.created_at, r.expires_at, r.max_uses],
                )
                .ctx("insert a token")
                .map(drop)
            })
            .await?;
        Ok(row)
    }

    /// Every token, newest first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn list_tokens(&self) -> Result<Vec<TokenRow>, StoreError> {
        self.db
            .read(|c| {
                query_all(
                    c,
                    "SELECT id, label, created_at, expires_at, max_uses, uses, revoked
                     FROM enroll_tokens ORDER BY created_at DESC, id",
                    [],
                    |r| {
                        Ok(TokenRow {
                            id: r.get(0)?,
                            label: r.get(1)?,
                            created_at: r.get(2)?,
                            expires_at: r.get(3)?,
                            max_uses: r.get(4)?,
                            uses: r.get(5)?,
                            revoked: r.get(6)?,
                        })
                    },
                    ("prepare the token list", "list tokens"),
                )
            })
            .await
    }

    /// Revokes a token. Returns whether it exists.
    ///
    /// # Errors
    /// The write failed.
    pub async fn revoke_token(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE enroll_tokens SET revoked = 1 WHERE id = ?1", [id])
                    .ctx("revoke a token")
                    .map(|n| n > 0)
            })
            .await
    }

    /// Enrolls a worker in one transaction: checks the token, counts one use, gives the worker
    /// the next id (`w-01`, `w-02`, …), and stores the certificate `sign` issues for that id
    /// (its PEM and fingerprint). If `sign` fails, nothing is stored and the use is not counted.
    ///
    /// # Errors
    /// [`StoreError::Sign`] if `sign` failed, or the write failed.
    pub async fn enroll_worker<F>(&self, req: Enrollment, sign: F) -> Result<EnrollOutcome, StoreError>
    where
        F: FnOnce(&str) -> Result<(String, String), String> + Send + 'static,
    {
        let hash = hash_secret(&req.secret);
        let capabilities = serde_json::to_string(&req.capabilities).map_err(|_| StoreError::Encode("capabilities"))?;
        self.db
            .write(move |c| {
                if let Some(problem) = check_token(c, &req.token_id, &hash)? {
                    return Ok(EnrollOutcome::Refused(problem));
                }
                c.execute("UPDATE enroll_tokens SET uses = uses + 1 WHERE id = ?1", [&req.token_id])
                    .ctx("count a token use")?;
                let seq: i64 = query_value(
                    c,
                    "SELECT COALESCE(MAX(seq), 0) + 1 FROM workers",
                    [],
                    |r| r.get(0),
                    "pick the next worker id",
                )?;
                let worker_id = format!("w-{seq:02}");
                let (cert_pem, fingerprint) = sign(&worker_id).map_err(StoreError::Sign)?;
                c.execute(
                    "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at, capabilities)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![worker_id, seq, req.name, fingerprint, req.token_id, now_ms(), capabilities],
                )
                .ctx("insert a worker")?;
                Ok(EnrollOutcome::Enrolled { worker_id, cert_pem })
            })
            .await
    }
}

fn check_token(c: &rusqlite::Connection, id: &str, hash: &str) -> Result<Option<TokenProblem>, StoreError> {
    let row: Option<(String, i64, u32, u32, bool)> = query_one(
        c,
        "SELECT secret_hash, expires_at, max_uses, uses, revoked FROM enroll_tokens WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        "read a token",
    )?;
    let Some((stored, expires_at, max_uses, uses, revoked)) = row else {
        return Ok(Some(TokenProblem::Unknown));
    };
    Ok(if !eq_constant_time(&stored, hash) {
        Some(TokenProblem::WrongSecret)
    } else if revoked {
        Some(TokenProblem::Revoked)
    } else if expires_at <= now_ms() {
        Some(TokenProblem::Expired)
    } else if uses >= max_uses {
        Some(TokenProblem::UsedUp)
    } else {
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use serde_json::json;

    fn token(id: &str, max_uses: u32, ttl: Duration) -> NewToken<'_> {
        NewToken { id, secret: "secret", label: "test", max_uses, ttl }
    }

    fn enrollment(token_id: &str, secret: &str) -> Enrollment {
        Enrollment {
            token_id: token_id.into(),
            secret: secret.into(),
            name: "vm".into(),
            capabilities: json!({"cpus": 4}),
        }
    }

    fn signer(id: &str) -> Result<(String, String), String> {
        Ok((format!("cert for {id}"), format!("fp-{id}")))
    }

    async fn enroll(s: &Store, token_id: &str, secret: &str) -> EnrollOutcome {
        s.enroll_worker(enrollment(token_id, secret), signer).await.unwrap()
    }

    #[tokio::test]
    async fn a_token_enrolls_up_to_its_uses_with_sequential_ids() {
        let (_d, s) = store().await;
        s.create_token(token("t1", 2, Duration::from_secs(60))).await.unwrap();
        let first = enroll(&s, "t1", "secret").await;
        assert_eq!(first, EnrollOutcome::Enrolled { worker_id: "w-01".into(), cert_pem: "cert for w-01".into() });
        assert!(
            matches!(enroll(&s, "t1", "secret").await, EnrollOutcome::Enrolled { worker_id, .. } if worker_id == "w-02")
        );
        assert_eq!(enroll(&s, "t1", "secret").await, EnrollOutcome::Refused(TokenProblem::UsedUp));
        let w = s.worker_by_fingerprint("fp-w-01").await.unwrap().unwrap();
        assert_eq!((w.name.as_str(), w.token_id.as_str(), &w.capabilities), ("vm", "t1", &json!({"cpus": 4})));
        assert_eq!(s.list_tokens().await.unwrap()[0].uses, 2);
    }

    #[tokio::test]
    async fn bad_tokens_are_refused_for_the_right_reason() {
        let (_d, s) = store().await;
        s.create_token(token("t1", 5, Duration::from_secs(60))).await.unwrap();
        s.create_token(token("t2", 5, Duration::ZERO)).await.unwrap();
        s.create_token(token("t3", 5, Duration::from_secs(60))).await.unwrap();
        assert!(s.revoke_token("t3").await.unwrap());
        assert!(!s.revoke_token("missing").await.unwrap());
        assert_eq!(enroll(&s, "t1", "wrong").await, EnrollOutcome::Refused(TokenProblem::WrongSecret));
        assert_eq!(enroll(&s, "nope", "secret").await, EnrollOutcome::Refused(TokenProblem::Unknown));
        assert_eq!(enroll(&s, "t2", "secret").await, EnrollOutcome::Refused(TokenProblem::Expired));
        assert_eq!(enroll(&s, "t3", "secret").await, EnrollOutcome::Refused(TokenProblem::Revoked));
        assert!(s.list_workers().await.unwrap().is_empty());
        assert!(s.list_tokens().await.unwrap().iter().all(|t| t.uses == 0));
    }

    #[tokio::test]
    async fn a_failed_signature_stores_nothing_and_keeps_the_use() {
        let (_d, s) = store().await;
        s.create_token(token("t1", 1, Duration::from_secs(60))).await.unwrap();
        let err = s.enroll_worker(enrollment("t1", "secret"), |_| Err("no key".into())).await.unwrap_err();
        assert!(matches!(err, StoreError::Sign(ref m) if m == "no key"), "{err}");
        assert!(s.list_workers().await.unwrap().is_empty());
        assert!(matches!(enroll(&s, "t1", "secret").await, EnrollOutcome::Enrolled { .. }));
    }

    #[tokio::test]
    async fn concurrent_enrollments_never_exceed_max_uses() {
        let (_d, s) = store().await;
        s.create_token(token("t", 3, Duration::from_secs(60))).await.unwrap();
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let s = s.clone();
                tokio::spawn(async move { enroll(&s, "t", "secret").await })
            })
            .collect();
        let mut enrolled = 0;
        for t in tasks {
            if matches!(t.await.unwrap(), EnrollOutcome::Enrolled { .. }) {
                enrolled += 1;
            }
        }
        assert_eq!(enrolled, 3);
        assert_eq!(s.list_workers().await.unwrap().len(), 3);
    }
}
