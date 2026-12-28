//! The brief cut into numbered passages, so that code can see whether every one of them led to
//! something.
//!
//! A passage is a sentence, an entry of a list, a row of a table, a heading or a block of code. A
//! number stands for one passage in one text only: when the owner changes the brief, passages are
//! recognized by their words.

use std::collections::BTreeSet;
use std::fmt::Write as _;

/// A sentence shorter than this belongs to the one before it: "Not now."
const SHORT: usize = 12;
/// What ends with a dot and no sentence.
const SHORTENED: [&str; 20] = [
    "e.g.", "i.e.", "etc.", "vs.", "approx.", "no.", "nr.", "ca.", "z.b.", "d.h.", "bzw.", "usw.", "ex.", "dr.", "mr.",
    "mrs.", "st.", "fig.", "incl.", "max.",
];

/// The brief with its passages in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Passages {
    /// The words of each, in one line.
    pub list: Vec<String>,
    /// The brief as its reader gets it: `[7]` before the passage 7.
    pub numbered: String,
}

/// `text` with every run of white space as one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` as it is compared: without marks for bold and code, with plain quotation marks.
pub(super) fn plain(text: &str) -> String {
    let plain: String = text
        .chars()
        .filter(|c| !matches!(c, '*' | '`'))
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' | '\u{201e}' => '"',
            '\u{2013}' | '\u{2014}' => '-',
            c => c,
        })
        .collect();
    one_line(&plain)
}

/// Where the text of a list's entry begins in `line`, if it is one.
fn entry(line: &str) -> Option<usize> {
    let rest = line.trim_start();
    let at = line.len() - rest.len();
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let mark = match rest.chars().next()? {
        '-' | '*' | '+' | '\u{2022}' => rest.chars().next()?.len_utf8(),
        _ if (1..=3).contains(&digits) && rest.get(digits..)?.starts_with(['.', ')']) => digits + 1,
        _ => return None,
    };
    rest.get(mark..)?.starts_with(' ').then_some(at + mark + 1)
}

/// Whether `line` only draws a line, or the one below a table's head.
fn rule(line: &str) -> bool {
    let line = line.trim();
    line.len() >= 3 && line.chars().all(|c| matches!(c, '-' | '=' | '*' | '_' | '|' | ':' | ' '))
}

/// The sentences of `text`, which is one line.
fn sentences(text: &str) -> Vec<&str> {
    let mut found: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    let mut cut = |to: usize, start: &mut usize| {
        let long = text.get(*start..to).is_some_and(|s| s.trim().chars().count() >= SHORT);
        match found.last_mut() {
            Some(last) if !long => last.1 = to,
            _ => found.push((*start, to)),
        }
        *start = to;
    };
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        let after = text.get(end..).unwrap_or_default();
        if matches!(c, '\u{3002}' | '\u{ff01}' | '\u{ff1f}') {
            cut(end, &mut start);
            continue;
        }
        if !matches!(c, '.' | '!' | '?') {
            continue;
        }
        let closed = after.len() - after.trim_start_matches(['"', '\'', ')', ']', '*', '\u{201d}', '\u{2019}']).len();
        let rest = after.get(closed..).unwrap_or_default();
        let next = rest.trim_start();
        let begins = |c: char| !c.is_lowercase() && !matches!(c, ',' | ';' | ')');
        if next.len() == rest.len() || !next.starts_with(begins) {
            continue;
        }
        let word = text.get(start..end).and_then(|s| s.rsplit(' ').next()).unwrap_or_default();
        let word = word.trim_start_matches(['(', '"', '*']).to_lowercase();
        // "e.g.", "1." and the "J." of a name.
        if c == '.' && (SHORTENED.contains(&word.as_str()) || word.chars().count() <= 2) {
            continue;
        }
        cut(end + closed, &mut start);
    }
    if text.get(start..).is_some_and(|s| !s.trim().is_empty()) {
        cut(text.len(), &mut start);
    }
    found.into_iter().filter_map(|(from, to)| text.get(from..to)).map(str::trim).filter(|s| !s.is_empty()).collect()
}

