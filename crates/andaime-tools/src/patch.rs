//! `apply_patch`: change several files in one call, from structured operations or a unified
//! diff, with strict path checks, atomic per-file replacement and rollback on failure.
//!
//! Every path goes through the guard before anything is touched, the same per-file locks as
//! `write` and `edit` serialise concurrent calls, and every target is read and checked in memory
//! before the first write. A change that fails part way restores the files already changed.

use crate::beneath::{Opened, Target};
use crate::diff::{LineStats, line_stats};
use crate::edit::{MAX_EDIT_BYTES, plan as plan_edit};
use crate::error::{ToolError, blocking};
use crate::fsutil::{FileLocks, looks_binary};
use crate::input::parse;
use crate::text::plural;
use crate::{PathGuard, Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::fs::Permissions;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The most operations one call may make.
const MAX_CHANGES: usize = 100;
/// The most bytes of patch text or content one call may carry.
const MAX_PATCH_BYTES: usize = 8 * 1024 * 1024;
/// Lines listed in a summary before it says how many more there are.
const MAX_LISTED: usize = 40;

pub(crate) struct ApplyPatchTool {
    locks: Arc<FileLocks>,
}

impl ApplyPatchTool {
    pub(crate) fn new(locks: Arc<FileLocks>) -> Self {
        Self { locks }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    changes: Option<Vec<Change>>,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    dry_run: Option<bool>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Op {
    Write,
    Edit,
    Delete,
    Move,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    op: Op,
    path: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    old_string: Option<String>,
    #[serde(default)]
    new_string: Option<String>,
    #[serde(default)]
    replace_all: Option<bool>,
    #[serde(default)]
    to: Option<String>,
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".to_owned(),
            description: "Change several files at once: all of it, or nothing when a part does not fit. Give \
                          `changes`, done in order, or `diff`, a unified diff whose context lines are exactly the \
                          file's."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "changes": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {"type": "string", "enum": ["write", "edit", "delete", "move"]},
                                "path": {"type": "string"},
                                "content": {"type": "string", "description": "write: the whole file"},
                                "old_string": {"type": "string", "description": "edit: as in the edit tool"},
                                "new_string": {"type": "string"},
                                "replace_all": {"type": "boolean"},
                                "to": {"type": "string", "description": "move: the new path"}
                            },
                            "required": ["op", "path"]
                        }
                    },
                    "diff": {"type": "string"},
                    "dry_run": {"type": "boolean"}
                }
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        self.apply(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn mutates_files(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

impl ApplyPatchTool {
    async fn apply(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        let input: Input = parse(input)?;
        let raw_paths = raw_paths(&input).map_err(ToolError::Patch)?;
        if raw_paths.is_empty() {
            return Err(ToolError::Patch("the call names no files to change".to_owned()));
        }
        // Every path once, in one order, so that two calls cannot wait for each other's locks.
        let resolved =
            raw_paths.iter().map(|raw| ctx.guard.resolve(&ctx.cwd, raw)).collect::<Result<BTreeSet<PathBuf>, _>>()?;
        let _locks: Vec<_> = {
            let mut locks = Vec::with_capacity(resolved.len());
            for path in &resolved {
                locks.push(self.locks.lock(path).await);
            }
            locks
        };
        let guard = Arc::clone(&ctx.guard);
        let cwd = ctx.cwd.clone();
        blocking(move || execute(&guard, &cwd, &input)).await
    }
}

/// The paths an `apply_patch` call would touch, without touching the disk. For the controller's
/// workspace and lease checks: every path is treated as one the call writes.
///
/// # Errors
/// The input is not a valid patch, or names no files.
pub fn patch_target_paths(input: &Value) -> Result<Vec<String>, String> {
    if !input.is_object() && !input.is_null() {
        return Err("expected a JSON object with the tool's parameters".to_owned());
    }
    let parsed: Input = serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
    let paths = raw_paths(&parsed)?;
    if paths.is_empty() {
        return Err("the patch names no files".to_owned());
    }
    Ok(paths)
}

/// Every path named by the parsed input, in order, validating the shape first.
fn raw_paths(input: &Input) -> Result<Vec<String>, String> {
    match (&input.changes, &input.diff) {
        (Some(_), Some(_)) => Err("give exactly one of `changes` and `diff`".to_owned()),
        (None, None) => Err("give one of `changes` and `diff`".to_owned()),
        (Some(changes), None) => {
            if changes.is_empty() {
                return Err("`changes` is empty".to_owned());
            }
            if changes.len() > MAX_CHANGES {
                return Err(format!("at most {MAX_CHANGES} changes in one call"));
            }
            let mut bytes = 0usize;
            let mut paths = Vec::with_capacity(changes.len() * 2);
            for (i, change) in changes.iter().enumerate() {
                validate_change(change).map_err(|e| format!("change {}: {e}", i + 1))?;
                bytes = bytes.saturating_add(change.path.len());
                bytes = bytes.saturating_add(change.to.as_deref().map_or(0, str::len));
                bytes = bytes.saturating_add(change.content.as_deref().map_or(0, str::len));
                bytes = bytes.saturating_add(change.old_string.as_deref().map_or(0, str::len));
                bytes = bytes.saturating_add(change.new_string.as_deref().map_or(0, str::len));
                paths.push(change.path.clone());
                if let Some(to) = &change.to {
                    paths.push(to.clone());
                }
            }
            if bytes > MAX_PATCH_BYTES {
                return Err(format!("the patch is larger than {MAX_PATCH_BYTES} bytes; split it into smaller calls"));
            }
            Ok(paths)
        }
        (None, Some(diff)) => {
            if diff.len() > MAX_PATCH_BYTES {
                return Err(format!("the diff is larger than {MAX_PATCH_BYTES} bytes; split it into smaller calls"));
            }
            let files = parse_diff(diff)?;
            let mut paths = Vec::with_capacity(files.len() * 2);
            for file in &files {
                for path in file.paths() {
                    paths.push(path);
                }
            }
            Ok(paths)
        }
    }
}

fn validate_change(change: &Change) -> Result<(), String> {
    let forbid = |value: &Option<String>, name: &str| -> Result<(), String> {
        if value.is_some() { Err(format!("`{name}` does not go with op={}", op_name(change.op))) } else { Ok(()) }
    };
    if change.path.trim().is_empty() {
        return Err("`path` is empty".to_owned());
    }
    match change.op {
        Op::Write => {
            if change.content.is_none() {
                return Err("op=write needs `content`".to_owned());
            }
            forbid(&change.old_string, "old_string")?;
            forbid(&change.new_string, "new_string")?;
            forbid(&change.to, "to")?;
            if change.replace_all.is_some() {
                return Err("`replace_all` does not go with op=write".to_owned());
            }
        }
        Op::Edit => {
            let old = change.old_string.as_deref().ok_or("op=edit needs `old_string`")?;
            let new = change.new_string.as_deref().ok_or("op=edit needs `new_string`")?;
            if old.is_empty() {
                return Err("`old_string` is empty; use op=write to replace the whole file".to_owned());
            }
            if old == new {
                return Err("`old_string` and `new_string` are the same, so nothing would change".to_owned());
            }
            forbid(&change.content, "content")?;
            forbid(&change.to, "to")?;
        }
        Op::Delete => {
            forbid(&change.content, "content")?;
            forbid(&change.old_string, "old_string")?;
            forbid(&change.new_string, "new_string")?;
            forbid(&change.to, "to")?;
            if change.replace_all.is_some() {
                return Err("`replace_all` does not go with op=delete".to_owned());
            }
        }
        Op::Move => {
            let to = change.to.as_deref().ok_or("op=move needs `to`")?;
            if to.trim().is_empty() {
                return Err("`to` is empty".to_owned());
            }
            forbid(&change.content, "content")?;
            forbid(&change.old_string, "old_string")?;
            forbid(&change.new_string, "new_string")?;
            if change.replace_all.is_some() {
                return Err("`replace_all` does not go with op=move".to_owned());
            }
        }
    }
    Ok(())
}

fn op_name(op: Op) -> &'static str {
    match op {
        Op::Write => "write",
        Op::Edit => "edit",
        Op::Delete => "delete",
        Op::Move => "move",
    }
}

// ---- unified diff --------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Context,
    Remove,
    Add,
}

