//! Reading a unified diff: its files, its hunks, and what is wrong with it.

use super::write::shorten;

// ---- unified diff --------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Context,
    Remove,
    Add,
}

#[derive(Debug)]
pub(super) struct Hunk {
    pub(super) old_start: usize,
    pub(super) old_count: usize,
    pub(super) lines: Vec<(Kind, String)>,
    old_no_newline: bool,
    pub(super) new_no_newline: bool,
}

#[derive(Debug)]
enum HeaderPath {
    Null,
    Path(String),
}

#[derive(Default)]
struct DiffFileBuilder {
    old: Option<HeaderPath>,
    new: Option<HeaderPath>,
    rename_from: Option<String>,
    rename_to: Option<String>,
    new_file_mode: bool,
    deleted_file_mode: bool,
    hunks: Vec<Hunk>,
}

impl DiffFileBuilder {
    fn is_empty(&self) -> bool {
        self.old.is_none()
            && self.new.is_none()
            && self.rename_from.is_none()
            && self.rename_to.is_none()
            && !self.new_file_mode
            && !self.deleted_file_mode
            && self.hunks.is_empty()
    }
}

/// One file's section of a unified diff.
#[derive(Debug)]
pub(super) struct DiffFile {
    pub(super) kind: DiffKind,
    /// Source path for edit/delete/move.
    pub(super) from: Option<String>,
    /// Target path for edit/create/move.
    pub(super) to: Option<String>,
    pub(super) hunks: Vec<Hunk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiffKind {
    Create,
    Update,
    Delete,
    Move,
}

impl DiffFile {
    pub(super) fn paths(&self) -> Vec<String> {
        match (self.from.as_ref(), self.to.as_ref()) {
            (Some(from), Some(to)) if from != to => vec![from.clone(), to.clone()],
            (Some(p), _) | (_, Some(p)) => vec![p.clone()],
            _ => Vec::new(),
        }
    }
}

/// Parses a unified diff into its file sections, strictly: malformed headers, hunk counts that
/// do not add up, or binary patches are errors.
pub(super) fn parse_diff(diff: &str) -> Result<Vec<DiffFile>, String> {
    let lines: Vec<&str> = diff.lines().collect();
    let mut files: Vec<DiffFile> = Vec::new();
    let mut cur: Option<DiffFileBuilder> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines.get(i).copied().unwrap_or_default();
        if line.starts_with("diff --git ") {
            flush(cur.take(), &mut files)?;
            cur = Some(DiffFileBuilder::default());
            i += 1;
        } else if let Some(rest) = line.strip_prefix("--- ") {
            if cur.as_ref().is_some_and(|b| b.old.is_some() || b.new.is_some() || !b.hunks.is_empty()) {
                flush(cur.take(), &mut files)?;
            }
            let b = cur.get_or_insert_with(DiffFileBuilder::default);
            b.old = Some(parse_header_path(rest)?);
            i += 1;
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let b = cur.get_or_insert_with(DiffFileBuilder::default);
            if b.new.is_some() {
                return Err(format!("line {}: a second `+++` header in one file section", i + 1));
            }
            b.new = Some(parse_header_path(rest)?);
            i += 1;
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            let b = cur.get_or_insert_with(DiffFileBuilder::default);
            b.rename_from = Some(parse_plain_path(rest)?);
            i += 1;
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            let b = cur.get_or_insert_with(DiffFileBuilder::default);
            b.rename_to = Some(parse_plain_path(rest)?);
            i += 1;
        } else if line.starts_with("new file mode ") {
            cur.get_or_insert_with(DiffFileBuilder::default).new_file_mode = true;
            i += 1;
        } else if line.starts_with("deleted file mode ") {
            cur.get_or_insert_with(DiffFileBuilder::default).deleted_file_mode = true;
            i += 1;
        } else if line.starts_with("@@") {
            let b = cur.as_mut().ok_or_else(|| format!("line {}: a hunk before any file header", i + 1))?;
            let (hunk, next) = parse_hunk(&lines, i)?;
            b.hunks.push(hunk);
            i = next;
        } else if line.is_empty()
            || line.starts_with("index ")
            || line.starts_with("similarity index ")
            || line.starts_with("dissimilarity index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
        {
            i += 1;
        } else if line.starts_with("GIT binary patch") || line.starts_with("Binary files ") {
            return Err(format!("line {}: binary patches are not supported; write the file instead", i + 1));
        } else {
            return Err(format!("line {}: unrecognized diff line `{}`", i + 1, shorten(line, 80)));
        }
    }
    flush(cur.take(), &mut files)?;
    if files.is_empty() {
        return Err("the diff is empty".to_owned());
    }
    Ok(files)
}

fn flush(builder: Option<DiffFileBuilder>, files: &mut Vec<DiffFile>) -> Result<(), String> {
    let Some(b) = builder else { return Ok(()) };
    if b.is_empty() {
        return Ok(());
    }
    let old_header = match &b.old {
        Some(HeaderPath::Path(p)) => Some(p.clone()),
        Some(HeaderPath::Null) => None,
        None => None,
    };
    let new_header = match &b.new {
        Some(HeaderPath::Path(p)) => Some(p.clone()),
        Some(HeaderPath::Null) => None,
        None => None,
    };
    let old_null = matches!(b.old, Some(HeaderPath::Null));
    let new_null = matches!(b.new, Some(HeaderPath::Null));
    let creation = b.new_file_mode || old_null;
    let deletion = b.deleted_file_mode || new_null;
    if creation && deletion {
        return Err("a file section is both a creation and a deletion".to_owned());
    }
    if creation {
        if b.rename_from.is_some() || b.rename_to.is_some() {
            return Err("a new file cannot also be a rename".to_owned());
        }
        let to = new_header.or_else(|| b.rename_to.clone()).ok_or("a new file section has no `+++` path")?;
        files.push(DiffFile { kind: DiffKind::Create, from: None, to: Some(to), hunks: b.hunks });
        return Ok(());
    }
    if deletion {
        if b.rename_from.is_some() || b.rename_to.is_some() {
            return Err("a deleted file cannot also be a rename".to_owned());
        }
        let from = old_header.ok_or("a deleted file section has no `---` path")?;
        files.push(DiffFile { kind: DiffKind::Delete, from: Some(from), to: None, hunks: b.hunks });
        return Ok(());
    }
    if b.rename_from.is_some() || b.rename_to.is_some() {
        let from = b.rename_from.clone().or_else(|| old_header.clone()).ok_or("a rename has no source path")?;
        let to = b.rename_to.clone().or_else(|| new_header.clone()).ok_or("a rename has no destination path")?;
        if from == to {
            if b.hunks.is_empty() {
                return Err(format!("rename from and to the same path `{from}`"));
            }
            push_update(files, from, b.hunks);
            return Ok(());
        }
        if old_header.as_deref().is_some_and(|p| p != from) || new_header.as_deref().is_some_and(|p| p != to) {
            return Err(format!("the rename headers and `---`/`+++` paths disagree for `{from}` -> `{to}`"));
        }
        files.push(DiffFile { kind: DiffKind::Move, from: Some(from), to: Some(to), hunks: b.hunks });
        return Ok(());
    }
    let (Some(from), Some(to)) = (old_header, new_header) else {
        return Err("a file section needs `---` and `+++` headers".to_owned());
    };
    if from != to {
        return Err(format!("`---` names `{from}` but `+++` names `{to}` without rename headers"));
    }
    if b.hunks.is_empty() {
        return Err(format!("the diff for `{from}` has no hunks (mode-only changes are not supported)"));
    }
    push_update(files, from, b.hunks);
    Ok(())
}

fn push_update(files: &mut Vec<DiffFile>, path: String, hunks: Vec<Hunk>) {
    files.push(DiffFile { kind: DiffKind::Update, from: Some(path.clone()), to: Some(path), hunks });
}

fn parse_header_path(rest: &str) -> Result<HeaderPath, String> {
    let raw = rest.split('\t').next().unwrap_or_default().trim();
    let path = unquote(raw)?;
    if path == "/dev/null" {
        return Ok(HeaderPath::Null);
    }
    let path = path.strip_prefix("a/").or_else(|| path.strip_prefix("b/")).unwrap_or(&path);
    let path = path.strip_prefix("./").unwrap_or(path);
    if path.is_empty() {
        return Err("a `---`/`+++` header has an empty path".to_owned());
    }
    Ok(HeaderPath::Path(path.to_owned()))
}

fn parse_plain_path(rest: &str) -> Result<String, String> {
    let path = unquote(rest.trim())?;
    let path = path.strip_prefix("./").unwrap_or(&path);
    if path.is_empty() {
        return Err("a rename header has an empty path".to_owned());
    }
    Ok(path.to_owned())
}

/// A path as git writes it, quoted with C/JSON escapes when it has spaces or unusual bytes.
fn unquote(raw: &str) -> Result<String, String> {
    if raw.starts_with('"') {
        if !raw.ends_with('"') || raw.len() < 2 {
            return Err("a quoted path is missing its closing quote".to_owned());
        }
        return serde_json::from_str::<String>(raw).map_err(|e| format!("a quoted path is not valid: {e}"));
    }
    Ok(raw.to_owned())
}

fn parse_range(raw: &str, marker: char) -> Result<(usize, usize), String> {
    let raw =
        raw.strip_prefix(marker).ok_or_else(|| format!("the hunk range `{raw}` does not start with `{marker}`"))?;
    if let Some((start, count)) = raw.split_once(',') {
        let start = start.parse::<usize>().map_err(|_| format!("the hunk range `{raw}` has a bad start"))?;
        let count = count.parse::<usize>().map_err(|_| format!("the hunk range `{raw}` has a bad count"))?;
        Ok((start, count))
    } else {
        let start = raw.parse::<usize>().map_err(|_| format!("the hunk range `{raw}` has a bad start"))?;
        Ok((start, 1))
    }
}

fn parse_hunk(lines: &[&str], at: usize) -> Result<(Hunk, usize), String> {
    let header = lines.get(at).copied().unwrap_or_default();
    let after = header.strip_prefix("@@").ok_or_else(|| format!("line {}: malformed hunk header", at + 1))?;
    let close = after.find("@@").ok_or_else(|| format!("line {}: hunk header has no closing `@@`", at + 1))?;
    let spec = after.get(..close).unwrap_or_default().trim();
    let mut parts = spec.split_whitespace();
    let old_part = parts.next().ok_or_else(|| format!("line {}: hunk header has no old range", at + 1))?;
    let new_part = parts.next().ok_or_else(|| format!("line {}: hunk header has no new range", at + 1))?;
    if parts.next().is_some() {
        return Err(format!("line {}: hunk header has extra fields", at + 1));
    }
    let (old_start, old_count) = parse_range(old_part, '-').map_err(|e| format!("line {}: {e}", at + 1))?;
    let (new_start, new_count) = parse_range(new_part, '+').map_err(|e| format!("line {}: {e}", at + 1))?;
    let _ = new_start;
    let mut hunk = Hunk { old_start, old_count, lines: Vec::new(), old_no_newline: false, new_no_newline: false };
    let mut old_left = old_count;
    let mut new_left = new_count;
    let mut last: Option<Kind> = None;
    let mut j = at + 1;
    loop {
        if old_left == 0 && new_left == 0 {
            if let Some(line) = lines.get(j).copied()
                && line.starts_with('\\')
            {
                mark_no_newline(&mut hunk, last);
                j += 1;
            }
            break;
        }
        let Some(line) = lines.get(j).copied() else {
            return Err(format!("line {}: the hunk ends before its declared line counts", at + 1));
        };
        if line.starts_with('\\') {
            mark_no_newline(&mut hunk, last);
            j += 1;
            continue;
        }
        if line.is_empty() {
            if old_left == 0 || new_left == 0 {
                return Err(format!("line {}: the hunk has more context than its header says", j + 1));
            }
            hunk.lines.push((Kind::Context, String::new()));
            old_left -= 1;
            new_left -= 1;
            last = Some(Kind::Context);
            j += 1;
        } else if let Some(text) = line.strip_prefix(' ') {
            if old_left == 0 || new_left == 0 {
                return Err(format!("line {}: the hunk has more context than its header says", j + 1));
            }
            hunk.lines.push((Kind::Context, text.to_owned()));
            old_left -= 1;
            new_left -= 1;
            last = Some(Kind::Context);
            j += 1;
        } else if let Some(text) = line.strip_prefix('-') {
            if old_left == 0 {
                return Err(format!("line {}: the hunk removes more lines than its header says", j + 1));
            }
            hunk.lines.push((Kind::Remove, text.to_owned()));
            old_left -= 1;
            last = Some(Kind::Remove);
            j += 1;
        } else if let Some(text) = line.strip_prefix('+') {
            if new_left == 0 {
                return Err(format!("line {}: the hunk adds more lines than its header says", j + 1));
            }
            hunk.lines.push((Kind::Add, text.to_owned()));
            new_left -= 1;
            last = Some(Kind::Add);
            j += 1;
        } else {
            return Err(format!("line {}: unexpected line in hunk `{}`", j + 1, shorten(line, 80)));
        }
    }
    Ok((hunk, j))
}

fn mark_no_newline(hunk: &mut Hunk, last: Option<Kind>) {
    match last {
        Some(Kind::Remove) => hunk.old_no_newline = true,
        Some(Kind::Context) => {
            hunk.old_no_newline = true;
            hunk.new_no_newline = true;
        }
        Some(Kind::Add) | None => hunk.new_no_newline = true,
    }
}
