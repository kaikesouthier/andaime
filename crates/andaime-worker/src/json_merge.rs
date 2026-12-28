//! Merges three versions of a JSON file by key, for where git cannot merge them by line.
//!
//! Work done side by side adds its keys to the same files at the same place: the texts of a page in
//! each language, the scripts and packages of a `package.json`. To git these are changes of the same
//! lines, though nobody wants anything the other one does not. By key:
//!
//! - what one side alone added, changed or removed is taken, and the same change on both sides is one;
//! - objects are merged key by key, also one that both sides added;
//! - two different changes of one value, and a change against a removal, are a conflict;
//! - so are two different changes of an array, but for one case: both sides only appended to it. That
//!   is told apart by care, for an array does not say whether it is a list to add to or a sequence that
//!   means something as a whole. All of it must be strings (two objects appended to a journal carry the
//!   same number), there must be some already (one string in an empty array may be a choice), and no
//!   string may be there twice, also not between the two sides: `--port 80` and `--port 81` are not two
//!   entries of a list. Then the result has ours first and theirs after it;
//! - keys that theirs put into another order are a conflict, unless ours did the same: order means
//!   something in some files (`exports` of a `package.json`), and dropping it would not be noticed.
//!
//! The result is ours with theirs' changes written into it: every piece keeps the text it has in its
//! file, so numbers keep their digits and characters their escapes, and what theirs adds stands after
//! the key it stands after there, in ours' indent and line endings. What is not plain JSON, or has a key
//! twice with two values, is not touched: comments and trailing commas are in no place that a key could
//! carry along. A key that is there twice with the same value, as a merge by hand leaves it, is one: else
//! nobody's work on that file would be merged ever again.

use serde::de::IgnoredAny;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Deeper files are nobody's work, and reading them takes stack.
const MAX_DEPTH: usize = 100;

/// The merge of `ours` and `theirs`, which both come from `base` (none: both sides made the file).
/// `None` when it is for somebody to decide, or not to be read.
pub(crate) fn merge(base: Option<&str>, ours: &str, theirs: &str) -> Option<String> {
    if ours == theirs || base == Some(theirs) {
        return Some(ours.to_owned());
    }
    if base == Some(ours) {
        return Some(theirs.to_owned());
    }
    let (o, t) = (File::read(ours)?, File::read(theirs)?);
    let b = match base {
        Some(text) => Some(File::read(text)?),
        None => None,
    };
    let style = Style::of(&o, &t);
    let root = style.value(b.as_ref().map(|b| &b.root), &o.root, &t.root, "")?;
    // The end of the file is a value of its own: a newline that theirs alone added there stays.
    let lines = |file: &File<'_>| file.after.matches('\n').count();
    let theirs = b.is_some_and(|b| lines(&b) == lines(&o) && lines(&b) != lines(&t));
    let end = if theirs { Cow::Owned(style.newline.repeat(lines(&t))) } else { Cow::Borrowed(o.after) };
    let merged = format!("{}{root}{end}", o.before);
    // Whatever happened above, nothing leaves here that is not JSON.
    File::read(&merged).is_some().then_some(merged)
}

/// A file: its value, and the space around it.
struct File<'a> {
    before: &'a str,
    root: Node<'a>,
    after: &'a str,
}

/// A value and its text in the file.
struct Node<'a> {
    text: &'a str,
    kind: Kind<'a>,
}

enum Kind<'a> {
    Text,
    Other,
    List(Vec<Item<'a>>),
    Map(Vec<Item<'a>>),
}

/// An element of an array or an object.
struct Item<'a> {
    /// The space before it.
    lead: &'a str,
    /// Only in an object.
    key: Option<Key<'a>>,
    value: Node<'a>,
    /// The space between it and what ends it: a comma or the bracket.
    trail: &'a str,
}

struct Key<'a> {
    text: &'a str,
    /// Without its escapes.
    name: Cow<'a, str>,
    /// What stands between the key and its value.
    colon: &'a str,
}

impl<'a> Item<'a> {
    fn name(&self) -> &str {
        self.key.as_ref().map_or("", |key| &key.name)
    }
}

impl<'a> File<'a> {
    fn read(text: &'a str) -> Option<Self> {
        // With the text known to be JSON, what is left is to find where its pieces begin and end.
        serde_json::from_str::<IgnoredAny>(text).ok()?;
        let mut reader = Reader { text, at: 0 };
        let before = reader.space()?;
        let root = reader.value(0)?;
        let after = reader.space()?;
        (reader.at == text.len()).then_some(Self { before, root, after })
    }
}

