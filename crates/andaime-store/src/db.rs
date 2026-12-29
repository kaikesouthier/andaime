//! Connections: one writer thread with group commit, and a bounded pool of readers sized to the
//! machine.
//!
//! One dedicated thread owns the only read-write connection. Writes are queued closures. The
//! thread takes everything queued, runs it in one transaction (group commit), and answers each
//! caller only after that transaction committed. A closure that fails is rolled back to its own
//! savepoint, so it cannot spoil the others in the batch. The queue is bounded: when it is full,
//! writers wait. Reads run on read-only connections on the blocking thread pool; the kinds of read
//! that take long share a few of them, so the short ones always find a free one ([`crate::meter`]).
//! A thread of its own moves the write-ahead log into the file ([`crate::checkpoint`]), so no commit
//! waits for that. The database is in WAL mode with `synchronous = FULL` by default, so a write that was answered survives
//! power loss; [`Durability::Normal`] is an explicit opt-in for callers that can trade that away.

use crate::checkpoint::Checkpointer;
use crate::meter::Meter;
use crate::schema::migrate;
use crate::{Durability, Sql, StoreError};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::fs;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc, oneshot};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Writes waiting for the writer thread. Callers wait when it is full.
const WRITE_QUEUE: usize = 1024;
/// The most writes committed in one transaction.
const MAX_BATCH: usize = 256;
/// Read-only connections: at least this many, however few CPUs the machine has. More than a small
/// machine has: a few long reads must not keep all the short ones waiting.
const MIN_READERS: usize = 8;
/// Read-only connections: at most this many, however many CPUs the machine has.
const MAX_READERS: usize = 16;
/// How much of the file a reader maps into memory. Mapped pages come from the system's own file
/// cache, which every reader shares and the system takes back when memory runs short, so this is
/// address space and not memory. SQLite caps a map just under 2 GB.
const READER_MMAP_BYTES: i64 = 2 * 1024 * 1024 * 1024;
/// Each reader's own cache for what the map does not hold (the write-ahead log, and the file past
/// the map): 32 MB. Negative, as SQLite counts kibibytes that way and pages otherwise.
const READER_CACHE_KIB: i64 = -32 * 1024;
/// The writer's own cache: 64 MB. SQLite's 2 MB do not hold the indexes a batch touches, and a
/// batch that outgrows them is written out before it commits.
const WRITER_CACHE_KIB: i64 = -64 * 1024;
/// The write-ahead log's length, in pages, from which a commit moves it into the file itself: 256 MB.
/// Only reached when the thread for that ([`crate::checkpoint`]) failed.
const AUTO_CHECKPOINT_PAGES: i64 = 65_536;
/// Of so many readers, one is for the kinds of read that take long, and at least two.
const SLOW_SHARE: usize = 4;
/// The most rows of an index the statistics are taken from, so taking them stays quick on a
/// large file.
const ANALYSIS_LIMIT: i64 = 400;

/// The number of read-only connections for a machine with `parallelism` CPUs, clamped to
/// [`MIN_READERS`]..=[`MAX_READERS`].
fn reader_pool_size(parallelism: usize) -> usize {
    parallelism.clamp(MIN_READERS, MAX_READERS)
}

/// The number of read-only connections on this machine.
fn reader_count() -> usize {
    std::thread::available_parallelism().map_or(MIN_READERS, |n| reader_pool_size(n.get()))
}

