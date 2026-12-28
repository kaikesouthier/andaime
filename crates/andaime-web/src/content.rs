//! A response body as readable text, by its type: HTML through [`crate::render`], JSON pretty
//! printed, plain text as it is. Text is decoded by the charset the response or the page names.

use crate::render::{Rendered, collapse, render_html};
use encoding_rs::{Encoding, UTF_8};
use std::collections::BTreeSet;
use url::Url;

/// The most HTML parsed. Past it the page is cut: its start is what a reader sees first.
pub const MAX_HTML_BYTES: usize = 3 * 1024 * 1024;
/// Room kept for the line that says which part of the text this is.
const PART_NOTE_ROOM: usize = 200;
/// The least room the text gets, however long the header is: each part must bring the reader on.
const LEAST_TEXT: usize = 1000;
/// The longest title shown, in characters.
const MAX_TITLE: usize = 300;
/// The longest address listed, in bytes: a longer one would take the room of the text.
const MAX_LINK: usize = 2000;
/// A part that starts at words looked for starts this many bytes before them at most, at a line.
const LEAD: usize = 300;

/// What a body holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Html,
    Json,
    Text,
    Pdf,
    /// Anything else: images, archives, executables. Its media type, when known.
    Binary(String),
}

/// A body read as text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub kind: Kind,
    pub title: String,
    pub text: String,
    pub links: Vec<String>,
    /// A remark for the reader, such as "only the page's main content is shown".
    pub note: Option<String>,
}

/// The media type of a `Content-Type` value, lowercase, without parameters.
#[must_use]
pub fn media_type(content_type: Option<&str>) -> Option<String> {
    let t = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    (!t.is_empty()).then_some(t)
}

/// What `body` is, by its media type, else by its first bytes.
#[must_use]
pub fn kind_of(content_type: Option<&str>, body: &[u8]) -> Kind {
    let start = body.iter().position(|b| !b.is_ascii_whitespace()).and_then(|i| body.get(i..)).unwrap_or_default();
    let sniffed = || {
        let head: Vec<u8> = start.iter().take(64).map(u8::to_ascii_lowercase).collect();
        if head.starts_with(b"%pdf") {
            Kind::Pdf
        } else if head.starts_with(b"<!doctype html") || head.starts_with(b"<html") || head.starts_with(b"<head") {
            Kind::Html
        } else if (head.starts_with(b"{") || head.starts_with(b"["))
            && serde_json::from_slice::<serde_json::Value>(body).is_ok()
        {
            Kind::Json
        } else if std::str::from_utf8(body.get(..body.len().min(4096)).unwrap_or_default()).is_ok()
            || start.first().is_some_and(|&b| b == b'<')
        {
            Kind::Text
        } else {
            Kind::Binary(String::new())
        }
    };
    match media_type(content_type).as_deref() {
        Some("text/html" | "application/xhtml+xml") => Kind::Html,
        Some("application/pdf") => Kind::Pdf,
        Some(t) if t == "application/json" || t.ends_with("+json") => Kind::Json,
        Some(t)
            if t.starts_with("text/")
                || t.ends_with("+xml")
                || matches!(t, "application/xml" | "application/javascript" | "application/x-javascript") =>
        {
            if start.first().is_some_and(|&b| b == b'<') && sniffed() == Kind::Html { Kind::Html } else { Kind::Text }
        }
        None | Some("application/octet-stream" | "binary/octet-stream") => sniffed(),
        Some(t) => Kind::Binary(t.to_owned()),
    }
}

/// `body` decoded: by a byte-order mark, else the charset of `content_type`, else (for HTML)
/// a `<meta>` charset in its first 2 KiB, else UTF-8. Bad bytes become U+FFFD.
#[must_use]
pub fn decode(body: &[u8], content_type: Option<&str>, html: bool) -> String {
    let named = content_type.and_then(charset_param).or_else(|| if html { meta_charset(body) } else { None });
    let encoding = named.and_then(|label| Encoding::for_label(label.as_bytes())).unwrap_or(UTF_8);
    let (text, _, _) = encoding.decode(body);
    text.into_owned()
}

fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim().eq_ignore_ascii_case("charset").then(|| v.trim().trim_matches(['"', '\'']).to_owned())
    })
}