#[derive(Debug)]
struct Hunk {
    old_start: usize,
    old_count: usize,
    lines: Vec<(Kind, String)>,
    old_no_newline: bool,
    new_no_newline: bool,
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
struct DiffFile {
    kind: DiffKind,
    /// Source path for edit/delete/move.
    from: Option<String>,
    /// Target path for edit/create/move.
    to: Option<String>,
    hunks: Vec<Hunk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    Create,
    Update,
    Delete,
    Move,
}

impl DiffFile {
    fn paths(&self) -> Vec<String> {
        match (self.from.as_ref(), self.to.as_ref()) {
            (Some(from), Some(to)) if from != to => vec![from.clone(), to.clone()],
            (Some(p), _) | (_, Some(p)) => vec![p.clone()],
            _ => Vec::new(),
        }
    }
}

/// Parses a unified diff into its file sections, strictly: malformed headers, hunk counts that
/// do not add up, or binary patches are errors.
fn parse_diff(diff: &str) -> Result<Vec<DiffFile>, String> {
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

/// A text file split into lines without endings, keeping its line-ending style.
struct TextFile {
    lines: Vec<String>,
    eol: &'static str,
    final_newline: bool,
}

fn split_text(text: &str) -> TextFile {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let final_newline = text.ends_with('\n');
    let mut lines: Vec<String> = if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned()).collect()
    };
    if final_newline {
        lines.pop();
    }
    TextFile { lines, eol, final_newline }
}

fn join_text(file: &TextFile, lines: &[String], final_newline: bool) -> String {
    let mut out = lines.join(file.eol);
    if final_newline && !lines.is_empty() {
        out.push_str(file.eol);
    }
    out
}

/// Applies unified-diff hunks to `original`. `empty_is_new` says `original` is a new file (whose
/// default is a trailing newline unless the diff says otherwise). Strict: no fuzz and no
/// out-of-range or mismatched context.
fn apply_hunks(original: &str, hunks: &[Hunk], empty_is_new: bool) -> Result<String, String> {
    let file = split_text(original);
    let mut lines = file.lines.clone();
    let mut delta: isize = 0;
    let mut new_no_newline = false;
    for (h, hunk) in hunks.iter().enumerate() {
        let base = if hunk.old_count == 0 {
            isize::try_from(hunk.old_start).map_err(|_| "the hunk's old line number is too large".to_owned())?
        } else {
            isize::try_from(hunk.old_start.saturating_sub(1))
                .map_err(|_| "the hunk's old line number is too large".to_owned())?
        };
        let start = base
            .checked_add(delta)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| format!("hunk {} starts before the file", h + 1))?;
        if start > lines.len() {
            return Err(format!(
                "hunk {} starts at line {}, past the end of the file ({} lines)",
                h + 1,
                hunk.old_start,
                lines.len()
            ));
        }
        let mut pos = start;
        let mut replacement: Vec<String> = Vec::new();
        let mut old_consumed = 0usize;
        let mut new_consumed = 0usize;
        for (kind, text) in &hunk.lines {
            match kind {
                Kind::Context | Kind::Remove => {
                    let current = lines.get(pos);
                    if current.map(String::as_str) != Some(text.as_str()) {
                        let found = current
                            .map_or_else(|| "the end of the file".to_owned(), |l| format!("`{}`", shorten(l, 80)));
                        return Err(format!(
                            "hunk {} does not match at line {}: expected `{}`, found {found}",
                            h + 1,
                            pos + 1,
                            shorten(text, 80)
                        ));
                    }
                    if *kind == Kind::Context {
                        replacement.push(text.clone());
                        old_consumed += 1;
                        new_consumed += 1;
                    } else {
                        old_consumed += 1;
                    }
                    pos += 1;
                }
                Kind::Add => {
                    replacement.push(text.clone());
                    new_consumed += 1;
                }
            }
        }
        lines.splice(start..pos, replacement);
        let change = isize::try_from(new_consumed)
            .ok()
            .and_then(|new| isize::try_from(old_consumed).ok().and_then(|old| new.checked_sub(old)))
            .ok_or_else(|| "the patch is too large to apply".to_owned())?;
        delta = delta.checked_add(change).ok_or_else(|| "the patch is too large to apply".to_owned())?;
        new_no_newline |= hunk.new_no_newline;
    }
    let final_newline = if new_no_newline {
        false
    } else if empty_is_new {
        !lines.is_empty()
    } else {
        file.final_newline
    };
    Ok(join_text(&file, &lines, final_newline))
}

