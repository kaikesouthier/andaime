//! `edit`: replace an exact string in a file, atomically.

use crate::beneath::{Opened, Target};
use crate::error::{ToolError, blocking};
use crate::fsutil::{FileLocks, looks_binary};
use crate::input::parse;
use crate::text::plural;
use crate::{PathGuard, Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

/// Files larger than this are not edited (the whole file is held in memory).
pub(crate) const MAX_EDIT_BYTES: u64 = 32 * 1024 * 1024;
/// Lines of an ambiguous match listed in the error.
const MAX_LISTED_LINES: usize = 20;
/// How much of the file a text that was not found is answered with.
const MAX_NEAR_LINES: usize = 40;
const MAX_NEAR_BYTES: usize = 3000;

pub(crate) struct EditTool {
    locks: Arc<FileLocks>,
}

impl EditTool {
    pub(crate) fn new(locks: Arc<FileLocks>) -> Self {
        Self { locks }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(alias = "file_path", alias = "filePath")]
    path: String,
    #[serde(alias = "oldString", alias = "old_text", alias = "oldText")]
    old_string: String,
    #[serde(alias = "newString", alias = "new_text", alias = "newText")]
    new_string: String,
    #[serde(default, alias = "replaceAll")]
    replace_all: Option<bool>,
}

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".to_owned(),
            description: "Replace text in a file. `old_string` must be exactly what the file has, with its \
                          indentation and without read's line numbers, and must occur only once: take in enough \
                          lines around it, or set `replace_all`."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"},
                    "replace_all": {"type": "boolean"}
                },
                "required": ["path", "old_string", "new_string"]
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        self.edit(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn mutates_files(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

impl EditTool {
    async fn edit(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        let input: Input = parse(input)?;
        if input.old_string.is_empty() {
            return Err(ToolError::Input(
                "old_string is empty; to create or replace a whole file use write".to_owned(),
            ));
        }
        if input.old_string == input.new_string {
            return Err(ToolError::Input("old_string and new_string are the same, so nothing would change".to_owned()));
        }
        let path = ctx.guard.resolve(&ctx.cwd, &input.path)?;
        tracing::debug!(path = %path.display(), "edit");
        let _lock = self.locks.lock(&path).await;
        let guard = Arc::clone(&ctx.guard);
        blocking(move || edit_file(&guard, &path, &input)).await
    }
}

fn edit_file(guard: &PathGuard, path: &Path, input: &Input) -> Result<ToolOutput, ToolError> {
    let shown = input.path.as_str();
    let target = Target::new(guard, path, false).map_err(|e| ToolError::io("edit", shown, e))?;
    let (file, meta) = match target.open().map_err(|e| ToolError::io("edit", shown, e))? {
        Opened::File(file, meta) => (file, meta),
        Opened::Dir => return Err(ToolError::IsDir { path: shown.to_owned(), hint: "pass the path of a file" }),
        Opened::Other => return Err(ToolError::NotFile(shown.to_owned())),
    };
    if meta.len() > MAX_EDIT_BYTES {
        return Err(ToolError::TooLarge { path: shown.to_owned(), size: meta.len(), max: MAX_EDIT_BYTES });
    }
    if meta.permissions().readonly() {
        return Err(ToolError::ReadOnly(shown.to_owned()));
    }
    let mut bytes = Vec::new();
    // At most a byte past the limit, should the file grow after its size was read.
    file.take(MAX_EDIT_BYTES + 1).read_to_end(&mut bytes).map_err(|e| ToolError::io("read", shown, e))?;
    let size = bytes.len() as u64;
    if size > MAX_EDIT_BYTES {
        return Err(ToolError::TooLarge { path: shown.to_owned(), size, max: MAX_EDIT_BYTES });
    }
    if looks_binary(&bytes) {
        return Err(ToolError::Binary(shown.to_owned()));
    }
    let text = String::from_utf8(bytes).map_err(|_| ToolError::NotUtf8(shown.to_owned()))?;
    let plan = plan(&text, &input.old_string, &input.new_string, input.replace_all.unwrap_or(false), shown)?;
    target.replace(plan.text.as_bytes(), Some(meta.permissions())).map_err(|e| ToolError::io("write", shown, e))?;
    let summary = if plan.count == 1 {
        format!("Edited {shown}: 1 replacement at line {}.", plan.first_line)
    } else {
        format!("Edited {shown}: {} (the first at line {}).", plural(plan.count, "replacement"), plan.first_line)
    };
    Ok(ToolOutput::ok(summary).with_metadata(json!({
        "path": path.display().to_string(),
        "replacements": plan.count,
        "first_line": plan.first_line,
        "crlf": plan.crlf,
    })))
}

/// An edit worked out in memory.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) text: String,
    pub(crate) count: usize,
    /// 1-based line where the first replacement starts.
    pub(crate) first_line: usize,
    /// The strings were matched and written with CRLF line endings.
    pub(crate) crlf: bool,
}

/// Applies the edit to `text`. When the file uses CRLF and the strings carry plain `\n`, the
/// strings are converted to CRLF first; a file mixing both endings also gets a try with the
/// strings as given.
pub(crate) fn plan(text: &str, old: &str, new: &str, replace_all: bool, shown: &str) -> Result<Plan, ToolError> {
    let convert = text.contains("\r\n") && !old.contains('\r') && !new.contains('\r');
    let mut tries = Vec::with_capacity(2);
    if convert {
        tries.push((old.replace('\n', "\r\n"), new.replace('\n', "\r\n"), true));
    }
    if !convert || old.contains('\n') {
        tries.push((old.to_owned(), new.to_owned(), false));
    }
    for (old, new, crlf) in &tries {
        let count = text.matches(old.as_str()).count();
        if count == 0 {
            continue;
        }
        let lines = match_lines(text, old, MAX_LISTED_LINES + 1);
        if count > 1 && !replace_all {
            let mut listed: Vec<String> = lines.iter().take(MAX_LISTED_LINES).map(usize::to_string).collect();
            if count > MAX_LISTED_LINES {
                listed.push("...".to_owned());
            }
            return Err(ToolError::Ambiguous { path: shown.to_owned(), count, lines: listed.join(", ") });
        }
        // Work out the result's size before building it: replace_all can multiply a file.
        let replaced = if replace_all { count } else { 1 };
        let size = (text.len() as u64)
            .saturating_sub((replaced as u64).saturating_mul(old.len() as u64))
            .saturating_add((replaced as u64).saturating_mul(new.len() as u64));
        if size > MAX_EDIT_BYTES {
            return Err(ToolError::TooLarge { path: shown.to_owned(), size, max: MAX_EDIT_BYTES });
        }
        let text = if replace_all { text.replace(old.as_str(), new) } else { text.replacen(old.as_str(), new, 1) };
        let first_line = lines.first().copied().unwrap_or(1);
        return Ok(Plan { text, count, first_line, crlf: *crlf });
    }
    Err(ToolError::NoMatch { path: shown.to_owned(), near: near(text, old) })
}

/// How the message about a text that is not there ends: with what the file has where it was meant, so
/// that nobody has to read the file again for it.
fn near(text: &str, old: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = place_of(&lines, old) else {
        return ", and nothing in the file comes close to it; read the file again and copy the text from it, without its \
                line numbers."
            .to_owned();
    };
    let mut near = String::new();
    for line in lines.iter().skip(start).take(old.lines().count().clamp(3, MAX_NEAR_LINES)) {
        if near.len() + line.len() > MAX_NEAR_BYTES {
            break;
        }
        near.push_str(line);
        near.push('\n');
    }
    if near.is_empty() {
        return "; read the file again and copy the text from it, without its line numbers.".to_owned();
    }
    format!(". From line {} on, where it comes closest, the file has:\n\n{near}", start + 1)
}

/// The index of the line where most of the lines of `old` are found, whatever their indentation; with none
/// of them, of the line that shares most of the words of its longest.
fn place_of(lines: &[&str], old: &str) -> Option<usize> {
    let mut found: HashMap<&str, Vec<usize>> = HashMap::new();
    for (at, line) in lines.iter().enumerate().filter(|(_, l)| l.trim().len() > 3) {
        found.entry(line.trim()).or_default().push(at);
    }
    let mut votes: BTreeMap<usize, usize> = BTreeMap::new();
    for (nth, line) in old.lines().enumerate() {
        for at in found.get(line.trim()).into_iter().flatten().take(MAX_NEAR_LINES) {
            *votes.entry(at.saturating_sub(nth)).or_default() += 1;
        }
    }
    if let Some((start, _)) = votes.into_iter().max_by_key(|(start, n)| (*n, Reverse(*start))) {
        return Some(start);
    }
    let (nth, longest) = old.lines().enumerate().max_by_key(|(_, l)| l.trim().len())?;
    let wanted: HashSet<&str> = words(longest).collect();
    let shares = |line: &str| words(line).collect::<HashSet<_>>().intersection(&wanted).count();
    let (at, shared) = lines.iter().map(|l| shares(l)).enumerate().max_by_key(|(at, n)| (*n, Reverse(*at)))?;
    (shared > 0 && shared * 2 >= wanted.len()).then(|| at.saturating_sub(nth))
}

fn words(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2)
}

