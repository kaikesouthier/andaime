//! Names in square brackets inside globs.
//!
//! Web frameworks call the folder or file of a route parameter `[id]`, `[...slug]` or `[id].ts`.
//! In a glob, `[id]` means "an `i` or a `d`", so a task that declares `servers/[id]/route.ts` would
//! be refused that very file. A folder or file name that starts with a whole word in brackets is
//! therefore taken as that name; `[a-f]*`, `[0-9]` and `test_[ab].py` stay character classes.

use std::borrow::Cow;

/// Where the first wildcard of `pattern` starts, if it has one.
#[must_use]
pub fn first_wildcard(pattern: &str) -> Option<usize> {
    let mut start = 0;
    for part in pattern.split('/') {
        let name = bracketed_name(part);
        if let Some(at) = part.get(name..).and_then(|rest| rest.find(['*', '?', '[', '{'])) {
            return Some(start + name + at);
        }
        start += part.len() + 1;
    }
    None
}

/// `pattern` for a glob matcher, which then takes names in brackets as they are written.
#[must_use]
pub fn escape_names(pattern: &str) -> Cow<'_, str> {
    if !pattern.split('/').any(|part| bracketed_name(part) > 0) {
        return Cow::Borrowed(pattern);
    }
    let parts = pattern.split('/').map(|part| {
        let (name, rest) = part.split_at(bracketed_name(part));
        let mut out = String::with_capacity(part.len() + 8);
        for c in name.chars() {
            match c {
                '[' => out.push_str("[[]"),
                ']' => out.push_str("[]]"),
                c => out.push(c),
            }
        }
        out + rest
    });
    Cow::Owned(parts.collect::<Vec<_>>().join("/"))
}

/// The length of the name in brackets that the path component `part` starts with, brackets
/// included; 0 if it starts with none.
fn bracketed_name(part: &str) -> usize {
    let (open, close) = if part.starts_with("[[") { ("[[", "]]") } else { ("[", "]") };
    let Some((inner, after)) = part.strip_prefix(open).and_then(|rest| rest.split_once(close)) else { return 0 };
    let word = inner.strip_prefix("...").unwrap_or(inner);
    let is_word = word.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && word.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '='));
    // `[a-f]` and `[A-Za-z]` are ranges, `[server-id]` is a name.
    let is_range = word.contains('-') && word.split('-').any(|piece| piece.chars().count() < 2);
    if is_word && !is_range && (after.is_empty() || after.starts_with('.')) { part.len() - after.len() } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_words_in_brackets_are_names_and_the_rest_are_classes() {
        for name in ["[vmid]", "[id]", "[x]", "[server-id]", "[_id]", "[...slug]", "[[...slug]]", "[lang=lang]"] {
            assert_eq!(bracketed_name(name), name.len(), "{name}");
            assert_eq!(first_wildcard(&format!("app/{name}/route.ts")), None, "{name}");
        }
        assert_eq!(bracketed_name("[id].ts"), "[id]".len());
        for class in ["[a-f]", "[A-Za-z]", "[0-9]", "[a-z]*.py", "[!ab]", "[^ab]", "[ab]*", "[id", "[", "[]", "a[id]"] {
            assert_eq!(bracketed_name(class), 0, "{class}");
            assert_eq!(escape_names(class), class);
        }
    }

    #[test]
    fn the_first_wildcard_is_found_after_names() {
        assert_eq!(first_wildcard("app/[id]/**"), Some("app/[id]/".len()));
        assert_eq!(first_wildcard("app/[id].*"), Some("app/[id].".len()));
        assert_eq!(first_wildcard("tests/test_[a-f]*.py"), Some("tests/test_".len()));
        assert_eq!(first_wildcard("src/{a,b}.rs"), Some("src/".len()));
        assert_eq!(first_wildcard("src/lib.rs"), None);
        assert_eq!(first_wildcard(""), None);
    }

    #[test]
    fn names_are_escaped_and_nothing_else_is() {
        assert_eq!(escape_names("app/[id]/[...slug]/*.ts"), "app/[[]id[]]/[[]...slug[]]/*.ts");
        assert_eq!(escape_names("app/[[...slug]]/a.ts"), "app/[[][[]...slug[]][]]/a.ts");
        assert_eq!(escape_names("m/[0-9]*_[ab].sql"), "m/[0-9]*_[ab].sql");
    }
}
