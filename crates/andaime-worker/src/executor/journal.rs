//! The journal: which calls ran and what came of them, kept across restarts and made shorter in time.

use super::{Executor, ExecutorError};
use andaime_core::{MAX_PICTURE_BYTES, MAX_PICTURES, ToolOutput};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use tokio_util::sync::CancellationToken;

/// Finished results remembered for repeated ids, by count...
const KEEP_DONE: usize = 50_000;
/// ...and by the total size of their output. Well under [`COMPACT_AT_BYTES`], so a compacted
/// journal is far below the next compaction.
const KEEP_DONE_BYTES: usize = 16 << 20;
/// The newest results keep their pictures, up to this size; older ones keep only their text.
const KEEP_PICTURE_BYTES: usize = 8 << 20;
/// Ids of finished execs remembered after their result was dropped.
const KEEP_KNOWN: usize = 200_000;
/// The journal is rewritten with only what is remembered once it grows past this, or past twice
/// its size after the last rewrite, whichever is more: a rewrite is never followed by another
/// right away.
const COMPACT_AT_BYTES: u64 = 32 << 20;
/// While the disk is short, this much is kept instead of the full limits: enough for the newest
/// results and ids so a call re-sent after a reconnect is answered, never run again.
const PRESSURE: Keep = Keep { results: 1_000, bytes: 2 << 20, pictures: 512 << 10, known: 20_000 };

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum JournalEntry {
    Started {
        exec_id: String,
    },
    Done {
        exec_id: String,
        output: ToolOutput,
        duration_ms: u64,
    },
    /// Finished, its result no longer kept (written by compaction).
    Known {
        exec_id: String,
    },
}

/// What a dropped result is answered with.
const FORGOTTEN: &str = "This call already ran on this worker; its result is no longer kept. It was not run again.";

/// What is added to a result whose pictures were taken off it.
const SHED: &str = "\n[the pictures of this result are no longer kept]";

fn picture_bytes(output: &ToolOutput) -> usize {
    output.images.iter().map(|p| p.data_base64.len()).sum()
}

/// `output` with no more and no larger pictures than one message to the controller has room for.
/// The tools keep far below that; this holds whatever a tool does.
pub(super) fn sendable(mut output: ToolOutput) -> ToolOutput {
    let most = MAX_PICTURE_BYTES.div_ceil(3) * 4;
    let made = output.images.len();
    output.images.retain(|p| p.data_base64.len() <= most);
    output.images.truncate(MAX_PICTURES);
    let left_out = made - output.images.len();
    if left_out > 0 {
        output.content.push_str(&format!(
            "\n[{left_out} pictures left out: a result has at most {MAX_PICTURES}, each of at most {} KB]",
            MAX_PICTURE_BYTES >> 10
        ));
    }
    output
}

/// The limits of what is remembered.
#[derive(Clone, Copy, Debug)]
pub(super) struct Keep {
    results: usize,
    bytes: usize,
    /// Bytes of the results' pictures, on top of `bytes`.
    pictures: usize,
    known: usize,
}

pub(super) const KEEP: Keep =
    Keep { results: KEEP_DONE, bytes: KEEP_DONE_BYTES, pictures: KEEP_PICTURE_BYTES, known: KEEP_KNOWN };

pub(super) struct State {
    keep: Keep,
    pub(super) running: HashMap<String, CancellationToken>,
    /// Results, and their ids oldest first.
    done: HashMap<String, (ToolOutput, u64)>,
    order: VecDeque<String>,
    done_bytes: usize,
    /// The results that still have their pictures, oldest first, and the pictures' bytes.
    pictured: VecDeque<String>,
    picture_bytes: usize,
    /// Ids of finished execs whose result was dropped, oldest first.
    known: HashSet<String>,
    known_order: VecDeque<String>,
    /// The journal's size, to know when to compact it.
    journal_bytes: u64,
    /// The size at which it is compacted next.
    compact_at: u64,
    /// The records written to it since the start, and how many of those are surely on the disk.
    written: u64,
    synced: u64,
}

impl State {
    pub(super) fn new(keep: Keep) -> Self {
        Self {
            keep,
            running: HashMap::new(),
            done: HashMap::new(),
            order: VecDeque::new(),
            done_bytes: 0,
            pictured: VecDeque::new(),
            picture_bytes: 0,
            known: HashSet::new(),
            known_order: VecDeque::new(),
            journal_bytes: 0,
            compact_at: COMPACT_AT_BYTES,
            written: 0,
            synced: 0,
        }
    }

