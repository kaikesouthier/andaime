//! Whether two titles mean the same work, and whether a title is work at all.

/// Whether a task packet is bookkeeping *about* other tasks rather than work on the project:
/// withdrawal records, supersession fragments/folds, canonical-owner memos, retirement
/// packets, no-op records or per-task paperwork guards. General across projects: it matches the
/// task-graph record-keeping vocabulary, not any project's names, files or live task ids.
/// Legitimate documentation, research and tests for the product are not matched.
pub(crate) fn bookkeeping_marker(title: &str, description: &str) -> Option<&'static str> {
    const MARKERS: [(&str, &str); 18] = [
        ("withdrawal record", "withdrawal record"),
        ("withdrawn-task", "withdrawn-task record"),
        ("withdrawn task", "withdrawn-task record"),
        ("withdrawn duplicate", "withdrawn duplicate record"),
        ("withdrawn packet", "withdrawn packet paperwork"),
        ("withdrawn-packet", "withdrawn packet paperwork"),
        ("supersession fragment", "supersession fragment"),
        ("supersession record", "supersession record"),
        ("supersession fold", "supersession fold"),
        ("supersession packet", "supersession packet"),
        ("supersession registry", "supersession registry"),
        ("retirement paperwork", "retirement paperwork"),
        ("retirement packet", "retirement packet"),
        ("no-op record", "no-op record"),
        ("cancellation manifest", "cancellation manifest"),
        ("canonical owner", "canonical-owner memo"),
        ("single owner of", "canonical-owner confirmation"),
        ("own-file stdlib", "per-task paperwork guard"),
    ];
    let title_norm = normalize_title(title);
    let text = format!("{title_norm} {}", description.to_ascii_lowercase());
    for (needle, label) in MARKERS {
        if text.contains(needle) {
            return Some(label);
        }
    }
    if title_norm.starts_with("retire t-") {
        return Some("retirement packet");
    }
    None
}

/// Whether a task only looks whether the lint or the checks are clean, which the gate's checks
/// say on every merge: its title sets out to verify that, and it writes nothing but a note, or
/// says itself that it records the outcome. A task that fixes something, or that writes the test,
/// is not matched.
pub(crate) fn only_rechecks(title: &str, files: &[String]) -> bool {
    let title = title.to_lowercase();
    let words: Vec<&str> = title
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    if !words.first().is_some_and(|w| matches!(*w, "verify" | "confirm" | "check" | "re-verify" | "recheck")) {
        return false;
    }
    let says_clean = words.iter().any(|w| w.ends_with("-clean") || w.ends_with("-green"))
        || words.windows(2).any(|w| {
            matches!(w, [before, "clean" | "green"]
                if matches!(*before, "is" | "are" | "stays" | "runs" | "fully" | "lint" | "baseline" | "ci"))
        });
    let records = words.iter().position(|w| *w == "record").is_some_and(|at| {
        words.iter().skip(at + 1).take(3).any(|w| matches!(*w, "evidence" | "result" | "results" | "outcome"))
    });
    let note = |f: &String| f.starts_with("docs/") || f.ends_with(".md") || f.ends_with(".txt");
    says_clean && (records || files.iter().all(note))
}

/// A title normalized for duplicate comparison: trimmed, case-folded and single-spaced.
pub(crate) fn normalize_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for word in title.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for ch in word.chars() {
            out.extend(ch.to_lowercase());
        }
    }
    out
}

/// A title normalized for duplicate comparison including punctuation variants: lowercase,
/// alphanumeric characters kept, every other run collapsed to one space, trimmed.
pub(crate) fn canonical_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut gap = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.extend(ch.to_lowercase());
        } else {
            gap = true;
        }
    }
    out
}

/// A sorted, lowercase alphanumeric token signature for title dedup beyond punctuation.
fn title_tokens(title: &str) -> String {
    let mut toks: Vec<String> =
        title.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_ascii_lowercase).collect();
    toks.sort();
    toks.dedup();
    toks.join(" ")
}

pub(super) fn title_duplicate(a: &str, b: &str) -> bool {
    let ca = canonical_title(a);
    let ca = if ca.is_empty() { normalize_title(a) } else { ca };
    let cb = canonical_title(b);
    let cb = if cb.is_empty() { normalize_title(b) } else { cb };
    if !ca.is_empty() && ca == cb {
        return true;
    }
    let ta = title_tokens(a);
    !ta.is_empty() && ta == title_tokens(b)
}

#[cfg(test)]
#[path = "titles_tests.rs"]
mod tests;