// ---- preparing changes ---------------------------------------------------------------------------

struct PreparedOp {
    kind: PreparedKind,
    path: PathBuf,
    shown: String,
    target: Option<(PathBuf, String)>,
    bytes: Vec<u8>,
    original: Option<Vec<u8>>,
    permissions: Option<Permissions>,
    existed: bool,
    stats: LineStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparedKind {
    Write,
    Edit,
    Delete,
    Move,
}

fn execute(guard: &PathGuard, cwd: &Path, input: &Input) -> Result<ToolOutput, ToolError> {
    let dry_run = input.dry_run.unwrap_or(false);
    let ops = prepare(guard, cwd, input)?;
    if ops.is_empty() {
        return Err(ToolError::Patch("the call names no files to change".to_owned()));
    }
    let summary = render_summary(&ops, dry_run);
    let meta = outcomes_metadata(&ops, dry_run);
    if !dry_run {
        apply_prepared(guard, &ops).map_err(ToolError::Patch)?;
    }
    Ok(ToolOutput::ok(summary).with_metadata(meta))
}

fn prepare(guard: &PathGuard, cwd: &Path, input: &Input) -> Result<Vec<PreparedOp>, ToolError> {
    match (&input.changes, &input.diff) {
        (Some(changes), None) => {
            let mut ops = Vec::with_capacity(changes.len());
            for (i, change) in changes.iter().enumerate() {
                let op = prepare_change(guard, cwd, change, &mut ops).map_err(|e| contextual(i + 1, e))?;
                ops.extend(op);
            }
            reject_duplicates(&ops)?;
            Ok(ops)
        }
        (None, Some(diff)) => {
            let files = parse_diff(diff).map_err(ToolError::Patch)?;
            let mut ops = Vec::with_capacity(files.len());
            for file in &files {
                ops.push(prepare_diff_file(guard, cwd, file)?);
            }
            reject_duplicates(&ops)?;
            Ok(ops)
        }
        _ => Err(ToolError::Patch("give exactly one of `changes` and `diff`".to_owned())),
    }
}

fn contextual(index: usize, error: ToolError) -> ToolError {
    match error {
        ToolError::Patch(message) => ToolError::Patch(format!("change {index}: {message}")),
        other => other,
    }
}

fn reject_duplicates(ops: &[PreparedOp]) -> Result<(), ToolError> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for op in ops {
        let mut paths = vec![op.path.clone()];
        if let Some((to, _)) = &op.target {
            paths.push(to.clone());
        }
        for path in paths {
            if !seen.insert(path) {
                return Err(ToolError::Patch(format!(
                    "{} is named more than once; combine its changes into one operation",
                    op.shown
                )));
            }
        }
    }
    Ok(())
}

/// Edits the new content of `op`, which writes or edits the file already.
fn edit_again(op: &mut PreparedOp, change: &Change) -> Result<(), ToolError> {
    let (old, new) =
        (change.old_string.as_deref().unwrap_or_default(), change.new_string.as_deref().unwrap_or_default());
    let text = text_of(&op.bytes, &op.shown)?;
    let plan = plan_edit(&text, old, new, change.replace_all.unwrap_or(false), &op.shown)?;
    check_size(&op.shown, plan.text.len())?;
    let before = op.original.as_deref().map(String::from_utf8_lossy);
    op.stats = line_stats(before.as_deref(), Some(plan.text.as_str()));
    op.bytes = plan.text.into_bytes();
    Ok(())
}

/// What `change` does to its file; `None` when it was added to the operation of `earlier` that
/// changes the same file.
fn prepare_change(
    guard: &PathGuard,
    cwd: &Path,
    change: &Change,
    earlier: &mut [PreparedOp],
) -> Result<Option<PreparedOp>, ToolError> {
    validate_change(change).map_err(ToolError::Patch)?;
    let path = guard.resolve(cwd, &change.path)?;
    if change.op == Op::Edit
        && let Some(op) =
            earlier.iter_mut().find(|op| op.path == path && matches!(op.kind, PreparedKind::Write | PreparedKind::Edit))
    {
        return edit_again(op, change).map(|()| None);
    }
    prepare_first(guard, cwd, change, path).map(Some)
}

