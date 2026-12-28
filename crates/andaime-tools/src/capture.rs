//! Capturing a command's output: decoding a byte stream as UTF-8 and keeping the head and tail
//! of a text too long to keep whole. Used by `shell` (Unix only); compiled everywhere for tests.

use crate::text::floor_boundary;
use andaime_core::failure::{Names, is_passing_line, names_failure};

/// The smallest char boundary of `s` at or above `index`.
pub(crate) fn ceil_boundary(s: &str, index: usize) -> usize {
    let mut i = index.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// `s` split after at most `max` bytes, on a char boundary.
pub(crate) fn split_at_most(s: &str, max: usize) -> (&str, &str) {
    s.split_at_checked(floor_boundary(s, max)).unwrap_or((s, ""))
}

/// Decodes a byte stream that arrives in chunks as UTF-8. A sequence split between two chunks is
/// carried over; invalid bytes become U+FFFD.
#[derive(Debug, Default)]
pub(crate) struct Utf8Stream {
    /// The start of a sequence cut off at the end of the last chunk (at most 3 bytes).
    carry: Vec<u8>,
}

impl Utf8Stream {
    /// Decodes the next chunk.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() + self.carry.len());
        if self.carry.is_empty() {
            self.carry = decode_into(bytes, &mut out);
        } else {
            let mut joined = std::mem::take(&mut self.carry);
            joined.extend_from_slice(bytes);
            self.carry = decode_into(&joined, &mut out);
        }
        out
    }

    /// The end of the stream: a sequence still incomplete becomes U+FFFD.
    pub(crate) fn finish(&mut self) -> String {
        if self.carry.is_empty() {
            String::new()
        } else {
            self.carry.clear();
            char::REPLACEMENT_CHARACTER.to_string()
        }
    }
}

/// Appends `data` decoded to `out`; returns an incomplete sequence at its end, if any.
fn decode_into(data: &[u8], out: &mut String) -> Vec<u8> {
    let mut chunks = data.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        out.push_str(chunk.valid());
        let invalid = chunk.invalid();
        if invalid.is_empty() {
            continue;
        }
        let incomplete = std::str::from_utf8(invalid).err().is_some_and(|e| e.error_len().is_none());
        if incomplete && chunks.peek().is_none() {
            return invalid.to_vec();
        }
        out.push(char::REPLACEMENT_CHARACTER);
    }
    Vec::new()
}

/// Keeps the beginning and the end of a text too long to keep whole, in bounded memory: the head
/// fills first, then only the last `tail_cap` bytes are kept. Of what is dropped between them, the
/// lines that name a failure stay: a script that goes on after a failure buries it there.
#[derive(Debug)]
pub(crate) struct HeadTail {
    head: String,
    tail: String,
    head_cap: usize,
    tail_cap: usize,
    /// The dropped lines that name a failure, each with a few of the lines after it.
    failures: String,
    failures_cap: usize,
    /// How many more lines belong to the last of them.
    context: usize,
    /// Bytes dropped between head and tail.
    dropped: usize,
}

impl HeadTail {
    /// Room for about `cap` bytes in all, the markers included: a sixth goes to the head and a
    /// quarter to dropped lines that name a failure.
    pub(crate) fn new(cap: usize) -> Self {
        let room = cap.saturating_sub(MARKER_RESERVE);
        let (head_cap, failures_cap) = (room / 6, room / 4);
        Self {
            head: String::new(),
            tail: String::new(),
            head_cap,
            tail_cap: room - head_cap - failures_cap,
            failures: String::new(),
            failures_cap,
            context: 0,
            dropped: 0,
        }
    }

    pub(crate) fn push(&mut self, text: &str) {
        let mut rest = text;
        if self.tail.is_empty() {
            let (head, after) = split_at_most(rest, self.head_cap.saturating_sub(self.head.len()));
            self.head.push_str(head);
            rest = after;
            if !rest.is_empty() {
                // The line on which the head is full goes on below it: cut in two, it names nothing.
                let line = self.head.rfind('\n').map_or(0, |i| i + 1);
                if line > 0 && self.head.len() - line < FAILURE_LINE_BYTES {
                    self.tail = self.head.split_off(line);
                }
            }
        }
        if rest.is_empty() {
            return;
        }
        self.tail.push_str(rest);
        // Trimming only once the tail has doubled keeps the copying linear.
        if self.tail.len() > self.tail_room().saturating_mul(2) {
            self.trim_tail(self.tail_room());
        }
    }