impl Passages {
    /// Cuts `brief`.
    pub(super) fn of(brief: &str) -> Self {
        let mut all = Self::default();
        let mut open = String::new();
        let mut code: Option<String> = None;
        for line in brief.lines() {
            let trimmed = line.trim();
            if let Some(block) = &mut code {
                block.push_str(line);
                block.push('\n');
                if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                    let block = code.take().unwrap_or_default();
                    all.add(&block, true);
                }
                continue;
            }
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                all.flush(&mut open);
                code = Some(format!("{line}\n"));
            } else if trimmed.is_empty() {
                all.flush(&mut open);
                all.space();
            } else if rule(line) {
                all.flush(&mut open);
                let _ = writeln!(all.numbered, "{trimmed}");
            } else if trimmed.starts_with('#') || trimmed.starts_with('|') {
                all.flush(&mut open);
                all.add(line, false);
            } else {
                if entry(line).is_some() {
                    all.flush(&mut open);
                }
                open.push_str(line);
                open.push('\n');
            }
        }
        all.flush(&mut open);
        if let Some(block) = code {
            all.add(&block, true);
        }
        all
    }

    /// Ends the paragraph or entry that is `open`.
    fn flush(&mut self, open: &mut String) {
        let text = std::mem::take(open);
        if text.trim().is_empty() {
            return;
        }
        let at = entry(&text).unwrap_or(0);
        let (mark, body) = text.split_at_checked(at).unwrap_or(("", &text));
        self.numbered.push_str(mark.trim_end());
        if !mark.trim_end().is_empty() {
            self.numbered.push(' ');
        }
        let body = one_line(body);
        for (n, sentence) in sentences(&body).into_iter().enumerate() {
            if n > 0 {
                self.numbered.push(' ');
            }
            self.list.push(sentence.to_owned());
            let _ = write!(self.numbered, "[{}] {sentence}", self.list.len());
        }
        self.numbered.push('\n');
    }

    /// Adds a passage that is not cut any further, as it is written.
    fn add(&mut self, text: &str, block: bool) {
        self.list.push(one_line(text));
        let _ = write!(self.numbered, "[{}]{}", self.list.len(), if block { "\n" } else { " " });
        let _ = writeln!(self.numbered, "{}", text.trim_end());
    }

    fn space(&mut self) {
        if !self.numbered.is_empty() && !self.numbered.ends_with("\n\n") {
            self.numbered.push('\n');
        }
    }

    /// The words of the passage `n`, from 1.
    pub(super) fn get(&self, n: usize) -> Option<&str> {
        n.checked_sub(1).and_then(|at| self.list.get(at)).map(String::as_str)
    }

    /// The words of those of `numbers` that there are, as they are compared.
    pub(super) fn words(&self, numbers: &BTreeSet<usize>) -> String {
        plain(&numbers.iter().filter_map(|n| self.get(*n)).collect::<Vec<_>>().join(" "))
    }
}

/// `numbers` as they are written: `3, 5-7`.
pub(super) fn spans(numbers: &BTreeSet<usize>) -> Vec<String> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for n in numbers {
        match spans.last_mut() {
            Some((_, to)) if *to + 1 == *n => *to = *n,
            _ => spans.push((*n, *n)),
        }
    }
    spans.into_iter().map(|(from, to)| if from == to { from.to_string() } else { format!("{from}-{to}") }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sentence_entry_heading_and_row_has_a_number() {
        let brief = "# Tea shop\n\nWe sell tea, e.g. green tea. People pay by card.\nIs there a guest checkout? Yes!\n\n\
                     - A basket that\n  is kept. It lasts a week.\n- Mail (J. Smith writes it).\n1. First\n\n| a | b \
                     |\n|---|---|\n| x | y |\n\n---\n```\nrun.\nit.\n```\n";
        let p = Passages::of(brief);
        assert_eq!(
            p.list,
            [
                "# Tea shop",
                "We sell tea, e.g. green tea.",
                "People pay by card.",
                "Is there a guest checkout? Yes!",
                "A basket that is kept.",
                "It lasts a week.",
                "Mail (J. Smith writes it).",
                "First",
                "| a | b |",
                "| x | y |",
                "``` run. it. ```",
            ]
        );
        assert!(p.numbered.starts_with("[1] # Tea shop\n\n[2] We sell"), "{}", p.numbered);
        assert!(p.numbered.contains("\n- [5] A basket that is kept. [6] It lasts a week.\n- [7]"), "{}", p.numbered);
        assert!(p.numbered.contains("[9] | a | b |\n|---|---|\n[10]"), "{}", p.numbered);
        assert!(p.numbered.contains("---\n[11]\n```\nrun.\nit.\n```\n"), "{}", p.numbered);
    }

    #[test]
    fn other_languages_and_odd_ends_are_cut_too() {
        let of = |text: &str| Passages::of(text).list;
        assert_eq!(
            of("Der Kunde zahlt z.B. mit Karte. Danach kommt eine Mail."),
            ["Der Kunde zahlt z.B. mit Karte.", "Danach kommt eine Mail."]
        );
        assert_eq!(
            of("Version 2.0 reads a.txt and b.bin. \"Fast\" means 2 s."),
            ["Version 2.0 reads a.txt and b.bin.", "\"Fast\" means 2 s."]
        );
        assert_eq!(
            of("\u{5e97}\u{5356}\u{8336}\u{3002}\u{5ba2}\u{4eba}\u{4ed8}\u{6b3e}\u{3002}").len(),
            1,
            "short ones stay together"
        );
        assert_eq!(of("no end"), ["no end"]);
        assert!(of("\n \n").is_empty());
        assert_eq!(of("~~~\nnever closed").len(), 1);
    }

    #[test]
    fn words_are_compared_without_marks_and_numbers_are_written_as_spans() {
        assert_eq!(
            plain("**Pay**  by\n`card` \u{2013} it\u{2019}s \u{201c}safe\u{201d}"),
            "Pay by card - it's \"safe\""
        );
        assert_eq!(spans(&BTreeSet::from([1, 3, 4, 5, 9])), ["1", "3-5", "9"]);
        let p = Passages::of("One is here. Two is there. Three is gone.");
        assert_eq!(p.words(&BTreeSet::from([1, 2, 9])), "One is here. Two is there.");
        assert_eq!(p.get(0), None);
    }
}
