//! What the mirror keeps on the disk, and the downloads on their way.
//!
//! Each file lies there as it is served, `<key>` with what is known about it in `<key>.json`. A
//! download writes to a file of its own first, and whoever wants the same meanwhile reads along
//! from there: a slow line carries each package once. Only whole files are kept.

use super::Missed;
use crate::caps::disk;
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::Instant;

/// The most the kept files take, on a disk with room enough.
const MOST_BYTES: u64 = 8 << 30;
/// They take no more than this part of what the disk would have free without them.
const PART_OF_FREE: u64 = 5;
/// How long a list of versions is served without asking again.
const FRESH_MS: i64 = 10 * 60_000;
/// How long whoever wants a list waits for a newer one while there is an older one.
const NEWER_WITHIN: Duration = Duration::from_secs(5);
/// How long a source may take until its answer begins.
const HEAD_WITHIN: Duration = Duration::from_secs(90);
/// Downloads at once.
const DOWNLOADS: usize = 48;
/// The largest answer that is changed before it is served, and so held in memory.
const MOST_CHANGED: usize = 64 << 20;
/// The most of a source's own words for a refusal that are passed on.
const MOST_REFUSAL: usize = 64 << 10;
/// How much is read from the disk at once.
const PIECE: usize = 64 << 10;
/// How often the log says what the mirror saved.
const SAY_EVERY: Duration = Duration::from_secs(600);

/// How long an answer is good for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keep {
    /// The file of one version: it never changes.
    ForGood,
    /// A list of versions.
    Minutes,
}

/// A file somebody wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Order {
    pub(super) url: String,
    pub(super) accept: &'static str,
    /// Whether it may come compressed.
    pub(super) gzip: bool,
    pub(super) keep: Keep,
    /// What each address in it that begins with the first begins with instead.
    pub(super) change: Option<(String, String)>,
}

impl Order {
    fn key(&self) -> String {
        let mut hash = Sha256::new();
        let (from, to) = self.change.as_ref().map_or(("", ""), |(from, to)| (from.as_str(), to.as_str()));
        for part in [self.url.as_str(), self.accept, if self.gzip { "gzip" } else { "" }, from, to] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// What is known about a file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct About {
    pub(super) url: String,
    pub(super) content_type: String,
    pub(super) encoding: String,
    etag: String,
    /// Not known while a download without one is on its way.
    pub(super) length: Option<u64>,
    /// When the source last said so, in milliseconds of the Unix time.
    at: i64,
}

#[derive(Debug)]
struct Kept {
    about: About,
    bytes: u64,
    /// When it was last wanted.
    used: i64,
}

/// How far a download is.
#[derive(Clone, Debug, Default)]
struct Seen {
    about: Option<About>,
    bytes: u64,
    end: Option<Result<(), Missed>>,
}

/// A download on its way. Its file is gone with the last one who reads along, unless it was kept.
#[derive(Debug)]
struct Flight {
    path: PathBuf,
    seen: watch::Sender<Seen>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Default)]
struct State {
    kept: HashMap<String, Kept>,
    flights: HashMap<String, Arc<Flight>>,
}

/// What went out since the log last said so.
#[derive(Debug)]
struct Count {
    since: Instant,
    fetched: u64,
    kept: u64,
    bytes_kept: u64,
}

/// A file on its way to whoever wants it.
#[derive(Debug)]
pub(super) struct Found {
    pub(super) about: About,
    pub(super) pieces: mpsc::Receiver<Result<Bytes, Missed>>,
}

#[derive(Debug)]
pub(super) struct Shelf {
    dir: PathBuf,
    client: reqwest::Client,
    most: u64,
    state: Mutex<State>,
    downloads: Semaphore,
    next: AtomicU64,
    count: Mutex<Count>,
}