    /// What the tail may keep: its own room, and what the failures leave of theirs.
    fn tail_room(&self) -> usize {
        self.tail_cap + self.failures_cap.saturating_sub(self.failures.len())
    }

    /// Drops the front of the tail so at most `keep` bytes remain, up to the start of a line if one
    /// begins close by.
    fn trim_tail(&mut self, keep: usize) {
        let cut = ceil_boundary(&self.tail, self.tail.len().saturating_sub(keep));
        let near = self.tail.len().saturating_sub(cut) / 8;
        let to_line = self.tail.get(cut..).and_then(|kept| kept.find('\n')).filter(|&i| i < near).map_or(0, |i| i + 1);
        let kept = self.tail.split_off(cut + to_line);
        let dropped = std::mem::replace(&mut self.tail, kept);
        self.dropped += dropped.len();
        self.keep_failures(&dropped);
    }

    /// Keeps the lines of `dropped` that name a failure, and what follows them, while there is room.
    /// The fuller it gets, the less follows each: the last failure must not be a bare name because
    /// the first ones told their whole story.
    fn keep_failures(&mut self, dropped: &str) {
        for line in dropped.lines() {
            if names_failure(line) == Some(Names::Failure) && !is_passing_line(line) {
                let used = self.failures.len();
                self.context = match self.failures_cap {
                    cap if used < cap / 2 => FAILURE_LINES,
                    cap if used < cap / 4 * 3 => FAILURE_LINES / 2,
                    _ => FAILURE_LINES / 3,
                };
            }
            if self.context == 0 {
                continue;
            }
            let (line, _) = split_at_most(line.trim_end(), FAILURE_LINE_BYTES);
            if self.failures.len() + line.len() >= self.failures_cap {
                return;
            }
            self.context -= 1;
            self.failures.push_str(line);
            self.failures.push('\n');
        }
    }

    /// The kept text, with a marker where bytes were dropped, and whether any were.
    pub(crate) fn finish(self) -> (String, bool) {
        self.finish_with(0, "")
    }

    /// [`HeadTail::finish`] for a text that is itself what was kept of `printed` bytes. `how` tells
    /// the reader how to see what is left out.
    fn finish_with(mut self, printed: usize, how: &str) -> (String, bool) {
        // What is dropped may name failures, which take of the tail's room.
        while self.tail.len() > self.tail_room() {
            self.trim_tail(self.tail_room());
        }
        let mut out = self.head;
        if self.dropped == 0 {
            out.push_str(&self.tail);
            return (out, false);
        }
        let omitted = self.dropped.max(printed.saturating_sub(out.len() + self.failures.len() + self.tail.len()));
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if self.failures.is_empty() {
            out.push_str(&format!("[... {omitted} bytes of output omitted{how} ...]\n"));
        } else {
            out.push_str(&format!("[... {omitted} bytes of output omitted{how}, but for what failed in them:]\n"));
            out.push_str(&self.failures);
            out.push_str(THE_END);
            out.push('\n');
        }
        out.push_str(&self.tail);
        (out, true)
    }
}

/// How an agent sees what was left out of a command's output.
pub const SEE_ALL: &str = " (to see them, run it with `> /tmp/out.txt 2>&1` in `shell` and search that file)";

/// `output`, all or a part of the `printed` bytes there were, as an agent gets it when it is longer
/// than `max` bytes: its start, its end and what failed between them. `how` tells how to see the
/// rest.
#[must_use]
pub fn shortened(output: &str, printed: u64, max: usize, how: &str) -> Option<String> {
    if output.len() <= max {
        return None;
    }
    let mut kept = HeadTail::new(max.saturating_sub(how.len()));
    kept.push(output);
    Some(kept.finish_with(usize::try_from(printed).unwrap_or(usize::MAX), how).0)
}

/// Whether `output`, of which the middle was left out by [`HeadTail`], has every line that names a
/// failure all the same: those of the middle took less room than there was for them. No for an output
/// that was cut in another way.
#[must_use]
pub fn has_every_failure(output: &str) -> bool {
    let Some((_, after)) = output.split_once(OMITTED) else { return false };
    let Some((how, after)) = after.split_once('\n') else { return false };
    if how.ends_with(" ...]") {
        return true;
    }
    // Their room is a quarter of what the whole was allowed, which is at least its length.
    let room = output.len().saturating_sub(MARKER_RESERVE * 8) / 4;
    after.split_once(THE_END).is_some_and(|(failures, _)| failures.len() + FAILURE_LINE_BYTES < room)
}

