//! Done-tests that can never run: the shell or Python cannot read them.

use super::noop::python_dash_c_code;
use super::report::{REPORT_LINE_BYTES, clip};
use andaime_core::ToolOutput;
use serde_json::Value;

/// Why `command` is not valid shell, when that is certain from its text: a quote or a backtick
/// that never closes. Such a command can never run, whatever the task's code does. Follows the
/// shell's nesting of quotes and substitutions, and stays silent on a command with a here-document,
/// whose body has rules of its own: what this misses, the shell says ([`shell_syntax_fault`]).
#[must_use]
pub(super) fn unclosed_shell_quote(command: &str) -> Option<&'static str> {
    #[derive(PartialEq, Eq)]
    enum In {
        Double,
        Backtick,
        Paren,
    }
    if command.contains("<<") {
        return None;
    }
    let mut stack: Vec<In> = Vec::new();
    let mut chars = command.chars().peekable();
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        let quoted = stack.last() == Some(&In::Double);
        match c {
            '\\' => {
                chars.next();
            }
            '`' => match stack.iter().rposition(|open| *open == In::Backtick) {
                Some(open) => stack.truncate(open),
                None => stack.push(In::Backtick),
            },
            '"' if quoted => {
                stack.pop();
            }
            '"' => stack.push(In::Double),
            '\'' if !quoted => {
                // `$'…'` knows backslash escapes; a plain single quote does not.
                let escapes = previous == '$';
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some('\\') if escapes => {
                            chars.next();
                        }
                        Some(_) => {}
                        None => return Some("a single quote never closes"),
                    }
                }
            }
            '(' if !quoted || previous == '$' => stack.push(In::Paren),
            ')' if stack.last() == Some(&In::Paren) => {
                stack.pop();
            }
            '#' if !quoted && (previous.is_whitespace() || matches!(previous, ';' | '&' | '|' | '(')) => {
                while chars.next_if(|c| *c != '\n').is_some() {}
            }
            _ => {}
        }
        previous = c;
    }
    if stack.contains(&In::Backtick) {
        return Some("a backtick never closes");
    }
    stack.contains(&In::Double).then_some("a double quote never closes")
}

/// The shell's own words when it could not parse the command it was given (`bash -c`), as
/// opposed to a script the command ran, whose messages name that script.
#[must_use]
pub(in crate::run::gate) fn shell_syntax_fault(out: &ToolOutput) -> Option<String> {
    let code = out.metadata.get("exit_code").and_then(Value::as_i64)?;
    if code == 0 {
        return None;
    }
    let line = out.content.lines().map(str::trim).find(|line| {
        let bash = line.starts_with("/bin/bash: -c:") || line.starts_with("/bin/sh: -c:");
        let dash = line.strip_prefix("/bin/sh: ").is_some_and(|rest| {
            rest.split_once(": ").is_some_and(|(n, why)| n.parse::<u32>().is_ok() && why.starts_with("Syntax error"))
        });
        dash || (bash && (line.contains("syntax error") || line.contains("unexpected EOF")))
    })?;
    Some(clip(line, REPORT_LINE_BYTES).to_owned())
}

/// Python's own words when it could not parse the code `command` gives it with `-c`, as opposed to
/// a file the code loads, whose messages name that file, or to code that ran and then failed.
#[must_use]
pub(in crate::run::gate) fn python_syntax_fault(command: &str, out: &ToolOutput) -> Option<String> {
    let code = out.metadata.get("exit_code").and_then(Value::as_i64)?;
    if code == 0 || python_dash_c_code(command).is_none() {
        return None;
    }
    let mut lines = out.content.lines().map(str::trim).skip_while(|line| line.is_empty());
    if !lines.next()?.starts_with("File \"<string>\", line ") {
        return None;
    }
    let says = lines.find(|l| ["SyntaxError:", "IndentationError:", "TabError:"].iter().any(|e| l.starts_with(e)))?;
    Some(format!("Python says {}", clip(says, REPORT_LINE_BYTES)))
}

/// Why `command` can never run, when that is certain from its text: the shell cannot read it, or
/// Python the code it is given.
#[must_use]
pub(in crate::run::gate) fn unreadable_done_test(command: &str) -> Option<String> {
    if let Some(why) = unclosed_shell_quote(command) {
        return Some(why.to_owned());
    }
    let word = andaime_store::python_misplaced_block(&python_dash_c_code(command)?)?;
    Some(format!("Python takes no `{word}` after a `;` or `:` on one line"))
}