fn now_ms() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shelf {
    /// The files kept in `dir`, which is made if missing. What an earlier run did not finish goes.
    pub(super) fn open(dir: &Path, client: reqwest::Client) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut kept = HashMap::new();
        for entry in std::fs::read_dir(dir)?.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(key) = name.strip_suffix(".json") else {
                // A file without what is known about it, or half of one.
                if entry.file_type().is_ok_and(|t| t.is_file()) && !dir.join(format!("{name}.json")).is_file() {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            };
            let about = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<About>(&b).ok());
            let bytes = std::fs::metadata(dir.join(key)).ok().map(|m| m.len());
            match (about, bytes) {
                (Some(about), Some(bytes)) if about.length == Some(bytes) => {
                    kept.insert(key.to_owned(), Kept { used: about.at, about, bytes });
                }
                _ => {
                    let _ = std::fs::remove_file(&path);
                    let _ = std::fs::remove_file(dir.join(key));
                }
            }
        }
        Ok(Self {
            dir: dir.to_owned(),
            client,
            most: MOST_BYTES,
            state: Mutex::new(State { kept, flights: HashMap::new() }),
            downloads: Semaphore::new(DOWNLOADS),
            next: AtomicU64::new(0),
            count: Mutex::new(Count { since: Instant::now(), fetched: 0, kept: 0, bytes_kept: 0 }),
        })
    }

    pub(super) fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// The file `order` names: from the disk, or as it comes.
    ///
    /// # Errors
    /// The source has none or cannot be reached, and there is no older one.
    pub(super) async fn get(self: &Arc<Self>, order: &Order) -> Result<Found, Missed> {
        let key = order.key();
        let old = self.kept(&key);
        if let Some(about) = &old
            && (order.keep == Keep::ForGood || now_ms().saturating_sub(about.at) < FRESH_MS)
            && let Some(found) = self.read_kept(&key, about.clone()).await
        {
            self.count(about.length.unwrap_or(0), true);
            return Ok(found);
        }
        let flight = self.flight(&key, order, old.as_ref());
        let mut seen = flight.seen.subscribe();
        let within = if old.is_some() { NEWER_WITHIN } else { HEAD_WITHIN };
        let begun = seen.wait_for(|s| s.about.is_some() || s.end.is_some());
        let begun = tokio::time::timeout(within, begun).await.map(|seen| seen.map(|seen| seen.clone()));
        let missed = match begun {
            Ok(Ok(Seen { about: Some(about), .. })) => {
                self.count(about.length.unwrap_or(0), false);
                return self.read_along(&key, about, flight).await;
            }
            Ok(Ok(Seen { end: Some(Err(missed)), .. })) => missed,
            // The older one is still right.
            Ok(Ok(_)) => Missed::unreachable("it is as it was"),
            Ok(Err(_)) => Missed::unreachable("the download ended"),
            Err(_) => Missed::unreachable(&format!("no answer within {} s", within.as_secs())),
        };
        if missed.is_final() {
            return Err(missed);
        }
        // A list that is some minutes old serves as well.
        if let Some(about) = self.kept(&key)
            && let Some(found) = self.read_kept(&key, about.clone()).await
        {
            self.count(about.length.unwrap_or(0), true);
            return Ok(found);
        }
        Err(missed)
    }

    /// What is known about the kept file `key`, which is wanted now.
    fn kept(&self, key: &str) -> Option<About> {
        let mut state = lock(&self.state);
        let kept = state.kept.get_mut(key)?;
        kept.used = now_ms();
        Some(kept.about.clone())
    }

    async fn read_kept(&self, key: &str, about: About) -> Option<Found> {
        let file = match File::open(self.dir.join(key)).await {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(%error, url = %about.url, "a kept package cannot be read; it is fetched again");
                lock(&self.state).kept.remove(key);
                return None;
            }
        };
        let whole = Seen { about: None, bytes: about.length.unwrap_or(0), end: Some(Ok(())) };
        Some(Found { about, pieces: read_out(file, watch::channel(whole).1, None) })
    }

    async fn read_along(&self, key: &str, about: About, flight: Arc<Flight>) -> Result<Found, Missed> {
        // It may just have been moved to where it is kept.
        let file = match File::open(&flight.path).await {
            Ok(file) => Ok(file),
            Err(_) => File::open(self.dir.join(key)).await,
        };
        let file = file.map_err(|e| Missed::unreachable(&format!("the download cannot be read: {e}")))?;
        Ok(Found { about, pieces: read_out(file, flight.seen.subscribe(), Some(flight)) })
    }

    /// The download of `key` that is on its way, or a new one.
    fn flight(self: &Arc<Self>, key: &str, order: &Order, old: Option<&About>) -> Arc<Flight> {
        let mut state = lock(&self.state);
        if let Some(flight) = state.flights.get(key) {
            return Arc::clone(flight);
        }
        let part = format!("{key}.{}.part", self.next.fetch_add(1, Ordering::Relaxed));
        let flight = Arc::new(Flight { path: self.dir.join(part), seen: watch::Sender::new(Seen::default()) });
        state.flights.insert(key.to_owned(), Arc::clone(&flight));
        drop(state);
        // It goes on when whoever wanted it leaves: the next one finds it here.
        let (shelf, own, key, order) = (Arc::clone(self), Arc::clone(&flight), key.to_owned(), order.clone());
        let etag = old.map(|about| about.etag.clone()).filter(|etag| !etag.is_empty());
        tokio::spawn(async move {
            let ended = shelf.download(&key, &order, etag, &own).await;
            if let Err(missed) = &ended
                && !missed.is_final()
            {
                tracing::warn!(url = %order.url, why = %missed.why, "a package could not be fetched");
            }
            // Whoever comes from here on finds what is kept, or starts anew.
            lock(&shelf.state).flights.remove(&key);
            own.seen.send_modify(|seen| seen.end = Some(ended));
            drop(own);
            shelf.make_room().await;
        });
        flight
    }

    async fn download(&self, key: &str, order: &Order, etag: Option<String>, flight: &Flight) -> Result<(), Missed> {
        let _permit = self.downloads.acquire().await.map_err(|_| Missed::unreachable("the mirror is closed"))?;
        let mut ask = self.client.get(&order.url).header("accept", order.accept);
        ask = ask.header("accept-encoding", if order.gzip { "gzip" } else { "identity" });
        if let Some(etag) = etag {
            ask = ask.header("if-none-match", etag);
        }
        let asked = now_ms();
        let mut answer = ask.send().await.map_err(|e| Missed::gone(&e))?;
        if answer.status() == reqwest::StatusCode::NOT_MODIFIED {
            return self.still_right(key, asked).await;
        }
        if answer.status() != reqwest::StatusCode::OK {
            return Err(refused(answer).await);
        }
        let field =
            |name: &str| answer.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
        let mut about = About {
            url: order.url.clone(),
            content_type: field("content-type"),
            encoding: field("content-encoding"),
            etag: field("etag"),
            length: field("content-length").parse().ok(),
            at: asked,
        };
        let wrong = |e: std::io::Error| Missed::unreachable(&format!("the worker's disk: {e}"));
        let mut file = File::create(&flight.path).await.map_err(wrong)?;
        let mut bytes = 0_u64;
        if let Some((from, to)) = &order.change {
            let mut whole = Vec::new();
            while let Some(piece) = answer.chunk().await.map_err(|e| Missed::gone(&e))? {
                whole.extend_from_slice(&piece);
                if whole.len() > MOST_CHANGED {
                    return Err(Missed::unreachable("the list is too long"));
                }
            }
            let whole = match String::from_utf8(whole) {
                Ok(text) => text.replace(from, to).into_bytes(),
                Err(other) => other.into_bytes(),
            };
            file.write_all(&whole).await.map_err(wrong)?;
            file.flush().await.map_err(wrong)?;
            bytes = whole.len() as u64;
            about.length = Some(bytes);
            flight.seen.send_modify(|seen| (seen.about, seen.bytes) = (Some(about.clone()), bytes));
        } else {
            flight.seen.send_modify(|seen| seen.about = Some(about.clone()));
            while let Some(piece) = answer.chunk().await.map_err(|e| Missed::gone(&e))? {
                file.write_all(&piece).await.map_err(wrong)?;
                file.flush().await.map_err(wrong)?;
                bytes = bytes.saturating_add(piece.len() as u64);
                flight.seen.send_modify(|seen| seen.bytes = bytes);
            }
            if about.length.is_some_and(|length| length != bytes) {
                return Err(Missed::unreachable("the download broke off"));
            }
            about.length = Some(bytes);
        }
        drop(file);
        if let Err(error) = self.keep(key, &about, bytes, &flight.path).await {
            tracing::warn!(%error, url = %order.url, "a package was fetched but cannot be kept");
        }
        Ok(())
    }

    async fn keep(&self, key: &str, about: &About, bytes: u64, from: &Path) -> std::io::Result<()> {
        tokio::fs::rename(from, self.dir.join(key)).await?;
        self.write_about(key, about).await?;
        lock(&self.state).kept.insert(key.to_owned(), Kept { about: about.clone(), bytes, used: now_ms() });
        Ok(())
    }

    async fn write_about(&self, key: &str, about: &About) -> std::io::Result<()> {
        // Written aside and moved: a worker that stops here leaves the old one or the new one.
        let aside = self.dir.join(format!("{key}.{}.part", self.next.fetch_add(1, Ordering::Relaxed)));
        tokio::fs::write(&aside, serde_json::to_vec(about)?).await?;
        tokio::fs::rename(&aside, self.dir.join(format!("{key}.json"))).await
    }

    /// The source says that the kept file `key` is as it was.
    async fn still_right(&self, key: &str, asked: i64) -> Result<(), Missed> {
        let about = {
            let mut state = lock(&self.state);
            let Some(kept) = state.kept.get_mut(key) else {
                return Err(Missed::unreachable("the older one is gone meanwhile"));
            };
            kept.about.at = asked;
            kept.about.clone()
        };
        if let Err(error) = self.write_about(key, &about).await {
            tracing::warn!(%error, "could not note that a kept list is still right");
        }
        Ok(())
    }

    /// Lets go of what was not wanted for longest until the rest fits. Safe to call again when the
    /// disk has become short without a download in between.
    pub(super) async fn sweep(&self) {
        self.make_room().await;
    }

    /// Lets go of what was not wanted for longest until the rest fits.
    async fn make_room(&self) {
        let free_mb = disk(&self.dir).free_mb;
        let gone = {
            let mut state = lock(&self.state);
            let mut held: u64 = state.kept.values().map(|k| k.bytes).sum();
            // A system that does not say how much is free counts as one with room.
            let free = if free_mb == 0 { u64::MAX } else { free_mb << 20 };
            let most = self.most.min(free.saturating_add(held) / PART_OF_FREE);
            if held <= most {
                return;
            }
            let mut by_use: Vec<(i64, String)> = state.kept.iter().map(|(k, v)| (v.used, k.clone())).collect();
            by_use.sort_unstable();
            let mut gone = Vec::new();
            for (_, key) in by_use {
                if held <= most - most / 10 {
                    break;
                }
                if let Some(kept) = state.kept.remove(&key) {
                    held = held.saturating_sub(kept.bytes);
                    gone.push(key);
                }
            }
            gone
        };
        if !gone.is_empty() {
            tracing::info!(files = gone.len(), "the mirror let go of packages nobody wanted for longest");
        }
        for key in gone {
            let _ = tokio::fs::remove_file(self.dir.join(format!("{key}.json"))).await;
            let _ = tokio::fs::remove_file(self.dir.join(&key)).await;
        }
    }

    fn count(&self, bytes: u64, from_disk: bool) {
        let mut count = lock(&self.count);
        if from_disk {
            count.kept = count.kept.saturating_add(1);
            count.bytes_kept = count.bytes_kept.saturating_add(bytes);
        } else {
            count.fetched = count.fetched.saturating_add(1);
        }
        if count.since.elapsed() >= SAY_EVERY {
            tracing::info!(
                fetched = count.fetched,
                from_disk = count.kept,
                saved_mb = count.bytes_kept >> 20,
                "packages served to the sandboxes since the last such line"
            );
            *count = Count { since: Instant::now(), fetched: 0, kept: 0, bytes_kept: 0 };
        }
    }
}