/// Reads text that is JSON.
struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Reader<'a> {
    fn next(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn since(&self, start: usize) -> Option<&'a str> {
        self.text.get(start..self.at)
    }

    /// Goes on as long as `with` says so.
    fn pass(&mut self, with: impl Fn(u8) -> bool) {
        while self.next().is_some_and(&with) {
            self.at += 1;
        }
    }

    fn space(&mut self) -> Option<&'a str> {
        let start = self.at;
        self.pass(|c| c.is_ascii_whitespace());
        self.since(start)
    }

    fn string(&mut self) -> Option<&'a str> {
        let start = self.at;
        self.at += 1;
        loop {
            match self.next()? {
                b'\\' => self.at += 2,
                b'"' => break,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        self.since(start)
    }

    fn value(&mut self, depth: usize) -> Option<Node<'a>> {
        let start = self.at;
        let kind = match self.next()? {
            b'"' => {
                self.string()?;
                Kind::Text
            }
            b'[' => Kind::List(self.items(depth, b']')?),
            b'{' => Kind::Map(self.items(depth, b'}')?),
            _ => {
                self.pass(|c| !c.is_ascii_whitespace() && !matches!(c, b',' | b']' | b'}'));
                Kind::Other
            }
        };
        Some(Node { text: self.since(start)?, kind })
    }

    /// What is in an array or an object, up to and with its `end`.
    fn items(&mut self, depth: usize, end: u8) -> Option<Vec<Item<'a>>> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.at += 1;
        let (mut items, mut names) = (Vec::<Item<'a>>::new(), HashMap::new());
        let mut lead = self.space()?;
        if self.next()? == end {
            self.at += 1;
            return Some(items);
        }
        loop {
            let key = if end == b'}' {
                let text = self.string()?;
                let start = self.at;
                self.pass(|c| c.is_ascii_whitespace() || c == b':');
                Some(Key { text, name: plain(text)?, colon: self.since(start)? })
            } else {
                None
            };
            let value = self.value(depth + 1)?;
            let trail = self.space()?;
            let last = self.next()? == end;
            let before = key.as_ref().and_then(|key| names.insert(key.name.clone(), items.len()));
            if let Some(at) = before {
                // Which of two values counts is not for a merge to say.
                if !same(&items.get(at)?.value, &value) {
                    return None;
                }
                names.insert(key?.name, at);
                if let Some(end) = items.last_mut().filter(|_| last) {
                    end.trail = trail;
                }
            } else {
                items.push(Item { lead, key, value, trail });
            }
            self.at += 1;
            if last {
                return Some(items);
            }
            lead = self.space()?;
        }
    }
}

/// The string that `text` writes, quotes and all; `None` when that is no text (half a character).
fn plain(text: &str) -> Option<Cow<'_, str>> {
    if text.contains('\\') {
        return serde_json::from_str(text).ok().map(Cow::Owned);
    }
    text.get(1..text.len().checked_sub(1)?).map(Cow::Borrowed)
}

/// Whether two values are the same but for the space in them and the escapes of their strings. Numbers
/// are the same when they are written the same, and objects when their keys are in the same order.
fn same(a: &Node<'_>, b: &Node<'_>) -> bool {
    if a.text == b.text {
        return true;
    }
    match (&a.kind, &b.kind) {
        (Kind::Text, Kind::Text) => plain(a.text).is_some_and(|text| plain(b.text) == Some(text)),
        (Kind::List(a), Kind::List(b)) | (Kind::Map(a), Kind::Map(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.name() == b.name() && same(&a.value, &b.value))
        }
        _ => false,
    }
}

/// An element of the merged array or object: where it is in ours, if it is, and its text.
struct Part<'n, 'a> {
    ours: Option<(usize, &'n Item<'a>)>,
    text: Cow<'a, str>,
}

/// How ours is written.
struct Style<'a> {
    newline: &'static str,
    /// The indent of one level.
    indent: &'a str,
    /// Whether it is all on one line.
    flat: bool,
    /// What stands after a comma or a colon where nothing shows it.
    gap: &'static str,
}

fn items<'n, 'a>(node: &'n Node<'a>) -> &'n [Item<'a>] {
    match &node.kind {
        Kind::List(items) | Kind::Map(items) => items,
        Kind::Text | Kind::Other => &[],
    }
}

