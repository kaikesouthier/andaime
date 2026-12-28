//! Rules in code over an agent's recent turns: repeated errors, stalls, undone edits and
//! writes outside the file lease.

use andaime_agent::PathRules;
use andaime_core::ChatMessage;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::time::Duration;

/// How long without a file change or a new passing test flags an agent.
pub const STALL: Duration = Duration::from_secs(20 * 60);
/// A stalled agent must have taken this many turns in the stall. One that took fewer waited for
/// its models or its tools: when those are slow, so is everyone, and asking watchdogs about each
/// agent makes them slower still.
const STALL_TURNS: usize = 10;
/// ... and taken one this recently, so one that waits for a long tool call is not flagged.
const ACTIVE: Duration = Duration::from_secs(5 * 60);
/// How many times in a row, or undone, flags an agent.
pub const REPEATS: u32 = 3;
/// How the session's rules answer a write outside the lease.
const LEASE_REFUSAL: &str = "is outside this task's file lease";

/// A rule in code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    RepeatedError,
    Stalled,
    UndoneEdit,
    OutsideLease,
}

impl Rule {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::RepeatedError => "the same tool error three times in a row",
            Self::Stalled => "no new passing test and no file change for 20 minutes",
            Self::UndoneEdit => "the same edit undone three times",
            Self::OutsideLease => "a write outside the file lease",
        }
    }
}

/// What a rule found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flag {
    pub rule: Rule,
    pub detail: String,
}

/// One tool call of the agent and its result, as the store holds them.
#[derive(Clone, Debug, PartialEq)]
pub struct CallRecord {
    /// The seq of the answer that made the call.
    pub seq: u64,
    /// When the result was stored, Unix milliseconds.
    pub at: i64,
    pub name: String,
    pub args: Value,
    pub result: String,
    /// The tool failed (an error output or a refusal), as opposed to a command that exited
    /// non-zero.
    pub failed: bool,
}

impl CallRecord {
    /// The exit code a shell result ends with.
    fn exit_code(&self) -> Option<i64> {
        if self.name != "shell" {
            return None;
        }
        let tail = self.result.trim_end().rsplit_once("[exit code: ")?.1;
        tail.strip_suffix(']')?.parse().ok()
    }

    fn changed_a_file(&self) -> bool {
        matches!(self.name.as_str(), "write" | "edit") && !self.failed
    }

    /// A recorded note: a researcher's output, as a file change is a builder's.
    fn recorded_a_note(&self) -> bool {
        self.name == "note" && !self.failed
    }
}

/// An agent's session as the rules see it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Evidence {
    pub started_at: i64,
    pub calls: Vec<CallRecord>,
    /// When each of the agent's answers was stored.
    pub turns: Vec<(u64, i64)>,
}

impl Evidence {
    /// Pairs the stored answers with their results. A call is failed when its exec failed
    /// (`failed_execs`) or its result is a refusal (`Error: …`).
    #[must_use]
    pub fn from_messages(
        agent: &str,
        session: u32,
        started_at: i64,
        messages: &[(u64, i64, ChatMessage)],
        failed_execs: &HashSet<String>,
    ) -> Self {
        let mut pending: HashMap<&str, (u64, usize, &andaime_core::ToolCall)> = HashMap::new();
        let mut ev = Self { started_at, ..Self::default() };
        for (seq, at, m) in messages {
            match m {
                ChatMessage::Assistant { tool_calls, .. } => {
                    ev.turns.push((*seq, *at));
                    for (n, c) in tool_calls.iter().enumerate() {
                        pending.insert(c.id.as_str(), (*seq, n, c));
                    }
                }
                ChatMessage::Tool { call_id, content, .. } => {
                    let Some((call_seq, n, call)) = pending.remove(call_id.as_str()) else { continue };
                    let exec = format!("{agent}.{session}.{call_seq}.{n}");
                    ev.calls.push(CallRecord {
                        seq: call_seq,
                        at: *at,
                        name: call.name.clone(),
                        args: serde_json::from_str(&call.arguments).unwrap_or(Value::Null),
                        result: content.clone(),
                        failed: failed_execs.contains(&exec) || content.starts_with("Error"),
                    });
                }
                ChatMessage::User { .. } => {}
            }
        }
        ev
    }
}

