//! Headroom thresholds and cache sweeps.

use super::*;
use std::time::Duration;

fn disk(free_mb: u64, total_mb: u64) -> Disk {
    Disk { free_mb, total_mb, free_files: 5_000_000, total_files: 10_000_000 }
}

#[test]
fn pressure_follows_bytes_and_files_and_unknown_disks_are_ok() {
    assert_eq!(pressure(Disk::default()), Pressure::Ok, "no answer is not low");
    assert_eq!(pressure(disk(30_000, 150_000)), Pressure::Ok);
    assert_eq!(pressure(disk(7_000, 150_000)), Pressure::Low);
    assert_eq!(pressure(disk(11_000, 150_000)), Pressure::Low, "less than a tenth of a big disk");
    assert_eq!(pressure(disk(600, 150_000)), Pressure::Critical);
    assert_eq!(
        pressure(Disk { free_mb: 50_000, total_mb: 150_000, free_files: 150_000, total_files: 10_000_000 }),
        Pressure::Critical,
        "no room for files"
    );
    assert_eq!(
        pressure(Disk { free_mb: 50_000, total_mb: 150_000, free_files: 1_000_000, total_files: 10_000_000 }),
        Pressure::Low,
        "few files left"
    );
    assert_eq!(pressure(disk(9_000, 40_000)), Pressure::Ok, "a small disk with a fifth free");
}

#[test]
fn reads_always_run_writes_need_the_floor_and_heavy_calls_the_headroom() {
    let ok = disk(30_000, 150_000);
    let low = disk(5_000, 150_000);
    let critical = disk(500, 150_000);
    for need in [Need::Read, Need::Write, Need::Heavy] {
        assert!(allows(need, ok), "{need:?}");
    }
    assert!(allows(Need::Read, critical) && allows(Need::Write, low));
    assert!(!allows(Need::Heavy, low), "a checkout or sandbox waits below the headroom");
    assert!(!allows(Need::Write, critical), "no write below the floor");
    assert!(!allows(Need::Heavy, critical));
}

#[test]
fn worst_is_the_more_constrained_disk() {
    let big = disk(30_000, 150_000);
    let low = disk(5_000, 150_000);
    assert_eq!(worst(big, low), low);
    assert_eq!(worst(low, big), low);
    assert_eq!(worst(big, Disk::default()), big);
}

fn ago(secs: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(secs)
}

fn write_aged(path: &Path, bytes: usize, secs_ago: u64) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, vec![b'x'; bytes]).unwrap();
    std::fs::File::options().write(true).open(path).unwrap().set_modified(ago(secs_ago)).unwrap();
}

#[test]
fn a_cache_sweep_keeps_recent_files_and_trims_the_oldest_to_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join(".npm");
    write_aged(&cache.join("old/a"), 100, 10 * 24 * 3600);
    write_aged(&cache.join("old/b"), 100, 5 * 24 * 3600);
    write_aged(&cache.join("fresh"), 100, 60);
    // Limit 250 bytes: the old-max-age file goes (age > 7 days), then the folder is 200 <= 250.
    let swept = sweep_cache_dir(&cache, 250, Duration::from_secs(7 * 24 * 3600), Duration::from_secs(3600));
    assert_eq!((swept.files, swept.bytes), (1, 100));
    assert!(!cache.join("old/a").exists() && cache.join("old/b").exists() && cache.join("fresh").exists());
    // Limit 150 bytes: the remaining old file goes too; the recent one is protected by min_age.
    let swept = sweep_cache_dir(&cache, 150, Duration::from_secs(30 * 24 * 3600), Duration::from_secs(3600));
    assert_eq!((swept.files, swept.bytes), (1, 100));
    assert!(cache.join("fresh").exists(), "a file written a moment ago stays");
    // With zero min_age, a tiny limit removes it too.
    let swept = sweep_cache_dir(&cache, 0, Duration::from_secs(30 * 24 * 3600), Duration::ZERO);
    assert_eq!(swept.files, 1);
    assert!(!cache.join("fresh").exists());
}

#[test]
fn worker_caches_sweep_only_under_its_own_home_and_never_follows_links() {
    let home = tempfile::tempdir().unwrap();
    write_aged(&home.path().join(".npm/old"), 128, 10 * 24 * 3600);
    let swept = sweep_caches(home.path(), false);
    assert_eq!(swept.files, 1);
    assert!(!home.path().join(".npm/old").exists());
    #[cfg(unix)]
    {
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("keep"), "important").unwrap();
        std::fs::create_dir_all(home.path().join(".cache")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), home.path().join(".cache/pip")).unwrap();
        let swept = sweep_caches(home.path(), true);
        assert_eq!(swept.files, 0);
        assert!(elsewhere.path().join("keep").is_file(), "a link is never followed");
    }
}