    fn remember(&mut self, id: String, output: ToolOutput, duration_ms: u64) {
        self.done_bytes = self.done_bytes.saturating_add(output.content.len());
        let pictures = picture_bytes(&output);
        match self.done.insert(id.clone(), (output, duration_ms)) {
            None => self.order.push_back(id.clone()),
            Some((old, _)) => self.dropped(&id, &old),
        }
        if pictures > 0 {
            self.picture_bytes = self.picture_bytes.saturating_add(pictures);
            self.pictured.push_back(id);
            self.shed_pictures();
        }
        while self.order.len() > self.keep.results || (self.done_bytes > self.keep.bytes && self.order.len() > 1) {
            let Some(old) = self.order.pop_front() else { break };
            if let Some((out, _)) = self.done.remove(&old) {
                self.dropped(&old, &out);
            }
            self.forget(old);
        }
    }

    /// Takes a result that is no longer kept out of the counts.
    fn dropped(&mut self, id: &str, output: &ToolOutput) {
        self.done_bytes = self.done_bytes.saturating_sub(output.content.len());
        let pictures = picture_bytes(output);
        if pictures > 0 {
            self.picture_bytes = self.picture_bytes.saturating_sub(pictures);
            self.pictured.retain(|p| p != id);
        }
    }

    /// Takes the pictures off the oldest results until the rest fits: a few megabytes of them
    /// must not push out the text of thousands of results. The newest result keeps its own.
    fn shed_pictures(&mut self) {
        while self.picture_bytes > self.keep.pictures && self.pictured.len() > 1 {
            let Some(oldest) = self.pictured.pop_front() else { break };
            let Some((output, _)) = self.done.get_mut(&oldest) else { continue };
            self.picture_bytes = self.picture_bytes.saturating_sub(picture_bytes(output));
            output.images.clear();
            output.content.push_str(SHED);
            self.done_bytes = self.done_bytes.saturating_add(SHED.len());
        }
    }

    /// Keeps only the fact that `id` finished: its result is gone.
    fn forget(&mut self, id: String) {
        if self.known.insert(id.clone()) {
            self.known_order.push_back(id);
        }
        while self.known_order.len() > self.keep.known {
            let Some(old) = self.known_order.pop_front() else { break };
            self.known.remove(&old);
        }
    }

    /// Shrinks what is remembered to `keep`, keeping the newest results and ids.
    fn shrink(&mut self, keep: Keep) {
        self.keep = keep;
        while self.order.len() > keep.results || (self.done_bytes > keep.bytes && self.order.len() > 1) {
            let Some(old) = self.order.pop_front() else { break };
            if let Some((output, _)) = self.done.remove(&old) {
                self.dropped(&old, &output);
            }
            self.forget(old);
        }
        while self.known_order.len() > keep.known {
            let Some(old) = self.known_order.pop_front() else { break };
            self.known.remove(&old);
        }
        self.shed_pictures();
    }

    /// The answer for an id that already finished, if it did.
    pub(super) fn finished(&self, id: &str) -> Option<(ToolOutput, u64)> {
        match self.done.get(id) {
            Some((output, ms)) => Some((output.clone(), *ms)),
            None if self.known.contains(id) => Some((ToolOutput::error(FORGOTTEN), 0)),
            None => None,
        }
    }
}