/// Reads `file` out as far as `seen` says it is written, to its end. It keeps `flight` meanwhile.
fn read_out(
    mut file: File,
    mut seen: watch::Receiver<Seen>,
    flight: Option<Arc<Flight>>,
) -> mpsc::Receiver<Result<Bytes, Missed>> {
    let (pieces, taken) = mpsc::channel(4);
    tokio::spawn(async move {
        let _flight = flight;
        let mut at = 0_u64;
        loop {
            let (bytes, end) = {
                let now = seen.borrow_and_update();
                (now.bytes, now.end.clone())
            };
            while at < bytes {
                let size = usize::try_from(bytes - at).unwrap_or(PIECE).min(PIECE);
                let mut piece = vec![0; size];
                let read = match file.read(&mut piece).await {
                    Ok(0) => Err(Missed::unreachable("the file is shorter than it was")),
                    Ok(n) => {
                        piece.truncate(n);
                        at = at.saturating_add(n as u64);
                        Ok(Bytes::from(piece))
                    }
                    Err(e) => Err(Missed::unreachable(&format!("the worker's disk: {e}"))),
                };
                let failed = read.is_err();
                if pieces.send(read).await.is_err() || failed {
                    return;
                }
            }
            match end {
                Some(Ok(())) => return,
                Some(Err(missed)) => {
                    let _ = pieces.send(Err(missed)).await;
                    return;
                }
                None if seen.changed().await.is_err() => return,
                None => {}
            }
        }
    });
    taken
}

/// What a source says when it does not give what was asked for.
async fn refused(mut answer: reqwest::Response) -> Missed {
    let status = answer.status().as_u16();
    let mut text = Vec::new();
    while let Ok(Some(piece)) = answer.chunk().await {
        text.extend_from_slice(&piece);
        if text.len() > MOST_REFUSAL {
            break;
        }
    }
    text.truncate(MOST_REFUSAL);
    Missed { status, why: String::from_utf8_lossy(&text).into_owned() }
}

#[cfg(test)]
impl Shelf {
    /// As it is with room for `most` bytes.
    pub(super) fn with_room(mut self, most: u64) -> Self {
        self.most = most;
        self
    }

    /// Makes every list so old that it is asked for again.
    pub(super) fn age(&self) {
        for kept in lock(&self.state).kept.values_mut() {
            kept.about.at -= FRESH_MS;
        }
    }
}
