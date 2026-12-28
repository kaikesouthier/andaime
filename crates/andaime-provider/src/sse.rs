//! An incremental Server-Sent Events decoder.
//!
//! Bytes arrive in chunks of any size; complete events come out. Lines end in `\n`, `\r\n` or
//! `\r`, and a `\r\n` may be split across two chunks. Those are ASCII bytes, which never occur
//! inside a multi-byte UTF-8 sequence, so a chunk boundary may fall anywhere: an event's text is
//! only decoded once the whole event is in.
//!
//! Memory is bounded: the bytes held for one event (its unfinished line plus its data so far)
//! may not exceed the cap given to [`SseDecoder::new`], so a server that never ends a line or an
//! event cannot grow the buffer without limit.

/// One decoded event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    /// The payload of one event: its `data:` lines joined with `\n`.
    Data(String),
    /// The OpenAI end-of-stream marker, `data: [DONE]`.
    Done,
}

/// An event grew past the decoder's cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a server-sent event exceeds {limit} bytes")]
pub(crate) struct TooLarge {
    pub(crate) limit: usize,
}

/// The decoder state between chunks. After an error it must not be fed again.
#[derive(Debug)]
pub(crate) struct SseDecoder {
    max_event_bytes: usize,
    /// The bytes of a line whose terminator has not arrived yet.
    line: Vec<u8>,
    /// The data of the event being assembled.
    data: Vec<u8>,
    has_data: bool,
    /// The previous chunk ended in `\r`: a `\n` starting the next one belongs to it.
    skip_lf: bool,
    /// A line was processed already: a byte-order mark is only stripped from the first.
    started: bool,
}

const BOM: &[u8] = b"\xEF\xBB\xBF";

impl SseDecoder {
    /// A decoder that refuses events larger than `max_event_bytes`.
    pub(crate) fn new(max_event_bytes: usize) -> Self {
        Self { max_event_bytes, line: Vec::new(), data: Vec::new(), has_data: false, skip_lf: false, started: false }
    }

    /// Feeds one chunk and appends the events it completed to `out`. Comment lines (`:`, used as
    /// keep-alives) and fields other than `data` are skipped.
    pub(crate) fn feed(&mut self, mut chunk: &[u8], out: &mut Vec<Frame>) -> Result<(), TooLarge> {
        if self.skip_lf
            && let Some((&first, rest)) = chunk.split_first()
        {
            self.skip_lf = false;
            if first == b'\n' {
                chunk = rest;
            }
        }
        while let Some(end) = chunk.iter().position(|&b| matches!(b, b'\n' | b'\r')) {
            let Some((line, rest)) = chunk.split_at_checked(end) else { break };
            let Some((&terminator, mut rest)) = rest.split_first() else { break };
            if terminator == b'\r' {
                match rest.split_first() {
                    Some((b'\n', after)) => rest = after,
                    Some(_) => {}
                    None => self.skip_lf = true,
                }
            }
            self.complete_line(line, out)?;
            chunk = rest;
        }
        self.reserve(chunk.len())?;
        self.line.extend_from_slice(chunk);
        Ok(())
    }

