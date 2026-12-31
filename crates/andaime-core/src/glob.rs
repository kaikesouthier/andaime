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
    // `[a-f]`, `[A-Za-z]` and `[a-z0-9]` are ranges or classes, `[server-id]`, `[id-1]` and `[x-1]` are names.
    let is_range = word.contains('-') && !has_letter_run(word) && looks_like_class(word);
    if is_word && !is_range && (after.is_empty() || after.starts_with('.')) { part.len() - after.len() } else { 0 }
}

/// Whether `word` has the shape of a glob character class: single characters and ascending ranges
/// of one kind (`a-z`, `0-9`, `A-Z`, `A-z`), with a hyphen literal only at the end
/// (`[A-Za-z0-9_-]`). `[x-1]` and `[a-b-1]` do not have that shape and stay names.
fn looks_like_class(word: &str) -> bool {
    let mut chars = word.chars();
    let mut items = 0;
    while let Some(c) = chars.next() {
        if c == '-' {
            // A hyphen is literal only at the end of a class.
            return chars.next().is_none() && items > 0;
        }
        items += 1;
        if chars.clone().next() == Some('-') {
            let mut after = chars.clone();
            after.next();
            // Without a character after the hyphen, `c` is one item and the hyphen is handled next.
            if let Some(end) = after.next() {
                if !range_ends(c, end) || c >= end {
                    return false;
                }
                chars = after;
            }
        }
    }
    items > 0
}

/// Whether `c` and `d` can end a range in a character class: two letters (of one case, or across
/// cases as `[A-z]` does) or two digits.
fn range_ends(c: char, d: char) -> bool {
    (c.is_ascii_alphabetic() && d.is_ascii_alphabetic()) || (c.is_ascii_digit() && d.is_ascii_digit())
}

/// Whether `word` has two letters of the same case side by side, as a name does (`id`, `server`)
/// and a range or class does not (`a-f`, `A-Za-z`, `a-z0-9`).
fn has_letter_run(word: &str) -> bool {
    let mut chars = word.chars();
    let mut prev = chars.next();
    for c in chars {
        if let Some(p) = prev
            && p.is_alphabetic()
            && c.is_alphabetic()
            && p.is_lowercase() == c.is_lowercase()
            && p.is_uppercase() == c.is_uppercase()
        {
            return true;
        }
        prev = Some(c);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_words_in_brackets_are_names_and_the_rest_are_classes() {
        for name in [
            "[vmid]",
            "[id]",
            "[x]",
            "[server-id]",
            "[id-1]",
            "[x-id]",
            "[slug-2]",
            "[user-id-2]",
            "[foo-1]",
            "[x-1]",
            "[a-b-1]",
            "[_id]",
            "[...slug]",
            "[[...slug]]",
            "[lang=lang]",
        ] {
            assert_eq!(bracketed_name(name), name.len(), "{name}");
            assert_eq!(first_wildcard(&format!("app/{name}/route.ts")), None, "{name}");
        }
        assert_eq!(bracketed_name("[id].ts"), "[id]".len());
        assert_eq!(bracketed_name("[id-1].ts"), "[id-1]".len());
        assert_eq!(bracketed_name("[x-1].ts"), "[x-1]".len());
        assert_eq!(bracketed_name("[a-b-1].ts"), "[a-b-1]".len());
        for class in [
            "[a-f]",
            "[A-Za-z]",
            "[A-z]",
            "[x-y]",
            "[0-9]",
            "[a-z0-9]",
            "[a-z0-9_]",
            "[A-Za-z0-9_-]",
            "[a-zA-Z0-9_-]",
            "[a-z-]",
            "[a-z]*.py",
            "[!ab]",
            "[^ab]",
            "[ab]*",
            "[id",
            "[",
            "[]",
            "a[id]",
        ] {
            assert_eq!(bracketed_name(class), 0, "{class}");
            assert_eq!(escape_names(class), class);
        }
    }

    #[test]
    fn the_first_wildcard_is_found_after_names() {
        assert_eq!(first_wildcard("app/[id]/**"), Some("app/[id]/".len()));
        assert_eq!(first_wildcard("app/[id].*"), Some("app/[id].".len()));
        assert_eq!(first_wildcard("app/[id-1]/**"), Some("app/[id-1]/".len()));
        assert_eq!(first_wildcard("app/[x-id]/route.*"), Some("app/[x-id]/route.".len()));
        assert_eq!(first_wildcard("app/[user-id-2]/**"), Some("app/[user-id-2]/".len()));
        assert_eq!(first_wildcard("app/[x-1]/**"), Some("app/[x-1]/".len()));
        assert_eq!(first_wildcard("app/[a-b-1]/route.ts"), None);
        assert_eq!(first_wildcard("app/caf\u{e9}/[id-1]/**"), Some("app/caf\u{e9}/[id-1]/".len()));
        assert_eq!(first_wildcard("tests/test_[a-f]*.py"), Some("tests/test_".len()));
        assert_eq!(first_wildcard("src/{a,b}.rs"), Some("src/".len()));
        assert_eq!(first_wildcard("src/lib.rs"), None);
        assert_eq!(first_wildcard(""), None);
    }

    #[test]
    fn names_are_escaped_and_nothing_else_is() {
        assert_eq!(escape_names("app/[id]/[...slug]/*.ts"), "app/[[]id[]]/[[]...slug[]]/*.ts");
        assert_eq!(escape_names("app/[[...slug]]/a.ts"), "app/[[][[]...slug[]][]]/a.ts");
        assert_eq!(escape_names("app/[id-1]/route.ts"), "app/[[]id-1[]]/route.ts");
        assert_eq!(escape_names("app/[x-1]/route.ts"), "app/[[]x-1[]]/route.ts");
        assert_eq!(escape_names("app/[a-b-1]/route.ts"), "app/[[]a-b-1[]]/route.ts");
        assert_eq!(escape_names("m/[0-9]*_[ab].sql"), "m/[0-9]*_[ab].sql");
    }
}
