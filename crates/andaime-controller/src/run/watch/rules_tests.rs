//! What the rules flag, and what they let pass.

use super::*;
use andaime_core::ToolCall;
use serde_json::json;

pub(crate) const MIN: i64 = 60_000;

/// Builds a session's messages: each call is an answer that comes at once, and its result at the minute given.
#[derive(Default)]
pub(crate) struct Session {
    pub(crate) messages: Vec<(u64, i64, ChatMessage)>,
    seq: u64,
    /// When the result before was there.
    last: i64,
}

impl Session {
    #[allow(clippy::needless_pass_by_value, reason = "the calls read better with json! inline")]
    pub(crate) fn call(self, at_min: i64, name: &str, args: Value, result: &str) -> Self {
        let answered = (self.last + 1000).min(at_min * MIN);
        self.call_after(answered, at_min, name, args, result)
    }

    /// As `call`, with an answer that came at `answered`.
    #[allow(clippy::needless_pass_by_value, reason = "the calls read better with json! inline")]
    fn call_after(mut self, answered: i64, at_min: i64, name: &str, args: Value, result: &str) -> Self {
        self.last = at_min * MIN;
        self.seq += 1;
        let id = format!("c{}", self.seq);
        let call = ToolCall { id: id.clone(), name: name.into(), arguments: args.to_string() };
        self.messages.push((
            self.seq,
            answered,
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
    let s = s.call(4, "shell", json!({"command": "make"}), "make: *** No rule to make target 13\n[exit code: 2]").call(
        5,
        "shell",
        json!({"command": "make"}),
        "make: *** No rule to make target 14\n[exit code: 2]",
    );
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
        .call(30, "read", json!({"path": "src/a.py"}), "x = 1");
    assert!(makes_progress(&s.evidence(&[]), 29 * MIN), "the edit at minute 10 counts");
    assert!(!makes_progress(&s.evidence(&[]), 30 * MIN), "reading does not");
    let new = Session::default().call(3, "read", json!({"path": "a"}), "x");
    assert!(makes_progress(&new.evidence(&[]), 19 * MIN), "a session that began lately is given its time");
}

/// Seen live: an agent had 18 answers in 410 minutes, as another project had the bigger share, and was paused for them.
#[test]
fn the_time_in_line_for_an_answer_is_no_standstill() {
    let edit = json!({"path": "src/a.py", "old": "a", "new": "b"});
    let begun = || Session::default().call(1, "edit", edit.clone(), "Edited src/a.py");
    // Each answer is there after 22 minutes, and each call takes one.
    let slow = |turns: i64| {
        (1..=turns)
            .fold(begun(), |s, n| s.call_after(n * 23 * MIN, n * 23 + 1, "read", json!({"path": "src/a.py"}), "x = 1"))
    };
    let nine = slow(9).evidence(&[]);
    assert!(makes_progress(&nine, 208 * MIN), "nine turns are 18 minutes of work");
    assert!(makes_progress(&nine, 300 * MIN), "and the next answer may take its time");
    assert_eq!(check_rules(&slow(9).evidence(&[]), &lease(), 0, 0, 208 * MIN), None);
    let ten = slow(10).evidence(&[]);
    assert!(!makes_progress(&ten, 231 * MIN), "reading alone is no progress for anyone");
    let flag = check_rules(&ten, &lease(), 0, 0, 231 * MIN).unwrap();
    assert_eq!(
        flag.detail,
        "10 turns in 20 minutes without a file change or a new passing test, without the 210 minutes it waited in \
         line for answers"
    );
    let new = Session::default().evidence(&[]);
    assert!(makes_progress(&new, 34 * MIN), "it waits for its first answer");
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
