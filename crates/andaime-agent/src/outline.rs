//! What stands for a file that a request had no more room for: the lines that say what is in it,
//! with their numbers.
//!
//! An agent that works with more files than its route passes on whole loses the ones it read first,
//! asks for them again, and loses the next ones with that. Mostly it only wants to know what a file
//! holds and where. The outline tells that in a tenth of the size, and the lines to ask for.
//!
//! It goes by how definitions and headings start in the usual languages, not by a parser for each:
//! a line it misses costs a read.

use std::path::Path;

/// The most bytes of an outline, and of one of its lines.
const MOST: usize = 1_200;
const LINE: usize = 110;
/// A file's outline takes at most this part of it.
const PART: usize = 5;
/// How the outline of a file starts.
pub(crate) const START: &str = "[andaime] To keep the request short, ";
/// What may stand before the word that says what a line defines.
const BEFORE: [&str; 13] = [
    "pub",
    "export",
    "default",
    "async",
    "static",
    "public",
    "private",
    "protected",
    "abstract",
    "final",
    "unsafe",
    "declare",
    "override",
];
/// The words that start a definition.
const DEFINES: [&str; 17] = [
    "def",
    "class",
    "fn",
    "function",
    "func",
    "struct",
    "enum",
    "trait",
    "impl",
    "interface",
    "type",
    "mod",
    "module",
    "macro_rules!",
    "namespace",
    "object",
    "record",
];
/// Those that do only at the start of a line: further in, they are details.
const DEFINES_AT_THE_START: [&str; 5] = ["const", "let", "var", "val", "create"];

/// The outline of the file `path`, of which `shown` is what `read` showed: lines with their numbers.
/// `None` when nothing in it tells what it holds.
pub(crate) fn of(path: &str, shown: &str) -> Option<String> {
    let kind = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    let found: Vec<(usize, &str, &str)> = shown
        .lines()
        .filter_map(|line| {
            let (number, text) = line.split_once('\t')?;
            number.trim().parse::<u64>().ok()?;
            let deep = text.len() - text.trim_start().len();
            tells(&kind, deep == 0, text.trim()).then_some((deep, number.trim(), text.trim_end()))
        })
        .collect();
    let most = MOST.min(shown.len() / PART);
    let mut depths: Vec<usize> = found.iter().map(|(deep, ..)| *deep).collect();
    depths.sort_unstable();
    depths.dedup();
    // As deep as there is room for, the outermost at least.
    let lines_to = |depth: usize| {
        let lines = found.iter().filter(move |(deep, ..)| *deep <= depth);
        lines.map(|(_, number, text)| format!("\n{number}\t{}", start_of(text)))
    };
    let depth =
        depths.iter().rev().find(|d| lines_to(**d).map(|l| l.len()).sum::<usize>() <= most).or(depths.first())?;
    let mut lines = String::new();
    let mut more = 0_usize;
    for line in lines_to(*depth) {
        if lines.len() + line.len() > most {
            more += 1;
        } else {
            lines += &line;
        }
    }
    if lines.is_empty() {
        return None;
    }
    let more = if more > 0 { format!("\n({more} more)") } else { String::new() };
    Some(format!(
        "{START}only what {path} defines is left here:{lines}{more}\nIf that is not enough, read the lines you need, \
         not all of it."
    ))
}

/// Whether a line of a file of `kind` tells what is in it.
fn tells(kind: &str, at_the_start: bool, text: &str) -> bool {
    match kind {
        "md" | "mdx" => return at_the_start && text.starts_with('#'),
        "css" | "scss" | "less" => return text.ends_with('{'),
        "toml" | "ini" | "cfg" => return at_the_start && text.starts_with('['),
        "yml" | "yaml" => return at_the_start && !text.starts_with(['#', '-']) && text.contains(':'),
        "html" | "htm" => {
            return [
                "<h1", "<h2", "<h3", "<section", "<main", "<header", "<footer", "<nav", "<form", "<script", "<style",
            ]
            .iter()
            .any(|tag| text.starts_with(tag));
        }
        "sh" | "bash" => return at_the_start && text.contains("()"),
        _ => {}
    }
    let word = |w: &str| w.split('(').next().unwrap_or_default().to_ascii_lowercase();
    let Some(first) = text.split_whitespace().map(word).find(|w| !BEFORE.contains(&w.as_str())) else { return false };
    DEFINES.contains(&first.as_str()) || (at_the_start && DEFINES_AT_THE_START.contains(&first.as_str()))
}

