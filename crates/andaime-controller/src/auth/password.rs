//! Password hashing and policy.
//!
//! `argon2` is not in the offline dependency set, so this uses PBKDF2-HMAC-SHA256 (a standard
//! construction from `sha2`, with a per-user random salt and a high iteration count, stored as a
//! PHC-like string `$pbkdf2-sha256$i=<iterations>$<salt_hex>$<hash_hex>`). Comparison is constant
//! time, a fixed dummy hash is verified for unknown users so they take as long as a wrong
//! password, and hashing/verification run in `spawn_blocking` behind a small semaphore.

use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

/// PBKDF2-HMAC-SHA256 iterations for new hashes.
pub const ITERATIONS: u32 = 600_000;
/// Minimum password length in characters.
pub const MIN_CHARS: usize = 12;
/// Maximum password length in bytes (rejected before hashing).
pub const MAX_BYTES: usize = 256;
/// Per-user salt length in bytes.
const SALT_BYTES: usize = 16;
/// Derived key length in bytes.
const KEY_BYTES: usize = 32;
/// Concurrent hash/verify jobs allowed on the blocking pool.
const HASH_SLOTS: usize = 4;

const ALGORITHM: &str = "pbkdf2-sha256";

/// A freshly hashed password, ready to store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashedPassword {
    pub phc: String,
    pub algorithm: &'static str,
    pub params: String,
}

/// Why hashing could not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordError {
    /// Too many hashes/verifications are already running.
    Busy,
    /// The random source or the blocking task failed.
    Internal,
}

const COMMON_PASSWORDS: [&str; 8] = [
    "password1234",
    "123456789012",
    "qwertyuiop12",
    "letmein12345",
    "welcome12345",
    "admin1234567",
    "iloveyou1234",
    "changeme1234",
];

impl From<PasswordError> for crate::panel::ApiError {
    fn from(e: PasswordError) -> Self {
        match e {
            PasswordError::Busy => Self::TooManyAttempts(std::time::Duration::from_secs(1)),
            PasswordError::Internal => Self::Internal,
        }
    }
}

fn slots() -> &'static Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(Semaphore::new(HASH_SLOTS)))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        for (slot, byte) in key_block.iter_mut().zip(digest.iter()) {
            *slot = *byte;
        }
    } else {
        for (slot, byte) in key_block.iter_mut().zip(key.iter()) {
            *slot = *byte;
        }
    }
    let ipad: [u8; 64] = std::array::from_fn(|i| key_block.get(i).copied().unwrap_or(0) ^ 0x36);
    let opad: [u8; 64] = std::array::from_fn(|i| key_block.get(i).copied().unwrap_or(0) ^ 0x5c);

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    let outer = outer.finalize();
    let mut out = [0u8; 32];
    for (slot, byte) in out.iter_mut().zip(outer.iter()) {
        *slot = *byte;
    }
    out
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32, out_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(out_len);
    let rounds = iterations.max(1);
    let mut block = 1u32;
    while out.len() < out_len {
        let mut msg = Vec::with_capacity(salt.len() + 4);
        msg.extend_from_slice(salt);
        msg.extend_from_slice(&block.to_be_bytes());
        let mut u = hmac_sha256(password, &msg);
        let mut t = u;
        for _ in 1..rounds {
            u = hmac_sha256(password, &u);
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= *b;
            }
        }
        out.extend_from_slice(&t);
        block = block.saturating_add(1);
    }
    out.truncate(out_len);
    out
}

