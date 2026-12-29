//! The backends' answers as one list: which pages are the same, which answers are about the query, and their order.

use super::{Hit, Merged, Query};
use std::collections::HashMap;
use url::Url;

/// Reciprocal rank fusion's usual constant.
const RRF_K: f64 = 60.0;

/// What makes two URLs one page: the host without `www.`, no fragment, no tracking parameters,
/// no trailing slash, either scheme.
#[must_use]
pub fn canonical(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else { return raw.to_owned() };
    url.set_fragment(None);
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            !k.starts_with("utm_") && !matches!(k.as_str(), "gclid" | "fbclid" | "msclkid" | "ref_src" | "ref")
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/').to_owned();
    match url.query() {
        Some(q) => format!("{host}{port}{path}?{q}"),
        None => format!("{host}{port}{path}"),
    }
}

/// Words of the query that say what it is about: three letters or more, not filler or an
/// operator (`site:`, `-word`), lower case. Empty for a script without spaces between words.
pub(super) fn terms(query: &str) -> Vec<String> {
    const FILLER: &[&str] = &[
        "the", "and", "for", "with", "how", "what", "why", "when", "which", "who", "are", "does", "from", "into",
        "that", "this", "best", "using", "use", "can", "you", "not", "about", "site",
    ];
    if query.chars().any(is_cjk) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for word in query.split_whitespace() {
        let bare = word.strip_prefix('-').unwrap_or(word);
        if ["site:", "lang:", "after:", "before:", "filetype:"].iter().any(|p| bare.starts_with(p)) {
            continue;
        }
        if word.starts_with('-') && bare.chars().next().is_some_and(char::is_alphanumeric) {
            continue;
        }
        for piece in word.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            let piece = piece.to_lowercase();
            if piece.chars().count() >= 3 && !FILLER.contains(&piece.as_str()) && !out.contains(&piece) {
                out.push(piece);
            }
        }
    }
    out
}

/// Chinese, Japanese or Korean script.
fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ac00}'..='\u{d7af}'
    )
}

/// Whether `hits` look like they are about `query`: one of the first five holds a quarter of the
/// query's significant words (at most three are needed, so a long question is not held to a long
/// list). Nothing to judge counts as on topic.
pub(super) fn on_topic(query: &str, hits: &[Hit]) -> bool {
    let terms = terms(query);
    if terms.is_empty() || hits.is_empty() {
        return true;
    }
    let need = terms.len().min(12).div_ceil(4).max(1);
    hits.iter().take(5).any(|h| {
        let text = format!("{} {} {}", h.title, h.url, h.snippet).to_lowercase();
        terms.iter().filter(|t| text.contains(t.as_str())).count() >= need
    })
}

/// The backends' results as one list: reciprocal rank fusion, duplicates (by [`canonical`] URL)
/// joined, cut to the query's number. A result keeps the title and snippet of the backend that
/// ranked it best.
pub(super) fn merge(query: &Query, found: &[(&'static str, bool, Vec<Hit>)]) -> Vec<Merged> {
    let mut by_url: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<Merged> = Vec::new();
    for (name, general, hits) in found {
        let weight = match (*general, on_topic(&query.text, hits)) {
            (true, _) => 1.0,
            (false, true) => 0.6,
            (false, false) => continue,
        };
        for (rank, hit) in hits.iter().enumerate() {
            let score = weight / (RRF_K + rank as f64 + 1.0);
            let key = canonical(&hit.url);
            if let Some(m) = by_url.get(&key).and_then(|&i| merged.get_mut(i)) {
                m.score += score;
                if !m.from.contains(name) {
                    m.from.push(name);
                }
                if m.hit.snippet.chars().count() < hit.snippet.chars().count() {
                    m.hit.snippet.clone_from(&hit.snippet);
                }
            } else {
                by_url.insert(key, merged.len());
                merged.push(Merged { hit: hit.clone(), from: vec![name], score });
            }
        }
    }
    merged.sort_by(|a, b| b.score.total_cmp(&a.score));
    merged.truncate(query.max_results);
    merged
}