fn prepare_first(guard: &PathGuard, cwd: &Path, change: &Change, path: PathBuf) -> Result<PreparedOp, ToolError> {
    let shown = change.path.clone();
    match change.op {
        Op::Write => {
            let content = change.content.clone().unwrap_or_default();
            let bytes = content.as_bytes().to_vec();
            check_size(&shown, bytes.len())?;
            PathGuard::new_name(&path, &shown)?;
            let existing = read_existing(guard, &path, &shown)?;
            let (original, permissions, existed) = match existing {
                Some((bytes, perms)) => (Some(bytes), Some(perms), true),
                None => (None, None, false),
            };
            let old_text = original.as_deref().map(String::from_utf8_lossy);
            let stats = line_stats(old_text.as_deref(), Some(content.as_str()));
            Ok(PreparedOp {
                kind: PreparedKind::Write,
                path,
                shown,
                target: None,
                bytes,
                original,
                permissions,
                existed,
                stats,
            })
        }
        Op::Edit => {
            let new_text = change.new_string.clone().unwrap_or_default();
            let old_string = change.old_string.clone().unwrap_or_default();
            check_size(&shown, new_text.len())?;
            let (original, permissions) =
                read_existing(guard, &path, &shown)?.ok_or_else(|| ToolError::NotFound(shown.clone()))?;
            if permissions.readonly() {
                return Err(ToolError::ReadOnly(shown));
            }
            let text = text_of(&original, &shown)?;
            let plan = plan_edit(&text, &old_string, &new_text, change.replace_all.unwrap_or(false), &shown)?;
            check_size(&shown, plan.text.len())?;
            let stats = line_stats(Some(text.as_str()), Some(plan.text.as_str()));
            Ok(PreparedOp {
                kind: PreparedKind::Edit,
                path,
                shown,
                target: None,
                bytes: plan.text.into_bytes(),
                original: Some(original),
                permissions: Some(permissions),
                existed: true,
                stats,
            })
        }
        Op::Delete => {
            let (original, permissions) =
                read_existing(guard, &path, &shown)?.ok_or_else(|| ToolError::NotFound(shown.clone()))?;
            if permissions.readonly() {
                return Err(ToolError::ReadOnly(shown));
            }
            let old_text = String::from_utf8_lossy(&original);
            let stats = line_stats(Some(old_text.as_ref()), None);
            Ok(PreparedOp {
                kind: PreparedKind::Delete,
                path,
                shown,
                target: None,
                bytes: Vec::new(),
                original: Some(original),
                permissions: Some(permissions),
                existed: true,
                stats,
            })
        }
        Op::Move => {
            let to_raw = change.to.clone().unwrap_or_default();
            let to = guard.resolve(cwd, &to_raw)?;
            if to == path {
                return Err(ToolError::Patch(format!("move source and destination are both {to_raw}")));
            }
            let (original, permissions) =
                read_existing(guard, &path, &shown)?.ok_or_else(|| ToolError::NotFound(shown.clone()))?;
            if permissions.readonly() {
                return Err(ToolError::ReadOnly(shown));
            }
            PathGuard::new_name(&to, &to_raw)?;
            if read_existing(guard, &to, &to_raw)?.is_some() {
                return Err(ToolError::Patch(format!("{to_raw} already exists, so {shown} cannot be moved there")));
            }
            Ok(PreparedOp {
                kind: PreparedKind::Move,
                path,
                shown,
                target: Some((to, to_raw)),
                bytes: original.clone(),
                original: Some(original),
                permissions: Some(permissions),
                existed: true,
                stats: LineStats::default(),
            })
        }
    }
}

fn prepare_diff_file(guard: &PathGuard, cwd: &Path, file: &DiffFile) -> Result<PreparedOp, ToolError> {
    match file.kind {
        DiffKind::Create => {
            let shown = file.to.clone().ok_or_else(|| ToolError::Patch("a new file has no path".to_owned()))?;
            let path = guard.resolve(cwd, &shown)?;
            PathGuard::new_name(&path, &shown)?;
            if read_existing(guard, &path, &shown)?.is_some() {
                return Err(ToolError::Patch(format!("{shown} already exists; edit or write it instead")));
            }
            if file.hunks.iter().any(|h| h.old_count != 0) {
                return Err(ToolError::Patch(format!("the diff creating {shown} expects old lines in an empty file")));
            }
            let text = apply_hunks("", &file.hunks, true).map_err(ToolError::Patch)?;
            check_size(&shown, text.len())?;
            let stats = line_stats(None, Some(text.as_str()));
            Ok(PreparedOp {
                kind: PreparedKind::Write,
                path,
                shown,
                target: None,
                bytes: text.into_bytes(),
                original: None,
                permissions: None,
                existed: false,
                stats,
            })
        }
        DiffKind::Update => {
            let shown = file.from.clone().ok_or_else(|| ToolError::Patch("an update has no path".to_owned()))?;
            let path = guard.resolve(cwd, &shown)?;
            let (original, permissions) =
                read_existing(guard, &path, &shown)?.ok_or_else(|| ToolError::NotFound(shown.clone()))?;
            if permissions.readonly() {
                return Err(ToolError::ReadOnly(shown));
            }
            let old_text = text_of(&original, &shown)?;
            let new_text = apply_hunks(&old_text, &file.hunks, false).map_err(ToolError::Patch)?;
            check_size(&shown, new_text.len())?;
            let stats = line_stats(Some(old_text.as_str()), Some(new_text.as_str()));
            Ok(PreparedOp {
                kind: PreparedKind::Edit,
                path,
                shown,
                target: None,
                bytes: new_text.into_bytes(),
                original: Some(original),
                permissions: Some(permissions),
                existed: true,
                stats,
            })
        }
        DiffKind::Delete => {
            let shown = file.from.clone().ok_or_else(|| ToolError::Patch("a deletion has no path".to_owned()))?;
            let path = guard.resolve(cwd, &shown)?;
            let (original, permissions) =
                read_existing(guard, &path, &shown)?.ok_or_else(|| ToolError::NotFound(shown.clone()))?;
            if permissions.readonly() {
                return Err(ToolError::ReadOnly(shown));
            }
            if !file.hunks.is_empty() {
                let old_text = text_of(&original, &shown)?;
                let left = apply_hunks(&old_text, &file.hunks, false).map_err(ToolError::Patch)?;
                if !left.is_empty() {
                    return Err(ToolError::Patch(format!("the diff deleting {shown} leaves lines behind")));
                }
            }
            let old_text = String::from_utf8_lossy(&original);
            let stats = line_stats(Some(old_text.as_ref()), None);
            Ok(PreparedOp {
                kind: PreparedKind::Delete,
                path,
                shown,
                target: None,
                bytes: Vec::new(),
                original: Some(original),
                permissions: Some(permissions),
                existed: true,
                stats,
            })
        }
        DiffKind::Move => {
            let shown = file.from.clone().ok_or_else(|| ToolError::Patch("a rename has no source path".to_owned()))?;
            let to_raw =
                file.to.clone().ok_or_else(|| ToolError::Patch("a rename has no destination path".to_owned()))?;
            let path = guard.resolve(cwd, &shown)?;
            let to = guard.resolve(cwd, &to_raw)?;
            if path == to {
                return Err(ToolError::Patch(format!("rename source and destination are both {to_raw}")));
            }
            let (original, permissions) =
                read_existing(guard, &path, &shown)?.ok_or_else(|| ToolError::NotFound(shown.clone()))?;
            if permissions.readonly() {
                return Err(ToolError::ReadOnly(shown));
            }
            PathGuard::new_name(&to, &to_raw)?;
            if read_existing(guard, &to, &to_raw)?.is_some() {
                return Err(ToolError::Patch(format!("{to_raw} already exists, so {shown} cannot be moved there")));
            }
            let (bytes, stats) = if file.hunks.is_empty() {
                (original.clone(), LineStats::default())
            } else {
                let old_text = text_of(&original, &shown)?;
                let new_text = apply_hunks(&old_text, &file.hunks, false).map_err(ToolError::Patch)?;
                check_size(&shown, new_text.len())?;
                let stats = line_stats(Some(old_text.as_str()), Some(new_text.as_str()));
                (new_text.into_bytes(), stats)
            };
            Ok(PreparedOp {
                kind: PreparedKind::Move,
                path,
                shown,
                target: Some((to, to_raw)),
                bytes,
                original: Some(original),
                permissions: Some(permissions),
                existed: true,
                stats,
            })
        }
    }
}

