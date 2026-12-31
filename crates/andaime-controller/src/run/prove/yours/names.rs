//! The pages and documents that words name: those of an outcome, and those of its owner.

use andaime_store::OutcomeData;

/// The letters a word keeps at least when its ending goes.
const STEM: usize = 4;
/// The documents people name without an ending.
const DOCUMENTS: [&str; 6] = ["README", "CHANGELOG", "CONTRIBUTING", "INSTALL", "LICENSE", "MANUAL"];
const FIRST_PAGE: [&str; 5] = ["home", "homepage", "landing", "front page", "start page"];

/// The pages of `pages` that an outcome is about, in the order it names them.
pub(super) fn about(data: &OutcomeData, pages: &[String]) -> Vec<String> {
    named(&all_words(data), pages)
}

/// All that an outcome says, and its steps.
fn all_words(data: &OutcomeData) -> String {
    let steps = data.steps.iter().flat_map(|s| s.names.iter().chain([&s.says]));
    let text: Vec<&str> = [&data.says].into_iter().chain(steps).map(String::as_str).collect();
    text.join("\n")
}

/// The documents that an outcome speaks of, each once: `README`, or a name that ends with `.md`.
pub(super) fn documents(data: &OutcomeData) -> Vec<String> {
    let text = all_words(data);
    let words = text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-' | '/'));
    let mut found: Vec<String> = Vec::new();
    for word in words.map(|w| w.trim_matches(['.', '/', '-'])) {
        let is_one = DOCUMENTS.contains(&word) || word.strip_suffix(".md").is_some_and(|name| !name.is_empty());
        if is_one && !found.iter().any(|there| is_called(word, there) || is_called(there, word)) {
            found.push(word.to_owned());
        }
    }
    found
}

/// Whether `file` is the document people call `name`, wherever it lies: `docs/README.md` for `README`.
pub(super) fn is_called(file: &str, name: &str) -> bool {
    let last = |path: &str| path.rsplit('/').next().unwrap_or_default().to_lowercase();
    let (file, name) = (last(file), last(name));
    file == name || file.split('.').next() == Some(name.as_str())
}

/// The pages of `pages` that `text` names, by their address or the words in it, in that order. A word
/// that no page is called by stands for the pages below it: "dashboard" for `/dashboard/servers`.
///
/// Who writes one address means addresses. Seen live: "on the site (/en/machines/) the notes about the port, the
/// prices" was work on four pages, among them `/about`.
pub(super) fn named(text: &str, pages: &[String]) -> Vec<String> {
    let addressed = addressed(text, pages);
    if addressed.iter().any(|page| page != "/") {
        return addressed;
    }
    let words = plain_words(text);
    let place = |name: &str| {
        let name = plain_words(name);
        (!name.is_empty()).then(|| words.windows(name.len()).position(|w| w == name)).flatten()
    };
    let last = |page: &str| page.rsplit('/').next().map(plain_words).unwrap_or_default();
    let mut found: Vec<(usize, &String)> = Vec::new();
    for page in pages {
        let at = if page == "/" {
            let sign = |c: char| !c.is_alphanumeric() && c != '/';
            let first = FIRST_PAGE.iter().filter_map(|name| place(name)).min();
            first.or_else(|| text.split_whitespace().position(|word| word.trim_matches(sign) == "/"))
        } else {
            let parts: Vec<&str> = page.split('/').filter(|p| !p.is_empty()).collect();
            let below = |part: &&str| !pages.iter().any(|other| last(other) == plain_words(part));
            let own = parts.last().into_iter().copied();
            own.chain(parts.iter().copied().filter(below)).filter_map(place).min()
        };
        found.extend(at.map(|at| (at, page)));
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, page)| page.clone()).collect()
}

/// The pages of `pages` whose address stands in `text`, in that order, also below a language: `/en/blog/` is `/blog`.
fn addressed(text: &str, pages: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');
        let address = if word == "/" { word } else { word.trim_end_matches('/') };
        if !address.starts_with('/') {
            continue;
        }
        let bare = address.get(3..).filter(|rest| rest.starts_with('/')).unwrap_or(address);
        let page = pages.iter().find(|page| *page == address).or_else(|| pages.iter().find(|page| *page == bare));
        found.extend(page.filter(|page| !found.contains(page)).cloned());
    }
    found
}

/// The words of `text` in small letters, each without its ending: one page of prices is called "price",
/// "prices" and "pricing".
fn plain_words(text: &str) -> Vec<String> {
    let words = text.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().any(char::is_alphabetic));
    let plain = |word: &str| {
        let word = word.to_lowercase();
        let one = word.strip_suffix('s').unwrap_or(&word);
        let stem = one.strip_suffix("ing").or_else(|| one.strip_suffix('e'));
        stem.filter(|stem| stem.chars().count() >= STEM).unwrap_or(one).to_owned()
    };
    words.map(plain).collect()
}