impl Executor {
    pub(super) fn load_journal(&self) -> Result<(), ExecutorError> {
        let file = match std::fs::File::open(&self.journal) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(self.io(e)),
        };
        let mut started = Vec::new();
        // Every id the file says finished, whatever is kept in memory: an id evicted from memory
        // is not interrupted.
        let mut finished_ids = HashSet::new();
        let mut st = self.lock();
        let mut file = std::io::BufReader::new(file);
        // Bytes, not text: a crash can end the file in the middle of a letter.
        let mut line = Vec::new();
        let mut torn = false;
        while file.read_until(b'\n', &mut line).map_err(|e| self.io(e))? > 0 {
            torn = !line.ends_with(b"\n");
            let entry = serde_json::from_slice::<JournalEntry>(&line);
            let blank = line.trim_ascii().is_empty();
            line.clear();
            // A torn last line (a crash mid-append) is skipped.
            match entry {
                _ if blank => {}
                Ok(JournalEntry::Started { exec_id }) => started.push(exec_id),
                Ok(JournalEntry::Done { exec_id, output, duration_ms }) => {
                    finished_ids.insert(exec_id.clone());
                    st.remember(exec_id, output, duration_ms);
                }
                Ok(JournalEntry::Known { exec_id }) => {
                    finished_ids.insert(exec_id.clone());
                    st.forget(exec_id);
                }
                Err(_) => tracing::warn!("skipped an unreadable journal line"),
            }
        }
        let mut seen = HashSet::new();
        let interrupted: Vec<String> =
            started.into_iter().filter(|id| !finished_ids.contains(id) && seen.insert(id.clone())).collect();
        drop(finished_ids);
        let finished = st.known.len() + st.done.len();
        if torn {
            // The next record would continue the torn line and be as unreadable as it.
            self.write_line(&mut st, "")?;
        }
        drop(st);
        for exec_id in interrupted {
            let output = ToolOutput::error(
                "The worker stopped before this call finished. It was not run again, because a half-run call \
                 may already have changed files; check its effects before retrying.",
            );
            self.record_done(&exec_id, output, 0)?;
        }
        if finished > 0 {
            tracing::info!(results = finished, "loaded finished execs from the journal");
        }
        let mut st = self.lock();
        st.journal_bytes = std::fs::metadata(&self.journal).map_or(0, |m| m.len());
        if st.journal_bytes > st.compact_at {
            self.compact(&mut st)?;
        }
        Ok(())
    }

    /// Rewrites the journal with only what is remembered: `known` and `done` records, and a
    /// `started` record for every call running now. The caller holds the state lock, which
    /// every journal write takes, so no record is lost.
    fn compact(&self, st: &mut State) -> Result<(), ExecutorError> {
        let mut text = String::new();
        let mut line = |entry: &JournalEntry| {
            if let Ok(l) = serde_json::to_string(entry) {
                text.push_str(&l);
                text.push('\n');
            }
        };
        for id in &st.known_order {
            line(&JournalEntry::Known { exec_id: id.clone() });
        }
        for id in &st.order {
            if let Some((output, duration_ms)) = st.done.get(id) {
                line(&JournalEntry::Done { exec_id: id.clone(), output: output.clone(), duration_ms: *duration_ms });
            }
        }
        for id in st.running.keys() {
            line(&JournalEntry::Started { exec_id: id.clone() });
        }
        andaime_pki::write_private(&self.journal, text.as_bytes())?;
        st.journal_bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
        st.compact_at = COMPACT_AT_BYTES.max(st.journal_bytes.saturating_mul(2));
        // The new file was synced before it took the old one's place.
        st.synced = st.written;
        tracing::info!(bytes = st.journal_bytes, "compacted the exec journal");
        Ok(())
    }

    /// Appends one record, for [`Executor::on_disk`] to sync. The caller holds the state lock.
    pub(super) fn append(&self, st: &mut State, entry: &JournalEntry) -> Result<(), ExecutorError> {
        let line = serde_json::to_string(entry).map_err(|e| self.io(std::io::Error::other(e)))?;
        self.write_line(st, &line)
    }

    fn write_line(&self, st: &mut State, line: &str) -> Result<(), ExecutorError> {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.journal).map_err(|e| self.io(e))?;
        writeln!(file, "{line}").map_err(|e| self.io(e))?;
        st.journal_bytes = st.journal_bytes.saturating_add(u64::try_from(line.len() + 1).unwrap_or(u64::MAX));
        st.written += 1;
        Ok(())
    }

    /// Waits until every record written so far is on the disk. On a busy disk a sync takes seconds:
    /// it holds neither the state nor a thread of the runtime, and calls that wait at the same time
    /// share one.
    pub(super) async fn on_disk(&self) -> std::io::Result<()> {
        let mine = self.lock().written;
        let _turn = self.syncing.lock().await;
        let upto = {
            let st = self.lock();
            if st.synced >= mine {
                return Ok(());
            }
            st.written
        };
        #[cfg(test)]
        self.syncs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let journal = self.journal.clone();
        // A compaction may replace the file meanwhile: the new one is synced and has these records.
        tokio::task::spawn_blocking(move || std::fs::OpenOptions::new().append(true).open(journal)?.sync_data())
            .await
            .map_err(std::io::Error::other)??;
        let mut st = self.lock();
        st.synced = st.synced.max(upto);
        Ok(())
    }

    /// Rewrites the journal with less kept while the disk is short: the newest results and ids
    /// stay, so calls re-sent after a reconnect are still answered. Returns whether it compacted.
    pub(super) fn compact_pressure(&self) -> Result<bool, ExecutorError> {
        let mut st = self.lock();
        if st.journal_bytes <= 8 << 20 {
            return Ok(false);
        }
        st.shrink(PRESSURE);
        self.compact(&mut st)?;
        Ok(true)
    }

    pub(super) fn record_done(&self, exec_id: &str, output: ToolOutput, duration_ms: u64) -> Result<(), ExecutorError> {
        let mut st = self.lock();
        let entry = JournalEntry::Done { exec_id: exec_id.to_owned(), output, duration_ms };
        let result = self.append(&mut st, &entry);
        if let JournalEntry::Done { exec_id, output, duration_ms } = entry {
            st.running.remove(&exec_id);
            st.remember(exec_id, output, duration_ms);
        }
        result?;
        if st.journal_bytes > st.compact_at {
            self.compact(&mut st)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
