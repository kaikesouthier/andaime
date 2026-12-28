//! How many pages each site was asked for, where the owner says how many that may be at most.

use super::{clock, lock};
use andaime_store::now_ms;
use std::collections::HashMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use url::Url;

/// The count of one limit. It is a file with a line for each page, written before its request goes: whatever
/// ends the controller, no site is asked for one page more.
#[derive(Debug)]
pub(super) struct Counted {
    file: PathBuf,
    most: Option<u32>,
    asked: Mutex<HashMap<String, u32>>,
}

impl Counted {
    /// The count so far, for a limit of `most` pages a site.
    pub(super) fn open(file: PathBuf, most: Option<u32>) -> io::Result<Self> {
        let mut asked = HashMap::new();
        if most.is_some() {
            let text = match std::fs::read(&file) {
                Ok(text) => String::from_utf8_lossy(&text).into_owned(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e),
            };
            for host in text.lines().filter_map(|line| line.split('\t').nth(1)) {
                let pages: &mut u32 = asked.entry(host.to_owned()).or_default();
                *pages = pages.saturating_add(1);
            }
            // The power went in the middle of a line: the next one begins on its own.
            if !text.is_empty() && !text.ends_with('\n') {
                append(&file, "\n")?;
            }
        }
        Ok(Self { file, most, asked: Mutex::new(asked) })
    }

    /// The pages `host` was asked for, and the most it may be; `None` where there is no such limit.
    pub(super) fn of(&self, host: &str) -> Option<(u32, u32)> {
        let most = self.most?;
        Some((lock(&self.asked).get(host).copied().unwrap_or_default(), most))
    }

    /// The limit, when `host` was asked for as many pages as it may be.
    pub(super) fn spent(&self, host: &str) -> Option<u32> {
        self.of(host).filter(|(asked, most)| asked >= most).map(|(_, most)| most)
    }

    /// Counts the page at `url` of `host`, which is asked for next. Only one request goes to a site at a time, so
    /// nobody takes the same last page.
    ///
    /// # Errors
    /// It could not be written down, so it may not be asked for.
    pub(super) async fn count(&self, host: &str, url: &Url) -> io::Result<()> {
        if self.most.is_none() {
            return Ok(());
        }
        let (file, line) = (self.file.clone(), format!("{}\t{host}\t{url}\n", clock(now_ms())));
        tokio::task::spawn_blocking(move || append(&file, &line)).await.map_err(io::Error::other)??;
        let mut asked = lock(&self.asked);
        let pages = asked.entry(host.to_owned()).or_default();
        *pages = pages.saturating_add(1);
        Ok(())
    }
}

/// Adds `line` to `file`, down to the disk.
fn append(file: &Path, line: &str) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(file)?;
    file.write_all(line.as_bytes())?;
    file.sync_data()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_count_outlives_the_controller_also_after_half_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pages.tsv");
        let url = |n: u32| Url::parse(&format!("https://a.org/{n}")).unwrap();
        let counted = Counted::open(file.clone(), Some(3)).unwrap();
        assert_eq!((counted.of("a.org"), counted.spent("a.org")), (Some((0, 3)), None));
        counted.count("a.org", &url(1)).await.unwrap();
        counted.count("b.org", &url(1)).await.unwrap();
        append(&file, "2026-12-28 05:00:00.000\ta.org\thttps://a.o").unwrap();
        let counted = Counted::open(file.clone(), Some(3)).unwrap();
        assert_eq!(counted.of("a.org"), Some((2, 3)), "a page that may have been asked for counts");
        counted.count("a.org", &url(3)).await.unwrap();
        for counted in [counted, Counted::open(file.clone(), Some(3)).unwrap()] {
            assert_eq!((counted.spent("a.org"), counted.of("b.org")), (Some(3), Some((1, 3))));
        }
        assert_eq!(Counted::open(file, Some(4)).unwrap().spent("a.org"), None, "the owner allows more");
    }

    #[tokio::test]
    async fn nothing_is_counted_without_a_limit_and_nothing_goes_uncounted_with_one() {
        let dir = tempfile::tempdir().unwrap();
        let url = Url::parse("https://a.org/").unwrap();
        let free = Counted::open(dir.path().join("free.tsv"), None).unwrap();
        free.count("a.org", &url).await.unwrap();
        assert_eq!((free.of("a.org"), dir.path().join("free.tsv").exists()), (None, false));
        // A folder in its place cannot be written to.
        let counted = Counted::open(dir.path().join("none").join("pages.tsv"), Some(3)).unwrap();
        counted.count("a.org", &url).await.unwrap_err();
        assert_eq!(counted.of("a.org"), Some((0, 3)));
    }
}
