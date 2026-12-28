//! What the store's reads and writes cost, and which kinds of read take long.
//!
//! The place in the code that asks is the kind of a read. The kinds that take long share a few of
//! the readers ([`crate::db`]), so a page or a sweep that reads thousands of rows never keeps an
//! agent's read of one row waiting. Which they are is measured, not written down: it changes with
//! the data. At most once a minute a line in the log says how long reads waited and which kinds
//! cost the most, so the next look at the store's speed starts from numbers.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::panic::Location;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// A kind of read takes long when it usually takes this long,
const LONG: Duration = Duration::from_millis(20);
/// and this many times as long as reads usually do: on a machine with too much to do, all of them
/// are slow, and then none is to wait for the others.
const TIMES_THE_USUAL: u32 = 4;
/// One read moves what is usual by one part in so many.
const WEIGHT: u32 = 8;
/// How often what was measured goes to the log.
const REPORT_EVERY: Duration = Duration::from_secs(60);
/// The kinds a report names.
const NAMED: usize = 6;

/// The file and line that ask. Not the `Location` itself: the same place can have several.
type Kind = (&'static str, u32);

/// One kind of read.
#[derive(Clone, Copy, Debug, Default)]
struct Cost {
    /// What one takes, lately.
    usual: Duration,
    /// Since the last report: how many, all their time, and the longest.
    count: u32,
    took: Duration,
    worst: Duration,
}

#[derive(Debug)]
struct Costs {
    since: Instant,
    kinds: HashMap<Kind, Cost>,
    /// What a read of any kind takes, lately.
    usual: Duration,
    waited: Duration,
    longest_wait: Duration,
    batches: u32,
    jobs: usize,
    writing: Duration,
    longest_batch: Duration,
}

impl Default for Costs {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            kinds: HashMap::new(),
            usual: Duration::ZERO,
            waited: Duration::ZERO,
            longest_wait: Duration::ZERO,
            batches: 0,
            jobs: 0,
            writing: Duration::ZERO,
            longest_batch: Duration::ZERO,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Meter {
    costs: Mutex<Costs>,
}

fn moved(usual: Duration, by: Duration) -> Duration {
    (usual * (WEIGHT - 1) + by) / WEIGHT
}

impl Meter {
    fn costs(&self) -> MutexGuard<'_, Costs> {
        self.costs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether reads asked for at `kind` usually take long.
    pub(crate) fn takes_long(&self, kind: &'static Location<'static>) -> bool {
        let costs = self.costs();
        let usual = costs.kinds.get(&(kind.file(), kind.line())).map_or(Duration::ZERO, |c| c.usual);
        usual >= LONG && usual >= costs.usual * TIMES_THE_USUAL
    }

    /// A read asked for at `kind` waited `waited` for its turn and then took `took`.
    pub(crate) fn read(&self, kind: &'static Location<'static>, waited: Duration, took: Duration) {
        let mut costs = self.costs();
        costs.usual = moved(costs.usual, took);
        costs.waited += waited;
        costs.longest_wait = costs.longest_wait.max(waited);
        let cost = costs.kinds.entry((kind.file(), kind.line())).or_default();
        cost.usual = if cost.usual.is_zero() { took } else { moved(cost.usual, took) };
        cost.count += 1;
        cost.took += took;
        cost.worst = cost.worst.max(took);
        Self::report(costs);
    }

    /// The writer committed `jobs` writes in one batch, which took `took`.
    pub(crate) fn batch(&self, jobs: usize, took: Duration) {
        let mut costs = self.costs();
        costs.batches += 1;
        costs.jobs += jobs;
        costs.writing += took;
        costs.longest_batch = costs.longest_batch.max(took);
        Self::report(costs);
    }

    /// Writes the line that is due, and begins to count anew.
    fn report(mut costs: MutexGuard<'_, Costs>) {
        let over = costs.since.elapsed();
        if over < REPORT_EVERY {
            return;
        }
        let fresh = Costs {
            kinds: costs.kinds.iter().map(|(k, c)| (*k, Cost { usual: c.usual, ..Cost::default() })).collect(),
            usual: costs.usual,
            ..Costs::default()
        };
        let done = std::mem::replace(&mut *costs, fresh);
        drop(costs);
        let reads: u32 = done.kinds.values().map(|c| c.count).sum();
        tracing::info!(
            over_s = over.as_secs(),
            reads,
            wait_ms = ms(done.waited / reads.max(1)),
            longest_wait_ms = ms(done.longest_wait),
            read_ms = ms(done.kinds.values().map(|c| c.took).sum::<Duration>() / reads.max(1)),
            batches = done.batches,
            writes = done.jobs,
            batch_ms = ms(done.writing / done.batches.max(1)),
            longest_batch_ms = ms(done.longest_batch),
            costly = %costly(&done.kinds),
            "what the store cost"
        );
    }
}

/// Milliseconds with one digit after the point.
#[expect(clippy::cast_precision_loss, reason = "a figure in a log line")]
fn ms(d: Duration) -> f64 {
    (d.as_micros() / 100) as f64 / 10.0
}

/// The kinds that took the most time, the most first: `tasks.rs:2160 x31 1290 ms (longest 88)`.
fn costly(kinds: &HashMap<Kind, Cost>) -> String {
    let mut all: Vec<(&Kind, &Cost)> = kinds.iter().filter(|(_, c)| c.count > 0).collect();
    all.sort_unstable_by_key(|(kind, c)| (std::cmp::Reverse(c.took), **kind));
    let mut line = String::new();
    for ((file, at), c) in all.into_iter().take(NAMED) {
        let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
        let gap = if line.is_empty() { "" } else { ", " };
        let _ =
            write!(line, "{gap}{file}:{at} x{} {} ms (longest {})", c.count, c.took.as_millis(), c.worst.as_millis());
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_kind_that_takes_long_is_known_by_what_it_took() {
        let meter = Meter::default();
        let (one, many) = (Location::caller(), Location::caller());
        assert_eq!(one.line(), many.line(), "the same place is the same kind");
        let many = here();
        assert!(!meter.takes_long(one) && !meter.takes_long(many), "nothing is known yet");
        for _ in 0..20 {
            meter.read(one, at(0), at(1));
        }
        meter.read(many, at(3), at(150));
        assert!(meter.takes_long(many) && !meter.takes_long(one));
        let line = costly(&meter.costs().kinds);
        assert!(line.starts_with(&format!("meter.rs:{} x1 150 ms (longest 150), meter.rs:", many.line())), "{line}");
        // It got quick again, as after an index: so it is treated as one.
        for _ in 0..40 {
            meter.read(many, at(0), at(1));
        }
        assert!(!meter.takes_long(many));
    }

    /// When everything is slow, nothing is held back for it.
    #[test]
    fn on_a_busy_machine_no_kind_stands_out() {
        let meter = Meter::default();
        let (one, other) = (Location::caller(), here());
        for _ in 0..50 {
            meter.read(one, at(0), at(60));
            meter.read(other, at(0), at(70));
        }
        assert!(!meter.takes_long(one) && !meter.takes_long(other));
    }

    fn here() -> &'static Location<'static> {
        Location::caller()
    }

    /// Long reads do not keep the short ones waiting, however many are asked for at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_short_read_finds_a_reader_while_long_ones_queue() {
        let (_d, s) = crate::testing::store().await;
        let long = async |s: &crate::Store| {
            s.db.read(|_| {
                std::thread::sleep(at(120));
                Ok(())
            })
            .await
            .unwrap();
        };
        for _ in 0..20 {
            s.meta("k").await.unwrap();
        }
        long(&s).await;
        let mut all = tokio::task::JoinSet::new();
        for _ in 0..24 {
            let s = s.clone();
            all.spawn(async move { long(&s).await });
        }
        tokio::time::sleep(at(30)).await;
        let asked = Instant::now();
        s.meta("k").await.unwrap();
        assert!(asked.elapsed() < at(100), "{:?}", asked.elapsed());
        assert!(!all.is_empty());
        while all.join_next().await.is_some() {}
    }
}

/// Measures the store on a file like the live one: `STORE_BENCH=<folder> cargo test -p andaime-store
/// --release -- --ignored --nocapture the_store_under_load`. The folder needs 3 GB and keeps the file
/// for the next time.
#[cfg(test)]
mod bench {
    #![allow(clippy::print_stderr, clippy::cast_precision_loss)]
    use crate::{ExecState, NewExec, Sql, Store};
    use andaime_core::ToolOutput;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const EXECS: u32 = 300_000;

    async fn filled(dir: &Path) -> Store {
        let path = dir.join("bench.db");
        let there = path.exists();
        let s = Store::open(&path).await.unwrap();
        if there {
            return s;
        }
        let run = s.current_run("p").await.unwrap().id;
        s.db.write(|c| {
            c.execute_batch(
                "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at)
                     VALUES ('w-01', 1, 'n', 'f', 't', 1);",
            )
            .ctx("seed")
        })
        .await
        .unwrap();
        for from in (0..EXECS).step_by(10_000) {
            s.db.write(move |c| {
                c.execute_batch(&format!(
                    "WITH RECURSIVE n (i) AS (SELECT {from} UNION ALL SELECT i + 1 FROM n WHERE i < {from} + 9999)
                     INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at,
                                        sent_at, done_at, duration_ms, output, sandbox, run_id)
                     SELECT 'builder-' || (i % 160) || '.' || (i / 20000) || '.' || i || '.0', 'w-01',
                            CASE i % 3 WHEN 0 THEN 'read' WHEN 1 THEN 'shell' ELSE 'repo' END,
                            '{{\"path\":\"' || hex(randomblob(150)) || '\"}}', 120, 'done', 'builder-' || (i % 160),
                            i * 200, i * 200 + 5, i * 200 + 90, 80,
                            '{{\"content\":\"' || hex(randomblob(1300)) || '\",\"is_error\":false}}',
                            '{{\"name\":\"' || hex(randomblob(250)) || '\"}}', {run} FROM n;"
                ))
                .ctx("fill")
            })
            .await
            .unwrap();
        }
        s
    }

    fn line(what: &str, mut took: Vec<Duration>) {
        took.sort_unstable();
        let at = |p: usize| took.get(took.len() * p / 100).copied().unwrap_or_default().as_secs_f64() * 1000.0;
        eprintln!("{what:34} n={:5}  p50={:7.1} ms  p90={:7.1} ms  p99={:7.1} ms", took.len(), at(50), at(90), at(99));
    }

    /// 60 agents make calls while pages and sweeps read long lists.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "measures; it proves nothing on a busy machine"]
    async fn the_store_under_load() {
        let dir = std::env::var("STORE_BENCH").expect("STORE_BENCH: a folder with 3 GB of room");
        let s = filled(Path::new(&dir)).await;
        let stop = Arc::new(AtomicBool::new(false));
        let mut long = tokio::task::JoinSet::new();
        for n in 0..12u32 {
            let (s, stop) = (s.clone(), Arc::clone(&stop));
            long.spawn(async move {
                let mut took = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let at = Instant::now();
                    let from = i64::from(n * 20_000);
                    s.db.read(move |c| {
                        c.query_row(
                            "SELECT SUM(length(output)) FROM (SELECT output FROM execs WHERE rowid > ?1 LIMIT 8000)",
                            [from],
                            |r| r.get::<_, i64>(0),
                        )
                        .ctx("read a long list")
                    })
                    .await
                    .unwrap();
                    took.push(at.elapsed());
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                took
            });
        }
        let round = ulid::Ulid::new().to_string();
        let mut agents = tokio::task::JoinSet::new();
        for a in 0..60u32 {
            let (s, round) = (s.clone(), round.clone());
            agents.spawn(async move {
                let (mut writes, mut reads) = (Vec::new(), Vec::new());
                for n in 0..40u32 {
                    let new = NewExec {
                        id: Some(format!("bench-{a}.{round}.{n}.0")),
                        worker_id: "w-01".into(),
                        tool: "read".into(),
                        input: serde_json::json!({"path": "src/main.rs"}),
                        cwd: None,
                        timeout_secs: 60,
                        requested_by: format!("bench-{a}"),
                    };
                    let at = Instant::now();
                    let (row, _) = s.create_sent_exec(new, None).await.unwrap();
                    writes.push(at.elapsed());
                    let at = Instant::now();
                    assert_eq!(s.exec(&row.id).await.unwrap().unwrap().state, ExecState::Sent);
                    reads.push(at.elapsed());
                    let at = Instant::now();
                    s.finish_exec(&row.id, &ToolOutput::ok("x".repeat(5_000)), 1).await.unwrap();
                    writes.push(at.elapsed());
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                (writes, reads)
            });
        }
        let began = Instant::now();
        let (mut writes, mut reads) = (Vec::new(), Vec::new());
        for (w, r) in agents.join_all().await {
            writes.extend(w);
            reads.extend(r);
        }
        eprintln!("60 agents, 40 calls each: {:.1} s", began.elapsed().as_secs_f64());
        stop.store(true, Ordering::Relaxed);
        line("a write of one call", writes);
        line("a read of one call", reads);
        line("a long read", long.join_all().await.into_iter().flatten().collect());
        let wal = std::fs::metadata(Path::new(&dir).join("bench.db-wal")).map_or(0, |m| m.len());
        eprintln!("the log holds {} MB; costly: {}", wal >> 20, super::costly(&s.db.meter().costs().kinds));
        s.close().await;
    }
}
