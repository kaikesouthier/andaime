//! HTML to readable text: the title, then the page as markdown-ish text (headings with `#`,
//! paragraphs, lists, fenced code blocks, tables as `|` rows), with each link marked `[n]` and
//! listed by its absolute URL.
//!
//! What a reader would not see is left out: scripts, styles, templates, forms' inputs, `hidden`
//! elements, `display: none` inline styles, and elements the browser marked hidden
//! (`data-andaime-hidden`, set by `browse` from the computed style). When the page has a `main`
//! element with real text, only that is shown: menus and footers otherwise eat the budget.

use crate::dom::{Data, Dom, Id};
use std::collections::HashMap;
use url::Url;

/// The least text a `main` element must hold to be shown alone.
const MAIN_MIN_CHARS: usize = 200;
/// The most links listed.
pub const MAX_LINKS: usize = 300;

/// A page as text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rendered {
    pub title: String,
    pub text: String,
    /// Absolute `http(s)` URLs; the text marks link `n` (from 1) as `[n]`.
    pub links: Vec<String>,
    /// Only the page's `main` element is shown.
    pub main_only: bool,
    /// The page was nested too deeply to read whole: this is its start.
    pub partial: bool,
}

/// Renders `html`, resolving links against `base` (or the page's own `<base href>`).
#[must_use]
pub fn render_html(html: &str, base: &Url) -> Rendered {
    render_dom(&Dom::parse(html), base)
}

pub(crate) fn render_dom(dom: &Dom, base: &Url) -> Rendered {
    let title = dom
        .find(Dom::ROOT, |d, n| d.tag(n) == Some("title"))
        .map(|t| collapse(&dom.text(t)))
        .filter(|t| !t.is_empty())
        .or_else(|| dom.find(Dom::ROOT, |d, n| d.tag(n) == Some("h1")).map(|h| collapse(&dom.text(h))))
        .unwrap_or_default();
    let base = dom
        .find(Dom::ROOT, |d, n| d.tag(n) == Some("base") && d.attr(n, "href").is_some())
        .and_then(|b| dom.attr(b, "href"))
        .and_then(|href| base.join(href).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .unwrap_or_else(|| base.clone());
    let body = dom.find(Dom::ROOT, |d, n| d.tag(n) == Some("body")).unwrap_or(Dom::ROOT);
    let main = dom
        .find(body, |d, n| d.tag(n) == Some("main") || d.attr(n, "role") == Some("main"))
        .filter(|&m| !hidden(dom, m) && collapse(&dom.text(m)).chars().count() >= MAIN_MIN_CHARS);
    let mut w = Writer::new(&base);
    w.walk(dom, main.unwrap_or(body));
    Rendered { title, text: tidy(&w.out), links: w.links, main_only: main.is_some(), partial: dom.partial }
}

/// Whitespace runs as one space, invisible characters dropped, trimmed.
#[must_use]
pub fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
        } else if !invisible(c) {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out
}

/// Characters that show nothing: controls, zero-width marks, the soft hyphen, BOMs.
fn invisible(c: char) -> bool {
    c.is_control() || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{feff}')
}

/// Elements whose content is never shown.
fn skipped(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "head"
            | "svg"
            | "iframe"
            | "object"
            | "embed"
            | "canvas"
            | "select"
            | "datalist"
            | "input"
            | "textarea"
            | "audio"
            | "video"
            | "map"
    )
}

/// Whether an element is marked hidden in the markup.
fn hidden(dom: &Dom, id: Id) -> bool {
    if dom.attr(id, "hidden").is_some() || dom.attr(id, "data-andaime-hidden").is_some() {
        return true;
    }
    if dom.tag(id) == Some("dialog") && dom.attr(id, "open").is_none() {
        return true;
    }
    dom.attr(id, "style").is_some_and(|s| {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
        s.contains("display:none") || s.contains("visibility:hidden")
    })
}