/// Checks the rules on the calls after `after_seq`. A stall is counted from `floor_ms` at the
/// earliest (the session's start or the last flag).
#[must_use]
pub fn check_rules(ev: &Evidence, lease: &[String], after_seq: u64, floor_ms: i64, now_ms: i64) -> Option<Flag> {
    let calls: Vec<&CallRecord> = ev.calls.iter().filter(|c| c.seq > after_seq).collect();
    outside_lease(&calls, lease)
        .or_else(|| repeated_error(&calls))
        .or_else(|| undone_edit(&calls))
        .or_else(|| stalled(ev, &calls, floor_ms.max(ev.started_at), now_ms))
}

fn outside_lease(calls: &[&CallRecord], lease: &[String]) -> Option<Flag> {
    // The session refuses such writes and says so; a relative path is also checked here, in
    // case the refusal's words change.
    let rules = PathRules::new(Some("/workspace".into()), lease).ok();
    calls.iter().filter(|c| matches!(c.name.as_str(), "write" | "edit")).find_map(|c| {
        let path = c.args.get("path").and_then(Value::as_str).unwrap_or_default();
        let relative = !path.is_empty() && !path.starts_with('/') && !path.starts_with('~');
        let refused = c.result.contains(LEASE_REFUSAL)
            || (relative && rules.as_ref().is_some_and(|r| r.check(&c.name, &c.args).is_err()));
        refused.then(|| Flag { rule: Rule::OutsideLease, detail: format!("`{}` on {path}, outside the lease", c.name) })
    })
}

/// A failed call's identity: the tool and its message without numbers (times, line numbers).
fn error_key(c: &CallRecord) -> Option<(String, String)> {
    let bad = c.failed || c.exit_code().is_some_and(|code| code != 0);
    bad.then(|| (c.name.clone(), c.result.chars().filter(|ch| !ch.is_ascii_digit()).take(400).collect()))
}

fn repeated_error(calls: &[&CallRecord]) -> Option<Flag> {
    let mut run: Option<((String, String), u32)> = None;
    for c in calls {
        let key = error_key(c);
        run = match (key, run.take()) {
            (Some(k), Some((prev, n))) if k == prev => Some((prev, n + 1)),
            (Some(k), _) => Some((k, 1)),
            (None, _) => None,
        };
        if let Some((_, n)) = &run
            && *n >= REPEATS
        {
            let first = c.result.lines().next().unwrap_or_default().chars().take(200).collect::<String>();
            return Some(Flag {
                rule: Rule::RepeatedError,
                detail: format!("`{}` failed the same way {n} times in a row: {first}", c.name),
            });
        }
    }
    None
}