/// The words of the marker where bytes were left out, and the marker after the failures among them.
const OMITTED: &str = " bytes of output omitted";
const THE_END: &str = "[... the end of the output:]";

/// How many lines [`HeadTail`] keeps from one that names a failure on, and the most bytes of each.
const FAILURE_LINES: usize = 15;
const FAILURE_LINE_BYTES: usize = 400;

/// Bytes [`HeadTail`] sets aside for its markers.
const MARKER_RESERVE: usize = 128;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_gets_a_long_output_with_its_failures_and_the_way_to_the_rest() {
        assert_eq!(shortened("short", 5, 100, SEE_ALL), None);
        let mut output = "compiling\n".repeat(400);
        output.push_str("FAILED: no such column\n");
        output.push_str(&"compiling\n".repeat(4000));
        output.push_str("[exit code: 1]");
        let short = shortened(&output, 900_000, 12_000, SEE_ALL).unwrap();
        assert!(short.len() <= 12_000 && short.len() > 8_000, "{}", short.len());
        assert!(short.starts_with("compiling\n") && short.ends_with("compiling\n[exit code: 1]"));
        assert!(short.contains("FAILED: no such column") && short.contains("> /tmp/out.txt"), "{short}");
        let omitted: usize = short.split("[... ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
        assert!(omitted > 880_000 && omitted < 900_000, "of all that was printed: {omitted}");
    }

    #[test]
    fn boundaries_never_split_a_character() {
        let s = "aé日🎉";
        assert_eq!(ceil_boundary(s, 2), 3);
        assert_eq!(split_at_most(s, 5), ("aé", "日🎉"));
        assert_eq!(split_at_most(s, 0), ("", s));
    }

    #[test]
    fn a_stream_carries_sequences_split_between_chunks() {
        let text = "ação 日本 🎉 done";
        let bytes = text.as_bytes();
        for split in 0..=bytes.len() {
            let (a, b) = bytes.split_at(split);
            let mut stream = Utf8Stream::default();
            let mut out = stream.push(a);
            out.push_str(&stream.push(b));
            out.push_str(&stream.finish());
            assert_eq!(out, text, "split at {split}");
        }
        // One byte at a time, too.
        let mut stream = Utf8Stream::default();
        let out: String = bytes.iter().map(|b| stream.push(std::slice::from_ref(b))).collect();
        assert_eq!(out, text);
    }

    #[test]
    fn a_stream_replaces_invalid_bytes() {
        let mut stream = Utf8Stream::default();
        assert_eq!(stream.push(b"a\xffb"), "a\u{fffd}b");
        assert_eq!(stream.push(b"\xe6\x97"), "", "an incomplete sequence waits for more");
        assert_eq!(stream.finish(), "\u{fffd}", "and is replaced at the end");
        assert_eq!(stream.push(b"\xe6\x97x"), "\u{fffd}x");
    }

    #[test]
    fn head_tail_keeps_short_text_whole() {
        let mut ht = HeadTail::new(1000);
        ht.push("one\n");
        ht.push("two\n");
        assert_eq!(ht.finish(), ("one\ntwo\n".to_owned(), false));
    }

    #[test]
    fn head_tail_keeps_both_ends_within_the_cap() {
        let cap = 1000;
        let mut ht = HeadTail::new(cap);
        for i in 0..10_000 {
            ht.push(&format!("line {i}\n"));
        }
        let (out, cut) = ht.finish();
        assert!(cut);
        assert!(out.len() <= cap, "{} > {cap}", out.len());
        assert!(out.starts_with("line 0\nline 1\n"), "{out}");
        assert!(out.ends_with("line 9999\n"), "{out}");
        assert!(out.contains("bytes of output omitted"), "{out}");
        let marker = out.lines().find(|l| l.starts_with("[...")).unwrap();
        let tail_start = out.split_once(marker).unwrap().1.trim_start_matches('\n');
        assert!(tail_start.starts_with("line "), "the tail starts at a line: {tail_start:.20}");
    }

    #[test]
    fn head_tail_keeps_the_dropped_lines_that_name_a_failure() {
        let cap = 16 * 1024;
        let mut ht = HeadTail::new(cap);
        for i in 0..5_000 {
            match i {
                1_000 => ht.push("FAIL: tests/test_a.py (exit 1)\n  AssertionError: 1 != 2\n"),
                2_000 => ht.push("PASS: tests/test_fail.py\nFAILED: 0\n"),
                // In two pieces, as a pipe may bring it.
                3_000 => {
                    ht.push("FAIL: tests/te");
                    ht.push("st_b.py (no result)\n");
                }
                _ => ht.push(&format!("PASS: unit {i}\n")),
            }
        }
        let (out, cut) = ht.finish();
        assert!(cut && out.len() <= cap, "{} > {cap}", out.len());
        let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("{text} is missing: {out}"));
        let order = [
            at("PASS: unit 0\n"),
            at(
                "bytes of output omitted, but for what failed in them:]\nFAIL: tests/test_a.py (exit 1)\n  AssertionError",
            ),
            at("\nFAIL: tests/test_b.py (no result)\n"),
            at("\n[... the end of the output:]\nPASS: unit "),
            at("PASS: unit 4999\n"),
        ];
        assert!(order.is_sorted(), "{order:?}");
        assert!(!out.contains("test_fail.py") && !out.contains("PASS: unit 2500\n"));
        assert!(has_every_failure(&out), "two are far from filling their room");
    }

    #[test]
    fn head_tail_keeps_the_end_of_one_endless_line_and_a_bounded_number_of_failures() {
        let mut ht = HeadTail::new(1000);
        for _ in 0..10_000 {
            ht.push("0123456789");
        }
        ht.push("\n");
        let (out, _) = ht.finish();
        assert!(out.ends_with("0123456789\n") && out.len() > 700, "{}", out.len());

        let mut ht = HeadTail::new(4000);
        for i in 0..10_000 {
            ht.push(&format!("FAIL: {i} {}\n", "x".repeat(600)));
        }
        let (out, _) = ht.finish();
        assert!(out.len() <= 4000, "{}", out.len());
        assert!(!has_every_failure(&out), "there was no room for the others");

        // The first failures tell their whole story, and the last ones still say what went wrong.
        let mut ht = HeadTail::new(16 * 1024);
        ht.push(&"compiling\n".repeat(400));
        for i in 0..12 {
            ht.push(&format!("FAIL: test_{i}\n{}  because of {i}\n", "  a line of its story\n".repeat(2)));
            ht.push(&"  more of what it printed, which is long\n".repeat(20));
        }
        ht.push(&"PASS: another\n".repeat(4000));
        let (out, _) = ht.finish();
        assert!(out.len() <= 16 * 1024, "{}", out.len());
        assert!((0..12).all(|i| out.contains(&format!("FAIL: test_{i}\n"))), "{out}");
        assert!(out.contains("  because of 0\n") && out.contains("  because of 9\n"), "{out}");
    }

    #[test]
    fn a_cut_output_tells_whether_all_that_failed_is_in_it() {
        let mut ht = HeadTail::new(16 * 1024);
        (0..5_000).for_each(|i| ht.push(&format!("PASS: unit {i}\n")));
        assert!(has_every_failure(&ht.finish().0), "nothing failed in what was left out");
        assert!(!has_every_failure("FAIL: a\n"), "whoever cut that did not say what is missing");

        // A failure on the line where the head is full, wherever that is, stays in one piece.
        for shift in 0..40 {
            let mut ht = HeadTail::new(6 * 1024);
            ht.push(&format!("{}\n", "x".repeat(shift)));
            (0..2_000).for_each(|i| ht.push(&format!("{}: unit {i}\n", if i % 300 == 67 { "FAIL" } else { "PASS" })));
            let (out, _) = ht.finish();
            let failed = (0..2_000).filter(|i| i % 300 == 67);
            assert!(failed.clone().all(|i| out.contains(&format!("FAIL: unit {i}\n"))), "{shift}: {out}");
        }
    }

    #[test]
    fn head_tail_never_splits_a_character() {
        let mut ht = HeadTail::new(200);
        for _ in 0..1000 {
            ht.push("日本🎉");
        }
        let (out, cut) = ht.finish();
        assert!(cut && out.len() <= 200);
        assert!(!out.contains('\u{fffd}'));
    }
}