/// How many newlines end a block: 2 leaves a blank line.
fn gap(tag: &str) -> Option<usize> {
    Some(match tag {
        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre" | "table" | "blockquote" | "figure" | "dl" | "hr"
        | "section" | "article" | "header" | "footer" | "main" | "aside" | "nav" | "form" | "details" => 2,
        "div" | "li" | "tr" | "dt" | "dd" | "figcaption" | "summary" | "address" | "fieldset" | "legend"
        | "caption" | "center" | "option" | "ul" | "ol" | "menu" => 1,
        _ => return None,
    })
}

enum Step {
    Enter(Id),
    /// Leaving an element: where its output began.
    Exit(Id, usize),
}

struct List {
    ordered: bool,
    next: u32,
}

struct Table {
    rows: u32,
    cells: u32,
    all_headers: bool,
}

struct Writer<'a> {
    out: String,
    /// Whitespace seen since the last thing written.
    space: bool,
    pre: u32,
    /// Inside a table cell: blocks become spaces.
    cell: u32,
    quote: u32,
    lists: Vec<List>,
    tables: Vec<Table>,
    links: Vec<String>,
    numbers: HashMap<String, usize>,
    base: &'a Url,
}

impl<'a> Writer<'a> {
    fn new(base: &'a Url) -> Self {
        Self {
            out: String::new(),
            space: false,
            pre: 0,
            cell: 0,
            quote: 0,
            lists: Vec::new(),
            tables: Vec::new(),
            links: Vec::new(),
            numbers: HashMap::new(),
            base,
        }
    }

    fn walk(&mut self, dom: &Dom, root: Id) {
        let mut stack = vec![Step::Enter(root)];
        while let Some(step) = stack.pop() {
            match step {
                Step::Enter(id) => match dom.data(id) {
                    Some(Data::Text(t)) => self.text(t),
                    Some(Data::Element { .. }) => {
                        let tag = dom.tag(id).unwrap_or_default();
                        if skipped(tag) || hidden(dom, id) {
                            continue;
                        }
                        self.open(dom, id, tag);
                        stack.push(Step::Exit(id, self.out.len()));
                        stack.extend(dom.children(id).iter().rev().map(|&c| Step::Enter(c)));
                    }
                    Some(Data::Document) => stack.extend(dom.children(id).iter().rev().map(|&c| Step::Enter(c))),
                    Some(Data::Other) | None => {}
                },
                Step::Exit(id, start) => self.close(dom, id, start),
            }
        }
    }

    fn at_line_start(&self) -> bool {
        self.out.is_empty() || self.out.ends_with('\n')
    }

    /// The quote marks and list indent of a new line.
    fn prefix(&mut self) {
        for _ in 0..self.quote {
            self.out.push_str("> ");
        }
        for _ in 0..self.lists.len() {
            self.out.push_str("  ");
        }
    }

    fn text(&mut self, text: &str) {
        if self.pre > 0 {
            self.out.push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
            return;
        }
        for c in text.chars() {
            if c.is_whitespace() {
                self.space = true;
            } else if !invisible(c) {
                if self.at_line_start() {
                    self.prefix();
                } else if self.space && !self.out.ends_with(' ') {
                    self.out.push(' ');
                }
                self.space = false;
                self.out.push(c);
            }
        }
    }

    /// Markup that opens something: it takes the pending space before it.
    fn mark(&mut self, s: &str) {
        if self.at_line_start() {
            self.prefix();
        } else if self.space && !self.out.ends_with(' ') {
            self.out.push(' ');
        }
        self.space = false;
        self.out.push_str(s);
    }

    /// Ends a block with `n` newlines (at most one blank line). In a table cell, a space.
    fn block(&mut self, n: usize) {
        if self.cell > 0 {
            self.space = true;
            return;
        }
        while self.out.ends_with(' ') {
            self.out.pop();
        }
        self.space = false;
        if self.out.is_empty() {
            return;
        }
        let have = self.out.chars().rev().take_while(|&c| c == '\n').count();
        for _ in have..n {
            self.out.push('\n');
        }
    }

