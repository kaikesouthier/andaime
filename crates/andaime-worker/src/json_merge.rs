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
#[path = "json_merge_tests.rs"]
mod tests;