/// `<meta charset="x">` or `<meta http-equiv="Content-Type" content="...; charset=x">`.
fn meta_charset(body: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(body.get(..body.len().min(2048)).unwrap_or_default()).to_ascii_lowercase();
    let at = head.find("charset=")? + "charset=".len();
    let rest = head.get(at..)?.trim_start_matches(['"', '\'', ' ']);
    let label: String =
        rest.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')).collect();
    (!label.is_empty()).then_some(label)
}

/// Reads `body` (served from `url` with `content_type`) as a page.
#[must_use]
pub fn read(body: &[u8], content_type: Option<&str>, url: &Url) -> Page {
    let kind = kind_of(content_type, body);
    match kind {
        Kind::Html => {
            let mut html = decode(body, content_type, true);
            let cut = html.len() > MAX_HTML_BYTES;
            if cut {
                let mut at = MAX_HTML_BYTES;
                while !html.is_char_boundary(at) {
                    at -= 1;
                }
                html.truncate(at);
            }
            from_rendered(render_html(&html, url), cut)
        }
        Kind::Json => {
            let text = decode(body, content_type, false);
            let pretty = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| serde_json::to_string_pretty(&v).ok())
                .unwrap_or(text);
            Page { kind, title: String::new(), text: pretty, links: Vec::new(), note: None }
        }
        Kind::Text => {
            let text = decode(body, content_type, false).replace("\r\n", "\n");
            Page { kind, title: String::new(), text, links: Vec::new(), note: None }
        }
        Kind::Pdf => Page {
            kind,
            title: String::new(),
            text: String::new(),
            links: Vec::new(),
            note: Some(
                "This is a PDF, which these tools cannot read yet: look for an HTML version of the document, or \
                 another source."
                    .to_owned(),
            ),
        },
        Kind::Binary(ref t) => {
            let what = if t.is_empty() { "binary data".to_owned() } else { format!("binary data ({t})") };
            Page {
                note: Some(format!("This is {what}, not text, so it is not shown.")),
                kind,
                title: String::new(),
                text: String::new(),
                links: Vec::new(),
            }
        }
    }
}

/// A page from HTML already rendered (by `browse`, from the live document).
#[must_use]
pub fn from_rendered(r: Rendered, cut: bool) -> Page {
    let mut notes = Vec::new();
    if r.main_only {
        notes.push("only the page's main content is shown");
    }
    if cut {
        notes.push("the page's HTML was cut at 3 MiB");
    }
    if r.partial {
        notes.push("the page is nested too deeply to read whole: only its start is shown");
    }
    let note = (!notes.is_empty()).then(|| {
        let mut s = notes.join("; ");
        if let Some(first) = s.get(..1) {
            s = first.to_uppercase() + s.get(1..).unwrap_or_default();
        }
        s + "."
    });
    Page { kind: Kind::Html, title: r.title, text: r.text, links: r.links, note }
}

/// One line of a header: a label and a value, the value flattened to one line.
pub type HeaderLine = (&'static str, String);

/// What [`compose`] made of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Composed {
    pub text: String,
    /// When this is not the whole page: which part it is, and how to get the next. It belongs at
    /// the very end of an answer.
    pub part: Option<String>,
    /// Text comes after this part.
    pub cut: bool,
}

/// The tool output for a page: header lines, the note, the text from its character `from` on,
/// then the links the shown text marks. The whole fits in `cap` bytes: past it the text is cut,
/// at a line end where one is near.
#[must_use]
pub fn compose(header: &[HeaderLine], page: &Page, from: usize, cap: usize) -> Composed {
    let mut head = String::new();
    for (label, value) in header {
        let value = collapse(value);
        if !value.is_empty() {
            head.push_str(&format!("{label}: {value}\n"));
        }
    }
    if !page.title.is_empty() {
        head.push_str(&format!("Title: {}\n", collapse(&page.title).chars().take(MAX_TITLE).collect::<String>()));
    }
    if let Some(note) = &page.note {
        head.push_str(&format!("Note: {note}\n"));
    }
    let whole = page.text.get(byte_of(&page.text, from)..).unwrap_or_default();
    let rest = whole.trim_start_matches('\n');
    let from = from + (whole.len() - rest.len());
    let budget = cap.saturating_sub(head.len() + PART_NOTE_ROOM).max(LEAST_TEXT);
    // The links listed depend on the text kept: the most text that fits with its links.
    let fits = |room: usize| {
        let text = cut_text(rest, room);
        text.len() + links_section(text, &page.links).len() <= budget
    };
    let room = if fits(budget) {
        budget
    } else {
        let (mut lo, mut hi) = (0, budget);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if fits(mid) { lo = mid } else { hi = mid }
        }
        lo
    };
    let text = cut_text(rest, room);
    let cut = text.len() < rest.len();
    let mut out = head;
    if !text.is_empty() {
        out.push('\n');
        out.push_str(text);
        out.push('\n');
    } else if page.note.is_none() {
        out.push_str("\n(The page has no readable text.)\n");
    }
    out.push_str(&links_section(text, &page.links));
    let (to, total) = (from + text.chars().count(), page.text.chars().count());
    let part = if cut {
        Some(format!(
            "[These are the characters {from} to {to} of the page's {total}. For the next part give `offset`: {to}; to \
             go to a place, give words of it as `find`.]"
        ))
    } else {
        (from > 0).then(|| format!("[This is the end of the page, from character {from} of {total}.]"))
    };
    Composed { text: out, part, cut }
}