    /// The stream ended. A last line without its terminator, and an event without its blank
    /// line, are still delivered: some servers end that way. Leaves the decoder empty.
    pub(crate) fn finish(&mut self, out: &mut Vec<Frame>) -> Result<(), TooLarge> {
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.process_line(&line, out)?;
        }
        self.dispatch(out);
        self.skip_lf = false;
        self.started = false;
        Ok(())
    }

    /// Bytes held for the event being assembled.
    #[cfg(test)]
    fn buffered(&self) -> usize {
        self.line.len() + self.data.len()
    }

    /// Fails if holding `extra` more bytes would exceed the cap.
    fn reserve(&self, extra: usize) -> Result<(), TooLarge> {
        let held = self.line.len().saturating_add(self.data.len()).saturating_add(extra);
        if held > self.max_event_bytes { Err(TooLarge { limit: self.max_event_bytes }) } else { Ok(()) }
    }

    /// `tail` ends the line that `self.line` started (if anything is buffered there).
    fn complete_line(&mut self, tail: &[u8], out: &mut Vec<Frame>) -> Result<(), TooLarge> {
        if self.line.is_empty() {
            return self.process_line(tail, out);
        }
        self.reserve(tail.len())?;
        self.line.extend_from_slice(tail);
        // Taken out and put back so the line buffer's allocation is reused.
        let mut line = std::mem::take(&mut self.line);
        let result = self.process_line(&line, out);
        line.clear();
        self.line = line;
        result
    }

    fn process_line(&mut self, line: &[u8], out: &mut Vec<Frame>) -> Result<(), TooLarge> {
        let line = if self.started {
            line
        } else {
            self.started = true;
            line.strip_prefix(BOM).unwrap_or(line)
        };
        if line.is_empty() {
            self.dispatch(out);
            return Ok(());
        }
        let mut parts = line.splitn(2, |&b| b == b':');
        let field = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        // An empty field name is a comment (the line starts with ':'). `event`, `id`, `retry`
        // and unknown fields carry nothing a chat-completion stream needs.
        if field != b"data" {
            return Ok(());
        }
        let value = value.strip_prefix(b" ").unwrap_or(value);
        self.reserve(value.len().saturating_add(usize::from(self.has_data)))?;
        if self.has_data {
            self.data.push(b'\n');
        }
        self.data.extend_from_slice(value);
        self.has_data = true;
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<Frame>) {
        if !std::mem::take(&mut self.has_data) {
            return;
        }
        let data = std::mem::take(&mut self.data);
        let text = String::from_utf8(data).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        out.push(if text.trim() == "[DONE]" { Frame::Done } else { Frame::Data(text) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/reasoning_tool_calls.sse");
    const BIG: usize = 1 << 20;

    fn decode(chunks: &[&[u8]]) -> Vec<Frame> {
        decode_capped(chunks, BIG).unwrap()
    }

    fn decode_capped(chunks: &[&[u8]], max: usize) -> Result<Vec<Frame>, TooLarge> {
        let mut d = SseDecoder::new(max);
        let mut out = Vec::new();
        for c in chunks {
            d.feed(c, &mut out)?;
        }
        d.finish(&mut out)?;
        Ok(out)
    }

    fn data(s: &str) -> Frame {
        Frame::Data(s.to_owned())
    }

    #[test]
    fn events_end_at_blank_lines() {
        assert_eq!(decode(&[b"data: a\n\ndata: b\n\n"]), [data("a"), data("b")]);
        assert_eq!(decode(&[b"data: a\n", b"\n"]), [data("a")]);
    }

    #[test]
    fn multi_line_data_is_joined_with_newlines() {
        assert_eq!(decode(&[b"data: one\ndata: two\ndata:\ndata:  indented\n\n"]), [data("one\ntwo\n\n indented")]);
    }

    #[test]
    fn only_one_space_after_the_colon_is_dropped() {
        assert_eq!(decode(&[b"data:x\n\ndata:  x\n\ndata\n\n"]), [data("x"), data(" x"), data("")]);
    }

    #[test]
    fn comments_keepalives_and_other_fields_are_skipped() {
        let got =
            decode(&[b": keep-alive\n\n:ping\ndata: x\n: mid-event\nevent: delta\nid: 7\nretry: 10\nfoo: bar\n\n"]);
        assert_eq!(got, [data("x")]);
    }

    #[test]
    fn events_without_data_are_not_dispatched() {
        assert_eq!(decode(&[b"event: ping\n\n\n\ndata: real\n\n"]), [data("real")]);
        assert!(decode(&[]).is_empty());
        assert!(decode(&[b"", b"\n\n\r\n"]).is_empty());
    }

    #[test]
    fn done_is_recognized_with_surrounding_space() {
        assert_eq!(decode(&[b"data: x\n\ndata: [DONE]\n\ndata:  [DONE] \n\n"]), [data("x"), Frame::Done, Frame::Done]);
        assert_eq!(decode(&[b"data: [DONE]!\n\n"]), [data("[DONE]!")]);
    }

    #[test]
    fn line_endings_are_equivalent_and_may_be_split() {
        assert_eq!(
            decode(&[b"data: a\r\n\r\ndata: b\r\rdata: c\n\r\ndata: d\n\n"]),
            [data("a"), data("b"), data("c"), data("d")]
        );
        let want = decode(&[FIXTURE.as_bytes()]);
        for ending in ["\r\n", "\r"] {
            let text = FIXTURE.replace('\n', ending);
            let bytes = text.as_bytes();
            assert_eq!(decode(&[bytes]), want, "{ending:?}");
            for i in 0..=bytes.len() {
                let (a, b) = bytes.split_at(i);
                assert_eq!(decode(&[a, b]), want, "{ending:?} split at {i}");
            }
        }
    }

    #[test]
    fn the_fixture_decodes_the_same_however_it_is_split() {
        let bytes = FIXTURE.as_bytes();
        let want = decode(&[bytes]);
        assert_eq!(want.last(), Some(&Frame::Done));
        assert_eq!(want.iter().filter(|f| matches!(f, Frame::Data(_))).count(), 11);
        for i in 0..=bytes.len() {
            let (a, b) = bytes.split_at(i);
            assert_eq!(decode(&[a, b]), want, "split at {i}");
        }
        let singles: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(decode(&singles), want);
    }

    #[test]
    fn utf8_split_across_chunks_survives() {
        let text = "data: {\"t\":\"Hi 👋 你好 é\"}\n\n";
        let bytes = text.as_bytes();
        for i in 0..=bytes.len() {
            let (a, b) = bytes.split_at(i);
            assert_eq!(decode(&[a, b]), [data("{\"t\":\"Hi 👋 你好 é\"}")], "split at {i}");
        }
    }

    #[test]
    fn invalid_utf8_is_replaced_not_fatal() {
        assert_eq!(decode(&[b"data: a\xFFb\n\n"]), [data("a\u{FFFD}b")]);
    }

    #[test]
    fn a_trailing_event_without_its_blank_line_is_delivered() {
        assert_eq!(decode(&[b"data: a\n\ndata: tail"]), [data("a"), data("tail")]);
        assert_eq!(decode(&[b"data: tail\n"]), [data("tail")]);
        assert_eq!(decode(&[b"data: tail\r"]), [data("tail")]);
    }

    #[test]
    fn a_byte_order_mark_is_stripped_only_at_the_start() {
        assert_eq!(decode(&[b"\xEF\xBB\xBFdata: a\n\n"]), [data("a")]);
        assert_eq!(decode(&[b"\xEF\xBB", b"\xBFdata: a\n\n"]), [data("a")]);
        // Mid-stream, the mark is part of the field name, which is then unknown.
        assert_eq!(decode(&[b"data: a\n\n\xEF\xBB\xBFdata: b\n\n"]), [data("a")]);
    }

    #[test]
    fn the_decoder_is_reusable_after_finish() {
        let mut d = SseDecoder::new(BIG);
        let mut out = Vec::new();
        d.feed(b"data: x", &mut out).unwrap();
        d.finish(&mut out).unwrap();
        d.feed(b"\xEF\xBB\xBFdata: y\n\n", &mut out).unwrap();
        assert_eq!(out, [data("x"), data("y")]);
    }

    #[test]
    fn a_line_that_never_ends_hits_the_cap() {
        let mut d = SseDecoder::new(64);
        let mut out = Vec::new();
        d.feed(&[b'x'; 40], &mut out).unwrap();
        assert_eq!(d.feed(&[b'x'; 40], &mut out), Err(TooLarge { limit: 64 }));
        assert!(d.buffered() <= 64);
        // A complete line in one chunk is checked too, once it would be held as data.
        let long = format!("data: {}\n\n", "y".repeat(100));
        assert_eq!(decode_capped(&[long.as_bytes()], 64), Err(TooLarge { limit: 64 }));
    }

    #[test]
    fn an_event_that_never_ends_hits_the_cap() {
        let line = b"data: 0123456789\n";
        let mut d = SseDecoder::new(100);
        let mut out = Vec::new();
        let mut result = Ok(());
        for _ in 0..20 {
            result = d.feed(line, &mut out);
            if result.is_err() {
                break;
            }
            assert!(d.buffered() <= 100);
        }
        assert_eq!(result, Err(TooLarge { limit: 100 }));
        assert!(out.is_empty());
    }

    #[test]
    fn an_event_exactly_at_the_cap_passes() {
        // 10 bytes of data, joined: "0123456789".
        assert_eq!(decode_capped(&[b"data: 0123456789\n\n"], 10), Ok(vec![data("0123456789")]));
        assert_eq!(decode_capped(&[b"data: 01234\ndata: 5678\n\n"], 10), Ok(vec![data("01234\n5678")]));
        assert!(decode_capped(&[b"data: 01234\ndata: 56789\n\n"], 10).is_err());
    }

    #[test]
    fn comments_do_not_count_against_the_cap_once_their_line_ends() {
        let mut chunks = Vec::new();
        let comment = format!(": {}\n", "k".repeat(50));
        for _ in 0..100 {
            chunks.push(comment.as_bytes());
        }
        chunks.push(b"data: x\n\n");
        assert_eq!(decode_capped(&chunks, 64), Ok(vec![data("x")]));
    }

    /// Serializes events the way a server would: each payload line as a `data:` line, comments
    /// and unrelated fields mixed in, the given line ending throughout.
    fn serialize(events: &[(String, bool)], ending: &str) -> String {
        let mut out = String::new();
        for (payload, with_noise) in events {
            if *with_noise {
                out.push_str(": keep-alive");
                out.push_str(ending);
                out.push_str("event: chunk");
                out.push_str(ending);
            }
            for line in payload.split('\n') {
                out.push_str("data: ");
                out.push_str(line);
                out.push_str(ending);
            }
            out.push_str(ending);
        }
        out
    }

    fn expected(events: &[(String, bool)]) -> Vec<Frame> {
        events.iter().map(|(p, _)| if p.trim() == "[DONE]" { Frame::Done } else { data(p) }).collect()
    }

    proptest! {
        #[test]
        fn any_chunking_of_any_stream_decodes_to_its_events(
            events in prop::collection::vec(("[a-z0-9 :{}\"é😀\\n]{0,24}|\\[DONE\\]", any::<bool>()), 0..12),
            ending in prop::sample::select(vec!["\n", "\r\n", "\r"]),
            cuts in prop::collection::vec(any::<prop::sample::Index>(), 0..16),
        ) {
            let text = serialize(&events, ending);
            let bytes = text.as_bytes();
            let mut points: Vec<usize> = cuts.iter().map(|i| i.index(bytes.len() + 1)).collect();
            points.sort_unstable();
            points.dedup();
            let mut chunks = Vec::new();
            let mut from = 0;
            for p in points {
                chunks.push(&bytes[from..p]);
                from = p;
            }
            chunks.push(&bytes[from..]);
            prop_assert_eq!(decode(&chunks), expected(&events));
        }
    }
}