fn check_size(shown: &str, size: usize) -> Result<(), ToolError> {
    let size_limit = u64::try_from(size).unwrap_or(u64::MAX);
    if size_limit > MAX_EDIT_BYTES {
        Err(ToolError::TooLarge { path: shown.to_owned(), size: size_limit, max: MAX_EDIT_BYTES })
    } else {
        Ok(())
    }
}

fn text_of(bytes: &[u8], shown: &str) -> Result<String, ToolError> {
    if looks_binary(bytes) {
        return Err(ToolError::Binary(shown.to_owned()));
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| ToolError::NotUtf8(shown.to_owned()))
}

/// Reads an existing regular file, `None` when it (or a parent) is missing. Refuses directories,
/// special files and files over the edit limit.
fn read_existing(guard: &PathGuard, path: &Path, shown: &str) -> Result<Option<(Vec<u8>, Permissions)>, ToolError> {
    let target = match Target::new(guard, path, false) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ToolError::io("read", shown, e)),
    };
    let meta = match target.metadata() {
        Ok(Some(meta)) => meta,
        Ok(None) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ToolError::io("read", shown, e)),
    };
    if meta.is_dir() {
        return Err(ToolError::IsDir { path: shown.to_owned(), hint: "pass the path of a file" });
    }
    if !meta.is_file() {
        return Err(ToolError::NotFile(shown.to_owned()));
    }
    if meta.len() > MAX_EDIT_BYTES {
        return Err(ToolError::TooLarge { path: shown.to_owned(), size: meta.len(), max: MAX_EDIT_BYTES });
    }
    let (mut file, meta) = match target.open().map_err(|e| ToolError::io("read", shown, e))? {
        Opened::File(file, meta) => (file, meta),
        Opened::Dir => return Err(ToolError::IsDir { path: shown.to_owned(), hint: "pass the path of a file" }),
        Opened::Other => return Err(ToolError::NotFile(shown.to_owned())),
    };
    let mut bytes = Vec::new();
    file.by_ref().take(MAX_EDIT_BYTES + 1).read_to_end(&mut bytes).map_err(|e| ToolError::io("read", shown, e))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_EDIT_BYTES {
        return Err(ToolError::TooLarge {
            path: shown.to_owned(),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            max: MAX_EDIT_BYTES,
        });
    }
    Ok(Some((bytes, meta.permissions())))
}

// ---- applying with rollback ----------------------------------------------------------------------

enum Undo {
    Restore { path: PathBuf, shown: String, bytes: Vec<u8>, permissions: Option<Permissions> },
    Remove { path: PathBuf, shown: String },
}

fn apply_prepared(guard: &PathGuard, ops: &[PreparedOp]) -> Result<(), String> {
    let mut undo: Vec<Undo> = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        if let Err(error) = apply_one(guard, op, &mut undo) {
            let message = format!("change {} ({}) failed: {error}", i + 1, op.shown);
            return Err(match rollback(guard, undo) {
                Ok(()) => format!("{message}; all earlier changes were rolled back"),
                Err(rollback_error) => format!("{message}; rollback also failed: {rollback_error}"),
            });
        }
    }
    Ok(())
}

fn apply_one(guard: &PathGuard, op: &PreparedOp, undo: &mut Vec<Undo>) -> Result<(), String> {
    match op.kind {
        PreparedKind::Write | PreparedKind::Edit => {
            let target = Target::new(guard, &op.path, true).map_err(|e| io_message("write", &op.shown, e))?;
            target.replace(&op.bytes, op.permissions.clone()).map_err(|e| io_message("write", &op.shown, e))?;
            if op.existed {
                let bytes = op.original.clone().unwrap_or_default();
                undo.push(Undo::Restore {
                    path: op.path.clone(),
                    shown: op.shown.clone(),
                    bytes,
                    permissions: op.permissions.clone(),
                });
            } else {
                undo.push(Undo::Remove { path: op.path.clone(), shown: op.shown.clone() });
            }
            Ok(())
        }
        PreparedKind::Delete => {
            let target = Target::new(guard, &op.path, false).map_err(|e| io_message("delete", &op.shown, e))?;
            target.remove().map_err(|e| io_message("delete", &op.shown, e))?;
            undo.push(Undo::Restore {
                path: op.path.clone(),
                shown: op.shown.clone(),
                bytes: op.original.clone().unwrap_or_default(),
                permissions: op.permissions.clone(),
            });
            Ok(())
        }
        PreparedKind::Move => {
            let (to, to_shown) =
                op.target.as_ref().ok_or_else(|| format!("move of {} has no destination", op.shown))?;
            let dest = Target::new(guard, to, true).map_err(|e| io_message("move", to_shown, e))?;
            if dest.metadata().map_err(|e| io_message("move", to_shown, e))?.is_some() {
                return Err(format!("{to_shown} already exists"));
            }
            dest.replace(&op.bytes, op.permissions.clone()).map_err(|e| io_message("write", to_shown, e))?;
            undo.push(Undo::Remove { path: to.clone(), shown: to_shown.clone() });
            let source = Target::new(guard, &op.path, false).map_err(|e| io_message("move", &op.shown, e))?;
            source.remove().map_err(|e| io_message("move", &op.shown, e))?;
            undo.push(Undo::Restore {
                path: op.path.clone(),
                shown: op.shown.clone(),
                bytes: op.original.clone().unwrap_or_default(),
                permissions: op.permissions.clone(),
            });
            Ok(())
        }
    }
}

fn io_message(op: &'static str, shown: &str, error: std::io::Error) -> String {
    match ToolError::io(op, shown, error) {
        ToolError::NotFound(_) => format!("{shown} does not exist"),
        ToolError::PermissionDenied { .. } => format!("permission denied: cannot {op} {shown}"),
        ToolError::Io { source, .. } => format!("cannot {op} {shown}: {source}"),
        other => other.to_string(),
    }
}

