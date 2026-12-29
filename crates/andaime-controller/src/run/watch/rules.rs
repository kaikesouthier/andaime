//! Rules in code over an agent's recent turns: repeated errors, stalls, undone edits and
//! writes outside the file lease.

use andaime_agent::PathRules;
use andaime_core::ChatMessage;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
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
/// How much of the time until an answer is there counts as work. Most answers take 15 seconds; an agent that has none
/// after a minute most likely waits in line, for half an hour when others have the bigger share.
const ANSWER: Duration = Duration::from_secs(60);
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
    /// When it asked for each answer and when it had it; one it still waits for has no end.
    pub asked: Vec<(i64, i64)>,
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
        // Since when it waits for an answer. Of a long session only the latest messages are here: when it asked for the
        // first of these is not known.
        let mut asks = messages.first().is_none_or(|(seq, ..)| *seq <= 1).then_some(started_at);
        for (seq, at, m) in messages {
            match m {
                ChatMessage::Assistant { tool_calls, .. } => {
                    ev.turns.push((*seq, *at));
                    ev.asked.extend(asks.take().map(|asked| (asked, *at)));
                    // An answer comes when every result is there: one that is missing will never come.
                    pending.clear();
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
            asks = pending.is_empty().then_some(*at);
        }
        ev.asked.extend(asks.map(|asked| (asked, i64::MAX)));
        ev
    }

    /// How long it worked since `from` and how long it waited in line for answers, in milliseconds.
    pub(super) fn worked(&self, from: i64, now_ms: i64) -> (i64, i64) {
        let in_line = |&(asked, had): &(i64, i64)| {
            let began = asked.saturating_add(ms(ANSWER)).max(from);
            had.min(now_ms).saturating_sub(began).max(0)
        };
        let waited = self.asked.iter().map(in_line).sum();
        (now_ms.saturating_sub(from).saturating_sub(waited), waited)
    }
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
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

/// Whether the session moved its work on within the last [`STALL`] of its working time, or began within it.
pub(super) fn makes_progress(ev: &Evidence, now_ms: i64) -> bool {
    let calls: Vec<&CallRecord> = ev.calls.iter().collect();
    ev.worked(last_progress(&calls, ev.started_at), now_ms).0 < ms(STALL)
}

fn stalled(ev: &Evidence, calls: &[&CallRecord], floor_ms: i64, now_ms: i64) -> Option<Flag> {
    let progress = last_progress(calls, floor_ms);
    let (worked, waited) = ev.worked(progress, now_ms);
    let turns = ev.turns.iter().filter(|(_, at)| *at > progress).count();
    let active = ev.turns.last().is_some_and(|(_, at)| now_ms.saturating_sub(*at) <= ms(ACTIVE));
    (worked >= ms(STALL) && turns >= STALL_TURNS && active).then(|| {
        let mut detail =
            format!("{turns} turns in {} minutes without a file change or a new passing test", worked / 60_000);
        if waited >= 60_000 {
            let _ = write!(detail, ", without the {} minutes it waited in line for answers", waited / 60_000);
        }
        Flag { rule: Rule::Stalled, detail }
    })
}

#[cfg(test)]
#[path = "rules_tests.rs"]
pub(crate) mod tests;
