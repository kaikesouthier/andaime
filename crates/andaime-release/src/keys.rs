//! The owner's signing key and the public key the machines hold.
//!
//! Each is one line of text. The two begin differently, so one is never taken for the other: a
//! secret key copied to a worker by mistake is refused there, with words that say what it is.

use crate::manifest::Manifest;
use crate::{ReleaseError, files, owner_only};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use std::fmt;
use std::fs::File;
use std::path::Path;

const SECRET_START: &str = "andaime-release-secret-1:";
const PUBLIC_START: &str = "andaime-release-public-1:";
/// Signed in front of the manifest, so a signature made for anything else is none for a release.
const DOMAIN: &[u8] = b"andaime release v1\n";
/// More than any key file has.
const MAX_KEY_FILE: u64 = 1024;

/// The owner's signing key: the root of trust. It signs releases and does nothing else.
pub struct SecretKey {
    pair: Ed25519KeyPair,
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretKey").field("public", &self.public()).finish_non_exhaustive()
    }
}

impl SecretKey {
    /// Makes a key and saves it in a new file that only its owner can open.
    ///
    /// # Errors
    /// The file exists, or could not be written and closed to everyone else; then no key is left.
    pub fn create(path: &Path) -> Result<Self, ReleaseError> {
        let mut seed = [0; 32];
        SystemRandom::new().fill(&mut seed).map_err(|_| ReleaseError::Random)?;
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| ReleaseError::Random)?;
        // The public key beside the secret one shows a damaged file for what it is.
        let text = format!("{SECRET_START}{}:{}\n", hex::encode(seed), hex::encode(pair.public_key()));
        owner_only::create(path, text.as_bytes()).map_err(ReleaseError::io(path))?;
        Ok(Self { pair })
    }

    /// Reads a key file.
    ///
    /// # Errors
    /// It cannot be read, others can read it too, or it holds no intact secret key.
    pub fn load(path: &Path) -> Result<Self, ReleaseError> {
        let bad = |reason: &str| ReleaseError::Key { path: path.to_owned(), reason: reason.into() };
        let file = File::open(path).map_err(ReleaseError::io(path))?;
        owner_only::check(path).map_err(ReleaseError::io(path))?;
        let bytes = files::read_bounded(file, MAX_KEY_FILE).map_err(ReleaseError::io(path))?;
        let line = std::str::from_utf8(&bytes).unwrap_or_default().trim();
        if line.starts_with(PUBLIC_START) {
            return Err(bad("this is a public key; signing needs the secret one"));
        }
        let (seed, public) = line
            .strip_prefix(SECRET_START)
            .and_then(|l| l.split_once(':'))
            .and_then(|(seed, public)| Some((hex::decode(seed).ok()?, hex::decode(public).ok()?)))
            .ok_or_else(|| bad("not a release signing key"))?;
        let pair = Ed25519KeyPair::from_seed_and_public_key(&seed, &public)
            .map_err(|_| bad("the signing key is damaged: its two halves do not belong together"))?;
        Ok(Self { pair })
    }

    /// The public key that checks what this one signs.
    #[must_use]
    pub fn public(&self) -> PublicKey {
        let mut bytes = [0; 32];
        // An Ed25519 public key always has 32 bytes.
        for (to, from) in bytes.iter_mut().zip(self.pair.public_key().as_ref()) {
            *to = *from;
        }
        PublicKey(bytes)
    }

    /// The signature of a manifest's exact bytes, as hex.
    #[must_use]
    pub fn sign(&self, manifest: &[u8]) -> String {
        hex::encode(self.pair.sign(&[DOMAIN, manifest].concat()))
    }
}

