//! Hunks laid onto the lines of a file: each must fit exactly where it says.

use super::diff::{Hunk, Kind};
use super::write::shorten;

/// A text file split into lines without endings, keeping its line-ending style.
struct TextFile {
    lines: Vec<String>,
    eol: &'static str,
    final_newline: bool,
}

fn split_text(text: &str) -> TextFile {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let final_newline = text.ends_with('\n');
    let mut lines: Vec<String> = if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned()).collect()
    };
    if final_newline {
        lines.pop();
    }
    TextFile { lines, eol, final_newline }
}

fn join_text(file: &TextFile, lines: &[String], final_newline: bool) -> String {
    let mut out = lines.join(file.eol);
    if final_newline && !lines.is_empty() {
        out.push_str(file.eol);
    }
    out
}

/// Applies unified-diff hunks to `original`. `empty_is_new` says `original` is a new file (whose
/// default is a trailing newline unless the diff says otherwise). Strict: no fuzz and no
/// out-of-range or mismatched context.
pub(super) fn apply_hunks(original: &str, hunks: &[Hunk], empty_is_new: bool) -> Result<String, String> {
    let file = split_text(original);
    let mut lines = file.lines.clone();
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
        let mut pos = start;
        let mut replacement: Vec<String> = Vec::new();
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
                    if *kind == Kind::Context {
                        replacement.push(text.clone());
                        old_consumed += 1;
                        new_consumed += 1;
                    } else {
                        old_consumed += 1;
                    }
                    pos += 1;
                }
                Kind::Add => {
                    replacement.push(text.clone());
                    new_consumed += 1;
                }
            }
        }
        lines.splice(start..pos, replacement);
        let change = isize::try_from(new_consumed)
            .ok()
            .and_then(|new| isize::try_from(old_consumed).ok().and_then(|old| new.checked_sub(old)))
            .ok_or_else(|| "the patch is too large to apply".to_owned())?;
        delta = delta.checked_add(change).ok_or_else(|| "the patch is too large to apply".to_owned())?;
        new_no_newline |= hunk.new_no_newline;
    }
    let final_newline = if new_no_newline {
        false
    } else if empty_is_new {
        !lines.is_empty()
    } else {
        file.final_newline
    };
    Ok(join_text(&file, &lines, final_newline))
}