    fn open(&mut self, dom: &Dom, id: Id, tag: &str) {
        if let Some(n) = gap(tag) {
            self.block(n);
        }
        match tag {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if self.cell == 0 => {
                let level = tag.get(1..).and_then(|l| l.parse::<usize>().ok()).unwrap_or(1);
                self.mark(&format!("{} ", "#".repeat(level)));
            }
            "br" => self.block(1),
            "hr" if self.cell == 0 => {
                self.mark("---");
                self.block(2);
            }
            "pre" if self.cell == 0 => {
                self.mark("```");
                self.out.push('\n');
                self.pre += 1;
            }
            "code" | "kbd" | "samp" if self.pre == 0 => self.mark("`"),
            "blockquote" if self.cell == 0 => self.quote += 1,
            "ul" | "ol" | "menu" => {
                let start = dom.attr(id, "start").and_then(|s| s.trim().parse().ok()).unwrap_or(1);
                self.lists.push(List { ordered: tag == "ol", next: start });
            }
            "li" => {
                let marker = match self.lists.last_mut() {
                    Some(List { ordered: true, next }) => {
                        let m = format!("{next}. ");
                        *next = next.saturating_add(1);
                        m
                    }
                    _ => "- ".to_owned(),
                };
                if self.cell > 0 || !self.at_line_start() {
                    self.mark(&marker);
                } else {
                    for _ in 0..self.quote {
                        self.out.push_str("> ");
                    }
                    for _ in 1..self.lists.len() {
                        self.out.push_str("  ");
                    }
                    self.out.push_str(&marker);
                }
            }
            "table" if self.cell == 0 => self.tables.push(Table { rows: 0, cells: 0, all_headers: true }),
            "tr" if self.cell == 0 => {
                if let Some(t) = self.tables.last_mut() {
                    t.cells = 0;
                    t.all_headers = true;
                }
            }
            "td" | "th" => {
                if self.cell == 0
                    && let Some(t) = self.tables.last_mut()
                {
                    let first = t.cells == 0;
                    t.cells += 1;
                    t.all_headers &= tag == "th";
                    if first {
                        self.mark("| ");
                    } else {
                        while self.out.ends_with(' ') {
                            self.out.pop();
                        }
                        self.out.push_str(" | ");
                    }
                    self.space = false;
                }
                self.cell += 1;
            }
            "img" => {
                let alt = collapse(dom.attr(id, "alt").unwrap_or_default());
                if alt.chars().count() >= 3 {
                    self.mark(&format!("[image: {alt}]"));
                }
            }
            _ => {}
        }
    }

    fn close(&mut self, dom: &Dom, id: Id, start: usize) {
        let tag = dom.tag(id).unwrap_or_default();
        match tag {
            "pre" if self.pre > 0 && self.cell == 0 => {
                self.pre -= 1;
                if !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
                self.out.push_str("```");
            }
            "code" | "kbd" | "samp" if self.pre == 0 => {
                // Trailing whitespace of the code goes after its closing mark.
                self.out.push('`');
            }
            "a" => {
                if self.out.len() > start
                    && let Some(url) = dom.attr(id, "href").and_then(|h| self.link(h))
                {
                    let n = self.number(url);
                    self.out.push_str(&format!(" [{n}]"));
                }
            }
            "blockquote" if self.cell == 0 => self.quote = self.quote.saturating_sub(1),
            "ul" | "ol" | "menu" => {
                self.lists.pop();
            }
            "td" | "th" => self.cell = self.cell.saturating_sub(1),
            "tr" if self.cell == 0 => {
                let row = self.tables.last_mut().map(|t| {
                    let header = t.rows == 0 && t.all_headers;
                    if t.cells > 0 {
                        t.rows += 1;
                    }
                    (t.cells, header)
                });
                if let Some((cells, header)) = row.filter(|(cells, _)| *cells > 0) {
                    while self.out.ends_with(' ') {
                        self.out.pop();
                    }
                    self.out.push_str(" |");
                    if header {
                        self.out.push('\n');
                        self.prefix();
                        self.out.push('|');
                        for _ in 0..cells {
                            self.out.push_str(" --- |");
                        }
                    }
                }
            }
            "table" if self.cell == 0 => {
                self.tables.pop();
            }
            _ => {}
        }
        if let Some(n) = gap(tag) {
            self.block(n);
        }
    }

