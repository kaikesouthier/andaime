//! Hunks laid onto the lines of a file: each must fit exactly where it says.

use super::diff::{Hunk, Kind};
use super::write::shorten;

/// One line-ending style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Eol {
    Lf,
    Crlf,
}

impl Eol {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// A text file split into lines without endings, keeping each line's own ending.
struct TextFile {
    lines: Vec<String>,
    /// The ending after each line; `None` is an unterminated last line.
    ends: Vec<Option<Eol>>,
    /// The most common ending, the default for added lines with nothing to take one from.
    eol: Eol,
}

fn split_text(text: &str) -> TextFile {
    let mut lines = Vec::new();
    let mut ends = Vec::new();
    let mut lf = 0usize;
    let mut crlf = 0usize;
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(i) = rest.find('\n') {
            let before = rest.get(..i).unwrap_or_default();
            let (line, eol) = match before.strip_suffix('\r') {
                Some(line) => (line, Eol::Crlf),
                None => (before, Eol::Lf),
            };
            match eol {
                Eol::Crlf => crlf += 1,
                Eol::Lf => lf += 1,
            }
            lines.push(line.to_owned());
            ends.push(Some(eol));
            rest = rest.get(i + 1..).unwrap_or_default();
        } else {
            lines.push(rest.to_owned());
            ends.push(None);
            rest = "";
        }
    }
    let eol = if crlf > 0 && crlf >= lf { Eol::Crlf } else { Eol::Lf };
    TextFile { lines, ends, eol }
}

fn join_text(lines: &[String], ends: &[Option<Eol>]) -> String {
    let mut out = String::new();
    for (line, ending) in lines.iter().zip(ends) {
        out.push_str(line);
        if let Some(eol) = ending {
            out.push_str(eol.as_str());
        }
    }
    out
}

/// Applies unified-diff hunks to `original`. Strict: no fuzz and no out-of-range or mismatched
/// context. Untouched lines keep their own endings; an added line takes the ending of the line it
/// replaces or of the hunk's first context line (the dominant ending of a new file), an
/// unterminated last line that gains lines after it takes their ending, and the final newline
/// follows the resulting last line unless the diff says the file has none.
pub(super) fn apply_hunks(original: &str, hunks: &[Hunk]) -> Result<String, String> {
    let file = split_text(original);
    let mut lines = file.lines.clone();
    let mut ends = file.ends.clone();
    let mut delta: isize = 0;
    let mut new_no_newline = false;
    for (h, hunk) in hunks.iter().enumerate() {
        let base = if hunk.old_count == 0 {
            isize::try_from(hunk.old_start).map_err(|_| "the hunk's old line number is too large".to_owned())?
        } else {
            isize::try_from(hunk.old_start.saturating_sub(1))
                .map_err(|_| "the hunk's old line number is too large".to_owned())?
        };
        let start = base
            .checked_add(delta)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| format!("hunk {} starts before the file", h + 1))?;
        if start > lines.len() {
            return Err(format!(
                "hunk {} starts at line {}, past the end of the file ({} lines)",
                h + 1,
                hunk.old_start,
                lines.len()
            ));
        }
        let first_context: Option<Eol> = {
            let mut old_before = 0usize;
            let mut found = None;
            for (kind, _) in &hunk.lines {
                match kind {
                    Kind::Context => {
                        if found.is_none() {
                            found = ends.get(start.saturating_add(old_before)).copied().flatten();
                        }
                        old_before += 1;
                    }
                    Kind::Remove => old_before += 1,
                    Kind::Add => {}
                }
            }
            found
        };
        let mut pos = start;
        let mut replacement: Vec<(String, Option<Eol>)> = Vec::new();
        let mut removed: Vec<Eol> = Vec::new();
        let mut added = 0usize;
        let mut old_consumed = 0usize;
        let mut new_consumed = 0usize;
        for (kind, text) in &hunk.lines {
            match kind {
                Kind::Context | Kind::Remove => {
                    let current = lines.get(pos);
                    if current.map(String::as_str) != Some(text.as_str()) {
                        let found = current
                            .map_or_else(|| "the end of the file".to_owned(), |l| format!("`{}`", shorten(l, 80)));
                        return Err(format!(
                            "hunk {} does not match at line {}: expected `{}`, found {found}",
                            h + 1,
                            pos + 1,
                            shorten(text, 80)
                        ));
                    }
                    let ending = ends.get(pos).copied().flatten();
                    if *kind == Kind::Context {
                        replacement.push((text.clone(), ending));
                        old_consumed += 1;
                        new_consumed += 1;
                        removed.clear();
                        added = 0;
                    } else {
                        removed.push(ending.unwrap_or(file.eol));
                        old_consumed += 1;
                    }
                    pos += 1;
                }
                Kind::Add => {
                    let ending =
                        removed.get(added).or(removed.last()).or(first_context.as_ref()).copied().unwrap_or(file.eol);
                    replacement.push((text.clone(), Some(ending)));
                    added += 1;
                    new_consumed += 1;
                }
            }
        }
        let (texts, line_ends): (Vec<String>, Vec<Option<Eol>>) = replacement.into_iter().unzip();
        lines.splice(start..pos, texts);
        ends.splice(start..pos, line_ends);
        let change = isize::try_from(new_consumed)
            .ok()
            .and_then(|new| isize::try_from(old_consumed).ok().and_then(|old| new.checked_sub(old)))
            .ok_or_else(|| "the patch is too large to apply".to_owned())?;
        delta = delta.checked_add(change).ok_or_else(|| "the patch is too large to apply".to_owned())?;
        new_no_newline |= hunk.new_no_newline;
    }
    // Only the final line may lack an ending: a line that was unterminated at the end of the
    // original and now has lines after it takes the next line's ending, or the file's own.
    let interior = ends.len().saturating_sub(1);
    for i in 0..interior {
        if ends.get(i).is_some_and(Option::is_none) {
            let next = ends.get(i + 1).copied().flatten().unwrap_or(file.eol);
            if let Some(ending) = ends.get_mut(i) {
                *ending = Some(next);
            }
        }
    }
    if new_no_newline && let Some(last) = ends.last_mut() {
        *last = None;
    }
    Ok(join_text(&lines, &ends))
}