/// Where each key is in `items`.
fn places<'n>(items: &'n [Item<'_>]) -> HashMap<&'n str, usize> {
    items.iter().enumerate().map(|(i, item)| (item.name(), i)).collect()
}

/// The indent of the line that begins in `space`; `None` when none does.
fn line(space: &str) -> Option<&str> {
    space.rsplit_once('\n').map(|(_, indent)| indent)
}

impl<'a> Style<'a> {
    fn of(ours: &File<'a>, theirs: &File<'a>) -> Self {
        let level = |file: &File<'a>| items(&file.root).first().and_then(|item| line(item.lead));
        let lines = |file: &File<'a>| file.root.text.contains('\n');
        let newline = |file: &File<'a>| if file.root.text.contains("\r\n") { "\r\n" } else { "\n" };
        let colon = items(&ours.root).first().and_then(|item| item.key.as_ref()).map(|key| key.colon);
        // An empty object shows no style: then it is theirs that is taken over.
        let empty = items(&ours.root).is_empty();
        Self {
            newline: newline(if empty { theirs } else { ours }),
            indent: level(ours).or_else(|| level(theirs)).filter(|indent| !indent.is_empty()).unwrap_or("  "),
            flat: !empty && !lines(ours),
            gap: if colon.is_none_or(|colon| colon.ends_with(' ')) { " " } else { "" },
        }
    }

    /// The merge of one value, whose line in ours is indented by `at`.
    fn value(&self, base: Option<&Node<'a>>, ours: &Node<'a>, theirs: &Node<'a>, at: &str) -> Option<Cow<'a, str>> {
        if same(ours, theirs) || base.is_some_and(|base| same(base, theirs)) {
            return Some(Cow::Borrowed(ours.text));
        }
        let merged = match (base.map(|base| &base.kind), &ours.kind, &theirs.kind) {
            (Some(Kind::Map(b)), Kind::Map(o), Kind::Map(t)) => self.map(Some(b), (ours, o), (theirs, t), at),
            (None, Kind::Map(o), Kind::Map(t)) => self.map(None, (ours, o), (theirs, t), at),
            (Some(Kind::List(b)), Kind::List(o), Kind::List(t)) => self.list(b, (ours, o), (theirs, t), at),
            _ => None,
        };
        // As a whole last: key by key less of ours is written anew.
        merged.or_else(|| base.is_some_and(|base| same(base, ours)).then(|| self.fit(theirs, at)))
    }

    fn map(
        &self,
        base: Option<&[Item<'a>]>,
        (ours, o): (&Node<'a>, &[Item<'a>]),
        (theirs, t): (&Node<'a>, &[Item<'a>]),
        at: &str,
    ) -> Option<Cow<'a, str>> {
        let (in_base, in_ours, in_theirs) = (base.map(places).unwrap_or_default(), places(o), places(t));
        let before = |name: &str| base?.get(*in_base.get(name)?).map(|item| &item.value);

        // The keys that all three have, in the order of each.
        let in_all = |name: &&str| [&in_base, &in_ours, &in_theirs].iter().all(|there| there.contains_key(name));
        let order = |items: &[Item<'a>]| -> Vec<String> {
            items.iter().map(Item::name).filter(in_all).map(str::to_owned).collect()
        };
        let moved = order(t);
        if base.is_some_and(|base| moved != order(base)) && moved != order(o) {
            return None;
        }

        // What theirs added, by the key of ours that it stands after there.
        let at_items = self.line_of(o, at);
        let mut added: HashMap<Option<usize>, Vec<Part<'_, 'a>>> = HashMap::new();
        let mut after = None;
        for item in t {
            match (before(item.name()), in_ours.get(item.name())) {
                (_, Some(there)) => after = Some(*there),
                (None, None) => {
                    let part = Part { ours: None, text: self.member(item, o, &at_items) };
                    added.entry(after).or_default().push(part);
                }
                // Ours removed it: for good, unless theirs changed it.
                (Some(base), None) if same(base, &item.value) => {}
                (Some(_), None) => return None,
            }
        }

        let mut parts = added.remove(&None).unwrap_or_default();
        for (i, item) in o.iter().enumerate() {
            let other = in_theirs.get(item.name()).and_then(|there| t.get(*there));
            let value = match (before(item.name()), other) {
                (base, Some(other)) => self.value(base, &item.value, &other.value, line(item.lead).unwrap_or(at))?,
                (None, None) => Cow::Borrowed(item.value.text),
                (Some(base), None) if same(base, &item.value) => continue,
                (Some(_), None) => return None,
            };
            let key = item.key.as_ref()?;
            parts.push(Part { ours: Some((i, item)), text: Cow::Owned(format!("{}{}{value}", key.text, key.colon)) });
            parts.extend(added.remove(&Some(i)).unwrap_or_default());
        }
        Some(self.write((ours, o), (theirs, t), &parts, at))
    }

    /// Both sides appended to one list of strings (see the module's notes).
    fn list(
        &self,
        b: &[Item<'a>],
        (ours, o): (&Node<'a>, &[Item<'a>]),
        (theirs, t): (&Node<'a>, &[Item<'a>]),
        at: &str,
    ) -> Option<Cow<'a, str>> {
        let same_start = |items: &[Item<'a>]| items.iter().zip(b).all(|(item, base)| same(&item.value, &base.value));
        if b.is_empty() || !same_start(o) || !same_start(t) {
            return None;
        }
        let (more_ours, more_theirs) = (o.get(b.len()..)?, t.get(b.len()..)?);
        let mut seen = HashSet::new();
        for item in o.iter().chain(more_theirs) {
            let Kind::Text = item.value.kind else { return None };
            if !seen.insert(plain(item.value.text)?) {
                return None;
            }
        }
        if more_ours.is_empty() || more_theirs.is_empty() {
            return None;
        }
        let mut parts: Vec<Part<'_, 'a>> = o
            .iter()
            .enumerate()
            .map(|(i, item)| Part { ours: Some((i, item)), text: Cow::Borrowed(item.value.text) })
            .collect();
        parts.extend(more_theirs.iter().map(|item| Part { ours: None, text: Cow::Borrowed(item.value.text) }));
        Some(self.write((ours, o), (theirs, t), &parts, at))
    }

    /// The indent of the lines in an array or object with `items` whose own line is indented by `at`.
    fn line_of(&self, items: &[Item<'a>], at: &str) -> String {
        match items.first() {
            Some(first) => line(first.lead).unwrap_or(at).to_owned(),
            None => format!("{at}{}", self.indent),
        }
    }

    /// A key and value of theirs as they are written in ours, where they come to stand beside `items`.
    fn member(&self, item: &Item<'a>, items: &[Item<'a>], at: &str) -> Cow<'a, str> {
        let value = self.fit(&item.value, at);
        let Some(key) = &item.key else { return value };
        let colon = items.first().and_then(|item| item.key.as_ref()).map_or(key.colon, |key| key.colon);
        Cow::Owned(format!("{}{colon}{value}", key.text))
    }

    /// A value of theirs in ours' indent and line endings, for a line that is indented by `at`.
    fn fit(&self, theirs: &Node<'a>, at: &str) -> Cow<'a, str> {
        if !theirs.text.contains('\n') {
            return Cow::Borrowed(theirs.text);
        }
        let mut out = String::with_capacity(theirs.text.len());
        self.fit_into(&mut out, theirs, at);
        Cow::Owned(out)
    }

    fn fit_into(&self, out: &mut String, node: &Node<'a>, at: &str) {
        let (open, items, close) = match &node.kind {
            Kind::List(items) if !items.is_empty() => ('[', items, ']'),
            Kind::Map(items) if !items.is_empty() => ('{', items, '}'),
            Kind::List(_) => return out.push_str("[]"),
            Kind::Map(_) => return out.push_str("{}"),
            Kind::Text | Kind::Other => return out.push_str(node.text),
        };
        let inner = format!("{at}{}", self.indent);
        out.push(open);
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            self.space_into(out, item.lead, &inner);
            if let Some(key) = &item.key {
                out.push_str(key.text);
                self.space_into(out, key.colon, &inner);
            }
            self.fit_into(out, &item.value, &inner);
            self.space_into(out, item.trail, if i + 1 == items.len() { at } else { &inner });
        }
        out.push(close);
    }

    /// Writes the space (or colon) `space` of theirs, with the lines in it indented by `at`.
    fn space_into(&self, out: &mut String, space: &str, at: &str) {
        let lines = space.matches('\n').count();
        if lines == 0 {
            return out.push_str(space);
        }
        if space.contains(':') {
            return out.push_str(": ");
        }
        if !self.flat {
            (0..lines).for_each(|_| out.push_str(self.newline));
            out.push_str(at);
        }
    }

    /// Ours with `parts` in it instead of what it has.
    fn write(
        &self,
        (ours, o): (&Node<'a>, &[Item<'a>]),
        (theirs, t): (&Node<'a>, &[Item<'a>]),
        parts: &[Part<'_, 'a>],
        at: &str,
    ) -> Cow<'a, str> {
        let (open, close) = if matches!(ours.kind, Kind::List(_)) { ('[', ']') } else { ('{', '}') };
        if parts.is_empty() {
            return Cow::Owned(format!("{open}{close}"));
        }
        // The space before the first one, before each other one, and after the last.
        let (first, next, last) = match (o, o.last()) {
            ([one, more @ ..], Some(end)) => {
                let next = match (more.first(), line(one.lead)) {
                    (Some(second), _) => second.lead,
                    (None, Some(_)) => one.lead,
                    (None, None) => self.gap,
                };
                // Without the empty lines that part groups.
                let next = line(next).map_or(Cow::Borrowed(next), |at| Cow::Owned(format!("{}{at}", self.newline)));
                (Cow::Borrowed(one.lead), next, Cow::Borrowed(end.trail))
            }
            _ if theirs.text.contains('\n') && !self.flat => {
                let inner: Cow<'_, str> = Cow::Owned(format!("{}{at}{}", self.newline, self.indent));
                (inner.clone(), inner, Cow::Owned(format!("{}{at}", self.newline)))
            }
            _ => {
                let one_line =
                    |space: Option<&'a str>| Cow::Borrowed(space.filter(|s| line(s).is_none()).unwrap_or(""));
                (one_line(t.first().map(|i| i.lead)), Cow::Borrowed(self.gap), one_line(t.last().map(|i| i.trail)))
            }
        };
        let mut out = String::with_capacity(ours.text.len() + theirs.text.len());
        out.push(open);
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            match part.ours {
                // Where it stands as in ours it keeps its space.
                Some((was, item)) if (was == 0) == (i == 0) => out.push_str(item.lead),
                _ => out.push_str(if i == 0 { &first } else { &next }),
            }
            out.push_str(&part.text);
            if i + 1 == parts.len() {
                out.push_str(&last);
            } else if let Some((_, item)) = part.ours.filter(|(was, _)| was + 1 < o.len()) {
                out.push_str(item.trail);
            }
        }
        out.push(close);
        Cow::Owned(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value, json};

    /// `text` as [`merge`] makes it, or a conflict.
    fn merged(base: &str, ours: &str, theirs: &str) -> Option<String> {
        merge(Some(base), ours, theirs)
    }

    #[test]
    fn keys_both_sides_added_at_the_same_place_are_all_there() {
        let base = "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\"\n}\n";
        let ours = "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\",\n  \"dns\": \"DNS\"\n}\n";
        let theirs = "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\",\n  \"mail\": \"Mail\",\n  \"menu\": {\n    \"open\": \"Open\"\n  }\n}\n";
        assert_eq!(
            merged(base, ours, theirs).unwrap(),
            "{\n  \"home\": \"Home\",\n  \"exit\": \"Exit\",\n  \"mail\": \"Mail\",\n  \"menu\": {\n    \"open\": \"Open\"\n  },\n  \"dns\": \"DNS\"\n}\n"
        );
        // In the middle and at the start, and what one side removed is gone.
        let ours = "{\n  \"a\": 1,\n  \"home\": \"Home\"\n}\n";
        let theirs = "{\n  \"b\": 2,\n  \"home\": \"Home\",\n  \"c\": 3,\n  \"exit\": \"Exit\"\n}\n";
        let both = "{\n  \"b\": 2,\n  \"a\": 1,\n  \"home\": \"Home\",\n  \"c\": 3\n}\n";
        assert_eq!(merged(base, ours, theirs).unwrap(), both);
    }

    #[test]
    fn objects_are_merged_at_every_depth_also_one_that_both_added() {
        let base = r#"{"en": {"nav": {"home": "Home"}}}"#;
        let ours = r#"{"en": {"nav": {"home": "Start"}, "dns": {"title": "DNS"}}}"#;
        let theirs = r#"{"en": {"nav": {"home": "Home", "back": "Back"}, "dns": {"title": "DNS", "add": "Add"}}}"#;
        assert_eq!(
            merged(base, ours, theirs).unwrap(),
            r#"{"en": {"nav": {"home": "Start", "back": "Back"}, "dns": {"title": "DNS", "add": "Add"}}}"#
        );
        // A file that both sides made.
        assert_eq!(merge(None, "{\"a\": 1}\n", "{\"b\": 2}\n").unwrap(), "{\"b\": 2, \"a\": 1}\n");
        assert_eq!(merge(None, "{\"a\": 1}", "{\"a\": 2}"), None);
    }

    #[test]
    fn what_is_for_somebody_to_decide_stays_a_conflict() {
        for (base, ours, theirs, why) in [
            (r#"{"a": 1}"#, r#"{"a": 2}"#, r#"{"a": 3}"#, "two changes of one value"),
            (r#"{"a": 1}"#, r#"{"a": 1, "b": 1}"#, r#"{"a": 1, "b": 2}"#, "one key with two values"),
            (r#"{"a": 1, "b": 1}"#, r#"{"a": 1}"#, r#"{"a": 1, "b": 2}"#, "removed and changed"),
            (r#"{"a": 1, "b": 1}"#, r#"{"a": 1, "b": 2}"#, r#"{"a": 1}"#, "changed and removed"),
            (r#"{"a": {"b": 1}}"#, r#"{"a": {"b": 1, "c": 1}}"#, "{}", "added to what is removed"),
            (r#"{"a": 1}"#, r#"{"a": {}}"#, r#"{"a": []}"#, "two kinds"),
            (r#"{"a": 1}"#, r#"{"a": 1.0}"#, r#"{"a": 1.00}"#, "numbers are what is written"),
            (r#"{"a": 1, "b": 2}"#, r#"{"a": 1, "b": 3}"#, r#"{"b": 2, "a": 1}"#, "theirs has another order"),
            (r#"{"a": 1}"#, r#"{"a": 1, "b": 1, "b": 2}"#, r#"{"a": 2}"#, "a key is there twice"),
            (r#"{"a": 1}"#, r#"{"a": 1, "b": 1, "b": 1, "b": 2}"#, r#"{"a": 2}"#, "a key is there three times"),
            (r#"{"a": 1}"#, r#"{"a": 1, "b": 1, "\u0062": 2}"#, r#"{"a": 2}"#, "a key is there twice, once escaped"),
            (r#"{"a": 1}"#, "{\"a\": 1, // one\n\"b\": 1}", r#"{"a": 2}"#, "a comment"),
            (r#"{"a": 1}"#, r#"{"a": 1, "b": 1,}"#, r#"{"a": 2}"#, "a comma at the end"),
            (r#"{"a": 1}"#, "\u{feff}{\"a\": 1, \"b\": 1}", r#"{"a": 2}"#, "a byte order mark"),
            ("<<<<<<< a\n{}\n", r#"{"b": 1}"#, r#"{"a": 2}"#, "a base that is a conflict itself"),
            ("[1]", "[1, 2]", "[1, 3]", "not a list of strings"),
        ] {
            assert_eq!(merged(base, ours, theirs), None, "{why}");
        }
        let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        let with = |key: &str| format!("{{\"{key}\": 1, \"deep\": {}}}", deep(5_000));
        assert_eq!(merged(&with("a"), &with("b"), &with("c")), None, "too deep");
    }

    #[test]
    fn a_key_that_is_there_twice_with_one_value_is_one() {
        let base = "{\n  \"a\": \"1\"\n}\n";
        let ours = "{\n  \"a\": \"1\",\n  \"b\": \"2\",\n  \"c\": {\"x\": 1, \"x\": 1},\n  \"b\": \"2\"\n}\n";
        let theirs = "{\n  \"a\": \"1\",\n  \"d\": \"4\",\n  \"\\u0064\": \"4\"\n}\n";
        for (ours, theirs, order) in [(ours, theirs, ["a", "d", "b", "c"]), (theirs, ours, ["a", "b", "c", "d"])] {
            let merged = merge(Some(base), ours, theirs).unwrap();
            let read: serde_json::Map<String, Value> = serde_json::from_str(&merged).unwrap();
            assert_eq!(Value::Object(read), json!({"a": "1", "b": "2", "c": {"x": 1}, "d": "4"}), "{merged}");
            let lines: Vec<&str> =
                merged.lines().filter_map(|l| l.trim().strip_prefix('"')?.split('"').next()).collect();
            assert_eq!(lines, order, "each once, in its own line: {merged}");
            assert!(merged.ends_with("\n}\n"), "{merged}");
        }
        let text = r#"{"b": 1, "b": 1}"#;
        assert_eq!(merge(None, text, r#"{"c": 1}"#).as_deref(), Some(r#"{"c": 1, "b": 1}"#));
    }

    #[test]
    fn an_array_takes_what_both_sides_appended_only_where_it_is_a_list() {
        let base = "{\n  \"include\": [\n    \"src\"\n  ]\n}\n";
        let ours = "{\n  \"include\": [\n    \"src\",\n    \"tests\"\n  ]\n}\n";
        let theirs = "{\n  \"include\": [\n    \"src\",\n    \"e2e\",\n    \"types\"\n  ]\n}\n";
        assert_eq!(
            merged(base, ours, theirs).unwrap(),
            "{\n  \"include\": [\n    \"src\",\n    \"tests\",\n    \"e2e\",\n    \"types\"\n  ]\n}\n"
        );
        assert_eq!(merged(r#"["a"]"#, r#"["a", "b"]"#, r#"["a", "c"]"#).unwrap(), r#"["a", "b", "c"]"#);
        assert_eq!(merged(r#"["a"]"#, r#"["a", "b"]"#, r#"["a", "b"]"#).unwrap(), r#"["a", "b"]"#);
        for (base, ours, theirs, why) in [
            (r#"["a", "b"]"#, r#"["a", "b", "c"]"#, r#"["b"]"#, "one removed"),
            (r#"["a", "b"]"#, r#"["a", "b", "c"]"#, r#"["b", "a", "d"]"#, "one sorted"),
            (r#"["a"]"#, r#"["a", "--port", "80"]"#, r#"["a", "--port", "81"]"#, "a string that both have"),
            (r#"["a"]"#, r#"["a", "b", "b"]"#, r#"["a", "c"]"#, "a string that is there twice"),
            (r"[]", r#"["fast"]"#, r#"["slow"]"#, "nothing shows that it is a list"),
            (r#"[{"idx": 0}]"#, r#"[{"idx": 0}, {"idx": 1}]"#, r#"[{"idx": 0}, {"idx": 1, "a": 1}]"#, "a journal"),
        ] {
            assert_eq!(merged(base, ours, theirs), None, "{why}");
        }
    }

    #[test]
    fn every_piece_keeps_its_text() {
        // Escapes, digits and inline arrays as they were, on both sides.
        let base = "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 1\n}\n";
        let ours = "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 1,\n  \"o\": [1,2,  3]\n}\n";
        let theirs =
            "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 12345678901234567890.10,\n  \"t\": \"n\\u00e3o, n\u{e3}o \\/\"\n}\n";
        assert_eq!(
            merged(base, ours, theirs).unwrap(),
            "{\n  \"a\": \"caf\\u00e9\",\n  \"n\": 12345678901234567890.10,\n  \"t\": \"n\\u00e3o, n\u{e3}o \\/\",\n  \"o\": [1,2,  3]\n}\n"
        );
        // The same letter written in two ways is no change.
        let plain = "{\n  \"a\": \"caf\u{e9}\",\n  \"n\": 2\n}\n";
        assert_eq!(
            merged(base, plain, ours).unwrap(),
            "{\n  \"a\": \"caf\u{e9}\",\n  \"n\": 2,\n  \"o\": [1,2,  3]\n}\n"
        );
        assert_eq!(
            merged(r#"{"caf\u00e9": 1}"#, "{\"caf\u{e9}\": 2}", r#"{"caf\u00e9": 1, "b": 1}"#).unwrap(),
            "{\"caf\u{e9}\": 2, \"b\": 1}"
        );
    }

    #[test]
    fn what_theirs_adds_is_written_as_ours_is() {
        // Windows line ends and tabs against two spaces.
        let base = "{\r\n\t\"a\": {\r\n\t\t\"b\": 1\r\n\t}\r\n}\r\n";
        let ours = "{\r\n\t\"a\": {\r\n\t\t\"b\": 1,\r\n\t\t\"c\": 2\r\n\t}\r\n}\r\n";
        let theirs = "{\n  \"a\": {\n    \"b\": 1,\n    \"d\": {\n      \"e\": [\n        3\n      ],\n      \"f\": {}\n    }\n  }\n}\n";
        assert_eq!(
            merged(base, ours, theirs).unwrap(),
            "{\r\n\t\"a\": {\r\n\t\t\"b\": 1,\r\n\t\t\"d\": {\r\n\t\t\t\"e\": [\r\n\t\t\t\t3\r\n\t\t\t],\r\n\t\t\t\"f\": {}\r\n\t\t},\r\n\t\t\"c\": 2\r\n\t}\r\n}\r\n"
        );
        // All on one line, with and without spaces.
        let lines = "{\n  \"a\": 1,\n  \"b\": {\n    \"c\": [\n      1\n    ]\n  }\n}\n";
        assert_eq!(merged("{\"a\":1}", "{\"a\":1,\"z\":0}", lines).unwrap(), "{\"a\":1,\"b\":{\"c\": [1]},\"z\":0}\n");
        assert_eq!(merged("{\"a\": 1}", "{\"a\": 2}", "{\"b\": 0, \"a\": 1}").unwrap(), "{\"b\": 0, \"a\": 2}");
        // Empty lines between groups stay where they are, and are not made more.
        let groups = "{\n  \"a\": 1,\n\n  \"b\": 1\n}";
        assert_eq!(
            merged(
                groups,
                "{\n  \"a\": 2,\n\n  \"b\": 1\n}",
                "{\n  \"a\": 1,\n  \"c\": 1,\n\n  \"b\": 1,\n\n  \"d\": 1\n}"
            )
            .unwrap(),
            "{\n  \"a\": 2,\n  \"c\": 1,\n\n  \"b\": 1,\n  \"d\": 1\n}"
        );
    }

    #[test]
    fn empty_objects_are_filled_and_emptied() {
        let base = "{\n  \"a\": {},\n  \"b\": 1\n}\n";
        let ours = "{\n  \"a\": {},\n  \"b\": 2\n}\n";
        let theirs = "{\n  \"a\": {\n    \"c\": 1\n  },\n  \"b\": 1\n}\n";
        assert_eq!(merged(base, ours, theirs).unwrap(), "{\n  \"a\": {\n    \"c\": 1\n  },\n  \"b\": 2\n}\n");
        assert_eq!(merged(theirs, "{\n  \"a\": {\n    \"c\": 1\n  },\n  \"b\": 2\n}\n", base).unwrap(), ours);
        assert_eq!(merged("{\"a\": 1, \"b\": 1}", "{\"a\": 1}", "{\"b\": 1}").unwrap(), "{}");
        assert_eq!(
            merged("{}", "{\n    \"a\": 1\n}\n", "{\n  \"b\": 1\n}").unwrap(),
            "{\n    \"b\": 1,\n    \"a\": 1\n}\n"
        );
        assert_eq!(merge(None, "{ }\n", "{\n  \"b\": 1\n}\n").unwrap(), "{\n  \"b\": 1\n}\n");
    }

    #[test]
    fn the_end_of_the_file_is_merged_too() {
        let (base, ours) = ("{\"a\": 1}", "{\"a\": 1, \"b\": 1}");
        assert_eq!(merged(base, ours, "{\"a\": 2}").unwrap(), "{\"a\": 2, \"b\": 1}");
        assert_eq!(merged(base, ours, "{\"a\": 2}\n").unwrap(), "{\"a\": 2, \"b\": 1}\n");
        assert_eq!(merged("{\"a\": 1}\n", ours, "{\"a\": 2}\n").unwrap(), "{\"a\": 2, \"b\": 1}");
    }

    /// Numbers that look like chance and are the same in every run.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % sides
        }

        fn value(&mut self, depth: u64) -> Value {
            match self.roll(if depth < 3 { 7 } else { 4 }) {
                0 => json!(self.roll(5)),
                1 => json!(self.roll(2) == 0),
                2 => json!(format!("t\u{e9}xt {}", self.roll(5))),
                3 => Value::Null,
                4 => (0..self.roll(3)).map(|n| json!(format!("item {n}"))).collect(),
                _ => Value::Object((0..self.roll(6)).map(|_| (self.name(), self.value(depth + 1))).collect()),
            }
        }

        fn name(&mut self) -> String {
            format!("k{}", self.roll(12))
        }

        /// `map` with a few of its keys changed, removed or added, at any depth.
        fn change(&mut self, map: &Map<String, Value>) -> Map<String, Value> {
            let mut map = map.clone();
            for _ in 0..self.roll(4) {
                let name = self.name();
                match (self.roll(4), map.get_mut(&name)) {
                    (0, Some(_)) => drop(map.remove(&name)),
                    (1 | 2, Some(Value::Object(inner))) => *inner = self.change(inner),
                    _ => drop(map.insert(name, self.value(1))),
                }
            }
            map
        }

        fn write(&mut self, map: &Map<String, Value>) -> String {
            match self.roll(4) {
                0 => serde_json::to_string(map).unwrap(),
                1 => serde_json::to_string_pretty(map).unwrap().replace('\n', "\r\n"),
                2 => serde_json::to_string_pretty(map).unwrap().replace('\u{e9}', "\\u00e9"),
                _ => format!("{}\n", serde_json::to_string_pretty(map).unwrap()),
            }
        }
    }

    /// What [`merge`] promises, said of values alone. The keys of these maps are always sorted.
    fn model(base: Option<&Value>, ours: Option<&Value>, theirs: Option<&Value>) -> Result<Option<Value>, ()> {
        if ours == theirs || base == theirs {
            return Ok(ours.cloned());
        }
        if base == ours {
            return Ok(theirs.cloned());
        }
        match (base, ours, theirs) {
            (Some(Value::Object(_)) | None, Some(Value::Object(o)), Some(Value::Object(t))) => {
                let mut out = Map::new();
                for key in o.keys().chain(t.keys()) {
                    let base = base.and_then(|base| base.get(key));
                    if let Some(value) = model(base, o.get(key), t.get(key))? {
                        out.insert(key.clone(), value);
                    }
                }
                Ok(Some(Value::Object(out)))
            }
            // The arrays made here are lists of strings, each a longer or shorter one of the same.
            _ => Err(()),
        }
    }

    #[test]
    fn many_files_are_merged_as_their_values_are() {
        let mut dice = Dice(7);
        let (mut solved, mut conflicts) = (0, 0);
        for round in 0..20_000 {
            let base: Map<String, Value> = (0..dice.roll(9)).map(|_| (dice.name(), dice.value(1))).collect();
            let (ours, theirs) = (dice.change(&base), dice.change(&base));
            let [b, o, t] = [&base, &ours, &theirs].map(|map| dice.write(map));
            // A side that changed nothing leaves the other one as it is, to the byte.
            assert_eq!(merged(&b, &b, &t).as_deref(), Some(t.as_str()), "{round}");
            assert_eq!(merged(&b, &o, &b).as_deref(), Some(o.as_str()), "{round}");
            let wanted = model(Some(&json!(base)), Some(&json!(ours)), Some(&json!(theirs)));
            let got = merged(&b, &o, &t);
            let value = got.as_deref().map(|text| serde_json::from_str::<Value>(text).unwrap());
            assert_eq!(value, wanted.clone().ok().flatten(), "{round}\n{b}\n{o}\n{t}\n{got:?}");
            // Nothing of the way ours is written is lost: where theirs changed no value, ours stays.
            if theirs == base && b != o {
                assert_eq!(got.as_deref().map(str::trim_end), Some(o.trim_end()), "{round}");
            }
            if wanted.is_ok() { solved += 1 } else { conflicts += 1 }
        }
        assert!(solved > 5_000 && conflicts > 1_000, "{solved} {conflicts}");
    }
}
