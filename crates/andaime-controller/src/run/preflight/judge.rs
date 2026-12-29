//! What one check of a preflight says: it passes, it fails, or nobody can tell.

use crate::run::gate::attempt::{counts_against, no_memory, tail};
use crate::run::gate::baseline;
use crate::run::gate::env;
use crate::run::repo::first_line;
use andaime_core::ToolOutput;
use andaime_store::TestCounts;
use serde_json::Value;

/// The end of the reason why no tools could be made that the model gets.
const LOG_TAIL: usize = 4096;

pub(super) enum Judged {
    Passed,
    Failed(String),
    Unknown(String),
}

/// What programs say when they can write no more.
const NO_ROOM: [&str; 5] =
    ["No space left on device", "ENOSPC", "Out of diskspace", "database or disk is full", "Disk quota exceeded"];

/// Whether a check that did not pass says that its disk was full. That is mostly the check's own
/// doing: one that leaves a copy of the project behind for each of its tests fills the folder for
/// temporary files, and then every test fails, whatever the change is. The change goes to the
/// gate, whose checks say whether it is right; a change that fills the disk itself fails there too.
fn no_room(out: &ToolOutput) -> bool {
    let passed = !out.is_error && out.metadata.get("exit_code").and_then(Value::as_i64) == Some(0);
    !passed && NO_ROOM.iter().any(|said| out.content.contains(said))
}

pub(super) fn judge(out: &ToolOutput, found: Option<TestCounts>, is_done_test: bool) -> Judged {
    let meta = &out.metadata;
    match env::no_tools(out) {
        Some(env::NoTools::Invalid(why)) => return Judged::Failed(tail(&why, LOG_TAIL)),
        Some(env::NoTools::Unavailable(why)) => return Judged::Unknown(first_line(&why)),
        None => {}
    }
    if let Some(why) = no_memory(out) {
        return Judged::Unknown(why.to_owned());
    }
    if no_room(out) {
        return Judged::Unknown("its disk was full while it ran".to_owned());
    }
    if meta.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return Judged::Unknown("the check timed out".to_owned());
    }
    match meta.get("exit_code").and_then(Value::as_i64) {
        Some(0) if !out.is_error => {
            if is_done_test {
                judge_done_test(out, found)
            } else {
                Judged::Passed
            }
        }
        Some(code) if code != 0 => Judged::Failed(baseline::report(out)),
        Some(_) => Judged::Unknown(first_line(&out.content)),
        None if meta.get("signal").is_some_and(|s| !s.is_null()) => {
            let sig = meta.get("signal").cloned().unwrap_or(Value::Null);
            Judged::Unknown(format!("the check was killed by signal {sig}"))
        }
        None => Judged::Unknown(if out.is_error {
            first_line(&out.content)
        } else {
            "the check exited without a code".to_owned()
        }),
    }
}

fn judge_done_test(out: &ToolOutput, found: Option<TestCounts>) -> Judged {
    match counts_against(found) {
        Some(why) => Judged::Failed(format!("{}\n\n{why}", baseline::report(out))),
        None => Judged::Passed,
    }
}
