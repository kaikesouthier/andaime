//! The pages that were read, on disk: one file each, its first line what the site said of it, the
//! rest the page, packed.

use andaime_store::now_ms;
use axum::body::Bytes;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How long an answer that is no page is kept at most: one that moved, or that is not there.
pub(super) const NO_PAGE_KEPT: Duration = Duration::from_secs(24 * 3600);

/// What a site answered to a request for a page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Said {
    pub(crate) url: String,
    pub(crate) status: u16,
    /// Where it moved to, in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) content_type: Option<String>,
    /// What it is, when it is no web page and only those are read: then it has no body here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dropped: Option<String>,
    /// When, in Unix milliseconds.
    pub(crate) at: i64,
}

/// A page, or what a site answered in its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Page {
    pub(crate) said: Said,
    pub(crate) body: Bytes,
}

/// The store of one limit.
#[derive(Debug)]
pub(super) struct Kept {
    dir: PathBuf,
    keep: Duration,
    /// How long an answer that is no page is kept.
    keep_others: Duration,
}

/// Whether an answer with `status` is kept: a page, one that moved, or one that is not there. Everything
/// else may be another the next time.
pub(super) const fn keeps(status: u16) -> bool {
    matches!(status, 200 | 301 | 302 | 303 | 307 | 308 | 404 | 410)
}

/// How long ago `page` was read.
pub(super) fn age(page: &Page) -> Duration {
    Duration::from_millis(now_ms().saturating_sub(page.said.at).unsigned_abs())
}

impl Kept {
    pub(super) fn new(dir: PathBuf, keep: Duration, keep_others: Duration) -> Self {
        Self { dir, keep, keep_others: keep_others.min(keep) }
    }

    fn file(&self, url: &str) -> PathBuf {
        let name = hex::encode(Sha256::digest(url.as_bytes()));
        let (first, rest) = name.split_at(2);
        self.dir.join(first).join(rest)
    }

    /// How long an answer with `status` is given.
    fn age(&self, status: u16) -> Duration {
        if status == 200 { self.keep } else { self.keep_others }
    }

    /// The page at `url`, if it was read and is not too old.
    pub(super) async fn get(&self, url: &str) -> Option<Page> {
        self.get_of_any_kind(url).await.filter(|page| age(page) < self.age(page.said.status))
    }

    /// The same, and an answer that is no page as long as if it were one.
    pub(super) async fn get_of_any_kind(&self, url: &str) -> Option<Page> {
        let (file, asked) = (self.file(url), url.to_owned());
        let page = tokio::task::spawn_blocking(move || read(&file)).await.ok()?;
        let page = match page {
            Ok(page) => page,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => {
                tracing::warn!(url = %asked, error = %e, "a kept page could not be read; it is fetched again");
                return None;
            }
        };
        (page.said.url == asked && age(&page) < self.keep).then_some(page)
    }

    /// Keeps `page`.
    pub(super) async fn put(&self, page: &Page) {
        let (file, page) = (self.file(&page.said.url), page.clone());
        let url = page.said.url.clone();
        let wrote = tokio::task::spawn_blocking(move || write(&file, &page)).await;
        if let Err(e) = wrote.unwrap_or_else(|e| Err(io::Error::other(e))) {
            tracing::warn!(%url, error = %e, "a page could not be kept; it is fetched again when it is asked for");
        }
    }

    /// Removes the pages that are too old to be given.
    pub(super) async fn sweep(&self) {
        let (dir, keep) = (self.dir.clone(), self.keep);
        let swept = tokio::task::spawn_blocking(move || sweep(&dir, keep)).await;
        if let Err(e) = swept.unwrap_or_else(|e| Err(io::Error::other(e))) {
            tracing::warn!(error = %e, "old pages could not be removed");
        }
    }
}

fn read(file: &Path) -> io::Result<Page> {
    let whole = std::fs::read(file)?;
    let wrong = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    let end = whole.iter().position(|b| *b == b'\n').ok_or_else(|| wrong("it has no first line"))?;
    let (head, packed) = whole.split_at(end);
    let said: Said = serde_json::from_slice(head)?;
    let mut body = Vec::new();
    GzDecoder::new(packed.get(1..).unwrap_or_default()).read_to_end(&mut body)?;
    Ok(Page { said, body: body.into() })
}

