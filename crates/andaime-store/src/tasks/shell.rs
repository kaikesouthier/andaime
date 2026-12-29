//! The words of a shell command, as far as a done-test needs them read.

#[derive(Clone, Debug)]
pub(super) struct ShellTok {
    pub(super) text: String,
    start: usize,
    end: usize,
    op: bool,
}

pub(super) fn basename(text: &str) -> &str {
    text.rsplit(['/', '\\']).next().unwrap_or(text)
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else { return false };
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// Whether the word only sets something up for the program that comes after it.
pub(super) fn goes_before_a_program(word: &str) -> bool {
    is_env_assignment(word) || matches!(basename(word), "env" | "sudo" | "command" | "exec" | "time")
}

/// Tokenizes a small shell command enough to normalize program words and find placeholder
/// segments. Operators (`;`, `&&`, `||`, `|`, `&`, newlines, parentheses) are kept as
/// [`ShellTok::op`] separators; quotes and backslash escapes are respected.
fn char_at(text: &str, i: usize) -> Option<char> {
    text.get(i..).and_then(|rest| rest.chars().next())
}

pub(super) fn shell_tokens(raw: &str) -> Result<Vec<ShellTok>, &'static str> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let len = raw.len();
    while i < len {
        let Some(ch) = char_at(raw, i) else { break };
        if ch.is_whitespace() {
            if ch == '\n' {
                out.push(ShellTok { text: "\n".into(), start: i, end: i + 1, op: true });
            }
            i += ch.len_utf8();
            continue;
        }
        if ch == '#' {
            while let Some(c) = char_at(raw, i) {
                if c == '\n' {
                    break;
                }
                i += c.len_utf8();
            }
            continue;
        }
        let head = raw.get(i..).unwrap_or_default();
        if head.starts_with("&&") || head.starts_with("||") {
            let op = raw.get(i..i + 2).unwrap_or_default().to_owned();
            out.push(ShellTok { text: op, start: i, end: i + 2, op: true });
            i += 2;
            continue;
        }
        // `&>file` sends both outputs there: the start of a word, as `2>&1` is one.
        let sends = ch == '&' && head.starts_with("&>");
        if !sends && matches!(ch, ';' | '|' | '&' | '(' | ')') {
            out.push(ShellTok { text: ch.to_string(), start: i, end: i + ch.len_utf8(), op: true });
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        let mut text = String::new();
        let mut quote: Option<char> = None;
        while i < len {
            let Some(c) = char_at(raw, i) else { break };
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                    i += c.len_utf8();
                    continue;
                }
                if q == '"' && c == '\\' {
                    i += 1;
                    if let Some(e) = char_at(raw, i) {
                        text.push(e);
                        i += e.len_utf8();
                    }
                    continue;
                }
                text.push(c);
                i += c.len_utf8();
                continue;
            }
            if matches!(c, '\'' | '"') {
                quote = Some(c);
                i += c.len_utf8();
                continue;
            }
            if c == '\\' {
                i += 1;
                if let Some(e) = char_at(raw, i) {
                    text.push(e);
                    i += e.len_utf8();
                }
                continue;
            }
            let sends = c == '&' && (text.is_empty() || text.ends_with(['>', '<']));
            if c.is_whitespace() || !sends && matches!(c, ';' | '|' | '&' | '(' | ')') {
                break;
            }
            text.push(c);
            i += c.len_utf8();
        }
        if quote.is_some() {
            return Err("an unterminated quote");
        }
        if i == start {
            if let Some(c) = char_at(raw, i) {
                i += c.len_utf8();
            } else {
                break;
            }
            continue;
        }
        out.push(ShellTok { text, start, end: i, op: false });
    }
    Ok(out)
}

pub(super) fn shell_segments(toks: &[ShellTok]) -> Vec<Vec<&ShellTok>> {
    let mut segs = Vec::new();
    let mut cur: Vec<&ShellTok> = Vec::new();
    for t in toks {
        if t.op {
            if !cur.is_empty() {
                segs.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(t);
        }
    }
    if !cur.is_empty() {
        segs.push(cur);
    }
    segs
}

/// Replaces program tokens that are the bare `python` command with `python3`, preserving every
/// other byte of the command (quotes, flags, redirections).
pub(super) fn normalize_python_tokens(raw: &str, toks: &[ShellTok]) -> (String, bool) {
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut expect_program = true;
    for t in toks {
        if t.op {
            expect_program = true;
            continue;
        }
        if expect_program {
            if goes_before_a_program(&t.text) {
                continue;
            }
            expect_program = false;
            if basename(&t.text) == "python" {
                let replacement = if let Some(pos) = t.text.rfind("python") {
                    let mut r = t.text.clone();
                    r.replace_range(pos..pos + 6, "python3");
                    r
                } else {
                    "python3".to_owned()
                };
                if raw.get(t.start..t.end) != Some(replacement.as_str()) {
                    replacements.push((t.start, t.end, replacement));
                }
            }
        }
    }
    if replacements.is_empty() {
        return (raw.to_owned(), false);
    }
    let mut out = String::with_capacity(raw.len() + replacements.len());
    let mut pos = 0usize;
    for (s, e, rep) in replacements {
        if let Some(prefix) = raw.get(pos..s) {
            out.push_str(prefix);
        }
        out.push_str(&rep);
        pos = e;
    }
    if let Some(rest) = raw.get(pos..) {
        out.push_str(rest);
    }
    (out, true)
}