/// Answers a caller once the batch's commit is known: `Err` with the reason if it failed.
type Finish = Box<dyn FnOnce(Result<(), Arc<str>>) + Send>;
/// One queued write. It gets the batch's transaction, or the reason there is none.
type Job = Box<dyn FnOnce(Result<&Transaction<'_>, Arc<str>>) -> Finish + Send>;

pub(crate) struct Db {
    path: PathBuf,
    writer: Mutex<Option<mpsc::Sender<Job>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    readers: Mutex<Vec<Connection>>,
    read_permits: Arc<Semaphore>,
    /// Held, beside a reader, by a read of a kind that takes long.
    slow_permits: Arc<Semaphore>,
    meter: Arc<Meter>,
    checkpointer: Checkpointer,
}

impl Db {
    pub(crate) fn open_with_durability(path: &Path, durability: Durability) -> Result<Self, StoreError> {
        prepare_file(path)?;
        let mut writer = Connection::open(path).ctx("open the database")?;
        configure(&writer, true, durability)?;
        migrate(&mut writer)?;
        // Before the readers open: a connection reads the statistics when it opens. The store works
        // without them, so failing to take them is no reason not to start.
        if let Err(e) = optimize(&writer) {
            tracing::warn!(error = %e, "could not take the store's statistics");
        }
        let readers = reader_count();
        let pool = (0..readers).map(|_| open_reader(path)).collect::<Result<Vec<_>, _>>()?;
        let meter = Arc::new(Meter::default());
        let checkpointer = Checkpointer::start(path)?;
        let (tx, rx) = mpsc::channel::<Job>(WRITE_QUEUE);
        let (timed, written) = (Arc::clone(&meter), checkpointer.written());
        let thread = std::thread::Builder::new()
            .name("andaime-store-writer".into())
            .spawn(move || writer_loop(writer, rx, &timed, &written))
            .map_err(|source| StoreError::Io { path: path.to_owned(), source })?;
        Ok(Self {
            path: path.to_owned(),
            writer: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
            readers: Mutex::new(pool),
            read_permits: Arc::new(Semaphore::new(readers)),
            slow_permits: Arc::new(Semaphore::new((readers / SLOW_SHARE).max(2))),
            meter,
            checkpointer,
        })
    }

    /// Leaves nothing of what was deleted in the log: it is emptied as soon as nobody reads from it.
    pub(crate) fn empty_log(&self) {
        self.checkpointer.empty();
    }

    /// Runs `f` in the next group-commit transaction and resolves after the commit.
    pub(crate) async fn write<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let (reply, done) = oneshot::channel::<Result<T, StoreError>>();
        // The caller may have gone away; the write stands anyway.
        self.post(f, move |result| drop(reply.send(result))).await?;
        done.await.map_err(|_| StoreError::Closed)?
    }

    /// Queues `f` for the next group-commit transaction and returns: `done` hears after the commit
    /// what came of it, on the writer's thread, so it must be quick. Writes run in the order in
    /// which they were queued.
    pub(crate) async fn post<T, F, D>(&self, f: F, done: D) -> Result<(), StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
        D: FnOnce(Result<T, StoreError>) + Send + 'static,
    {
        let job: Job = Box::new(move |tx| {
            let result = match tx {
                Ok(tx) => run_in_savepoint(tx, f),
                Err(why) => Err(StoreError::Batch(why)),
            };
            Box::new(move |commit: Result<(), Arc<str>>| {
                done(match (result, commit) {
                    (Ok(_), Err(why)) => Err(StoreError::Batch(why)),
                    (result, _) => result,
                });
            })
        });
        let sender = self.writer.lock().unwrap_or_else(PoisonError::into_inner).clone().ok_or(StoreError::Closed)?;
        sender.send(job).await.map_err(|_| StoreError::Closed)
    }

    /// Runs `f` on a free read-only connection, on the blocking thread pool. The place in the code
    /// that asks is the kind of read it is: see [`Meter`].
    #[track_caller]
    pub(crate) fn read<T, F>(self: &Arc<Self>, f: F) -> impl Future<Output = Result<T, StoreError>> + Send + use<T, F>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let kind = Location::caller();
        let db = Arc::clone(self);
        async move {
            let asked = Instant::now();
            let closed = |_| StoreError::Closed;
            let slow = if db.meter.takes_long(kind) {
                Some(db.slow_permits.clone().acquire_owned().await.map_err(closed)?)
            } else {
                None
            };
            let permit = db.read_permits.clone().acquire_owned().await.map_err(closed)?;
            tokio::task::spawn_blocking(move || {
                let _permits = (slow, permit);
                let conn = db.readers.lock().unwrap_or_else(PoisonError::into_inner).pop();
                // A connection is missing only if a read panicked while holding it: open a new one.
                let conn = match conn {
                    Some(c) => c,
                    None => open_reader(&db.path)?,
                };
                let began = Instant::now();
                let result = f(&conn);
                db.meter.read(kind, began.duration_since(asked), began.elapsed());
                db.readers.lock().unwrap_or_else(PoisonError::into_inner).push(conn);
                result
            })
            .await
            .map_err(|_| StoreError::ReadTask)?
        }
    }

    #[cfg(test)]
    pub(crate) fn meter(&self) -> &Meter {
        &self.meter
    }

    /// Stops taking writes, lets the writer finish what is queued, and waits for it.
    pub(crate) fn close(&self) {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(thread) = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take()
            && thread.join().is_err()
        {
            tracing::error!("the store writer thread panicked");
        }
        // After the last write, so that it too is moved into the file.
        self.checkpointer.stop();
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        self.close();
    }
}

