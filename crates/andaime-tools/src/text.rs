//! Text helpers: cutting on character boundaries, plurals, and the byte-capped line collector
//! tools build their output in.

use std::borrow::Cow;

/// The largest char boundary of `s` at or below `index`.
pub(crate) fn floor_boundary(s: &str, index: usize) -> usize {
    let mut i = index.min(s.len());
    while !s.is_char_boundary(i) {
        i = i.saturating_sub(1);
    }
    i
}

/// `n` and `noun`, in the plural unless `n` is 1: "1 line", "3 lines".
pub(crate) fn plural(n: usize, noun: &str) -> String {
    if n == 1 { format!("1 {noun}") } else { format!("{n} {noun}s") }
}

/// `line` cut to its first `max_chars` characters, with a note saying it was cut.
pub(crate) fn cut_line(line: &str, max_chars: usize) -> Cow<'_, str> {
    match line.char_indices().nth(max_chars) {
        None => Cow::Borrowed(line),
        Some((end, _)) => {
            let (kept, _) = line.split_at_checked(end).unwrap_or((line, ""));
            Cow::Owned(format!("{kept}... [line cut at {max_chars} characters]"))
        }
    }
}

/// Output built line by line, up to a byte cap.
#[derive(Debug)]
pub(crate) struct Lines {
    text: String,
    cap: usize,
    full: bool,
}

impl Lines {
    pub(crate) fn new(cap: usize) -> Self {
        Self { text: String::new(), cap, full: false }
    }

    /// Appends `line` and a newline if they fit. Otherwise nothing more is taken and this returns
    /// `false`.
    pub(crate) fn push(&mut self, line: &str) -> bool {
        if self.full || self.text.len() + line.len() + 1 > self.cap {
            self.full = true;
            return false;
        }
        self.text.push_str(line);
        self.text.push('\n');
        true
    }

    /// A line did not fit.
    pub(crate) fn is_full(&self) -> bool {
        self.full
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(crate) fn into_string(self) -> String {
        self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_boundaries_never_split_a_character() {
        let s = "aé日🎉";
        assert_eq!(floor_boundary(s, 2), 1);
        assert_eq!(floor_boundary(s, 99), s.len());
        assert_eq!(floor_boundary(s, 0), 0);
    }

    #[test]
    fn plurals() {
        assert_eq!(plural(0, "line"), "0 lines");
        assert_eq!(plural(1, "line"), "1 line");
        assert_eq!(plural(2, "byte"), "2 bytes");
    }

    #[test]
    fn long_lines_are_cut_on_a_character() {
        assert_eq!(cut_line("short", 10), "short");
        assert_eq!(cut_line("日本語のテキスト", 3), "日本語... [line cut at 3 characters]");
        assert_eq!(cut_line("abc", 3), "abc", "exactly the limit is not cut");
    }

    #[test]
    fn lines_stop_at_the_cap() {
        let mut lines = Lines::new(10);
        assert!(lines.is_empty());
        assert!(lines.push("1234"));
        assert!(lines.push("5678"));
        assert!(!lines.push("9"), "11 bytes do not fit in 10");
        assert!(!lines.push(""), "nothing more once full");
        assert!(lines.is_full());
        assert_eq!(lines.into_string(), "1234\n5678\n");
    }
}