/// The key a machine checks releases with. It is no secret.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PublicKey([u8; 32]);

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PUBLIC_START}{}", hex::encode(self.0))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl PublicKey {
    /// Reads a public key file, as `release keygen` wrote it.
    ///
    /// # Errors
    /// It cannot be read or holds no public key.
    pub fn load(path: &Path) -> Result<Self, ReleaseError> {
        Self::read(path, File::open(path).map_err(ReleaseError::io(path))?)
    }

    pub(crate) fn read(path: &Path, file: File) -> Result<Self, ReleaseError> {
        let bad = |reason: &str| ReleaseError::Key { path: path.to_owned(), reason: reason.into() };
        let bytes = files::read_bounded(file, MAX_KEY_FILE).map_err(ReleaseError::io(path))?;
        let line = std::str::from_utf8(&bytes).unwrap_or_default().trim();
        if line.starts_with(SECRET_START) {
            return Err(bad(
                "this is the SECRET signing key. It belongs on the owner's computer only: remove it from here",
            ));
        }
        let mut key = [0; 32];
        line.strip_prefix(PUBLIC_START)
            .and_then(|digits| hex::decode_to_slice(digits, &mut key).ok())
            .ok_or_else(|| bad("not a release public key"))?;
        Ok(Self(key))
    }

    /// The manifest in `bytes`, once `signature` (hex) proves that the owner signed exactly these
    /// bytes. There is no way to read a manifest without this check.
    ///
    /// # Errors
    /// The signature is not the owner's for these bytes, or the manifest is not one this version
    /// understands.
    pub fn open(&self, bytes: &[u8], signature: &str) -> Result<Manifest, ReleaseError> {
        hex::decode(signature.trim())
            .ok()
            .filter(|sig| UnparsedPublicKey::new(&ED25519, &self.0).verify(&[DOMAIN, bytes].concat(), sig).is_ok())
            .ok_or_else(|| ReleaseError::refused("the release is not signed with the owner's key"))?;
        Manifest::parse(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_saved_key_signs_what_its_public_key_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.key");
        let made = SecretKey::create(&path).unwrap();
        let loaded = SecretKey::load(&path).unwrap();
        assert_eq!(made.public(), loaded.public());
        let public = dir.path().join("release.pub");
        fs::write(&public, format!("{}\r\n", made.public())).unwrap();
        let public = PublicKey::load(&public).unwrap();
        assert_eq!(public, made.public());
        let signature = loaded.sign(b"text");
        // The signature holds; the text is no manifest.
        let error = public.open(b"text", &signature).unwrap_err().to_string();
        assert!(error.contains("manifest"), "{error}");
    }

    #[test]
    fn a_wrong_signature_is_refused_before_the_manifest_is_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::create(&dir.path().join("a")).unwrap();
        let other = SecretKey::create(&dir.path().join("b")).unwrap();
        let without_domain = hex::encode(key.pair.sign(b"text"));
        for signature in [other.sign(b"text"), key.sign(b"other text"), without_domain, String::new(), "zz".into()] {
            let error = key.public().open(b"text", &signature).unwrap_err().to_string();
            assert!(error.contains("not signed with the owner's key"), "{error}");
        }
    }

    #[test]
    fn keys_do_not_show_in_debug_output_or_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.key");
        let key = SecretKey::create(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let seed = text.strip_prefix(SECRET_START).unwrap().split(':').next().unwrap();
        assert_eq!(seed.len(), 64);
        assert!(!format!("{key:?}").contains(seed));
        let error = format!("{:?}", PublicKey::load(&path).unwrap_err());
        assert!(error.contains("SECRET") && !error.contains(seed), "{error}");
    }

    #[test]
    fn a_damaged_or_wrong_key_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.key");
        let key = SecretKey::create(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let seed = text.split(':').nth(1).unwrap();
        let damaged = text.replace(seed, &seed.chars().rev().collect::<String>());
        // `fs::write` keeps the file and with it who may open it.
        for (text, says) in [(damaged, "damaged"), (key.public().to_string(), "public key"), ("x".into(), "not a")] {
            fs::write(&path, text).unwrap();
            let error = SecretKey::load(&path).unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
        }
    }
}
