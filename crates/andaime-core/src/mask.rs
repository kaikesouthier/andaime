//! Taking a secret out of a stream of bytes: a service's key out of its answers, a call's token
//! out of its output.

use std::fmt;

/// Replaces every occurrence of some secrets by as many `*`, so lengths stay as they were. The
/// bytes come in pieces of any size: one that could be the start of a secret is held back until
/// the next piece, or the end, says whether it is.
#[derive(Clone, Default)]
pub struct Mask {
    secrets: Vec<Vec<u8>>,
    /// Bytes not given out yet, and which of them are part of a secret found already.
    held: Vec<u8>,
    hidden: Vec<bool>,
}

impl fmt::Debug for Mask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mask").field("secrets", &self.secrets.len()).finish_non_exhaustive()
    }
}

impl Mask {
    /// A mask for `secrets`; empty ones are left out.
    #[must_use]
    pub fn new<S: Into<Vec<u8>>>(secrets: impl IntoIterator<Item = S>) -> Self {
        let mut secrets: Vec<Vec<u8>> = secrets.into_iter().map(Into::into).filter(|s| !s.is_empty()).collect();
        secrets.sort();
        secrets.dedup();
        Self { secrets, held: Vec::new(), hidden: Vec::new() }
    }

    /// The next piece, masked, without the end of it that could be the start of a secret.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(bytes);
        self.hidden.resize(self.held.len(), false);
        for secret in &self.secrets {
            let Some(first) = secret.first() else { continue };
            for (at, _) in self.held.iter().enumerate().filter(|(_, b)| *b == first) {
                let end = at + secret.len();
                if self.held.get(at..end) == Some(secret.as_slice())
                    && let Some(hidden) = self.hidden.get_mut(at..end)
                {
                    hidden.fill(true);
                }
            }
        }
        let keep = self.could_begin();
        self.give(self.held.len().saturating_sub(keep))
    }

    /// The rest, once nothing more comes.
    pub fn finish(&mut self) -> Vec<u8> {
        self.give(self.held.len())
    }

    /// [`Mask::push`] for text. The secrets must be text too, or a character could be cut.
    pub fn push_text(&mut self, text: &str) -> String {
        into_text(self.push(text.as_bytes()))
    }

    /// [`Mask::finish`] for text.
    pub fn finish_text(&mut self) -> String {
        into_text(self.finish())
    }

    /// A whole text, masked.
    #[must_use]
    pub fn text(&self, text: &str) -> String {
        let mut whole = Self { held: Vec::new(), hidden: Vec::new(), ..self.clone() };
        let mut out = whole.push(text.as_bytes());
        out.append(&mut whole.finish());
        into_text(out)
    }

    /// Whether `text` holds a secret.
    #[must_use]
    pub fn finds(&self, text: &[u8]) -> bool {
        self.secrets.iter().any(|s| text.windows(s.len()).any(|w| w == s))
    }

    /// How many of the last bytes are the start of a secret whose rest may still come.
    fn could_begin(&self) -> usize {
        let longest = self.secrets.iter().map(Vec::len).max().unwrap_or(0).saturating_sub(1);
        let begins = |n: usize| {
            let tail = self.held.len().checked_sub(n).and_then(|from| self.held.get(from..));
            tail.is_some_and(|t| self.secrets.iter().any(|s| s.len() > n && s.starts_with(t)))
        };
        (1..=longest).rev().find(|n| begins(*n)).unwrap_or(0)
    }

    fn give(&mut self, n: usize) -> Vec<u8> {
        self.held.drain(..n).zip(self.hidden.drain(..n)).map(|(b, hide)| if hide { b'*' } else { b }).collect()
    }
}

fn into_text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` in pieces of `size` bytes through a mask.
    fn in_pieces(mask: &Mask, text: &str, size: usize) -> String {
        let mut mask = mask.clone();
        let mut out = Vec::new();
        for piece in text.as_bytes().chunks(size) {
            out.extend(mask.push(piece));
        }
        out.extend(mask.finish());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_secret_is_masked_however_the_bytes_are_cut() {
        let mask = Mask::new(["s3cret-key", "key-ring"]);
        let text = "a s3cret-key, s3cret-ke, s3s3cret-key-ring é s3cret-key";
        let want = "a **********, s3cret-ke, s3*************** é **********";
        for size in 1..text.len() + 1 {
            assert_eq!(in_pieces(&mask, text, size), want, "pieces of {size}");
        }
        assert_eq!(mask.text(text), want);
        assert_eq!(want.len(), text.len(), "a length said before stays true");
    }

    #[test]
    fn only_what_could_be_a_secret_is_held_back() {
        let mut mask = Mask::new(["token"]);
        assert_eq!(mask.push_text("line one\nto"), "line one\n");
        assert_eq!(mask.push_text("day\n"), "today\n");
        assert_eq!(mask.push_text("tok"), "");
        assert_eq!(mask.finish_text(), "tok");
    }

    #[test]
    fn a_mask_without_secrets_changes_nothing_and_none_is_printed() {
        let mask = Mask::new(["", ""]);
        assert_eq!(mask.text("as it is"), "as it is");
        let mask = Mask::new(["hidden"]);
        assert!(!format!("{mask:?}").contains("hidden"));
        assert!(mask.finds(b"a hidden word") && !mask.finds(b"hid"));
    }
}