/// The 1-based lines where the first `max` matches of `needle` start.
fn match_lines(text: &str, needle: &str, max: usize) -> Vec<usize> {
    let mut lines = Vec::new();
    let mut line = 1;
    let mut counted_to = 0;
    for (start, _) in text.match_indices(needle).take(max) {
        line += text.get(counted_to..start).map_or(0, |gap| gap.matches('\n').count());
        counted_to = start;
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, run_err, run_ok};

    async fn edit_in(dir: &std::path::Path, input: Value) -> Result<String, String> {
        let ctx = ctx_in(dir, &[]);
        let out = crate::testutil::run("edit", input, &ctx).await;
        if out.is_error { Err(out.content) } else { Ok(out.content) }
    }

    fn file(dir: &std::path::Path, text: &str) {
        std::fs::write(dir.join("f.txt"), text).unwrap();
    }

    fn content(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("f.txt")).unwrap()
    }

    #[tokio::test]
    async fn replaces_a_unique_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        file(dir.path(), "fn a() {}\nfn b() {}\n");
        let ctx = ctx_in(dir.path(), &[]);
        let input = json!({"path": "f.txt", "old_string": "fn b() {}", "new_string": "fn b() { todo() }"});
        let out = run_ok("edit", input, &ctx).await;
        assert_eq!(out.content, "Edited f.txt: 1 replacement at line 2.");
        assert_eq!(out.metadata["replacements"], 1);
        assert_eq!(content(dir.path()), "fn a() {}\nfn b() { todo() }\n");
    }

    /// Models that learned other tools name the fields as those do.
    #[tokio::test]
    async fn the_names_other_tools_give_the_fields_are_understood() {
        let dir = tempfile::tempdir().unwrap();
        for (old, new) in [("oldString", "newString"), ("old_text", "new_text")] {
            file(dir.path(), "a\na\n");
            edit_in(dir.path(), json!({"filePath": "f.txt", old: "a", new: "b", "replaceAll": true})).await.unwrap();
            assert_eq!(content(dir.path()), "b\nb\n");
        }
    }

    #[tokio::test]
    async fn an_ambiguous_match_is_refused_and_names_the_lines() {
        let dir = tempfile::tempdir().unwrap();
        file(dir.path(), "x = 1\ny = 2\nx = 1\n");
        let msg = edit_in(dir.path(), json!({"path": "f.txt", "old_string": "x = 1", "new_string": "x = 3"}))
            .await
            .unwrap_err();
        assert!(msg.starts_with("old_string occurs 2 times in f.txt (lines 1, 3)"), "{msg}");
        assert_eq!(content(dir.path()), "x = 1\ny = 2\nx = 1\n", "nothing changed");
    }

    #[tokio::test]
    async fn replace_all_replaces_every_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        file(dir.path(), "a a\nb\na\n");
        let out =
            edit_in(dir.path(), json!({"path": "f.txt", "old_string": "a", "new_string": "c", "replace_all": true}))
                .await
                .unwrap();
        assert_eq!(out, "Edited f.txt: 3 replacements (the first at line 1).");
        assert_eq!(content(dir.path()), "c c\nb\nc\n");
    }

    #[tokio::test]
    async fn a_missing_old_string_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        file(dir.path(), "hello\n");
        let msg = edit_in(dir.path(), json!({"path": "f.txt", "old_string": "goodbye", "new_string": "x"}))
            .await
            .unwrap_err();
        assert!(msg.starts_with("old_string was not found in f.txt"), "{msg}");
        assert!(msg.contains("nothing in the file comes close"), "{msg}");
    }

    #[tokio::test]
    async fn pointless_and_impossible_edits_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        file(dir.path(), "hello\n");
        std::fs::write(dir.path().join("bin"), b"a\0b").unwrap();
        std::fs::write(dir.path().join("latin1"), b"caf\xe9\n").unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("edit", json!({"path": "f.txt", "old_string": "hello", "new_string": "hello"}), &ctx).await;
        assert!(msg.contains("the same"), "{msg}");
        let msg = run_err("edit", json!({"path": "f.txt", "old_string": "", "new_string": "x"}), &ctx).await;
        assert!(msg.contains("old_string is empty"), "{msg}");
        let msg = run_err("edit", json!({"path": "gone.txt", "old_string": "a", "new_string": "b"}), &ctx).await;
        assert_eq!(msg, "gone.txt does not exist");
        let msg = run_err("edit", json!({"path": "bin", "old_string": "a", "new_string": "b"}), &ctx).await;
        assert!(msg.contains("binary"), "{msg}");
        let msg = run_err("edit", json!({"path": "latin1", "old_string": "caf", "new_string": "b"}), &ctx).await;
        assert!(msg.contains("not valid UTF-8"), "{msg}");
        let msg = run_err("edit", json!({"path": ".", "old_string": "a", "new_string": "b"}), &ctx).await;
        assert!(msg.contains("is a directory"), "{msg}");
    }

    #[test]
    fn what_is_not_there_is_answered_with_what_comes_closest() {
        let text = "use a;\n\nfn first() {\n    let x = 1;\n    call(x);\n}\n\nfn second() {\n    call(2);\n}\n";
        // Another indentation, and one line that is no longer so.
        let msg = near(text, "fn first() {\n  let x = 7;\n  call(x);\n}");
        assert_eq!(
            msg,
            ". From line 3 on, where it comes closest, the file has:\n\nfn first() {\n    let x = 1;\n    call(x);\n}\n"
        );
        // No line is there as it was given; one shares its words.
        assert!(near("a = 1\nreturn load(user, team)\n", "return load(user)").contains("From line 2 on"), "by words");
        assert!(near(text, "class Other:").contains("nothing in the file comes close"));
        assert!(near("", "x").contains("nothing in the file"));
        let long = format!("start here\n{}", "y".repeat(2 * MAX_NEAR_BYTES));
        assert!(near(&long, "start here\nand more").len() < MAX_NEAR_BYTES);
    }

    #[tokio::test]
    async fn crlf_files_match_plain_newlines_and_stay_crlf() {
        let dir = tempfile::tempdir().unwrap();
        file(dir.path(), "one\r\ntwo\r\nthree\r\n");
        let out = edit_in(dir.path(), json!({"path": "f.txt", "old_string": "one\ntwo", "new_string": "1\n2\n2.5"}))
            .await
            .unwrap();
        assert_eq!(out, "Edited f.txt: 1 replacement at line 1.");
        assert_eq!(content(dir.path()), "1\r\n2\r\n2.5\r\nthree\r\n");
        // A single-line match in a CRLF file writes new lines as CRLF too.
        edit_in(dir.path(), json!({"path": "f.txt", "old_string": "three", "new_string": "3\n4"})).await.unwrap();
        assert_eq!(content(dir.path()), "1\r\n2\r\n2.5\r\n3\r\n4\r\n");
    }

    #[test]
    fn a_file_mixing_line_endings_still_matches_plain_newlines() {
        let plan = plan("a\r\nb\nc\nd\r\n", "b\nc", "x\ny", false, "f").unwrap();
        assert_eq!(plan.text, "a\r\nx\ny\nd\r\n");
        assert!(!plan.crlf);
        assert_eq!(plan.first_line, 2);
    }

    #[test]
    fn match_lines_counts_newlines_between_matches() {
        assert_eq!(match_lines("a\nb a\n\na", "a", 10), [1, 2, 4]);
        assert_eq!(match_lines("aaaa", "a", 2), [1, 1]);
    }

    #[test]
    fn many_matches_list_a_bounded_number_of_lines() {
        let text = "x\n".repeat(100);
        let msg = plan(&text, "x", "y", false, "f").unwrap_err().to_string();
        assert!(msg.contains("occurs 100 times") && msg.contains("19, 20, ..."), "{msg}");
    }
}
