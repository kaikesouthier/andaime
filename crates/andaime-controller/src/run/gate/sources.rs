//! Whether a change says where it has its facts from: a list whose lines name pages of the web.
//!
//! Who judges such a change has to open some of them. Seen live: three auditors in a row said from memory
//! what a maker's pages hold, which hold nothing of it; and a table passed whose rows named the right pages
//! and said something else than they do. Seen live as well: a table was filled from another list after its
//! maker's page had failed to open, and every row named that page.

use std::collections::HashSet;

/// So many added lines of one file name a page before it counts as a list with its sources.
const LINES: usize = 5;
/// The files that are written to be read, not run.
const LISTS: [&str; 8] = ["csv", "tsv", "md", "txt", "json", "jsonl", "yaml", "yml"];
/// Addresses that are no source of anything.
const NO_SOURCE: [&str; 5] = ["localhost", "127.", "0.0.0.0", "[::1]", "example."];
/// So many pages that nobody opened are named to the auditor.
const SHOWN: usize = 8;

/// What the auditor of such a change is asked beside the rest.
pub(super) const QUESTION: &str = "## Its sources\n\nThis change names pages of the web as the sources of what it says. \
     Open three of them with `web_fetch`, from the start, the middle and the end of the list (`find` shows the place on a \
     long page), and compare every value that the line takes from there. A line that says something else than its page is \
     a reason to send the change back: name the line, what it says and what the page says, and whether others are wrong in \
     the same way. Where lines say that no page has the answer, look for one of those too. Say nothing about a page that \
     you did not open.\n\n";

/// What the auditor is asked when `unopened`, pages the change names as its sources, never gave a page to any agent
/// of a project whose every request is written down. `None` if there are none.
pub(super) fn never_opened(unopened: &[String]) -> Option<String> {
    let shown: Vec<String> = unopened.iter().take(SHOWN).map(|page| format!("- {page}\n")).collect();
    let more = match unopened.len().saturating_sub(shown.len()) {
        0 => String::new(),
        n => format!("- and {n} more\n"),
    };
    (!shown.is_empty()).then(|| {
        format!(
            "## Pages nobody opened\n\nEvery page this project asks for is written down. By that record these, which the \
             change names as sources, never gave anybody a page:\n\n{}{more}\nSo nothing was taken from there. A line \
             that says a value comes from such a page is a reason to send the change back, however right the value \
             looks: name the page, and say that the value has to come from a page that was read, or be left open. A line \
             that only says that the page could not be read is fine.\n\n",
            shown.concat()
        )
    })
}

/// Whether the file at `path` is a table or other data, whose lines may name their sources. A text links to many
/// a page without taking anything from there.
pub(super) fn is_data(path: &str) -> bool {
    list_of(path).is_some_and(|kind| !matches!(kind, "md" | "txt"))
}

/// The pages that lines of `now` name and none of `before` did, each once, in their order.
pub(super) fn new_pages(before: &str, now: &str) -> Vec<String> {
    let mut seen: HashSet<&str> = before.lines().flat_map(pages_in).collect();
    now.lines().flat_map(pages_in).filter(|page| seen.insert(page)).map(str::to_owned).collect()
}

/// The addresses in `line`, each up to where the text or the field goes on.
fn pages_in(line: &str) -> impl Iterator<Item = &str> {
    let begins = line.match_indices("http").map(|(at, _)| at);
    begins.filter_map(|at| {
        let from = line.get(at..)?;
        let host = from.strip_prefix("https://").or_else(|| from.strip_prefix("http://"))?;
        let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '|' | '`' | '\\');
        let page = from.split(ends).next()?.trim_end_matches(['.', ',', ';', ':']);
        // Several in one field stand with a separator between them.
        let page = page.split(";http").next()?.split(",http").next()?;
        (!host.is_empty() && !NO_SOURCE.iter().any(|own| host.starts_with(own))).then_some(page)
    })
}

/// Whether `patch` adds a list whose lines name pages of the web as their sources.
pub(super) fn named(patch: &str) -> bool {
    let (mut kind, mut lines, mut first) = (None, 0, false);
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            (kind, lines, first) = (list_of(path.trim()), 0, true);
        } else if let Some(kind) = kind.filter(|_| line.starts_with('+')) {
            // Of a long table only the start is shown, and the lines there may have no source.
            let head = std::mem::take(&mut first) && kind.ends_with("sv") && {
                let head = line.to_lowercase();
                head.contains("source") || head.contains("url")
            };
            lines += usize::from(names_a_page(line));
            if head || lines == LINES {
                return true;
            }
        }
    }
    false
}