fn write(file: &Path, page: &Page) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = file.parent().ok_or_else(|| io::Error::other("it has no folder"))?;
    std::fs::create_dir_all(dir)?;
    let mut whole = serde_json::to_vec(&page.said)?;
    whole.push(b'\n');
    let mut packer = GzEncoder::new(whole, Compression::default());
    packer.write_all(&page.body)?;
    let whole = packer.finish()?;
    // Whole or not at all: a controller that is killed leaves no half page.
    let part = dir.join(format!("part-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&part, whole)?;
    std::fs::rename(&part, file).inspect_err(|_| drop(std::fs::remove_file(&part)))
}

fn sweep(dir: &Path, keep: Duration) -> io::Result<()> {
    let folders = match std::fs::read_dir(dir) {
        Ok(folders) => folders,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for folder in folders {
        for file in std::fs::read_dir(folder?.path())? {
            let file = file?;
            let age = file.metadata()?.modified()?.elapsed().unwrap_or_default();
            // Half a page is one a killed controller left.
            let half = file.file_name().to_string_lossy().starts_with("part-") && age > Duration::from_secs(3600);
            if age > keep || half {
                std::fs::remove_file(file.path())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str, status: u16, at: i64) -> Page {
        let content_type = Some("text/html".into());
        let said = Said { url: url.into(), status, location: None, content_type, dropped: None, at };
        Page { said, body: Bytes::from("<p>hello</p>\n".repeat(50)) }
    }

    #[tokio::test]
    async fn a_page_comes_back_as_it_was_until_it_is_too_old() {
        let dir = tempfile::tempdir().unwrap();
        let two_days = Duration::from_secs(48 * 3600);
        let kept = Kept::new(dir.path().join("pages"), two_days, NO_PAGE_KEPT);
        assert_eq!(kept.get("https://a.org/").await, None);
        kept.sweep().await;

        let hour = 3600 * 1000;
        let new = page("https://a.org/x?y=1", 200, now_ms() - 30 * hour);
        kept.put(&new).await;
        assert_eq!(kept.get("https://a.org/x?y=1").await, Some(new));
        assert_eq!(kept.get("https://a.org/x?y=2").await, None);
        for (status, hours, there) in [(200, 49, false), (404, 23, true), (404, 25, false), (301, 23, true)] {
            kept.put(&page("https://a.org/z", status, now_ms() - hours * hour)).await;
            assert_eq!(kept.get("https://a.org/z").await.is_some(), there, "{status} after {hours} h");
        }
        let all_as_long = Kept::new(dir.path().join("pages"), two_days, Duration::MAX);
        for (hours, there) in [(25, true), (49, false)] {
            all_as_long.put(&page("https://a.org/z", 404, now_ms() - hours * hour)).await;
            assert_eq!(all_as_long.get("https://a.org/z").await.is_some(), there, "{hours} h");
        }
    }

    #[tokio::test]
    async fn half_a_page_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let kept = Kept::new(dir.path().to_owned(), Duration::from_secs(3600), NO_PAGE_KEPT);
        kept.put(&page("https://a.org/", 200, now_ms())).await;
        let file = kept.file("https://a.org/");
        let whole = std::fs::read(&file).unwrap();
        std::fs::write(&file, &whole[..whole.len() - 9]).unwrap();
        assert_eq!(kept.get("https://a.org/").await, None);
        kept.sweep().await;
        assert!(file.exists(), "it is not old");
        Kept::new(dir.path().to_owned(), Duration::ZERO, NO_PAGE_KEPT).sweep().await;
        assert!(!file.exists());
    }

    #[test]
    fn only_answers_that_stay_are_kept() {
        assert!([200, 301, 404, 410].into_iter().all(keeps));
        assert!(![0, 206, 304, 400, 403, 429, 500, 503].into_iter().any(keeps));
    }
}