fn rollback(guard: &PathGuard, undo: Vec<Undo>) -> Result<(), String> {
    let mut problems = Vec::new();
    for entry in undo.into_iter().rev() {
        match entry {
            Undo::Restore { path, shown, bytes, permissions } => {
                let done = Target::new(guard, &path, true).and_then(|t| t.replace(&bytes, permissions));
                if let Err(e) = done {
                    problems.push(format!("could not restore {shown}: {e}"));
                }
            }
            Undo::Remove { path, shown } => {
                let done = match Target::new(guard, &path, false) {
                    Ok(target) => target.remove(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                };
                if let Err(e) = done {
                    problems.push(format!("could not remove {shown}: {e}"));
                }
            }
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
}

// ---- reporting ------------------------------------------------------------------------------------

fn verb(op: &PreparedOp) -> &'static str {
    match op.kind {
        PreparedKind::Write if op.existed => "updated",
        PreparedKind::Write => "created",
        PreparedKind::Edit => "edited",
        PreparedKind::Delete => "deleted",
        PreparedKind::Move => "moved",
    }
}

fn op_name_of(op: &PreparedOp) -> &'static str {
    match op.kind {
        PreparedKind::Write => "write",
        PreparedKind::Edit => "edit",
        PreparedKind::Delete => "delete",
        PreparedKind::Move => "move",
    }
}

fn render_summary(ops: &[PreparedOp], dry_run: bool) -> String {
    let header = if dry_run {
        format!("Dry run: would apply {}:", plural(ops.len(), "change"))
    } else {
        format!("Applied {}:", plural(ops.len(), "change"))
    };
    let mut lines = vec![header];
    for (i, op) in ops.iter().take(MAX_LISTED).enumerate() {
        let stats = format!("(+{} -{})", op.stats.added, op.stats.removed);
        match &op.target {
            Some((_, to)) => lines.push(format!("{}. {} {} -> {to} {stats}", i + 1, verb(op), op.shown)),
            None => lines.push(format!("{}. {} {} {stats}", i + 1, verb(op), op.shown)),
        }
    }
    if ops.len() > MAX_LISTED {
        lines.push(format!("... and {} more", ops.len() - MAX_LISTED));
    }
    lines.join("\n")
}

fn outcomes_metadata(ops: &[PreparedOp], dry_run: bool) -> Value {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut files = Vec::with_capacity(ops.len());
    for op in ops {
        added = added.saturating_add(op.stats.added);
        removed = removed.saturating_add(op.stats.removed);
        let mut entry = json!({
            "path": op.path.display().to_string(),
            "shown": op.shown,
            "op": op_name_of(op),
            "status": verb(op),
            "added": op.stats.added,
            "removed": op.stats.removed,
        });
        if let (Some((to, to_shown)), Some(map)) = (&op.target, entry.as_object_mut()) {
            map.insert("to".to_owned(), json!(to.display().to_string()));
            map.insert("to_shown".to_owned(), json!(to_shown));
        }
        files.push(entry);
    }
    json!({
        "dry_run": dry_run,
        "count": ops.len(),
        "added": added,
        "removed": removed,
        "files": files,
    })
}

fn shorten(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OutputLimits;
    use crate::testutil::{ctx_in, ctx_with, run, run_err, run_ok};
    use std::fs;

    fn write(dir: &Path, name: &str, text: &str) {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).unwrap()
    }

    #[tokio::test]
    async fn structured_changes_write_edit_move_and_delete_together() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/a.py", "x = 1\ny = 2\n");
        write(dir.path(), "old.txt", "gone\n");
        write(dir.path(), "trash.txt", "bye\n");
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok(
            "apply_patch",
            json!({
                "changes": [
                    {"op": "write", "path": "docs/new.md", "content": "# Notes\nbody\n"},
                    {"op": "edit", "path": "src/a.py", "old_string": "x = 1", "new_string": "x = 10"},
                    {"op": "move", "path": "old.txt", "to": "archive/old.txt"},
                    {"op": "delete", "path": "trash.txt"}
                ]
            }),
            &ctx,
        )
        .await;
        assert!(!dir.path().join("old.txt").exists());
        assert_eq!(read(dir.path(), "archive/old.txt"), "gone\n");
        assert_eq!(read(dir.path(), "docs/new.md"), "# Notes\nbody\n");
        assert_eq!(read(dir.path(), "src/a.py"), "x = 10\ny = 2\n");
        assert!(!dir.path().join("trash.txt").exists());
        assert!(out.content.starts_with("Applied 4 changes:"), "{}", out.content);
        assert!(out.content.contains("created docs/new.md (+2 -0)"), "{}", out.content);
        assert!(out.content.contains("edited src/a.py (+1 -1)"), "{}", out.content);
        assert!(out.content.contains("moved old.txt -> archive/old.txt (+0 -0)"), "{}", out.content);
        assert!(out.content.contains("deleted trash.txt (+0 -1)"), "{}", out.content);
        assert_eq!(out.metadata["count"], 4);
        assert_eq!(out.metadata["added"], 3);
        assert_eq!(out.metadata["removed"], 2);
    }

    #[tokio::test]
    async fn dry_run_validates_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "f.txt", "one\n");
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok(
            "apply_patch",
            json!({"dry_run": true, "changes": [
                {"op": "write", "path": "new.txt", "content": "two\n"},
                {"op": "edit", "path": "f.txt", "old_string": "one", "new_string": "ONE"}
            ]}),
            &ctx,
        )
        .await;
        assert!(out.content.starts_with("Dry run: would apply 2 changes:"), "{}", out.content);
        assert_eq!(out.metadata["dry_run"], true);
        assert!(!dir.path().exists() || !dir.path().join("new.txt").exists());
        assert_eq!(read(dir.path(), "f.txt"), "one\n");
    }

    #[tokio::test]
    async fn invalid_changes_are_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "f.txt", "one\n");
        let ctx = ctx_in(dir.path(), &["secret"]);
        let msg = run_err(
            "apply_patch",
            json!({"changes": [
                {"op": "write", "path": "ok.txt", "content": "new\n"},
                {"op": "edit", "path": "f.txt", "old_string": "missing", "new_string": "x"}
            ]}),
            &ctx,
        )
        .await;
        assert!(msg.contains("old_string was not found"), "{msg}");
        assert!(!dir.path().join("ok.txt").exists(), "the first file was not written");
        assert_eq!(read(dir.path(), "f.txt"), "one\n");
        for (bad, want) in [
            (
                json!({"changes": [{"op": "edit", "path": "f.txt", "old_string": "one", "new_string": "one"}]}),
                "the same",
            ),
            (json!({"changes": [{"op": "write", "path": "f.txt"}]}), "needs `content`"),
            (json!({"changes": [{"op": "delete", "path": "f.txt", "content": "x"}]}), "does not go with"),
            (json!({"changes": [{"op": "move", "path": "f.txt"}]}), "needs `to`"),
            (json!({"changes": []}), "empty"),
            (json!({"changes": [{"op": "write", "path": "secret/x", "content": "x"}]}), "may not access"),
            (
                json!({"changes": [{"op": "write", "path": "f.txt", "content": "a"}, {"op": "delete", "path": "f.txt"}]}),
                "more than once",
            ),
            (json!({"diff": "--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-one\n+ONE\n", "changes": []}), "exactly one"),
            (json!({"content": "x"}), "unknown field"),
        ] {
            let msg = run_err("apply_patch", bad, &ctx).await;
            assert!(msg.contains(want), "missing {want:?} in {msg}");
        }
        assert_eq!(read(dir.path(), "f.txt"), "one\n");
    }

    #[tokio::test]
    async fn several_edits_of_one_file_are_applied_in_their_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "one\ntwo\nthree\n").unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let edit = |path: &str, old: &str, new: &str| json!({"op": "edit", "path": path, "old_string": old, "new_string": new});
        let changes = json!({"changes": [
            edit("f.txt", "one", "1"),
            {"op": "write", "path": "new.txt", "content": "a b\n"},
            edit("./f.txt", "1\ntwo", "1\n2"),
            edit("new.txt", "b", "c"),
        ]});
        run_ok("apply_patch", changes, &ctx).await;
        assert_eq!((read(dir.path(), "f.txt"), read(dir.path(), "new.txt")), ("1\n2\nthree\n".into(), "a c\n".into()));
        // One that does not fit leaves the file as it was.
        let changes = json!({"changes": [edit("f.txt", "three", "3"), edit("f.txt", "three", "4")]});
        let msg = run_err("apply_patch", changes, &ctx).await;
        assert!(msg.contains("was not found in f.txt"), "{msg}");
        assert_eq!(read(dir.path(), "f.txt"), "1\n2\nthree\n");
    }

    #[tokio::test]
    async fn unified_diff_updates_creates_deletes_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/a.txt", "one\ntwo\nthree\n");
        write(dir.path(), "gone.txt", "bye\n");
        write(dir.path(), "old.txt", "moved\n");
        let diff = "\
diff --git a/src/a.txt b/src/a.txt
--- a/src/a.txt
+++ b/src/a.txt
@@ -1,3 +1,3 @@
 one