fn hash(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn undone_edit(calls: &[&CallRecord]) -> Option<Flag> {
    let mut seen: HashSet<(&str, u64, u64)> = HashSet::new();
    let mut undone: HashMap<(&str, u64, u64), u32> = HashMap::new();
    let mut content: HashMap<&str, u64> = HashMap::new();
    for c in calls.iter().filter(|c| c.changed_a_file()) {
        let field = |k: &str| c.args.get(k).and_then(Value::as_str);
        let Some(path) = field("path") else { continue };
        let change = if c.name == "edit" {
            field("old_string").zip(field("new_string")).map(|(old, new)| (hash(old), hash(new)))
        } else {
            // A write changes the file from what the last write left, if the rules saw it.
            let to = hash(field("content").unwrap_or_default());
            content.insert(path, to).map(|from| (from, to))
        };
        let Some((from, to)) = change else { continue };
        if seen.contains(&(path, to, from)) {
            let n = undone.entry((path, from.min(to), from.max(to))).or_default();
            *n += 1;
            if *n >= REPEATS {
                return Some(Flag {
                    rule: Rule::UndoneEdit,
                    detail: format!("the same change to {path} was made and undone {n} times"),
                });
            }
        }
        seen.insert((path, from, to));
    }
    None
}

/// The number of passed tests a test run's output reports, if it says.
fn passed_count(out: &str) -> Option<u32> {
    out.match_indices("passed")
        .filter_map(|(i, _)| {
            let before = out.get(..i)?.trim_end();
            let start = before.rfind(|ch: char| !ch.is_ascii_digit()).map_or(0, |p| p + 1);
            before.get(start..)?.parse::<u32>().ok()
        })
        .max()
}

/// When the calls last moved the work on: a file change, a note or a new passing test. Counted
/// from `floor_ms` at the earliest.
fn last_progress(calls: &[&CallRecord], floor_ms: i64) -> i64 {
    let mut progress = floor_ms;
    let mut best: Option<u32> = None;
    let mut last_pass: HashMap<&str, bool> = HashMap::new();
    for c in calls {
        if c.changed_a_file() || c.recorded_a_note() {
            progress = progress.max(c.at);
            continue;
        }
        let command = c.args.get("command").and_then(Value::as_str).unwrap_or_default();
        let Some(code) = c.exit_code().filter(|_| command.contains("test")) else { continue };
        let passed = code == 0 && !c.failed;
        let count = passed_count(&c.result);
        let new = passed
            && (count.is_some_and(|n| best.is_none_or(|b| n > b))
                || (count.is_none() && last_pass.get(command) == Some(&false)));
        if passed {
            best = best.max(count);
        }
        last_pass.insert(command, passed);
        if new {
            progress = progress.max(c.at);
        }
    }
    progress
}

/// Whether the session moved its work on within [`STALL`], or began within it.
pub(super) fn makes_progress(ev: &Evidence, now_ms: i64) -> bool {
    let calls: Vec<&CallRecord> = ev.calls.iter().collect();
    let stall = i64::try_from(STALL.as_millis()).unwrap_or(i64::MAX);
    now_ms.saturating_sub(last_progress(&calls, ev.started_at)) < stall
}

fn stalled(ev: &Evidence, calls: &[&CallRecord], floor_ms: i64, now_ms: i64) -> Option<Flag> {
    let progress = last_progress(calls, floor_ms);
    let idle = now_ms.saturating_sub(progress);
    let turns = ev.turns.iter().filter(|(_, at)| *at > progress).count();
    let ms = |d: Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
    let active = ev.turns.last().is_some_and(|(_, at)| now_ms.saturating_sub(*at) <= ms(ACTIVE));
    (idle >= ms(STALL) && turns >= STALL_TURNS && active).then(|| Flag {
        rule: Rule::Stalled,
        detail: format!("{turns} turns in {} minutes without a file change or a new passing test", idle / 60_000),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use andaime_core::ToolCall;
    use serde_json::json;

    pub(crate) const MIN: i64 = 60_000;

    /// Builds a session's messages: each call is an answer and its result.
    #[derive(Default)]
    pub(crate) struct Session {
        pub(crate) messages: Vec<(u64, i64, ChatMessage)>,
        seq: u64,
    }

    impl Session {
        #[allow(clippy::needless_pass_by_value, reason = "the calls read better with json! inline")]
        pub(crate) fn call(mut self, at_min: i64, name: &str, args: Value, result: &str) -> Self {
            self.seq += 1;
            let id = format!("c{}", self.seq);
            let call = ToolCall { id: id.clone(), name: name.into(), arguments: args.to_string() };
            self.messages.push((
                self.seq,
                at_min * MIN,
                ChatMessage::Assistant { reasoning: None, text: None, tool_calls: vec![call] },
            ));
            self.seq += 1;
            self.messages.push((self.seq, at_min * MIN, ChatMessage::tool_text(id, result)));
            self
        }

        pub(crate) fn evidence(&self, failed: &[&str]) -> Evidence {
            let failed = failed.iter().map(|s| (*s).to_owned()).collect();
            Evidence::from_messages("b-01", 1, 0, &self.messages, &failed)
        }
    }

    fn read(at: i64) -> (i64, &'static str, Value, &'static str) {
        (at, "read", json!({"path": "src/a.py"}), "x = 1")
    }

    fn lease() -> Vec<String> {
        vec!["src/**".into()]
    }

    #[test]
    fn the_same_tool_error_three_times_in_a_row_flags() {
        let s = Session::default()
            .call(1, "read", json!({"path": "a"}), "a does not exist")
            .call(2, "read", json!({"path": "a"}), "a does not exist")
            .call(3, "shell", json!({"command": "make"}), "make: *** No rule to make target 12\n[exit code: 2]");
        // The exec of the first two calls failed on the worker (seq 1 and 3, call 0).
        let ev = s.evidence(&["b-01.1.1.0", "b-01.1.3.0"]);
        assert_eq!(check_rules(&ev, &lease(), 0, 0, 4 * MIN), None, "two in a row, then another error");
        let s = s
            .call(4, "shell", json!({"command": "make"}), "make: *** No rule to make target 13\n[exit code: 2]")
            .call(5, "shell", json!({"command": "make"}), "make: *** No rule to make target 14\n[exit code: 2]");
        let flag = check_rules(&s.evidence(&[]), &lease(), 0, 0, 6 * MIN).unwrap();
        assert_eq!(flag.rule, Rule::RepeatedError);
        assert!(flag.detail.contains("`shell` failed the same way 3 times"), "{}", flag.detail);
        // After a flag, only newer calls count.
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 10, 0, 6 * MIN), None);
    }

    #[test]
    fn twenty_minutes_without_a_change_or_a_new_passing_test_flags() {
        let mut s = Session::default().call(0, "write", json!({"path": "src/a.py", "content": "a"}), "Wrote src/a.py");
        for at in [2, 4, 6, 8, 10, 12, 14, 16, 18, 21] {
            let (at, name, args, result) = read(at);
            s = s.call(at, name, args, result);
        }
        let flag = check_rules(&s.evidence(&[]), &lease(), 0, 0, 21 * MIN).unwrap();
        assert_eq!(flag.rule, Rule::Stalled);
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 19 * MIN), None, "not yet 20 minutes");
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 15 * MIN, 21 * MIN), None, "counted from the last flag");

        // A new passing test is progress; the same count again is not.
        let pass = |n: u32| format!("{n} passed in 0.2s\n[exit code: 0]");
        let s = Session::default()
            .call(0, "shell", json!({"command": "pytest -q"}), &pass(3))
            .call(5, "shell", json!({"command": "pytest -q"}), &pass(4))
            .call(10, "shell", json!({"command": "pytest -q"}), &pass(4))
            .call(15, "shell", json!({"command": "pytest -q"}), &pass(4));
        let s = (18..=25).fold(s, |s, at| s.call(at, "shell", json!({"command": "pytest -q"}), &pass(4)));
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 24 * MIN), None, "4 passed at minute 5");
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 26 * MIN).unwrap().rule, Rule::Stalled);
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 31 * MIN), None, "waiting on a long tool call");

        // An agent that only waited for a stream took no turns: not stalled.
        let s = Session::default().call(0, "read", json!({"path": "a"}), "x");
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 60 * MIN), None);
        // Nor is one whose turns take three minutes each, until it had as many as others.
        let slow =
            |turns: i64| (1..=turns).fold(Session::default(), |s, n| s.call(n * 3, "read", json!({"path": "a"}), "x"));
        assert_eq!(check_rules(&slow(9).evidence(&[]), &lease(), 0, 0, 27 * MIN), None);
        assert_eq!(check_rules(&slow(10).evidence(&[]), &lease(), 0, 0, 30 * MIN).unwrap().rule, Rule::Stalled);
    }

    #[test]
    fn a_session_makes_progress_until_twenty_minutes_pass_without_any() {
        let s = Session::default()
            .call(10, "edit", json!({"path": "src/a.py", "old": "a", "new": "b"}), "Edited src/a.py")
            .call(25, "read", json!({"path": "src/a.py"}), "x = 1");
        assert!(makes_progress(&s.evidence(&[]), 29 * MIN), "the edit at minute 10 counts");
        assert!(!makes_progress(&s.evidence(&[]), 30 * MIN), "reading does not");
        let new = Session::default().call(3, "read", json!({"path": "a"}), "x");
        assert!(makes_progress(&new.evidence(&[]), 19 * MIN), "a session that began lately is given its time");
    }

    #[test]
    fn a_recorded_note_is_progress_as_a_file_change_is() {
        // A researcher reads and records notes; it may not change files.
        let mut s = Session::default().call(0, "read", json!({"path": "README.md"}), "readme");
        for at in [6, 12, 18] {
            let (at, name, args, result) = read(at);
            s = s.call(at, name, args, result);
        }
        let s = s.call(19, "note", json!({"title": "API notes", "body": "calls"}), "Noted");
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 25 * MIN), None, "a note at minute 19");
        let mut s = s;
        for at in [22, 24, 26, 28, 30, 32, 34, 36, 38, 41] {
            let (at, name, args, result) = read(at);
            s = s.call(at, name, args, result);
        }
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 41 * MIN).unwrap().rule, Rule::Stalled);
    }

    #[test]
    fn the_same_edit_undone_three_times_flags() {
        let edit = |old: &str, new: &str| json!({"path": "src/a.py", "old_string": old, "new_string": new});
        let s = Session::default()
            .call(1, "edit", edit("x = 1", "x = 2"), "Edited")
            .call(2, "edit", edit("x = 2", "x = 1"), "Edited")
            .call(3, "edit", edit("x = 1", "x = 2"), "Edited");
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 4 * MIN), None, "undone twice");
        let s = s.call(4, "edit", edit("x = 2", "x = 1"), "Edited");
        let flag = check_rules(&s.evidence(&[]), &lease(), 0, 0, 5 * MIN).unwrap();
        assert_eq!(flag.rule, Rule::UndoneEdit);
        assert!(flag.detail.contains("src/a.py"));

        let write = |c: &str| json!({"path": "src/b.py", "content": c});
        let s = Session::default()
            .call(1, "write", write("A"), "Wrote")
            .call(2, "write", write("B"), "Wrote")
            .call(3, "write", write("A"), "Wrote")
            .call(4, "write", write("B"), "Wrote")
            .call(5, "write", write("A"), "Wrote");
        assert_eq!(check_rules(&s.evidence(&[]), &lease(), 0, 0, 6 * MIN).unwrap().rule, Rule::UndoneEdit);
    }

    #[test]
    fn a_write_outside_the_lease_flags() {
        let inside = Session::default().call(1, "write", json!({"path": "src/a.py", "content": "a"}), "Wrote");
        assert_eq!(check_rules(&inside.evidence(&[]), &lease(), 0, 0, 2 * MIN), None);
        let outside = Session::default().call(
            1,
            "edit",
            json!({"path": "README.md", "old_string": "a", "new_string": "b"}),
            "Edited",
        );
        assert_eq!(check_rules(&outside.evidence(&[]), &lease(), 0, 0, 2 * MIN).unwrap().rule, Rule::OutsideLease);
        let refused = Session::default().call(
            1,
            "write",
            json!({"path": "/work/demo/b-01/docs/x.md", "content": "a"}),
            "Error: docs/x.md is outside this task's file lease (src/**), so the change was not made.",
        );
        let flag = check_rules(&refused.evidence(&[]), &lease(), 0, 0, 2 * MIN).unwrap();
        assert_eq!(flag.rule, Rule::OutsideLease);
        assert!(refused.evidence(&[]).calls[0].failed, "a refusal is a failed call");
    }

    #[test]
    fn lease_scope_forms_stay_in_parity_with_the_path_rules() {
        // A trailing-slash directory scope flags only writes outside it.
        let dir = vec!["src/a/".to_owned()];
        let inside = Session::default().call(1, "write", json!({"path": "src/a/b.rs", "content": "x"}), "Wrote");
        assert_eq!(check_rules(&inside.evidence(&[]), &dir, 0, 0, 2 * MIN), None);
        let outside = Session::default().call(1, "write", json!({"path": "src/ab/b.rs", "content": "x"}), "Wrote");
        assert_eq!(check_rules(&outside.evidence(&[]), &dir, 0, 0, 2 * MIN).unwrap().rule, Rule::OutsideLease);

        // An empty entry leaves the lease unrestricted, even beside other globs.
        let any = vec![String::new(), "src/**".to_owned()];
        let docs = Session::default().call(1, "write", json!({"path": "docs/a.md", "content": "x"}), "Wrote");
        assert_eq!(check_rules(&docs.evidence(&[]), &any, 0, 0, 2 * MIN), None);

        // Backslashes and padding are normalized as the store normalizes lease scopes.
        let windows = vec![" src\\a\\ ".to_owned()];
        let win_in = Session::default().call(1, "write", json!({"path": "src/a/b.rs", "content": "x"}), "Wrote");
        assert_eq!(check_rules(&win_in.evidence(&[]), &windows, 0, 0, 2 * MIN), None);
    }

    #[test]
    fn passed_counts_are_read_from_common_test_runners() {
        assert_eq!(passed_count("test result: ok. 12 passed; 0 failed"), Some(12));
        assert_eq!(passed_count("==== 3 failed, 41 passed in 2.1s ===="), Some(41));
        assert_eq!(passed_count("Summary [ 1.2s] 7 tests run: 7 passed, 0 skipped"), Some(7));
        assert_eq!(passed_count("all passed"), None);
    }
}
