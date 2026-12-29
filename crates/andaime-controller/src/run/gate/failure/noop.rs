//! Done-tests that prove nothing: they pass whatever the product does.

/// Whether a task done-test command is a placeholder/no-op that proves nothing: a trivial shell
/// command (`true`, `:`, `echo`, `printf`), or a `python -c` one-liner that always exits 0
/// without running a test. Conservative: real smoke tests (`import ...`), assertions, unittest
/// and pytest invocations are never flagged.
#[must_use]
pub fn noop_done_test(command: &str) -> Option<&'static str> {
    let cmd = command.trim();
    if cmd.is_empty() {
        return Some("the done-test is empty");
    }
    if let Some(code) = python_dash_c_code(cmd)
        && is_noop_python_code(&code)
    {
        return Some("the done-test is a placeholder that always exits 0 without running a test");
    }
    let parts = split_shell_commands(cmd);
    if !parts.is_empty() && parts.iter().all(|part| is_trivial_command(part)) {
        return Some("the done-test runs no test (only a trivial command)");
    }
    None
}

/// Splits a shell command into top-level simple commands on `;`, `&&`, `||` and newlines,
/// respecting simple single/double quoting.
fn split_shell_commands(command: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = command.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            current.push(ch);
            if ch == q && !current.ends_with('\\') {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                current.push(ch);
            }
            ';' | '\n' => {
                parts.push(std::mem::take(&mut current));
            }
            '&' | '|' => {
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    parts.push(current);
    parts.into_iter().map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect()
}

fn is_trivial_command(part: &str) -> bool {
    let trimmed = part.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.contains('|') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == ":" || lower == "true" || lower.starts_with("true ") || lower == "exit 0" || lower == "exit" {
        return true;
    }
    if lower.starts_with("echo ") || lower.starts_with("echo\t") || lower == "echo" {
        return true;
    }
    if lower.starts_with("printf ") || lower.starts_with("printf\t") || lower == "printf" {
        return true;
    }
    false
}

/// The code argument of a `python -c '<code>'` invocation, if the command has one.
pub(super) fn python_dash_c_code(command: &str) -> Option<String> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        let base = token.rsplit(['/', '\\']).next().unwrap_or(token).to_ascii_lowercase();
        if base != "python" && base != "python3" && base != "py" && !base.starts_with("python3.") {
            continue;
        }
        let mut j = i + 1;
        while let Some(t) = tokens.get(j).copied() {
            if t == "-c" {
                let rest = command.split_once(t).map(|(_, r)| r)?;
                return quoted_arg(rest.trim_start());
            }
            if !t.starts_with('-') {
                break;
            }
            j += 1;
        }
        return None;
    }
    None
}

fn quoted_arg(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let first = chars.next()?;
    if first != '\'' && first != '"' {
        return Some(text.split_whitespace().next()?.to_owned());
    }
    let mut out = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            out.push(ch);
            continue;
        }
        if ch == first {
            return Some(out);
        }
        out.push(ch);
    }
    Some(out)
}

/// Whether a python `-c` snippet is just a placeholder: `pass`, only `print`/writes, an
/// unconditional `sys.exit(0)`/`exit(0)`, or `exit(0 if '<literal>' else 1)`.
fn is_noop_python_code(code: &str) -> bool {
    let cleaned = strip_python_strings(&strip_python_comments(code));
    let lower = cleaned.to_ascii_lowercase();
    let compact: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() || compact == "pass" {
        return true;
    }
    if compact.contains("assert")
        || compact.contains("unittest")
        || compact.contains("pytest")
        || compact.contains("def test")
        || compact.contains("raise ")
    {
        return false;
    }
    // `sys.exit(0)` / `exit(0)` anywhere.
    if compact.contains("sys.exit(0)") || compact.contains("exit(0)") {
        return true;
    }
    // `sys.exit(0 if <constant> else 1)`: flag only when the condition is a non-empty string
    // literal or `True`/a nonzero number, never a variable/expression check.
    for call in ["sys.exit(", "exit("] {
        if let Some((_, after)) = compact.split_once(call) {
            let Some((arg, _)) = after.split_once(')') else { continue };
            let arg = arg.trim();
            if let Some(cond) = arg.strip_prefix("0 if ").and_then(|r| r.strip_suffix(" else 1")) {
                let cond = cond.trim();
                // String literals were replaced by `'s'`/`"s"` (non-empty) or `''`/`""` (empty).
                if cond == "true"
                    || cond.parse::<i64>().is_ok_and(|n| n != 0)
                    || matches!(cond, "''" | "\"\"" | "'s'" | "\"s\"")
                {
                    return true;
                }
            }
            if arg == "0" {
                return true;
            }
        }
    }
    // Only `pass`, `print(...)` and `sys.stdout.write(...)` statements.
    let mut only_trivial = true;
    for stmt in compact.split(';') {
        let s = stmt.trim();
        if s.is_empty() || s == "pass" || s == "import sys" || s == "import os" {
            continue;
        }
        if s.starts_with("print(") || s.starts_with("sys.stdout.write(") || s.starts_with("sys.stderr.write(") {
            continue;
        }
        if s.starts_with("sys.exit(0)") || s.starts_with("exit(0)") {
            continue;
        }
        only_trivial = false;
        break;
    }
    only_trivial
}

/// Replaces string literal contents with a placeholder so a constant string condition is
/// distinguishable from an expression.
fn strip_python_strings(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\'' && ch != '"' {
            out.push(ch);
            continue;
        }
        let quote = ch;
        out.push(quote);
        let mut escaped = false;
        let mut content = String::new();
        for c in chars.by_ref() {
            if escaped {
                content.push(c);
                escaped = false;
                continue;
            }
            if c == '\\' {
                escaped = true;
                continue;
            }
            if c == quote {
                break;
            }
            content.push(c);
        }
        if !content.is_empty() {
            out.push('S');
        }
        out.push(quote);
    }
    out
}

fn strip_python_comments(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for line in code.lines() {
        let mut quote: Option<char> = None;
        for ch in line.chars() {
            if let Some(q) = quote {
                out.push(ch);
                if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    out.push(ch);
                }
                '#' => break,
                _ => out.push(ch),
            }
        }
        out.push('\n');
    }
    out
}
