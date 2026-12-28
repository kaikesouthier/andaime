//! A release: the binary, the manifest that names its exact bytes, and the owner's signature.

use crate::{Identity, PublicKey, ReleaseError, SecretKey, files};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// The files of a release, in its folder.
pub const MANIFEST_FILE: &str = "manifest.json";
/// The signature, as hex.
pub const SIGNATURE_FILE: &str = "manifest.sig";
pub const BINARY_FILE: &str = "andaime";

const FORMAT: u32 = 1;
const PRODUCT: &str = "andaime";
/// Bounds on what is read before anything about it is known to be true.
pub(crate) const MAX_MANIFEST: u64 = 4096;
pub(crate) const MAX_SIGNATURE: u64 = 256;
const MAX_BINARY: u64 = 512 << 20;
/// How far ahead of the signer's clock a build may be.
const CLOCK_SLACK_SECS: u64 = 24 * 3600;

/// What the owner signs. [`PublicKey::open`] is the only way to get one from bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    format: u32,
    product: String,
    pub version: String,
    pub commit: String,
    /// Unix seconds of the build: a machine only goes to a higher one.
    pub build: u64,
    pub target: String,
    /// Of the binary, as lowercase hex.
    pub sha256: String,
    /// Of the binary, in bytes.
    pub size: u64,
}

impl Manifest {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, ReleaseError> {
        // Only this part is the same in every format.
        #[derive(Deserialize)]
        struct AnyFormat {
            format: u32,
        }
        let unreadable = |e: serde_json::Error| ReleaseError::Refused(format!("the manifest cannot be read: {e}"));
        let AnyFormat { format } = serde_json::from_slice(bytes).map_err(unreadable)?;
        if format != FORMAT {
            return Err(ReleaseError::Refused(format!(
                "the manifest has format {format}, and this version of Andaime reads only format {FORMAT}"
            )));
        }
        let manifest: Self = serde_json::from_slice(bytes).map_err(unreadable)?;
        let identity = manifest.identity();
        let sha_ok = manifest.sha256.len() == 64 && manifest.sha256.bytes().all(|b| b"0123456789abcdef".contains(&b));
        let problem = if manifest.product != PRODUCT {
            "it is for another product"
        } else if !identity.has_known_target() {
            "it is for a target Andaime is not made for"
        } else if !identity.is_valid() {
            "its version or commit is malformed"
        } else if manifest.build == 0 {
            "it has no build number"
        } else if !sha_ok {
            "its sha256 is malformed"
        } else if !(1..=MAX_BINARY).contains(&manifest.size) {
            "the size it gives is out of bounds"
        } else {
            return Ok(manifest);
        };
        Err(ReleaseError::Refused(format!("the manifest is not acceptable: {problem}")))
    }

    /// What the binary must say it is.
    #[must_use]
    pub fn identity(&self) -> Identity {
        Identity {
            version: self.version.clone(),
            commit: self.commit.clone(),
            build: self.build,
            target: self.target.clone(),
        }
    }

    /// Checks that the file at `path` is the binary this manifest names, and that the binary says
    /// the same of itself. Root relies on the second part later: it reads the installed build
    /// number, which no older release may replace, from the binary.
    ///
    /// # Errors
    /// It is another binary, or cannot be read.
    pub fn check_binary(&self, path: &Path) -> Result<(), ReleaseError> {
        let file = File::open(path).map_err(ReleaseError::io(path))?;
        let (sha256, size) = files::sha256(file).map_err(ReleaseError::io(path))?;
        if (sha256.as_str(), size) != (self.sha256.as_str(), self.size) {
            return Err(ReleaseError::refused("the binary is not the one the manifest names (its bytes differ)"));
        }
        if Identity::of_file(path)? != Some(self.identity()) {
            return Err(ReleaseError::refused("the binary says it is another build than the manifest says"));
        }
        Ok(())
    }
}

/// A checked release in a folder.
#[derive(Clone, Debug)]
pub struct Release {
    pub manifest: Manifest,
    /// The signed bytes: what travels to a worker, never `manifest` written out again.
    pub manifest_bytes: Vec<u8>,
    pub signature: String,
    pub binary: PathBuf,
}