fn run_in_savepoint<T>(
    tx: &Transaction<'_>,
    f: impl FnOnce(&Connection) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    // If SQLite already rolled the batch's transaction back on its own (a full disk, an I/O
    // error), a savepoint would open a new transaction that commits on its release: run nothing.
    if tx.is_autocommit() {
        return Err(StoreError::Batch(Arc::from("the batch's transaction was rolled back")));
    }
    tx.execute_batch("SAVEPOINT job").ctx("open a savepoint")?;
    match f(tx) {
        Ok(value) => {
            tx.execute_batch("RELEASE job").ctx("release a savepoint")?;
            Ok(value)
        }
        Err(e) => {
            // Undo this job only; the rest of the batch goes on.
            tx.execute_batch("ROLLBACK TO job; RELEASE job").ctx("roll back a savepoint")?;
            Err(e)
        }
    }
}

fn writer_loop(mut conn: Connection, mut rx: mpsc::Receiver<Job>, meter: &Meter, written: &AtomicU64) {
    let span = tracing::info_span!("store_writer");
    let _enter = span.enter();
    while let Some(first) = rx.blocking_recv() {
        let mut batch = vec![first];
        while batch.len() < MAX_BATCH
            && let Ok(more) = rx.try_recv()
        {
            batch.push(more);
        }
        let (began, jobs) = (Instant::now(), batch.len());
        match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(tx) => {
                let finishers: Vec<Finish> = batch.into_iter().map(|job| job(Ok(&tx))).collect();
                let commit = tx.commit().map_err(|e| {
                    tracing::error!(error = %e, "the store could not commit a batch");
                    Arc::<str>::from(e.to_string())
                });
                written.fetch_add(1, Ordering::Relaxed);
                meter.batch(jobs, began.elapsed());
                for finish in finishers {
                    finish(commit.clone());
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "the store could not begin a transaction");
                let why = Arc::<str>::from(e.to_string());
                for job in batch {
                    job(Err(why.clone()))(Err(why.clone()));
                }
            }
        }
    }
    tracing::debug!("the store writer stopped");
}

pub(crate) fn configure(conn: &Connection, writer: bool, durability: Durability) -> Result<(), StoreError> {
    conn.busy_timeout(BUSY_TIMEOUT).ctx("set busy_timeout")?;
    conn.pragma_update(None, "foreign_keys", "ON").ctx("set foreign_keys")?;
    if writer {
        conn.pragma_update(None, "journal_mode", "WAL").ctx("set journal_mode")?;
        let synchronous = match durability {
            Durability::Full => "FULL",
            Durability::Normal => "NORMAL",
        };
        conn.pragma_update(None, "synchronous", synchronous).ctx("set synchronous")?;
        conn.pragma_update(None, "secure_delete", "ON").ctx("set secure_delete")?;
        conn.pragma_update(None, "cache_size", WRITER_CACHE_KIB).ctx("set cache_size")?;
        conn.pragma_update(None, "wal_autocheckpoint", AUTO_CHECKPOINT_PAGES).ctx("set wal_autocheckpoint")?;
        conn.pragma_update(None, "journal_size_limit", crate::checkpoint::FILE_BYTES).ctx("set journal_size_limit")?;
    } else {
        conn.pragma_update(None, "mmap_size", READER_MMAP_BYTES).ctx("set mmap_size")?;
        conn.pragma_update(None, "cache_size", READER_CACHE_KIB).ctx("set cache_size")?;
    }
    Ok(())
}