fn eq_constant_time(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn encode_phc(salt: &[u8], hash: &[u8], iterations: u32) -> String {
    format!("${ALGORITHM}$i={iterations}${}${}", hex::encode(salt), hex::encode(hash))
}

struct ParsedPhc {
    iterations: u32,
    salt: Vec<u8>,
    hash: Vec<u8>,
}

fn parse_phc(phc: &str) -> Option<ParsedPhc> {
    let parts: Vec<&str> = phc.split('$').collect();
    let [_, algorithm, params, salt_hex, hash_hex] = parts.as_slice() else { return None };
    if *algorithm != ALGORITHM {
        return None;
    }
    let iterations: u32 = params.strip_prefix("i=")?.parse().ok()?;
    if iterations == 0 {
        return None;
    }
    let salt = hex::decode(salt_hex).ok()?;
    let hash = hex::decode(hash_hex).ok()?;
    (!salt.is_empty() && hash.len() == KEY_BYTES).then_some(ParsedPhc { iterations, salt, hash })
}

fn random_salt() -> Result<[u8; SALT_BYTES], PasswordError> {
    let bytes = andaime_pki::random_bytes::<SALT_BYTES>().map_err(|_| PasswordError::Internal)?;
    Ok(bytes)
}

fn hash_sync(password: &str, salt: &[u8]) -> HashedPassword {
    let hash = pbkdf2_sha256(password.as_bytes(), salt, ITERATIONS, KEY_BYTES);
    HashedPassword { phc: encode_phc(salt, &hash, ITERATIONS), algorithm: ALGORITHM, params: format!("i={ITERATIONS}") }
}

fn verify_sync(password: &str, phc: &str) -> bool {
    let Some(parsed) = parse_phc(phc) else { return false };
    let hash = pbkdf2_sha256(password.as_bytes(), &parsed.salt, parsed.iterations, parsed.hash.len());
    eq_constant_time(&hash, &parsed.hash)
}

/// Rejects overlong input and weak passwords before hashing.
///
/// # Errors
/// A human-readable policy reason.
pub fn validate_password(username: &str, password: &str) -> Result<(), String> {
    if password.len() > MAX_BYTES {
        return Err(format!("a password is at most {MAX_BYTES} bytes"));
    }
    if password.chars().count() < MIN_CHARS {
        return Err(format!("a password is at least {MIN_CHARS} characters"));
    }
    let lower = password.to_ascii_lowercase();
    let user = username.trim().to_ascii_lowercase();
    if user.len() >= 3 && lower.contains(&user) {
        return Err("a password must not contain the username".into());
    }
    if lower.contains("password") || COMMON_PASSWORDS.contains(&lower.as_str()) {
        return Err("that password is too common".into());
    }
    Ok(())
}

async fn run_blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Result<T, PasswordError> {
    let semaphore = Arc::clone(slots());
    let permit = semaphore.try_acquire_owned().map_err(|_| PasswordError::Busy)?;
    let result = tokio::task::spawn_blocking(move || {
        let out = job();
        drop(permit);
        out
    })
    .await
    .map_err(|_| PasswordError::Internal)?;
    Ok(result)
}

/// Hashes a password with a fresh random salt.
///
/// # Errors
/// Too many concurrent hashes, or the random source failed.
pub async fn hash_password(password: &str) -> Result<HashedPassword, PasswordError> {
    let salt = random_salt()?;
    let password = password.to_owned();
    run_blocking(move || {
        let hashed = hash_sync(&password, &salt);
        drop(password);
        hashed
    })
    .await
}

/// Verifies a password against a stored PHC string in constant time.
///
/// # Errors
/// Too many concurrent verifications.
pub async fn verify_password(password: &str, phc: &str) -> Result<bool, PasswordError> {
    let password = password.to_owned();
    let phc = phc.to_owned();
    run_blocking(move || {
        let ok = verify_sync(&password, &phc);
        drop(password);
        ok
    })
    .await
}

const DUMMY_PASSWORD: &str = "andaime-dummy-password-not-a-secret";

fn dummy_phc() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        let salt = [0x5au8; SALT_BYTES];
        hash_sync(DUMMY_PASSWORD, &salt).phc
    })
}

/// Spends the same work as a real verification for an unknown user.
///
/// # Errors
/// Too many concurrent verifications.
pub async fn verify_dummy(password: &str) -> Result<(), PasswordError> {
    let _ = verify_password(password, dummy_phc()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_matches_rfc_6070_vectors() {
        // RFC 6070 is for SHA-1; these are the standard PBKDF2-HMAC-SHA256 vectors.
        let out = pbkdf2_sha256(b"password", b"salt", 1, 32);
        assert_eq!(hex::encode(out), "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b");
        let out = pbkdf2_sha256(b"password", b"salt", 2, 32);
        assert_eq!(hex::encode(out), "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43");
        let out = pbkdf2_sha256(b"password", b"salt", 4096, 32);
        assert_eq!(hex::encode(out), "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a");
    }

    #[test]
    fn phc_round_trips_and_rejects_corruption() {
        let salt = [7u8; SALT_BYTES];
        let hash = pbkdf2_sha256(b"correct horse battery", &salt, 10, KEY_BYTES);
        let phc = encode_phc(&salt, &hash, 10);
        assert!(phc.starts_with("$pbkdf2-sha256$i=10$"));
        assert!(verify_sync("correct horse battery", &phc));
        assert!(!verify_sync("wrong horse battery", &phc));
        assert!(!verify_sync("correct horse battery", "$argon2id$v=19$m=1,t=1,p=1$a$b"));
        assert!(!verify_sync("x", "garbage"));
        let parsed = parse_phc(&phc).unwrap();
        assert_eq!(parsed.iterations, 10);
    }

    #[tokio::test]
    async fn passwords_hash_verify_and_use_a_fresh_salt() {
        let a = hash_password("a long enough secret").await.unwrap();
        let b = hash_password("a long enough secret").await.unwrap();
        assert_ne!(a.phc, b.phc, "per-user random salt");
        assert_eq!(a.algorithm, "pbkdf2-sha256");
        assert_eq!(a.params, format!("i={ITERATIONS}"));
        assert!(verify_password("a long enough secret", &a.phc).await.unwrap());
        assert!(!verify_password("a different secret", &a.phc).await.unwrap());
        assert!(!verify_password("x", "$pbkdf2-sha256$i=1$zz$zz").await.unwrap());
        verify_dummy("anything").await.unwrap();
    }

    #[test]
    fn password_policy_rejects_short_long_common_and_username() {
        assert!(validate_password("alice", "a long enough secret").is_ok());
        assert!(validate_password("alice", "short").is_err());
        assert!(validate_password("alice", &"x".repeat(257)).is_err());
        assert!(validate_password("alice", "alice is my password").is_err());
        assert!(validate_password("alice", "my password is long").is_err());
        assert!(validate_password("alice", "123456789012").is_err());
    }
}
