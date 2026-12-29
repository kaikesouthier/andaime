//! What the code of a `python -c` does, as far as a done-test needs it read.

pub(super) fn always_pass_code(code: &str) -> bool {
    let l = code.to_ascii_lowercase();
    if l.contains("placeholder") {
        return true;
    }
    let compact: String = l.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == "pass" || compact == "0" || compact == "1" {
        return true;
    }
    if compact.contains("asserttrue")
        || compact.contains("assert1==1")
        || compact.contains("assert(1==1)")
        || compact.contains("assert(1=1)")
    {
        return true;
    }
    if compact.contains("sys.exit(0)")
        || compact.contains("sys.exit(0if'")
        || compact.contains("sys.exit(0if\"")
        || compact.contains("exit(0)")
        || compact.contains("sys.exit()")
    {
        return true;
    }
    false
}

pub(super) fn code_only_prints(code: &str) -> bool {
    let l = code.to_ascii_lowercase();
    if ["assert", "unittest", "raise", "exit(1", "sys.exit(1", "wasunsuccessful", "fail", "pytest"]
        .iter()
        .any(|w| l.contains(w))
    {
        return false;
    }
    l.trim().is_empty()
        || l.trim() == "pass"
        || l.contains("print(")
        || (l.contains("import ") && !l.contains("assert"))
}

/// The statement in `code` that Python cannot read where it stands: one with a block of its own
/// (`try`, `for`, `with`, …) after a `;` or a `:` on the same line. A command with it can never
/// pass, whatever the task does.
#[must_use]
pub fn python_misplaced_block(code: &str) -> Option<String> {
    const BLOCKS: [&str; 12] =
        ["if", "elif", "else", "for", "while", "try", "except", "finally", "with", "def", "class", "async"];
    let chars: Vec<char> = code.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let (mut i, mut depth, mut inside_line) = (0usize, 0usize, false);
    while let Some(c) = at(i) {
        match c {
            '\\' => i += 1,
            '#' => {
                while at(i + 1).is_some_and(|c| c != '\n') {
                    i += 1;
                }
            }
            '\'' | '"' => {
                let long = at(i + 1) == Some(c) && at(i + 2) == Some(c);
                let quote = if long { 3 } else { 1 };
                i += quote;
                while at(i).is_some() && !(0..quote).all(|n| at(i + n) == Some(c)) {
                    i += if at(i) == Some('\\') { 2 } else { 1 };
                }
                i += quote - 1;
                inside_line = false;
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            '\n' => inside_line = false,
            ';' | ':' if depth == 0 => inside_line = true,
            c if c.is_whitespace() => {}
            _ => {
                let word: String =
                    chars.iter().skip(i).take_while(|c| c.is_alphanumeric() || **c == '_').copied().collect();
                if inside_line && depth == 0 && BLOCKS.contains(&word.as_str()) {
                    return Some(word);
                }
                inside_line = false;
                i += word.chars().count().saturating_sub(1);
            }
        }
        i += 1;
    }
    None
}