/// Takes the query planner's statistics of the tables that have none, or that grew or shrank
/// tenfold since. The mask is SQLite's advice for a connection that stays open: look at every
/// table, not only at those this connection read.
///
/// `tasks` and `gate_attempt` keep none. Nearly all their rows are closed ones, and what their
/// queries ask for is the few open ones; statistics only hold averages, so with them SQLite takes
/// the open tasks for most of the table and reads all of it.
pub(crate) fn optimize(conn: &Connection) -> Result<(), StoreError> {
    conn.pragma_update(None, "analysis_limit", ANALYSIS_LIMIT).ctx("set analysis_limit")?;
    conn.execute_batch("PRAGMA optimize = 0x10002").ctx("take statistics")?;
    // The table is there once any other table had rows to look at.
    if conn.table_exists(None, "sqlite_stat1").ctx("look for statistics")? {
        conn.execute_batch("DELETE FROM sqlite_stat1 WHERE tbl IN ('tasks', 'gate_attempt'); ANALYZE sqlite_schema;")
            .ctx("drop the skewed statistics")?;
    }
    Ok(())
}

fn open_reader(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .ctx("open a reader")?;
    configure(&conn, false, Durability::Full)?;
    Ok(conn)
}

/// Creates the database file owner-only before SQLite opens it; SQLite gives the `-wal` and
/// `-shm` files the main file's mode.
fn prepare_file(path: &Path) -> Result<(), StoreError> {
    let io = |source| StoreError::Io { path: path.to_owned(), source };
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir).map_err(io)?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map(drop).map_err(io)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn the_reader_pool_scales_with_the_machine_and_stays_bounded() {
        assert_eq!(reader_pool_size(0), MIN_READERS);
        assert_eq!(reader_pool_size(1), MIN_READERS);
        assert_eq!(reader_pool_size(4), MIN_READERS);
        assert_eq!(reader_pool_size(8), 8);
        assert_eq!(reader_pool_size(16), MAX_READERS);
        assert_eq!(reader_pool_size(128), MAX_READERS);
        let count = reader_count();
        assert!((MIN_READERS..=MAX_READERS).contains(&count), "{count}");
    }

    #[test]
    fn the_default_durability_is_full_and_normal_is_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        let conn = Connection::open(&path).unwrap();
        configure(&conn, true, Durability::Full).unwrap();
        let full: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(full, 2, "FULL");
        configure(&conn, true, Durability::Normal).unwrap();
        let normal: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(normal, 1, "NORMAL");
    }

    #[tokio::test]
    async fn readers_map_the_file_and_have_a_cache_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open_with_durability(&dir.path().join("t.db"), Durability::Full).unwrap());
        let (mmap, cache): (i64, i64) = db
            .read(|c| {
                let pragma = |name| c.pragma_query_value(None, name, |r| r.get(0)).ctx("read a pragma");
                Ok((pragma("mmap_size")?, pragma("cache_size")?))
            })
            .await
            .unwrap();
        // SQLite rounds the map down to what one call can map, just under what was asked for.
        assert!(mmap > READER_MMAP_BYTES - 1024 * 1024 && mmap <= READER_MMAP_BYTES, "{mmap}");
        assert_eq!(cache, READER_CACHE_KIB);
    }

    /// The tables whose few open rows the averages hide keep no statistics; the others do, on the
    /// first start with rows in them and again when asked.
    #[tokio::test]
    async fn statistics_are_taken_at_the_start_and_leave_the_skewed_tables_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let counted = |c: &Connection| {
            let mut st = c.prepare("SELECT DISTINCT tbl FROM sqlite_stat1 ORDER BY tbl").ctx("prepare statistics")?;
            st.query_map([], |r| r.get::<_, String>(0))
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .ctx("read them")
        };
        let s = crate::Store::open(&path).await.unwrap();
        let run = s.current_run("p").await.unwrap().id;
        s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES ('T-001', {run}, 'c', 't', 'ready', 1);
                 INSERT INTO events (at, level, kind, title) VALUES (1, 'info', 'task', 't');"
            ))
            .ctx("seed")
        })
        .await
        .unwrap();
        s.close().await;
        drop(s);
        let s = crate::Store::open(&path).await.unwrap();
        let at_start = s.db.read(counted).await.unwrap();
        assert!(at_start.contains(&"events".to_owned()), "{at_start:?}");
        assert!(!at_start.contains(&"tasks".to_owned()), "{at_start:?}");
        s.optimize().await.unwrap();
        assert_eq!(s.db.read(counted).await.unwrap(), at_start);
    }

    #[tokio::test]
    async fn the_reader_pool_holds_the_configured_connections() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open_with_durability(&dir.path().join("t.db"), Durability::Full).unwrap());
        assert_eq!(db.readers.lock().unwrap().len(), reader_count());
        assert_eq!(db.read_permits.available_permits(), reader_count());
    }

    #[tokio::test]
    async fn the_opt_in_durability_still_commits_and_reads() {
        let dir = tempfile::tempdir().unwrap();
        let s = crate::Store::open_with_durability(&dir.path().join("t.db"), Durability::Normal).await.unwrap();
        s.set_meta("k", "v").await.unwrap();
        assert_eq!(s.meta("k").await.unwrap().as_deref(), Some("v"));
    }

    /// Audit finding 14: once SQLite rolled a batch back, the jobs after it in the batch must
    /// neither run in a transaction of their own nor commit.
    #[tokio::test]
    async fn after_the_batch_is_rolled_back_the_rest_of_it_does_not_commit() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open_with_durability(&dir.path().join("t.db"), Durability::Full).unwrap());
        db.write(|c| c.execute_batch("CREATE TABLE t (v INTEGER)").ctx("create")).await.unwrap();

        // Hold the writer in one batch while the next two queue up, so they share a batch. The
        // writer must have taken the held job before the others queue: otherwise all three can
        // land in one batch, and the held one is rolled back with them.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel::<()>();
        let held = tokio::spawn({
            let db = Arc::clone(&db);
            async move {
                db.write(move |_| {
                    let _ = started.send(());
                    wait.recv().map_err(|_| StoreError::Closed)
                })
                .await
            }
        });
        running.await.unwrap();
        let breaker = tokio::spawn({
            let db = Arc::clone(&db);
            // Stands in for SQLite ending the transaction on its own.
            async move { db.write(|c| c.execute_batch("ROLLBACK").ctx("roll back")).await }
        });
        let later = tokio::spawn({
            let db = Arc::clone(&db);
            async move { db.write(|c| c.execute_batch("INSERT INTO t VALUES (1)").ctx("insert")).await }
        });
        while db.writer.lock().unwrap().as_ref().unwrap().capacity() > WRITE_QUEUE - 2 {
            tokio::task::yield_now().await;
        }
        go.send(()).unwrap();
        held.await.unwrap().unwrap();
        assert!(breaker.await.unwrap().is_err());
        assert!(later.await.unwrap().is_err(), "its caller is told it failed");
        let rows: i64 =
            db.read(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get(0)).ctx("count")).await.unwrap();
        assert_eq!(rows, 0, "and it did not commit");
    }
}