/// Reads what the release in `dir` says it is, and checks that the owner said so. Its binary may
/// still be anything: see [`check_release`].
///
/// # Errors
/// The manifest or its signature is missing or too large, or not the owner's.
pub fn read_release(dir: &Path, key: &PublicKey) -> Result<Release, ReleaseError> {
    let read = |name: &str, max| {
        let path = dir.join(name);
        File::open(&path).and_then(|f| files::read_bounded(f, max)).map_err(ReleaseError::io(&path))
    };
    let manifest_bytes = read(MANIFEST_FILE, MAX_MANIFEST)?;
    let signature = String::from_utf8_lossy(&read(SIGNATURE_FILE, MAX_SIGNATURE)?).trim().to_owned();
    let manifest = key.open(&manifest_bytes, &signature)?;
    Ok(Release { manifest, manifest_bytes, signature, binary: dir.join(BINARY_FILE) })
}

/// Checks everything about the release in `dir`: the signature, the manifest and the binary.
///
/// # Errors
/// A file is missing or too large, or the release is not the owner's or not intact.
pub fn check_release(dir: &Path, key: &PublicKey) -> Result<Release, ReleaseError> {
    let release = read_release(dir, key)?;
    release.manifest.check_binary(&release.binary)?;
    Ok(release)
}

/// Makes a release of `binary` in `out`, a new or empty folder. What the release says of the binary
/// comes from the binary itself. `now` is the time in unix seconds.
///
/// # Errors
/// The binary is not a build of Andaime that may be released, or the files cannot be written.
pub fn sign_release(key: &SecretKey, binary: &Path, out: &Path, now: u64) -> Result<Release, ReleaseError> {
    let empty = fs::create_dir_all(out).and_then(|()| Ok(fs::read_dir(out)?.next().is_none()));
    if !empty.map_err(ReleaseError::io(out))? {
        return Err(ReleaseError::Refused(format!("{}: this folder is not empty", out.display())));
    }
    // From here on only the copy counts: the build may write over the original at any moment.
    let copy = out.join(BINARY_FILE);
    let result =
        fs::copy(binary, &copy).map_err(ReleaseError::io(binary)).and_then(|_| sign_copy(key, &copy, out, now));
    if result.is_err() {
        for name in [BINARY_FILE, MANIFEST_FILE, SIGNATURE_FILE] {
            let _ = files::remove_if_there(&out.join(name));
        }
    }
    result
}

