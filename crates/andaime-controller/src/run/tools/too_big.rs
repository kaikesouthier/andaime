//! Files that a worker left out of a commit because they are too large or a program that a build
//! made, and what their agent is told of them.
//!
//! What is tested, merged and given to others is the commit, so an agent whose test needs such a
//! file has to know that it is not there. It is stopped once for that, since what `finish` says when
//! it ends a session is read by nobody who could still do something. After that the files are named
//! in every answer that comes of a commit, for a test that fails without them.

use super::text;
use crate::run::{Caller, RunCtx};
use andaime_store::{Level, NewEvent, StoreError};
use serde_json::Value;

/// How many of a task's latest events are read for what its agent was told already.
const EVENTS_READ: u32 = 200;

/// The files, by path and size, the largest first.
struct TooBig<'a> {
    files: Vec<(&'a str, u64)>,
    /// Those of them that a build made.
    built: Vec<&'a str>,
    /// How many there are, named or not.
    count: usize,
    /// The largest file a commit takes.
    most: u64,
    /// Whether the branch has nothing else.
    alone: bool,
}

impl<'a> TooBig<'a> {
    /// What the worker's answer to `commit` says of them. An older worker says nothing.
    fn of(commit: &'a Value) -> Option<Self> {
        let list = |key: &str| commit.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let number = |of: &Value, key: &str| of.get(key).and_then(Value::as_u64).unwrap_or_default();
        let files: Vec<_> = list("too_big").iter().map(|file| (text(file, "path"), number(file, "bytes"))).collect();
        let is_built = |file: &&Value| file.get("built").and_then(Value::as_bool).unwrap_or_default();
        let built = list("too_big").iter().filter(is_built).map(|file| text(file, "path")).collect();
        let count = usize::try_from(number(commit, "too_big_count")).unwrap_or_default().max(files.len());
        let (most, alone) = (number(commit, "max_file_bytes"), list("files").is_empty());
        (!files.is_empty()).then_some(Self { files, built, count, most, alone })
    }

    fn named(&self) -> String {
        let built = |path: &str| if self.built.contains(&path) { ", built" } else { "" };
        let files: Vec<String> =
            self.files.iter().map(|(path, bytes)| format!("{path} ({}{})", size(*bytes), built(path))).collect();
        let more = self.count - self.files.len();
        files.join(", ") + &if more > 0 { format!(" and {more} more") } else { String::new() }
    }

    fn news(&self) -> String {
        format!(
            "your commit leaves out what does not belong in the repository: {}. One file may have {}, and a program \
             that a build makes is built again where it is needed. {}They are still \
             in your folder, but the done-test, the merge gate and the other agents do not have them. Once committed, \
             a file is in every copy of the repository for ever, even after you delete it. So keep them out:\n\
             - Does a test or the product need the file? Commit its address, its size and its SHA-256, and a small \
             script that fetches it where it is needed and checks it.\n\
             - Is a part of it enough? Make a small sample and commit that.\n\
             - Did only you need it, as a download, a cache or a build? Name it in `.gitignore`.\n\
             - Must a built program be in the repository all the same? Name it there with `!` before it.\n\
             Is your work complete without them? Then call again as it is: this stops you only once.",
            self.named(),
            size(self.most),
            if self.alone { "Nothing else was changed, so your branch is empty. " } else { "" },
        )
    }

    fn note(&self) -> String {
        format!(
            "\n\nNote: these files are too large or built, and not in your commit, so nothing that was tried or checked \
             here has them: {}. What needs one must build it, fetch it by its address and SHA-256, or do with a small \
             sample.",
            self.named()
        )
    }
}

/// `bytes` for a person: `4.2 GB`, `20 MB`.
fn size(bytes: u64) -> String {
    let tenths = |unit: u64| {
        let tenths = bytes.saturating_mul(10) / unit;
        if tenths.is_multiple_of(10) { (tenths / 10).to_string() } else { format!("{}.{}", tenths / 10, tenths % 10) }
    };
    if bytes >= 1 << 30 { format!("{} GB", tenths(1 << 30)) } else { format!("{} MB", tenths(1 << 20)) }
}

/// What the agent of `task` is told of the files that `commit`, the worker's answer, left out. `Err`
/// stops it: it was not told of all of them before. Otherwise what is added to whatever it is
/// answered, which is nothing in most cases.
pub(super) async fn told(
    ctx: &RunCtx,
    caller: &Caller,
    task: &str,
    commit: &Value,
) -> Result<Result<String, String>, StoreError> {
    let Some(files) = TooBig::of(commit) else { return Ok(Ok(String::new())) };
    let title = format!("{} left large files out of its commit", caller.agent);
    let mut before = ctx.store.subject_events(task, EVENTS_READ).await?;
    before.retain(|event| event.title == title);
    if files.files.iter().all(|(path, _)| before.iter().any(|event| event.detail.contains(path))) {
        return Ok(Ok(files.note()));
    }
    let event = NewEvent {
        level: Level::Info,
        kind: "task",
        subject: task.to_owned(),
        title,
        detail: files.named(),
        link: "tasks",
    };
    ctx.store.add_event(event).await?;
    Ok(Err(files.news()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sizes_and_files_are_said_for_a_person() {
        assert_eq!((size(20 << 20), size((31 << 20) + (1 << 19))), ("20 MB".to_owned(), "31.5 MB".to_owned()));
        assert_eq!(size(4_509_715_661), "4.2 GB");
        for none in [json!({"commit": "a"}), json!({"too_big": [], "too_big_count": 0, "max_file_bytes": 1})] {
            assert!(TooBig::of(&none).is_none());
        }
        let commit = json!({"too_big": [{"path": "a.db", "bytes": 1_u64 << 31}], "too_big_count": 3, "files": []});
        let files = TooBig::of(&commit).unwrap();
        assert_eq!(files.named(), "a.db (2 GB) and 2 more");
        assert!(files.news().contains("your branch is empty"));
        let commit = json!({"too_big": [{"path": "cmd/a", "bytes": 9 << 20, "built": true}], "files": ["a.go"]});
        let files = TooBig::of(&commit).unwrap();
        assert_eq!(files.named(), "cmd/a (9 MB, built)");
        assert!(files.news().contains("with `!` before it") && files.note().contains("must build it"));
    }
}