/// The start of a long line.
fn start_of(line: &str) -> &str {
    let mut end = LINE.min(line.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line.get(..end).unwrap_or(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` as `read` shows it.
    fn shown(text: &str) -> String {
        text.lines().enumerate().map(|(n, line)| format!("{:>6}\t{line}\n", n + 1)).collect()
    }

    fn padded(text: &str) -> String {
        shown(&format!("{text}\n{}", "    filler = 1\n".repeat(400)))
    }

    #[test]
    fn a_file_leaves_what_it_defines_with_the_lines() {
        let python = "import os\nLIMIT = 3\n\nclass Store:\n    \"\"\"Keeps tickets.\"\"\"\n    def add(self, title: str) -> int:\n        definitely = 1\n\nasync def main() -> None:\n    pass";
        let outline = of("core/store.py", &padded(python)).unwrap();
        for line in
            ["\n4\tclass Store:", "\n6\t    def add(self, title: str) -> int:", "\n9\tasync def main() -> None:"]
        {
            assert!(outline.contains(line), "{outline}");
        }
        assert!(!outline.contains("definitely") && !outline.contains("import"), "{outline}");
        assert!(outline.starts_with(START) && outline.contains("core/store.py"), "{outline}");

        let rust = "use a::b;\npub(crate) fn fit(x: u8) -> u8 {\n    let y = x;\n}\nimpl Store {\n    pub async fn get() {}\n}";
        let outline = of("src/a.rs", &padded(rust)).unwrap();
        assert!(outline.contains("fn fit") && outline.contains("impl Store") && outline.contains("async fn get"));
        assert!(!outline.contains("let y"), "{outline}");

        let route = "import x from 'y';\nexport const dynamic = 'force';\nexport async function POST(request: Request) {\n  const body = 1;\n}";
        let outline = of("app/route.ts", &padded(route)).unwrap();
        assert!(outline.contains("const dynamic") && outline.contains("function POST") && !outline.contains("body"));
    }

    #[test]
    fn other_kinds_of_files_have_headings_of_their_own() {
        let has = |path: &str, text: &str, line: &str| {
            let outline = of(path, &padded(text)).unwrap_or_default();
            assert!(outline.contains(line), "{path}: {outline}");
        };
        has("README.md", "# Shop\ntext\n## Start", "\n3\t## Start");
        has("a.css", ".card {\n  color: red;\n}", "\n1\t.card {");
        has("Cargo.toml", "[package]\nname = 1", "\n1\t[package]");
        has("ci.sh", "set -e\nrun() {\n  ls\n}", "\n2\trun() {");
        has("index.html", "<main>\n  <h1>Hi</h1>", "\n2\t  <h1>Hi</h1>");
        has("001.sql", "CREATE TABLE tickets (\n  id INTEGER\n);", "\n1\tCREATE TABLE tickets (");
        assert_eq!(of("data.csv", &padded("a,b\n1,2")), None);
        assert_eq!(of("a.py", "no numbers here"), None);
    }

    #[test]
    fn an_outline_is_short_and_leaves_the_details_out_first() {
        let methods: String = (0..60).map(|n| format!("class C{n}:\n    def m(self): {}\n", "é".repeat(90))).collect();
        let outline = of("a.py", &padded(&methods)).unwrap();
        assert!(outline.len() < MOST + 250, "{}", outline.len());
        assert!(outline.contains("class C40:") && !outline.contains("def m"), "{outline}");
        let long: String = (0..90).map(|n| format!("def f{n}(): {}\n", "é".repeat(90))).collect();
        let outline = of("a.py", &shown(&long)).unwrap();
        assert!(outline.len() < MOST + 250 && outline.contains(" more)"), "{outline}");
    }
}
