//! Line counts for change reports: how many lines a write, edit, delete or patch added and
//! removed. Exact for the common sizes; a large replacement falls back to its changed span.

/// Lines added and removed between two versions of a text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LineStats {
    pub(crate) added: usize,
    pub(crate) removed: usize,
}

/// Most cells of the line-diff table computed before falling back to counting the changed span.
const MAX_CELLS: usize = 1_000_000;

/// Lines added and removed between `old` and `new`, as a unified diff would count them.
pub(crate) fn line_stats(old: Option<&str>, new: Option<&str>) -> LineStats {
    match (old, new) {
        (None, None) => LineStats::default(),
        (None, Some(new)) => LineStats { added: new.lines().count(), removed: 0 },
        (Some(old), None) => LineStats { added: 0, removed: old.lines().count() },
        (Some(old), Some(new)) if old == new => LineStats::default(),
        (Some(old), Some(new)) => stats_of(old, new),
    }
}

fn stats_of(old: &str, new: &str) -> LineStats {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    // Matching prefix and suffix need no table: this keeps a small edit in a long file cheap.
    let mut start = 0;
    while start < old.len() && start < new.len() && old.get(start) == new.get(start) {
        start += 1;
    }
    let mut old_end = old.len();
    let mut new_end = new.len();
    while old_end > start && new_end > start && old.get(old_end - 1) == new.get(new_end - 1) {
        old_end -= 1;
        new_end -= 1;
    }
    let a = old.get(start..old_end).unwrap_or_default();
    let b = new.get(start..new_end).unwrap_or_default();
    if a.is_empty() || b.is_empty() {
        return LineStats { added: b.len(), removed: a.len() };
    }
    let cells = a.len().saturating_mul(b.len());
    let common = if cells <= MAX_CELLS {
        lcs_len(a, b)
    } else {
        // Too large for the table: the whole changed span counts as replaced.
        0
    };
    LineStats { added: b.len().saturating_sub(common), removed: a.len().saturating_sub(common) }
}

/// Length of the longest common subsequence of lines, with one rolling row of memory.
fn lcs_len(a: &[&str], b: &[&str]) -> usize {
    let (rows, cols) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut prev = vec![0usize; cols.len().saturating_add(1)];
    let mut cur = vec![0usize; cols.len().saturating_add(1)];
    for row in rows {
        cur.fill(0);
        for (j, col) in cols.iter().enumerate() {
            let value = if row == col {
                prev.get(j).copied().unwrap_or_default().saturating_add(1)
            } else {
                cur.get(j).copied().unwrap_or_default().max(prev.get(j + 1).copied().unwrap_or_default())
            };
            if let Some(slot) = cur.get_mut(j + 1) {
                *slot = value;
            }
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev.get(cols.len()).copied().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additions_removals_and_modifications_count_as_a_diff_would() {
        assert_eq!(line_stats(None, Some("a\nb\n")), LineStats { added: 2, removed: 0 });
        assert_eq!(line_stats(Some("a\nb\n"), None), LineStats { added: 0, removed: 2 });
        assert_eq!(line_stats(Some("a\nb\n"), Some("a\nb\n")), LineStats::default());
        assert_eq!(line_stats(Some("a\nb\nc\n"), Some("a\nB\nc\n")), LineStats { added: 1, removed: 1 });
        assert_eq!(line_stats(Some("a\nb\n"), Some("a\nb\nc\n")), LineStats { added: 1, removed: 0 });
        assert_eq!(line_stats(Some("a\nb\nc\n"), Some("a\nc\n")), LineStats { added: 0, removed: 1 });
        // A moved line is a removal plus an addition.
        assert_eq!(line_stats(Some("a\nb\n"), Some("b\na\n")), LineStats { added: 1, removed: 1 });
    }

    #[test]
    fn a_huge_replacement_falls_back_to_its_changed_span() {
        let old: String = (0..2000).map(|i| format!("old {i}\n")).collect();
        let new: String = (0..2000).map(|i| format!("new {i}\n")).collect();
        let stats = line_stats(Some(&old), Some(&new));
        assert_eq!(stats, LineStats { added: 2000, removed: 2000 });
    }
}
