//! Disk headroom and disposable caches on a worker.
//!
//! The worker refuses calls that could fill its disk before it gets to zero: a heavy call (a
//! checkout, a sandbox or a command) needs room for what it will write, and any writing call needs
//! a floor above which the journal, the merge commit and the worker itself still fit. Between
//! those thresholds it runs its cleanup first: stale checkouts and git directories, Docker build
//! cache and dangling images, the tool and package stores, and the worker's own npm and pip caches.

use crate::caps::Disk;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Free space a heavy call needs before it starts, in MiB.
pub(crate) const HEADROOM_MB: u64 = 10 * 1024;
/// Free files a heavy call needs before it starts.
pub(crate) const HEADROOM_FILES: u64 = 1_500_000;
/// Free space below which any writing call is refused, in MiB.
pub(crate) const CRITICAL_MB: u64 = 1024;
/// Free files below which any writing call is refused.
pub(crate) const CRITICAL_FILES: u64 = 200_000;

/// How much room the disk has for what a call is going to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Pressure {
    /// Room for a heavy call (checkout, sandbox, command).
    Ok,
    /// Below the heavy-call headroom: light writes still fit, heavy calls should wait or clean.
    Low,
    /// Below the writing floor: no writing call runs.
    Critical,
}

/// What a call may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    /// Reads only, and the worker's own cleanup: always allowed.
    Read,
    /// A small write: needs the floor, not the headroom.
    Write,
    /// A checkout, sandbox or command: needs the headroom.
    Heavy,
}

/// The pressure of `disk`; an unknown disk (zeros, as on systems without `statvfs`) is not low.
pub(crate) fn pressure(disk: Disk) -> Pressure {
    if disk.total_mb == 0 {
        return Pressure::Ok;
    }
    let files_measured = disk.total_files > 0;
    let critical = disk.free_mb < CRITICAL_MB || (files_measured && disk.free_files < CRITICAL_FILES);
    if critical {
        return Pressure::Critical;
    }
    let low_space =
        disk.free_mb < HEADROOM_MB || (disk.free_mb < 20 * 1024 && disk.free_mb.saturating_mul(10) < disk.total_mb);
    let low_files = files_measured
        && ((disk.free_files < HEADROOM_FILES && disk.free_files.saturating_mul(8) < disk.total_files)
            || disk.free_files < 500_000);
    if low_space || low_files { Pressure::Low } else { Pressure::Ok }
}

/// Whether `need` may start with `disk` as it is.
pub(crate) fn allows(need: Need, disk: Disk) -> bool {
    match need {
        Need::Read => true,
        Need::Write => pressure(disk) != Pressure::Critical,
        Need::Heavy => pressure(disk) == Pressure::Ok,
    }
}

/// What one cache sweep removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CacheSwept {
    pub(crate) files: u64,
    pub(crate) bytes: u64,
}

/// The worker's disposable caches under its home (its data directory on an installed worker),
/// with the most each may take with room on the disk.
const CACHES: [(&str, u64); 6] = [
    (".npm", 512 << 20),
    (".cache/pip", 256 << 20),
    (".cache/uv", 256 << 20),
    (".cache/go-build", 1024 << 20),
    (".cargo/registry/cache", 512 << 20),
    (".local/share/pnpm/store", 512 << 20),
];

/// A cache keeps at most this many days of files, when not under pressure.
const CACHE_DAYS: u64 = 7;
/// How recently written a cache file may be to count as in use, when not under pressure.
const CACHE_ACTIVE: Duration = Duration::from_secs(24 * 3600);

impl CacheSwept {
    fn add(&mut self, bytes: u64) {
        self.files = self.files.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

/// Sweeps the worker's disposable caches under `root`; with `aggressive`, only 64 MiB is kept
/// per cache and files written in the last hour are left alone.
pub(crate) fn sweep_caches(root: &Path, aggressive: bool) -> CacheSwept {
    let mut total = CacheSwept::default();
    let limit_part = if aggressive { 8 } else { 1 };
    let max_age = if aggressive { Duration::from_secs(24 * 3600) } else { Duration::from_secs(CACHE_DAYS * 24 * 3600) };
    let min_age = if aggressive { Duration::from_secs(3600) } else { CACHE_ACTIVE };
    for (relative, limit) in CACHES {
        let dir = root.join(relative);
        let swept = sweep_cache_dir(&dir, limit / limit_part, max_age, min_age);
        total.files = total.files.saturating_add(swept.files);
        total.bytes = total.bytes.saturating_add(swept.bytes);
    }
    total
}

/// Sweeps one cache folder: regular files older than `min_age` are removed when older than
/// `max_age`, and the oldest of them go until the folder takes at most `limit` bytes. Links are
/// never followed; files written within `min_age` stay.
fn sweep_cache_dir(dir: &Path, limit: u64, max_age: Duration, min_age: Duration) -> CacheSwept {
    let mut found: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
    let mut total: u64 = 0;
    collect_cache_files(dir, &mut found, &mut total);
    let now = SystemTime::now();
    let mut eligible: Vec<(SystemTime, PathBuf, u64)> = found
        .into_iter()
        .filter(|(modified, _, _)| now.duration_since(*modified).unwrap_or_default() >= min_age)
        .collect();
    eligible.sort_by_key(|(modified, _, _)| *modified);
    let mut swept = CacheSwept::default();
    for (modified, path, bytes) in eligible {
        let too_old = now.duration_since(modified).unwrap_or_default() >= max_age;
        if !too_old && total <= limit {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(bytes);
            swept.add(bytes);
        }
    }
    if swept.files > 0 {
        tracing::info!(dir = %dir.display(), files = swept.files, mb = swept.bytes >> 20, "swept a worker cache");
    }
    swept
}

/// Every regular file under `dir`, never following a link.
fn collect_cache_files(dir: &Path, out: &mut Vec<(SystemTime, PathBuf, u64)>, total: &mut u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.filter_map(Result::ok) {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            collect_cache_files(&path, out, total);
        } else if kind.is_file() {
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            *total = total.saturating_add(meta.len());
            out.push((modified, path, meta.len()));
        }
    }
}

/// The more constrained of two readings of the same disk or of two disks (workspace and data).
pub(crate) fn worst(a: Disk, b: Disk) -> Disk {
    if a.total_mb == 0 {
        return b;
    }
    if b.total_mb == 0 {
        return a;
    }
    let a_pressure = pressure(a);
    let b_pressure = pressure(b);
    match b_pressure.cmp(&a_pressure) {
        std::cmp::Ordering::Greater => b,
        std::cmp::Ordering::Less => a,
        std::cmp::Ordering::Equal => {
            let free = a.free_mb.min(b.free_mb);
            Disk { free_mb: free, free_files: a.free_files.min(b.free_files), ..a }
        }
    }
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