    /// The absolute URL an `href` leads to, if it is a web page other than this one.
    fn link(&self, href: &str) -> Option<String> {
        let href = href.trim();
        if href.is_empty() || href.starts_with('#') {
            return None;
        }
        let url = self.base.join(href).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let mut same = url.clone();
        same.set_fragment(None);
        let mut page = self.base.clone();
        page.set_fragment(None);
        if same == page && url.fragment().is_some() {
            return None;
        }
        Some(url.to_string())
    }

    /// The link's number, from 1: the same URL keeps its number.
    fn number(&mut self, url: String) -> usize {
        if let Some(&n) = self.numbers.get(&url) {
            return n;
        }
        if self.links.len() >= MAX_LINKS {
            return 0;
        }
        self.links.push(url.clone());
        let n = self.links.len();
        self.numbers.insert(url, n);
        n
    }
}

/// Lines without trailing spaces, at most one blank line in a row, no blank start or end.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line == ">" {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(line);
    }
    // A link over the cap got number 0: drop its mark.
    out.replace(" [0]", "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://docs.example.org/guide/start.html").unwrap()
    }

    #[test]
    fn whitespace_is_collapsed_and_invisible_characters_dropped() {
        assert_eq!(collapse("  a \n\t b\u{200b}c\u{ad}  "), "a bc");
    }

    #[test]
    fn links_are_numbered_once_and_resolved() {
        let r = render_html(
            r##"<p>See <a href="../api/">the API</a>, <a href="https://x.org/a#b">x</a> and
            <a href="../api/">again</a>. <a href="#top">Top</a> <a href="mailto:a@b">mail</a>
            <a href="javascript:void(0)">js</a> <a href="/img"></a></p>"##,
            &base(),
        );
        assert_eq!(r.links, ["https://docs.example.org/api/", "https://x.org/a#b"]);
        assert_eq!(r.text, "See the API [1], x [2] and again [1]. Top mail js");
    }

    #[test]
    fn a_base_element_changes_where_links_lead() {
        let r = render_html(r#"<head><base href="https://cdn.example.net/v2/"></head><a href="p">p</a>"#, &base());
        assert_eq!(r.links, ["https://cdn.example.net/v2/p"]);
    }

    #[test]
    fn hidden_things_are_left_out() {
        let r = render_html(
            r#"<p>shown</p><p hidden>a</p><div style="display: none">b</div><script>c</script><style>d</style>
            <noscript>e</noscript><template>f</template><p data-andaime-hidden>g</p><dialog>h</dialog>
            <select><option>i</option></select><input value="j"><svg><text>k</text></svg>"#,
            &base(),
        );
        assert_eq!(r.text, "shown");
    }

    #[test]
    fn main_content_is_preferred_when_it_holds_text() {
        let long = "word ".repeat(60);
        let html = format!("<nav>Menu</nav><main><h1>Title</h1><p>{long}</p></main><footer>Foot</footer>");
        let r = render_html(&html, &base());
        assert!(r.main_only);
        assert!(r.text.starts_with("# Title") && !r.text.contains("Menu") && !r.text.contains("Foot"));
        let r = render_html("<nav>Menu</nav><main><p>short</p></main>", &base());
        assert!(!r.main_only);
        assert!(r.text.contains("Menu"));
    }

    #[test]
    fn the_title_falls_back_to_the_first_heading() {
        assert_eq!(render_html("<title> A\n page </title><h1>H</h1>", &base()).title, "A page");
        assert_eq!(render_html("<h1>The <b>heading</b></h1>", &base()).title, "The heading");
    }
}
