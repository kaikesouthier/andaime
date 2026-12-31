//! The signed releases this controller holds for its workers.
//!
//! `andaime release add` puts them there; [`crate::hub`] rolls them out. A release is a folder named
//! by the sha256 of its binary. The controller checks the owner's signature so that nothing useless
//! is stored or offered. No worker relies on that: each checks for itself.

use andaime_release::{
    BINARY_FILE, MANIFEST_FILE, Manifest, PublicKey, Release, ReleaseError, SIGNATURE_FILE, check_release, read_release,
};
use axum::body::Body;
use axum::http::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::path::{Path, PathBuf};
use std::{fs, io};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio_util::io::ReaderStream;

/// The folder in the data dir.
const FOLDER: &str = "releases";
/// Where a release lies until it is complete and checked.
const INCOMING: &str = ".incoming";
/// Releases kept for each target: the newest.
const KEPT: usize = 3;

/// The stored releases, and the owner's public key they are checked with.
#[derive(Clone, Debug)]
pub struct Releases {
    folder: PathBuf,
    key: PathBuf,
}

impl Releases {
    #[must_use]
    pub fn new(data_dir: &Path, key: &Path) -> Self {
        Self { folder: data_dir.join(FOLDER), key: key.to_owned() }
    }

    /// Whether this controller has the owner's public key; without it it accepts no release.
    #[must_use]
    pub fn has_key(&self) -> bool {
        self.key.exists()
    }

    /// Checks the release in `from`, stores a copy, and removes the oldest beyond those kept. One
    /// that is there already is stored anew, which repairs it. For the command line: it reads and
    /// writes files.
    ///
    /// # Errors
    /// There is no public key, the release is not the owner's or not intact, or a file failed.
    pub fn add(&self, from: &Path) -> Result<Manifest, ReleaseError> {
        let key = PublicKey::load(&self.key)?;
        let incoming = self.folder.join(INCOMING);
        remove_folder(&incoming)?;
        let stored = self.receive(from, &incoming, &key);
        if stored.is_err() {
            // The error to tell is the first one.
            let _ = remove_folder(&incoming);
        }
        let manifest = stored?;
        for old in self.superseded(&key, &manifest) {
            remove_folder(&self.folder.join(old.sha256))?;
        }
        Ok(manifest)
    }

    fn receive(&self, from: &Path, incoming: &Path, key: &PublicKey) -> Result<Manifest, ReleaseError> {
        fs::create_dir_all(incoming).map_err(at(incoming))?;
        for name in [MANIFEST_FILE, SIGNATURE_FILE, BINARY_FILE] {
            let source = from.join(name);
            fs::copy(&source, incoming.join(name)).map_err(at(&source))?;
        }
        // The copy: what is in `from` may change.
        let manifest = check_release(incoming, key)?.manifest;
        if let Some(other) = self.read_all(key).into_iter().find(|stored| {
            stored.version == manifest.version
                && stored.build == manifest.build
                && stored.target == manifest.target
                && stored.sha256 != manifest.sha256
        }) {
            return Err(ReleaseError::Refused(format!(
                "another binary is already stored for version {} build {} of {} ({}); give this one a newer build \
                 number",
                manifest.version, manifest.build, manifest.target, other.sha256,
            )));
        }
        let folder = self.folder.join(&manifest.sha256);
        remove_folder(&folder)?;
        fs::rename(incoming, &folder).map_err(at(&folder))?;
        Ok(manifest)
    }

    /// The releases for `added`'s target that are not worth keeping beside it.
    fn superseded(&self, key: &PublicKey, added: &Manifest) -> Vec<Manifest> {
        let mut same = self.read_all(key);
        same.retain(|m| m.target == added.target);
        same.into_iter().skip(KEPT).filter(|m| m.sha256 != added.sha256).collect()
    }

    /// Newest first. What cannot be read or is not the owner's is left out, with a line in the log.
    fn read_all(&self, key: &PublicKey) -> Vec<Manifest> {
        let Ok(entries) = fs::read_dir(&self.folder) else { return Vec::new() };
        let mut found: Vec<Manifest> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name() != INCOMING)
            .filter_map(|entry| match read_release(&entry.path(), key) {
                Ok(release) if entry.file_name() == release.manifest.sha256.as_str() => Some(release.manifest),
                Ok(_) => None,
                Err(e) => {
                    tracing::debug!(error = %e, "left out a stored release");
                    None
                }
            })
            .collect();
        found.sort_by(|a, b| b.build.cmp(&a.build).then_with(|| a.sha256.cmp(&b.sha256)));
        found
    }

    /// The stored releases, newest first: none without the owner's public key.
    pub async fn list(&self) -> Vec<Manifest> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || match PublicKey::load(&this.key) {
            Ok(key) => this.read_all(&key),
            Err(e) => {
                tracing::debug!(error = %e, "no usable release key");
                Vec::new()
            }
        })
        .await
        .unwrap_or_default()
    }

    /// The release whose binary has this sha256, to offer it to a worker.
    ///
    /// # Errors
    /// It is not stored, or not the owner's any more.
    pub async fn get(&self, sha256: &str) -> Result<Release, ReleaseError> {
        let Some(folder) = self.folder_of(sha256) else {
            return Err(ReleaseError::Refused("that is not the sha256 of a release".into()));
        };
        let key = self.key.clone();
        tokio::task::spawn_blocking(move || read_release(&folder, &PublicKey::load(&key)?))
            .await
            .map_err(|_| ReleaseError::Refused("the release could not be read".into()))?
    }

    /// The binary with this sha256, or `None` if it is not stored.
    pub(crate) fn binary(&self, sha256: &str) -> Option<PathBuf> {
        Some(self.folder_of(sha256)?.join(BINARY_FILE))
    }

    /// `None` for anything but a sha256, which could name another folder.
    fn folder_of(&self, sha256: &str) -> Option<PathBuf> {
        let is_sha256 = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit());
        is_sha256.then(|| self.folder.join(sha256))
    }
}

