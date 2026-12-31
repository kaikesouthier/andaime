//! The worker's periodic disk hygiene: every few minutes, and aggressively while the disk is short.

use crate::disk::Pressure;
use crate::executor::Executor;
use std::sync::Arc;
use std::time::Duration;

/// How often the worker cleans caches, Docker, orphaned folders and stores on its own.
pub(crate) const HYGIENE_EVERY: Duration = Duration::from_secs(300);

/// Cleans the disk at once and then every `every`; aggressive while the disk is below headroom.
pub(crate) async fn keep_disk(executor: Arc<Executor>, every: Duration) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let aggressive = executor.pressure() != Pressure::Ok;
        let _ = executor.hygiene(aggressive).await;
        tracing::debug!(aggressive, free_mb = executor.disk_now().free_mb, "disk hygiene pass ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Disk;
    use crate::sandbox::SandboxSettings;

    #[tokio::test(start_paused = true)]
    async fn a_short_disk_is_cleaned_on_the_first_tick() {
        let dir = tempfile::tempdir().unwrap();
        // No Docker: the pass goes straight to the worker's own caches, as on a machine without it.
        let settings = SandboxSettings { docker: dir.path().join("no-docker"), ..SandboxSettings::new("worker") };
        let ex = Arc::new(
            Executor::new(&dir.path().join("data"), &dir.path().join("ws"))
                .unwrap()
                .with_sandboxes(settings)
                .with_disk_probe(|_| Disk {
                    free_mb: 500,
                    total_mb: 150_000,
                    free_files: 5_000_000,
                    total_files: 10_000_000,
                }),
        );
        let old = dir.path().join("data/.npm/old");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, vec![b'x'; 64]).unwrap();
        // Two days old: a normal pass keeps it (under the cache limit and seven days), an aggressive one sweeps it.
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600))
            .unwrap();
        let running = tokio::spawn(keep_disk(Arc::clone(&ex), Duration::from_secs(3600)));
        for _ in 0..100 {
            if !old.exists() {
                break;
            }
            tokio::task::yield_now().await;
        }
        running.abort();
        assert!(!old.exists(), "the short disk made the first pass aggressive");
    }
}