fn sign_copy(key: &SecretKey, copy: &Path, out: &Path, now: u64) -> Result<Release, ReleaseError> {
    let Some(Identity { version, commit, build, target }) = Identity::of_file(copy)? else {
        return Err(ReleaseError::refused(
            "the binary has no build mark: it is not Andaime, or from before releases were signed",
        ));
    };
    if build == 0 {
        return Err(ReleaseError::refused(
            "the binary has no build number: build it with ANDAIME_BUILD set to the time in unix seconds",
        ));
    }
    if build > now.saturating_add(CLOCK_SLACK_SECS) {
        // Machines refuse anything older than what they run, so this one would lock out every
        // release until its own time has come.
        return Err(ReleaseError::refused("the binary's build number lies in the future: check the clock and rebuild"));
    }
    let file = File::open(copy).map_err(ReleaseError::io(copy))?;
    let (sha256, size) = files::sha256(file).map_err(ReleaseError::io(copy))?;
    let manifest = Manifest { format: FORMAT, product: PRODUCT.into(), version, commit, build, target, sha256, size };
    let mut bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| ReleaseError::Io { path: out.join(MANIFEST_FILE), source: io::Error::other(e) })?;
    bytes.push(b'\n');
    let write = |name: &str, bytes: &[u8]| {
        let path = out.join(name);
        files::replace(&path, bytes, 0o644).map_err(ReleaseError::io(&path))
    };
    write(MANIFEST_FILE, &bytes)?;
    write(SIGNATURE_FILE, format!("{}\n", key.sign(&bytes)).as_bytes())?;
    // As every machine will check it.
    check_release(out, &key.public())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::mark_of;
    use serde_json::{Value, json};

    const NOW: u64 = 1_800_000_000;

    fn identity(build: u64) -> Identity {
        Identity { version: "0.2.0".into(), commit: "7ca4855".into(), build, target: "x86_64-unknown-linux-gnu".into() }
    }

    /// A folder with a key and a made-up binary of build `build`.
    fn bench(build: u64) -> (tempfile::TempDir, SecretKey) {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::create(&dir.path().join("release.key")).unwrap();
        fs::write(dir.path().join("built"), [b"ELF".to_vec(), mark_of(&identity(build)), vec![7; 500]].concat())
            .unwrap();
        (dir, key)
    }

    #[test]
    fn a_signed_release_checks_out_and_says_what_the_binary_says() {
        let (dir, key) = bench(NOW);
        let out = dir.path().join("out");
        let made = sign_release(&key, &dir.path().join("built"), &out, NOW).unwrap();
        assert_eq!(made.manifest.identity(), identity(NOW));
        assert_eq!(made.manifest.size, 3 + 192 + 500);
        let checked = check_release(&out, &key.public()).unwrap();
        assert_eq!(checked.manifest, made.manifest);
        let error = sign_release(&key, &dir.path().join("built"), &out, NOW).unwrap_err().to_string();
        assert!(error.contains("not empty"), "{error}");
    }

    #[test]
    fn only_a_build_that_machines_can_later_go_on_from_is_signed() {
        for (build, says) in [(0, "no build number"), (NOW + CLOCK_SLACK_SECS + 1, "in the future")] {
            let (dir, key) = bench(build);
            let out = dir.path().join("out");
            let error = sign_release(&key, &dir.path().join("built"), &out, NOW).unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
            assert_eq!(fs::read_dir(&out).unwrap().count(), 0, "nothing is left to be taken for a release");
        }
        let (dir, key) = bench(NOW);
        fs::write(dir.path().join("built"), "#!/bin/sh").unwrap();
        let error = sign_release(&key, &dir.path().join("built"), &dir.path().join("out"), NOW).unwrap_err();
        assert!(error.to_string().contains("no build mark"), "{error}");
    }

    #[test]
    fn a_changed_file_or_another_key_is_refused() {
        let (dir, key) = bench(NOW);
        let out = dir.path().join("out");
        sign_release(&key, &dir.path().join("built"), &out, NOW).unwrap();
        let (_other_dir, other) = bench(NOW);
        assert!(check_release(&out, &other.public()).is_err());

        let mut binary = fs::read(out.join(BINARY_FILE)).unwrap();
        *binary.last_mut().unwrap() ^= 1;
        fs::write(out.join(BINARY_FILE), &binary).unwrap();
        let error = check_release(&out, &key.public()).unwrap_err().to_string();
        assert!(error.contains("its bytes differ"), "{error}");

        let manifest = fs::read_to_string(out.join(MANIFEST_FILE)).unwrap();
        fs::write(out.join(MANIFEST_FILE), manifest.replace("0.2.0", "0.3.0")).unwrap();
        let error = check_release(&out, &key.public()).unwrap_err().to_string();
        assert!(error.contains("not signed"), "{error}");
        fs::write(out.join(MANIFEST_FILE), vec![b' '; 5000]).unwrap();
        assert!(check_release(&out, &key.public()).unwrap_err().to_string().contains("larger than"));
    }

    #[test]
    fn a_manifest_of_another_kind_is_refused_even_with_the_owners_signature() {
        let good = json!({
            "format": 1, "product": "andaime", "version": "0.2.0", "commit": "7ca4855", "build": 5,
            "target": "x86_64-unknown-linux-gnu", "sha256": "ab".repeat(32), "size": 10,
        });
        let parse = |v: &Value| Manifest::parse(&serde_json::to_vec(v).unwrap());
        parse(&good).unwrap();
        for (field, value, says) in [
            ("format", json!(2), "format 2"),
            ("product", json!("other"), "another product"),
            ("target", json!("sparc-sun-solaris"), "target"),
            ("version", json!("1\n2"), "malformed"),
            ("commit", json!("a b"), "malformed"),
            ("build", json!(0), "no build number"),
            ("sha256", json!("AB".repeat(32)), "sha256"),
            ("size", json!(0), "size"),
            ("size", json!(MAX_BINARY + 1), "size"),
            ("size", json!(-1), "cannot be read"),
            ("extra", json!(1), "unknown field"),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            let error = parse(&bad).unwrap_err().to_string();
            assert!(error.contains(says), "{field}: {error}");
        }
    }

    #[test]
    fn a_binary_that_is_another_build_than_its_manifest_says_is_refused() {
        let (dir, key) = bench(NOW);
        let out = dir.path().join("out");
        let release = sign_release(&key, &dir.path().join("built"), &out, NOW).unwrap();
        // Signed by hand, not with `sign_release`.
        let wrong = Manifest { build: NOW + 1, ..release.manifest };
        let error = wrong.check_binary(&release.binary).unwrap_err().to_string();
        assert!(error.contains("another build"), "{error}");
    }
}