/// Sends the file at `path`, from the byte on that a `Range: bytes=<first>-` asks for: that is how a
/// worker goes on after a cut. Any other range gets the whole file, as HTTP allows.
pub(crate) async fn send(path: &Path, headers: &HeaderMap) -> Response {
    let opened = async {
        let file = tokio::fs::File::open(path).await?;
        let size = file.metadata().await?.len();
        Ok::<_, io::Error>((file, size))
    };
    let (mut file, size) = match opened.await {
        Ok(opened) => opened,
        Err(e) => {
            tracing::warn!(error = %e, "a release a worker asks for is gone");
            return (StatusCode::NOT_FOUND, "this release is not stored any more").into_response();
        }
    };
    let first = headers
        .get(RANGE)
        .and_then(|v| v.to_str().ok()?.strip_prefix("bytes=")?.strip_suffix('-')?.parse::<u64>().ok());
    let from = first.unwrap_or(0);
    if first.is_some() && from >= size {
        return (StatusCode::RANGE_NOT_SATISFIABLE, [(CONTENT_RANGE, format!("bytes */{size}"))]).into_response();
    }
    if let Err(e) = file.seek(io::SeekFrom::Start(from)).await {
        tracing::warn!(error = %e, "could not read a release");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let headers = [
        (CONTENT_TYPE, "application/octet-stream".to_owned()),
        (ACCEPT_RANGES, "bytes".to_owned()),
        (CONTENT_LENGTH, (size - from).to_string()),
    ];
    let body = Body::from_stream(ReaderStream::with_capacity(file.take(size - from), 64 << 10));
    if first.is_some() {
        let range = [(CONTENT_RANGE, format!("bytes {from}-{}/{size}", size - 1))];
        (StatusCode::PARTIAL_CONTENT, headers, range, body).into_response()
    } else {
        (headers, body).into_response()
    }
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> ReleaseError + '_ {
    move |source| ReleaseError::Io { path: path.to_owned(), source }
}

fn remove_folder(path: &Path) -> Result<(), ReleaseError> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(at(path)(e)),
        _ => Ok(()),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use andaime_release::{Release, SecretKey, TARGET, sign_release};
    use std::path::{Path, PathBuf};
    use std::sync::LazyLock;

    static KEYS: LazyLock<(tempfile::TempDir, SecretKey)> = LazyLock::new(|| {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::create(&dir.path().join("release.key")).unwrap();
        (dir, key)
    });

    /// Writes the test owner's public key into `dir`.
    pub(crate) fn public_key(dir: &Path) -> PathBuf {
        let path = dir.join("release.pub");
        std::fs::write(&path, format!("{}\n", KEYS.1.public())).unwrap();
        path
    }

    /// A signed release of a file that says it is this build.
    pub(crate) fn release(dir: &Path, version: &str, build: u64) -> Release {
        let binary = dir.join(format!("built-{version}-{build}"));
        std::fs::write(&binary, binary_of(version, build)).unwrap();
        sign_release(&KEYS.1, &binary, &dir.join(format!("signed-{version}-{build}")), build).unwrap()
    }

    /// A signed release of another binary with the same version and build, from another commit.
    pub(crate) fn release_like(dir: &Path, version: &str, build: u64, commit: &str) -> Release {
        let binary = dir.join(format!("built-{version}-{build}-{commit}"));
        let mark = format!("andaime-build-mark-1|{version}|{commit}|{build}|{TARGET}|");
        std::fs::write(&binary, format!("{mark:192}")).unwrap();
        sign_release(&KEYS.1, &binary, &dir.join(format!("signed-{version}-{build}-{commit}")), build).unwrap()
    }

    fn binary_of(version: &str, build: u64) -> String {
        format!("{:192}", format!("andaime-build-mark-1|{version}|abc|{build}|{TARGET}|"))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{public_key, release, release_like};
    use super::*;

    #[tokio::test]
    async fn the_owners_releases_are_stored_newest_first_and_the_oldest_removed() {
        let dir = tempfile::tempdir().unwrap();
        let releases = Releases::new(&dir.path().join("data"), &public_key(dir.path()));
        assert!(releases.has_key() && releases.list().await.is_empty());
        for build in [3, 1, 2, 5, 4] {
            let signed = release(dir.path(), "0.2.0", build);
            assert_eq!(releases.add(signed.binary.parent().unwrap()).unwrap(), signed.manifest);
        }
        let list = releases.list().await;
        assert_eq!(list.iter().map(|m| m.build).collect::<Vec<_>>(), [5, 4, 3]);
        let stored = releases.get(&list[0].sha256).await.unwrap();
        assert_eq!(stored.manifest, list[0]);
        assert_eq!(fs::read(&stored.binary).unwrap(), fs::read(dir.path().join("built-0.2.0-5")).unwrap());

        // Older than all it keeps: the owner asked for it, so it stays until the next one.
        releases.add(&dir.path().join("signed-0.2.0-1")).unwrap();
        assert_eq!(releases.list().await.last().unwrap().build, 1);

        // Adding it again repairs it.
        fs::write(&stored.binary, "cut").unwrap();
        releases.add(&dir.path().join("signed-0.2.0-5")).unwrap();
        assert!(list[0].check_binary(&stored.binary).is_ok());
    }

    #[tokio::test]
    async fn a_download_goes_on_where_it_was_cut() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("andaime");
        fs::write(&path, "0123456789").unwrap();
        let get = async |range: Option<&str>| {
            let headers = range.map(|r| (RANGE, r.parse().unwrap())).into_iter().collect();
            let answer = send(&path, &headers).await;
            let header = |name| answer.headers().get(name).map(|v| v.to_str().unwrap().to_owned());
            let (status, range, length) = (answer.status().as_u16(), header(CONTENT_RANGE), header(CONTENT_LENGTH));
            let body = axum::body::to_bytes(answer.into_body(), 100).await.unwrap();
            assert!(length.is_none_or(|l| l == body.len().to_string()));
            (status, range, String::from_utf8(body.to_vec()).unwrap())
        };
        assert_eq!(get(None).await, (200, None, "0123456789".into()));
        assert_eq!(get(Some("bytes=0-")).await, (206, Some("bytes 0-9/10".into()), "0123456789".into()));
        assert_eq!(get(Some("bytes=7-")).await, (206, Some("bytes 7-9/10".into()), "789".into()));
        for whole in ["bytes=2-5", "bytes=-3", "lines=1-", "bytes=x-"] {
            assert_eq!(get(Some(whole)).await, (200, None, "0123456789".into()), "{whole}");
        }
        assert_eq!(get(Some("bytes=10-")).await, (416, Some("bytes */10".into()), String::new()));
        fs::remove_file(&path).unwrap();
        assert_eq!(get(None).await.0, 404);
    }

    #[tokio::test]
    async fn nothing_but_an_intact_release_of_the_owner_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let folder = |name: &str| dir.path().join("data").join(FOLDER).join(name);
        let signed = release(dir.path(), "0.2.0", 7);
        let from = signed.binary.parent().unwrap().to_owned();
        let without_key = Releases::new(&dir.path().join("data"), &dir.path().join("none.pub"));
        assert!(without_key.add(&from).is_err() && !without_key.has_key());

        let releases = Releases::new(&dir.path().join("data"), &public_key(dir.path()));
        fs::write(&signed.binary, "other bytes").unwrap();
        assert!(releases.add(&from).is_err());
        assert!(!folder(INCOMING).exists() && releases.list().await.is_empty());

        // A folder someone else filled is neither listed nor offered.
        let sha = "ab".repeat(32);
        fs::create_dir_all(folder(&sha)).unwrap();
        fs::write(folder(&sha).join(MANIFEST_FILE), "{}").unwrap();
        fs::write(folder(&sha).join(SIGNATURE_FILE), "00").unwrap();
        assert!(releases.list().await.is_empty() && releases.get(&sha).await.is_err());
        let short = "ab".repeat(31);
        for not_a_sha in ["", "..", "../../etc", &short] {
            assert!(releases.get(not_a_sha).await.is_err() && releases.binary(not_a_sha).is_none());
        }
    }

    #[tokio::test]
    async fn two_binaries_cannot_claim_one_version_and_build() {
        let dir = tempfile::tempdir().unwrap();
        let releases = Releases::new(&dir.path().join("data"), &public_key(dir.path()));
        let first = release_like(dir.path(), "0.2.0", 7, "abc");
        let stored = releases.add(first.binary.parent().unwrap()).unwrap();
        let second = release_like(dir.path(), "0.2.0", 7, "def");
        let error = releases.add(second.binary.parent().unwrap()).unwrap_err().to_string();
        assert!(error.contains("already stored") && error.contains("newer build"), "{error}");
        assert_eq!(releases.list().await, vec![stored.clone()]);

        // The same release may be added again: that repairs it.
        let binary = releases.folder.join(&stored.sha256).join(BINARY_FILE);
        fs::write(&binary, "cut").unwrap();
        releases.add(first.binary.parent().unwrap()).unwrap();
        assert!(stored.check_binary(&binary).is_ok());

        // A newer build of the same code is another release.
        let newer = release_like(dir.path(), "0.2.0", 8, "def");
        releases.add(newer.binary.parent().unwrap()).unwrap();
        assert_eq!(releases.list().await.len(), 2);
    }
}