-two
+TWO
 three
diff --git a/added.txt b/added.txt
new file mode 100644
--- /dev/null
+++ b/added.txt
@@ -0,0 +1,2 @@
+hello
+world
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old.txt b/new.txt
similarity index 100%
rename from old.txt
rename to new.txt
";
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
        assert_eq!(read(dir.path(), "src/a.txt"), "one\nTWO\nthree\n");
        assert_eq!(read(dir.path(), "added.txt"), "hello\nworld\n");
        assert!(!dir.path().join("gone.txt").exists());
        assert!(!dir.path().join("old.txt").exists());
        assert_eq!(read(dir.path(), "new.txt"), "moved\n");
        assert!(out.content.contains("edited src/a.txt (+1 -1)"), "{}", out.content);
        assert!(out.content.contains("created added.txt (+2 -0)"), "{}", out.content);
        assert!(out.content.contains("deleted gone.txt (+0 -1)"), "{}", out.content);
        assert!(out.content.contains("moved old.txt -> new.txt"), "{}", out.content);
    }

    #[tokio::test]
    async fn unified_diff_is_strict_about_context_and_hunk_headers() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "f.txt", "one\ntwo\nthree\n");
        let ctx = ctx_in(dir.path(), &[]);
        let bad_context = "--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n-one\n+ONE\n+extra\n WRONG\n";
        let msg = run_err("apply_patch", json!({"diff": bad_context}), &ctx).await;
        assert!(msg.contains("does not match") || msg.contains("more context"), "{msg}");
        let bad_count = "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n";
        let msg = run_err("apply_patch", json!({"diff": bad_count}), &ctx).await;
        assert!(msg.contains("hunk ends before its declared line counts"), "{msg}");
        let bad_header = "--- a/f.txt\n+++ b/f.txt\n@@ -1,1 +1,1\n-one\n+ONE\n";
        let msg = run_err("apply_patch", json!({"diff": bad_header}), &ctx).await;
        assert!(msg.contains("hunk header"), "{msg}");
        let garbage = "this is not a diff";
        let msg = run_err("apply_patch", json!({"diff": garbage}), &ctx).await;
        assert!(msg.contains("unrecognized diff line"), "{msg}");
        assert_eq!(read(dir.path(), "f.txt"), "one\ntwo\nthree\n");
    }

    #[tokio::test]
    async fn unified_diff_handles_crlf_and_missing_final_newline() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "win.txt", "a\r\nb\r\n");
        write(dir.path(), "nonl.txt", "x\ny");
        let diff = "\
--- a/win.txt
+++ b/win.txt
@@ -1,2 +1,2 @@
 a
-b
+B
--- a/nonl.txt
+++ b/nonl.txt
@@ -1,2 +1,2 @@
 x