/// Where the character `n` of `text` begins, in bytes; its length when it has no more than `n`.
fn byte_of(text: &str, n: usize) -> usize {
    text.char_indices().nth(n).map_or(text.len(), |(at, _)| at)
}

/// Where `words` stand in `text`, each as the number of characters before it. ASCII letters
/// match in either case.
#[must_use]
pub fn places(text: &str, words: &str) -> Vec<usize> {
    let words = collapse(words).to_ascii_lowercase();
    if words.is_empty() {
        return Vec::new();
    }
    let text = text.to_ascii_lowercase();
    let (mut counted, mut place) = (0, 0);
    let mut all = Vec::new();
    for (at, _) in text.match_indices(&words) {
        place += text.get(counted..at).unwrap_or_default().chars().count();
        counted = at;
        all.push(place);
    }
    all
}

/// Where to begin so that the character `place` of `text` is seen with what leads to it: at the
/// start of its line or of one shortly before.
#[must_use]
pub fn lead_to(text: &str, place: usize) -> usize {
    let at = byte_of(text, place);
    let mut start = at.saturating_sub(LEAD);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let before = text.get(start..at).unwrap_or_default();
    let skipped = if start == 0 { 0 } else { before.find('\n').map_or(0, |nl| nl + 1) };
    place - before.get(skipped..).unwrap_or_default().chars().count()
}

/// `text` cut to at most `max` bytes, at a line end within the last 2 KiB when there is one.
fn cut_text(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut at = max;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let head = text.get(..at).unwrap_or_default();
    match head.rfind('\n') {
        Some(nl) if at - nl < 2048 => head.get(..nl).unwrap_or(head),
        _ => head,
    }
}

/// "Links:" and each link `text` marks, numbered as in the text.
fn links_section(text: &str, links: &[String]) -> String {
    let mut out = String::new();
    for n in marks(text) {
        let Some(link) = n.checked_sub(1).and_then(|i| links.get(i)) else { continue };
        if out.is_empty() {
            out.push_str("\nLinks:\n");
        }
        if link.len() > MAX_LINK {
            out.push_str(&format!("[{n}] (an address of {} characters, left out)\n", link.len()));
        } else {
            out.push_str(&format!("[{n}] {link}\n"));
        }
    }
    out
}