/// The kind of list or text that the file at `path` is, if it is one. What a package manager writes names
/// pages too, and nobody took a fact from there.
fn list_of(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let (_, kind) = name.rsplit_once('.')?;
    (LISTS.contains(&kind) && !name.contains("lock") && name != "package.json").then_some(kind)
}

fn names_a_page(line: &str) -> bool {
    ["https://", "http://"]
        .iter()
        .flat_map(|scheme| line.split(scheme).skip(1))
        .any(|rest| !NO_SOURCE.iter().any(|own| rest.starts_with(own)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adds(path: &str, line: &str, times: usize) -> String {
        format!("diff --git a/{path} b/{path}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n{}", line.repeat(times))
    }

    #[test]
    fn a_list_names_its_sources_and_code_does_not() {
        let row = "+CVE-2026-1\t9.0.0\t9.0.121\thttps://tomcat.apache.org/security-9.html\n";
        assert!(named(&adds("products/tomcat/fixed.tsv", row, 5)));
        assert!(!named(&adds("products/tomcat/fixed.tsv", row, 4)), "a link or two is no list");
        assert!(!named(&adds("products/tomcat/fixed.tsv", &row.replacen('+', "-", 1), 9)), "they are taken out");
        assert!(!named(&adds("src/links.ts", row, 9)));
        let head = "+cve\tintroduced\tfixed\tsource_url\n+CVE-2011-1\t0\tunknown\t\n";
        assert!(named(&adds("products/jenkins/fixed.tsv", head, 1)), "its first lines have none, and the rest is cut");
        assert!(!named(&adds("products/jenkins/versions.tsv", "+version\n+2.1\n", 1)));
        let two = adds("a.md", row, 3) + "\n" + &adds("b.md", row, 3);
        assert!(!named(&two), "each file for itself");
    }

    #[test]
    fn the_pages_a_table_names_anew_are_told_apart() {
        let row = |page: &str| format!("CVE-2026-1\t9.0\t9.1\t{page}\tquote\n");
        let before = row("https://a.org/old");
        let now =
            [&before, &row("https://a.org/new#x"), &row("https://a.org/new#x"), &row("http://b.org/1;http://b.org/2")];
        let pages = new_pages(&before, &now.map(String::as_str).concat());
        assert_eq!(pages, ["https://a.org/new#x", "http://b.org/1", "http://b.org/2"]);
        let json = r#"{"from": "https://c.org/a", "own": "http://localhost:80/x", "say": "see https://c.org/b."}"#;
        assert_eq!(new_pages("", json), ["https://c.org/a", "https://c.org/b"]);
        assert!(is_data("products/a/fixed.tsv") && is_data("a.json"));
        assert!(!is_data("README.md") && !is_data("package-lock.json") && !is_data("src/a.rs"));
    }

    #[test]
    fn the_auditor_hears_of_a_few_pages_and_how_many_there_are() {
        assert_eq!(never_opened(&[]), None);
        let pages: Vec<String> = (0..11).map(|n| format!("https://a.org/{n}")).collect();
        let told = never_opened(&pages).unwrap();
        assert!(told.contains("- https://a.org/7\n- and 3 more\n") && !told.contains("a.org/8"), "{told}");
        assert!(!never_opened(&pages[..8]).unwrap().contains("more"));
    }

    #[test]
    fn what_a_machine_wrote_and_addresses_of_ones_own_are_no_sources() {
        let resolved = "+      \"resolved\": \"https://registry.npmjs.org/a/-/a-1.0.0.tgz\",\n";
        for file in ["package-lock.json", "panel/pnpm-lock.yaml", "package.json"] {
            assert!(!named(&adds(file, resolved, 50)), "{file}");
        }
        assert!(!named(&adds("README.md", "+Open http://localhost:8080 or http://example.com/a\n", 9)));
        assert!(named(&adds("README.md", "+From http://localhost:8080 as https://nginx.org/a says\n", 9)));
    }
}
