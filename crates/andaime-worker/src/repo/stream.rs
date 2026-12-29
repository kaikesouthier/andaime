//! What git prints, read as it comes and only so much of it.

use tokio::io::{AsyncRead, AsyncReadExt as _};

/// What is kept of git's output, per stream.
pub(super) const MAX_OUTPUT: usize = 16 * 1024;

/// `s` cut to at most `max` bytes, on a character boundary.
pub(super) fn cut(s: &str, max: usize) -> &str {
    let mut at = max.min(s.len());
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    s.get(..at).unwrap_or_default()
}

/// The start of a stream: its first bytes, and how many it had.
#[derive(Debug, Default)]
pub(super) struct Head {
    bytes: Vec<u8>,
    seen: u64,
}

impl Head {
    /// Keeps `keep` bytes, and a few more so the last character is whole.
    fn push(&mut self, chunk: &[u8], keep: usize) {
        self.seen = self.seen.saturating_add(chunk.len() as u64);
        let room = (keep + 4).saturating_sub(self.bytes.len()).min(chunk.len());
        self.bytes.extend_from_slice(chunk.get(..room).unwrap_or_default());
    }

    fn full(&self, keep: usize) -> bool {
        self.bytes.len() > keep
    }

    pub(super) fn text(&self, keep: usize) -> String {
        clip(String::from_utf8_lossy(&self.bytes).into_owned(), keep)
    }
}

/// How much of a command's output to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Read {
    /// All of it, up to `limit` bytes; past that the command is stopped and fails.
    All { limit: u64 },
    /// Until more than the kept bytes came: then the command is stopped and what was kept is
    /// its answer, cut. For commands that only read.
    Head,
}

/// One read from `reader`: `None` at its end or on an error.
async fn next_chunk<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut [u8]) -> Option<usize> {
    match reader.read(buf).await {
        Ok(0) | Err(_) => None,
        Ok(n) => Some(n),
    }
}

/// Reads git's two streams as they come, keeping the start of each. `Ok(true)` when it stopped
/// early ([`Read::Head`]).
pub(super) async fn read_streams<O, E>(
    stdout: &mut O,
    stderr: &mut E,
    keep: usize,
    read: Read,
    (out, err): (&mut Head, &mut Head),
) -> Result<bool, String>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
{
    let (mut out_open, mut err_open) = (true, true);
    let (mut out_buf, mut err_buf) = (vec![0u8; 16 * 1024], vec![0u8; 8 * 1024]);
    while out_open || err_open {
        tokio::select! {
            n = next_chunk(stdout, &mut out_buf), if out_open => match n {
                Some(n) => out.push(out_buf.get(..n).unwrap_or_default(), keep),
                None => out_open = false,
            },
            n = next_chunk(stderr, &mut err_buf), if err_open => match n {
                Some(n) => err.push(err_buf.get(..n).unwrap_or_default(), MAX_OUTPUT),
                None => err_open = false,
            },
        }
        match read {
            Read::Head if out.full(keep) => return Ok(true),
            Read::All { limit } if out.seen.saturating_add(err.seen) > limit => {
                return Err(format!("git wrote more than {limit} bytes of output and was stopped"));
            }
            Read::Head | Read::All { .. } => {}
        }
    }
    Ok(false)
}

fn clip(mut s: String, keep: usize) -> String {
    if let Some((cut, _)) = s.char_indices().find(|(i, _)| *i >= keep) {
        s.truncate(cut);
        s.push_str("\n[cut]");
    }
    s
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