-y
\\ No newline at end of file
+z
\\ No newline at end of file
";
        let ctx = ctx_in(dir.path(), &[]);
        run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
        assert_eq!(read(dir.path(), "win.txt"), "a\r\nB\r\n");
        assert_eq!(read(dir.path(), "nonl.txt"), "x\nz");
    }

    #[tokio::test]
    async fn unified_diff_inserts_at_the_start_and_handles_empty_context_lines() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "f.txt", "one\ntwo\n");
        let diff = "--- a/f.txt\n+++ b/f.txt\n@@ -0,0 +1 @@\n+zero\n@@ -1,3 +2,4 @@\n one\n \n+extra\n two\n";
        // The file has no blank second line: strict matching refuses it.
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("apply_patch", json!({"diff": diff}), &ctx).await;
        assert!(msg.contains("does not match"), "{msg}");
        write(dir.path(), "f.txt", "one\n\ntwo\n");
        run_ok("apply_patch", json!({"diff": diff}), &ctx).await;
        assert_eq!(read(dir.path(), "f.txt"), "zero\none\n\nextra\ntwo\n");
    }

    #[tokio::test]
    async fn a_failed_apply_rolls_back_files_already_changed() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "keep.txt", "original\n");
        write(dir.path(), "blocker", "not a directory\n");
        let ctx = ctx_in(dir.path(), &[]);
        let guard = Arc::clone(&ctx.guard);
        let good = PreparedOp {
            kind: PreparedKind::Write,
            path: ctx.cwd.join("keep.txt"),
            shown: "keep.txt".into(),
            target: None,
            bytes: b"changed\n".to_vec(),
            original: Some(b"original\n".to_vec()),
            permissions: Some(fs::metadata(dir.path().join("keep.txt")).unwrap().permissions()),
            existed: true,
            stats: LineStats { added: 1, removed: 1 },
        };
        let bad = PreparedOp {
            kind: PreparedKind::Write,
            path: ctx.cwd.join("blocker").join("child.txt"),
            shown: "blocker/child.txt".into(),
            target: None,
            bytes: b"x".to_vec(),
            original: None,
            permissions: None,
            existed: false,
            stats: LineStats { added: 1, removed: 0 },
        };
        let err = apply_prepared(&guard, &[good, bad]).unwrap_err();
        assert!(err.contains("rolled back"), "{err}");
        assert_eq!(read(dir.path(), "keep.txt"), "original\n");
    }

    #[tokio::test]
    async fn a_failed_delete_or_create_restores_earlier_changes_in_a_real_call() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "gone.txt", "gone\n");
        write(dir.path(), "blocker", "file\n");
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err(
            "apply_patch",
            json!({"changes": [
                {"op": "delete", "path": "gone.txt"},
                {"op": "write", "path": "blocker/child.txt", "content": "x"}
            ]}),
            &ctx,
        )
        .await;
        assert!(msg.contains("blocker/child.txt") || msg.contains("not a directory"), "{msg}");
        assert_eq!(read(dir.path(), "gone.txt"), "gone\n");
    }

    #[tokio::test]
    async fn moves_refuse_an_existing_destination_and_delete_refuses_directories() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "a\n");
        write(dir.path(), "b.txt", "b\n");
        fs::create_dir(dir.path().join("sub")).unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg =
            run_err("apply_patch", json!({"changes": [{"op": "move", "path": "a.txt", "to": "b.txt"}]}), &ctx).await;
        assert!(msg.contains("already exists"), "{msg}");
        let msg = run_err("apply_patch", json!({"changes": [{"op": "delete", "path": "sub"}]}), &ctx).await;
        assert!(msg.contains("is a directory"), "{msg}");
        assert_eq!(read(dir.path(), "a.txt"), "a\n");
        assert_eq!(read(dir.path(), "b.txt"), "b\n");
    }

    #[tokio::test]
    async fn input_over_the_size_limit_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let big = "x".repeat(MAX_PATCH_BYTES + 1);
        let out = run("apply_patch", json!({"changes": [{"op": "write", "path": "f", "content": big}]}), &ctx).await;
        assert!(out.is_error && out.content.contains("larger than"), "{}", out.content);
    }

    #[test]
    fn patch_target_paths_reads_structured_changes_and_diffs() {
        let paths = patch_target_paths(&json!({"changes": [
            {"op": "write", "path": "src/a.rs", "content": "x"},
            {"op": "move", "path": "old/name.rs", "to": "new/name.rs"},
            {"op": "delete", "path": "gone.txt"}
        ]}))
        .unwrap();
        assert_eq!(paths, ["src/a.rs", "old/name.rs", "new/name.rs", "gone.txt"]);
        let diff = "diff --git a/old.txt b/new.txt\nrename from old.txt\nrename to new.txt\n";
        assert_eq!(patch_target_paths(&json!({"diff": diff})).unwrap(), ["old.txt", "new.txt"]);
        let diff =
            "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hi\n--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n";
        assert_eq!(patch_target_paths(&json!({"diff": diff})).unwrap(), ["new.txt", "gone.txt"]);
        let err = patch_target_paths(&json!({"changes": []})).unwrap_err();
        assert!(err.contains("empty"), "{err}");
        let err = patch_target_paths(&json!({"changes": [{"op": "write", "path": "x"}]})).unwrap_err();
        assert!(err.contains("content"), "{err}");
        assert!(patch_target_paths(&json!({"changes": [], "diff": "x"})).is_err());
        assert!(patch_target_paths(&json!({"diff": "nonsense"})).is_err());
    }

    #[tokio::test]
    async fn line_stats_large_write_and_crlf_edit_report_counts() {
        let stats = line_stats(Some("a\r\nb\r\n"), Some("a\r\nc\r\nd\r\n"));
        assert_eq!(stats, LineStats { added: 2, removed: 1 });
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "f", "a\r\nb\r\n");
        let ctx = ctx_in(dir.path(), &[]);
        let out = run(
            "apply_patch",
            json!({"changes": [{"op": "edit", "path": "f", "old_string": "b", "new_string": "B"}]}),
            &ctx,
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.metadata["files"][0]["added"], 1);
        assert_eq!(out.metadata["files"][0]["removed"], 1);
    }

    #[tokio::test]
    async fn a_tight_output_limit_still_cuts_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_with(dir.path(), OutputLimits { max_bytes: 60, ..OutputLimits::default() });
        let out = run(
            "apply_patch",
            json!({"dry_run": true, "changes": [{"op": "write", "path": "a-very-long-name.txt", "content": "x"}]}),
            &ctx,
        )
        .await;
        assert!(out.truncated && out.content.len() <= 60, "{}", out.content);
    }
}