/// The numbers of the `[n]` link marks in `text`.
fn marks(text: &str) -> BTreeSet<usize> {
    let mut all = BTreeSet::new();
    let mut rest = text;
    while let Some(open) = rest.find(" [") {
        rest = rest.get(open + 2..).unwrap_or_default();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty()
            && rest.get(digits.len()..).is_some_and(|r| r.starts_with(']'))
            && let Ok(n) = digits.parse::<usize>()
        {
            all.insert(n);
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url() -> Url {
        Url::parse("https://example.org/p").unwrap()
    }

    #[test]
    fn kinds_come_from_the_type_or_the_first_bytes() {
        assert_eq!(kind_of(Some("text/html; charset=utf-8"), b"x"), Kind::Html);
        assert_eq!(kind_of(Some("application/vnd.api+json"), b"{}"), Kind::Json);
        assert_eq!(kind_of(Some("text/plain"), b"<!DOCTYPE html><p>x"), Kind::Html);
        assert_eq!(kind_of(Some("text/markdown"), b"# x"), Kind::Text);
        assert_eq!(kind_of(None, b"  %PDF-1.7"), Kind::Pdf);
        assert_eq!(kind_of(None, b"[1,2]"), Kind::Json);
        assert_eq!(kind_of(Some("image/png"), b"\x89PNG"), Kind::Binary("image/png".into()));
        assert_eq!(kind_of(None, &[0xff, 0xd8, 0xff, 0x00, 0x9f]), Kind::Binary(String::new()));
    }

    #[test]
    fn charsets_come_from_the_header_then_the_page() {
        let latin = b"caf\xe9";
        assert_eq!(decode(latin, Some("text/plain; charset=ISO-8859-1"), false), "café");
        let page = b"<meta charset=\"windows-1252\"><p>caf\xe9";
        assert!(decode(page, Some("text/html"), true).ends_with("café"));
        assert_eq!(decode("ação".as_bytes(), None, false), "ação");
    }

    #[test]
    fn json_is_pretty_printed_and_pdfs_say_they_cannot_be_read() {
        let p = read(br#"{"a":[1,2]}"#, Some("application/json"), &url());
        assert_eq!(p.text, "{\n  \"a\": [\n    1,\n    2\n  ]\n}");
        let p = read(b"%PDF-1.4", Some("application/pdf"), &url());
        assert!(p.text.is_empty() && p.note.unwrap().contains("PDF"));
    }

    #[test]
    fn composing_cuts_the_text_and_keeps_only_the_links_it_marks() {
        let mut text = String::new();
        for i in 1..=50 {
            text.push_str(&format!("line {i} with a link [{i}]\n"));
        }
        let links: Vec<String> = (1..=50).map(|i| format!("https://example.org/{i}")).collect();
        let page = Page { kind: Kind::Html, title: "T".into(), text, links, note: None };
        let header = [("URL", "https://example.org/".into())];
        let Composed { text: out, part, cut } = compose(&header, &page, 0, 1300);
        assert!(cut);
        assert!(out.len() + part.as_ref().unwrap().len() <= 1300, "{}", out.len());
        assert!(out.starts_with("URL: https://example.org/\nTitle: T\n\nline 1 with a link [1]\n"), "{out}");
        let last = *marks(&out).last().unwrap();
        assert!(last > 3);
        assert!(out.ends_with(&format!("[{last}] https://example.org/{last}\n")), "{out}");
        let whole = compose(&[], &Page { text: "short [1]".into(), ..page }, 0, 100_000);
        assert!(!whole.cut && whole.part.is_none() && whole.text.ends_with("Links:\n[1] https://example.org/1\n"));
    }

    #[test]
    fn the_parts_of_a_page_make_the_whole_and_each_lists_its_own_links() {
        let text: String = (1..=300).map(|i| format!("ação {i} [{i}]\n")).collect();
        let links = (1..=300).map(|i| format!("https://example.org/{i}")).collect();
        let page = Page { kind: Kind::Html, title: "t".repeat(9000), text, links, note: None };
        let (mut from, mut read, mut parts) = (0, String::new(), 0);
        loop {
            let got = compose(&[], &page, from, 3000);
            let part = got.part.unwrap();
            assert!(got.text.len() + part.len() <= 3000, "{}", got.text.len());
            let (shown, listed) = got.text.split_once("\nLinks:\n").unwrap();
            let shown = shown.split_once("\n\n").unwrap().1;
            assert_eq!(listed.lines().count(), shown.trim_end().lines().count());
            read.push_str(shown);
            parts += 1;
            if !got.cut {
                assert!(part.contains("the end of the page"), "{part}");
                break;
            }
            from = part.split("`offset`: ").nth(1).unwrap().split(';').next().unwrap().parse().unwrap();
        }
        assert_eq!(read.trim_end(), page.text.trim_end());
        assert!(parts > 3);
    }

    #[test]
    fn words_are_found_and_shown_with_what_leads_to_them() {
        let text = format!("Início\n{}\n## Rate limits\nÉ de 5 por segundo.\nrate  LIMITS again", "x".repeat(900));
        let found = places(&text, " rate \n limits ");
        assert_eq!(found, [911], "blanks in the text count as they are");
        let from = lead_to(&text, found[0]);
        assert!(text.chars().skip(from).collect::<String>().starts_with("## Rate limits\n"));
        assert_eq!(lead_to(&text, 3), 0);
        let place = text.chars().count() - 5;
        assert!(text.chars().skip(lead_to(&text, place)).collect::<String>().starts_with("## Rate limits"));
        assert!(places(&text, " ").is_empty() && places(&text, "quota").is_empty());
    }
}
