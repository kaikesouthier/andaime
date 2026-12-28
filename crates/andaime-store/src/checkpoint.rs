//! Moves the write-ahead log into the database file, on a thread and a connection of its own.
//!
//! Left to SQLite, the commit that finds the log long does this itself, with everybody who writes
//! waiting for it. Worse, the log only starts over when nobody reads from it at that moment; while
//! somebody always does, it stays long, and then every commit does it. Here a commit writes the log
//! and nothing else. What was answered as stored is as safe as before: it is in the log, on the disk.

use crate::{Durability, Sql, StoreError};
use rusqlite::Connection;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// How often the log is moved into the file, while something was written.
const EVERY: Duration = Duration::from_secs(2);
/// From this length, in pages (64 MB), the log is made to start over.
const LONG: i64 = 16_384;
/// To start the log over, nobody may write, and those who read what it holds have to end. The writer
/// is held up for no longer than this, and it is tried again after [`EVERY`].
const HOLDS_UP: Duration = Duration::from_millis(150);
/// From this length (1 GB) every read of the store is slow for it, so it is worth a longer wait.
const TOO_LONG: i64 = 262_144;
const HOLDS_UP_LONGER: Duration = Duration::from_secs(2);

pub(crate) struct Checkpointer {
    /// Counts the committed batches.
    written: Arc<AtomicU64>,
    thread: Mutex<Option<(mpsc::Sender<()>, JoinHandle<()>)>>,
}

impl Checkpointer {
    /// # Errors
    /// The database could not be opened, or the thread not started.
    pub(crate) fn start(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path).ctx("open the log's connection")?;
        crate::db::configure(&conn, true, Durability::Full)?;
        let written = Arc::new(AtomicU64::new(0));
        let (stop, stopped) = mpsc::channel();
        let counted = Arc::clone(&written);
        let thread = std::thread::Builder::new()
            .name("andaime-store-log".into())
            .spawn(move || run(&conn, &stopped, &counted))
            .map_err(|source| StoreError::Io { path: path.to_owned(), source })?;
        Ok(Self { written, thread: Mutex::new(Some((stop, thread))) })
    }

    /// Where the writer counts its commits.
    pub(crate) fn written(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.written)
    }

    /// Moves what is left of the log, and ends.
    pub(crate) fn stop(&self) {
        let Some((stop, thread)) = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        drop(stop);
        if thread.join().is_err() {
            tracing::error!("the thread for the store's log panicked");
        }
    }
}

fn run(conn: &Connection, stopped: &mpsc::Receiver<()>, written: &AtomicU64) {
    let mut seen = 0;
    loop {
        let last = !matches!(stopped.recv_timeout(EVERY), Err(mpsc::RecvTimeoutError::Timeout));
        let now = written.load(Ordering::Relaxed);
        if now != seen {
            match advance(conn) {
                Ok(()) => seen = now,
                Err(e) => tracing::warn!(error = %e, "could not move the store's log into its file"),
            }
        }
        if last {
            return;
        }
    }
}

/// Moves what can be moved while others read and write; makes a long log start over.
fn advance(conn: &Connection) -> Result<(), StoreError> {
    let (_, length) = checkpoint(conn, "PRAGMA wal_checkpoint(PASSIVE)")?;
    if length < LONG {
        return Ok(());
    }
    let patience = if length < TOO_LONG { HOLDS_UP } else { HOLDS_UP_LONGER };
    conn.busy_timeout(patience).ctx("set busy_timeout")?;
    let (busy, _) = checkpoint(conn, "PRAGMA wal_checkpoint(RESTART)")?;
    if busy && length >= TOO_LONG {
        tracing::warn!(pages = length, "the store's log is long and somebody always reads from it");
    }
    Ok(())
}

/// Whether somebody was in the way, and the log's length in pages.
fn checkpoint(conn: &Connection, how: &str) -> Result<(bool, i64), StoreError> {
    conn.query_row(how, [], |r| Ok((r.get(0)?, r.get(1)?))).ctx("move the log")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wal(dir: &Path) -> u64 {
        std::fs::metadata(dir.join("t.db-wal")).map_or(0, |m| m.len())
    }

    /// A log that grew long starts over, though the store was read from all the while.
    #[test]
    fn a_long_log_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let writer = Connection::open(&path).unwrap();
        crate::db::configure(&writer, true, Durability::Normal).unwrap();
        writer.execute_batch("CREATE TABLE t (v BLOB)").unwrap();
        let log = Connection::open(&path).unwrap();
        crate::db::configure(&log, true, Durability::Normal).unwrap();
        let fill = || {
            for _ in 0..20 {
                writer.execute("INSERT INTO t VALUES (randomblob(4000000))", []).unwrap();
            }
        };
        fill();
        let long = wal(dir.path());
        assert!(long > 64 << 20, "{long}");

        // Somebody reads what the log holds: it stays, and the writer goes on after a moment.
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN; SELECT COUNT(*) FROM t;").unwrap();
        reader.query_row("SELECT COUNT(*) FROM t", [], |r| r.get::<_, i64>(0)).unwrap();
        writer.execute("INSERT INTO t VALUES (1)", []).unwrap();
        advance(&log).unwrap();
        writer.execute("INSERT INTO t VALUES (2)", []).unwrap();
        assert!(wal(dir.path()) > long, "appended to");

        reader.execute_batch("COMMIT").unwrap();
        advance(&log).unwrap();
        let before = wal(dir.path());
        fill();
        assert_eq!(wal(dir.path()), before, "what came after went over the old");
        let rows: i64 = reader.query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 42);
    }

    #[tokio::test]
    async fn what_was_written_is_in_the_file_once_the_store_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let s = crate::Store::open(&path).await.unwrap();
        s.set_meta("k", "in the file").await.unwrap();
        s.close().await;
        // The file alone, without its log.
        let copy = dir.path().join("copy.db");
        std::fs::copy(&path, &copy).unwrap();
        let v: String = Connection::open(&copy)
            .unwrap()
            .query_row("SELECT value FROM meta WHERE key = 'k'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "in the file");
    }
}
