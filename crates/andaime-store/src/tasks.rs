//! The task graph and the merge gate.
//!
//! A task waits until every task it depends on is merged, then it is ready; an agent claims
//! it; at `finish` it enters the merge gate, which merges it or sends it back to its owner.

use crate::lease::{Lease, LeasePolicy, Scope, hard_conflict, valid_entry};
use crate::query::{query_all, query_one, query_value};
use crate::{GateState, Sql, Store, StoreError, TaskState, json_column, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// How a task's declared write files are treated before the gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    /// Legacy behavior: overlapping declared leases serialize tasks before dispatch.
    #[default]
    Serial,
    /// Write intent is optimistic: tasks run in their isolated worktrees and the gate resolves
    /// overlapping edits (auto-merge or conflict send-back).
    Optimistic,
}

/// What a task carries besides its columns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskData {
    pub description: String,
    pub contract: String,
    /// A shell command that passes when the task is done.
    pub done_test: String,
    /// The file lease: globs of the files it may change.
    pub files: Vec<String>,
    /// Advisory read intent: files the task expects to read. Never blocks writers.
    pub reads: Vec<String>,
    /// How `files` is enforced before dispatch: legacy `serial`, or opt-in `optimistic`.
    pub lease_mode: LeaseMode,
    /// Scopes (globs or `resource:<name>`) that always serialize, even in optimistic mode.
    pub exclusive: Vec<String>,
    /// Files the committed task branch actually changed (the worker's commit report,
    /// cross-checked against the controller's repository when it holds the commit).
    pub actual_files: Vec<String>,
    /// Commit the task branch was based on, recorded at its first checkout (a later fresh
    /// begin on an existing branch returns the branch head, not the base, and does not
    /// overwrite it).
    pub base_sha: String,
    /// Bumped on every lease change for compare-and-set updates.
    pub lease_rev: u64,
    /// The branch its work is on, once claimed (`task/T-012`).
    pub branch: String,
    /// The worker its owner works on.
    pub worker: Option<String>,
    pub send_backs: u32,
    /// How many of the send-backs were merge conflicts (optimistic overlap); bounded separately
    /// by `project.max_conflict_send_backs`, 0 meaning `max_send_backs`.
    pub conflict_send_backs: u32,
    /// How many times an agent claimed it. The setup execs of a claim carry the number, so a
    /// new claim never gets the cached result of an old one.
    pub claims: u32,
    /// Who made it: `master-plan`, `owner`, …
    pub created_by: String,
    /// The owner's last status block.
    pub result: Option<Value>,
    /// The done-test's last counts.
    pub tests: Option<TestCounts>,
    /// The last finish-time preflight of the pushed head, when preflight ran (`[project.gate]
    /// pre_gate`). Never a gate bypass: only an exact cache hit replaces a run.
    pub preflight: Option<Preflight>,
    /// The project's outcome it works on ([`crate::OutcomeRow`]); a task that replaces it works on
    /// the same one.
    pub outcome: Option<String>,
    /// Agents that must not have it: whoever wrote an outcome's test builds nothing for it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_by: Vec<String>,
    /// The piece of work whose branch this one starts from while the merge gate still has it; the
    /// gate takes this one after it.
    pub builds_on: Option<String>,
    /// It builds its share of an outcome while others still make what that needs, so no test can say yet
    /// how far it came, and nobody counts it as a try.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub in_advance: bool,
    /// The piece of work of another builder that this one runs beside, for the same step in another way,
    /// because that one took long. What is on main first counts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beside: Option<String>,
    /// The step of the outcome, from 1, that such a piece is for: no run on main says which is next.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    /// How many outcomes that worked do not now, and work again once this lands, as it seems. Such a task
    /// goes before all others.
    #[serde(skip_serializing_if = "is_zero")]
    pub mends: u32,
    /// The task that delegated this helper task; `None` for tasks planned or added directly.
    pub parent: Option<String>,
    /// Helper nesting: 0 for a planned/owner task, 1 for a helper of a top-level task, 2 for a
    /// helper of a helper, ...
    pub spawn_depth: u8,
    /// Tasks this task replaces (split/reissue lineage); empty for an original task.
    pub replaces: Vec<String>,
    /// Tasks that replaced this one when it was retired; empty for an original task.
    pub replaced_by: Vec<String>,
    /// The first task of this task's replacement lineage (`None` for an original task).
    pub lineage_root: Option<String>,
    /// How many replacement hops separate this task from its lineage root.
    pub reissue_depth: u32,
    /// Bounded automatic in-place reissues/repair attempts spent on this task.
    pub auto_reissues: u32,
    /// The last classified failure recorded for this task (gate or recovery).
    pub last_failure: Option<FailureInfo>,
    /// What the merge gate sent it back for each time it then held it, the oldest first. It stays when
    /// the task is handed out again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_for: Vec<FailureInfo>,
    /// The agents that worked on it before it was held and handed out again: another one is given it,
    /// if there is one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub worked_by: Vec<String>,
    /// When the task was last paused/held (milliseconds since the epoch), when known.
    pub paused_at: Option<i64>,
    /// Set while a Split/Reissue planner request is outstanding for this task: dispatch skips
    /// it and the task is not paused, so it is neither re-dispatched nor held before the
    /// replacement is accepted.
    pub repair_pending: bool,
    /// A paused task whose automatic recovery was escalated once, so a repeated scan does not
    /// emit the same escalation every tick.
    pub recovery_escalated: bool,
    /// The skills its agent was given, each as `name@version`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// The other skills its agents opened themselves, each once, named the same way.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills_opened: Vec<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde asks for it
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A classified task failure. Only [`FailureClass::TaskCode`] (and, separately, a merge
/// conflict) should charge the task's send-back budget; environment, baseline, worker-infra,
/// stale-base and audit-no-verdict faults are machine or infrastructure concerns and should
/// keep the task eligible for normalization, requeue or repair instead of pausing it.
///
/// Expected gate contract (gate files are outside this change's ownership):
/// * classify every failed gate attempt with [`FailureClass::classify`] from its cause/reason
///   and persist it through [`Store::mark_task_failure`];
/// * increment `TaskData::send_backs` only when [`FailureClass::charges_send_back`] is true;
/// * increment `conflict_send_backs` only for [`FailureClass::Conflict`];
/// * never pause for [`FailureClass::Environment`] / [`FailureClass::BaselineRedMain`] /
///   [`FailureClass::WorkerInfra`] unless the failure budget for a task-code fault ran out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    #[default]
    Unknown,
    /// The task's own code, tests or audit findings failed.
    TaskCode,
    /// A packet/toolchain defect: missing command/interpreter/runner (exit 127, `No module named
    /// ...`), malformed or non-runnable done-test.
    Environment,
    /// A configured project check or project test failed identically on the base/main tree.
    BaselineRedMain,
    /// Worker/controller machinery: checkout, merge tooling, lost worker, tool failure.
    WorkerInfra,
    /// An optimistic merge conflict.
    Conflict,
    /// The task branch is stale against a moved main/base.
    StaleBase,
    /// The audit ended without a verdict (lazy/truncated/timeout).
    AuditNoVerdict,
}

impl FailureClass {
    /// The stable name stored in events/metrics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::TaskCode => "task_code",
            Self::Environment => "environment",
            Self::BaselineRedMain => "baseline_red_main",
            Self::WorkerInfra => "worker_infra",
            Self::Conflict => "conflict",
            Self::StaleBase => "stale_base",
            Self::AuditNoVerdict => "audit_no_verdict",
        }
    }

    /// Whether this failure should charge the task's ordinary send-back budget.
    #[must_use]
    pub fn charges_send_back(self) -> bool {
        matches!(self, Self::TaskCode | Self::Conflict)
    }

    /// Whether a paused task of this class may be automatically requeued in place once its packet
    /// is valid, bounded by the recovery budget.
    #[must_use]
    pub fn auto_requeueable(self) -> bool {
        matches!(
            self,
            Self::TaskCode
                | Self::Environment
                | Self::Conflict
                | Self::StaleBase
                | Self::AuditNoVerdict
                | Self::Unknown
        )
    }

    /// Classifies a gate attempt's `cause` and `reason` text. Conservative: only clear
    /// environment/baseline/infra/conflict/audit patterns are singled out; everything else that
    /// looks like a failed check or test is [`FailureClass::TaskCode`].
    #[must_use]
    pub fn classify(cause: &str, reason: &str) -> Self {
        let c = cause.trim().to_ascii_lowercase();
        let r = reason.trim().to_ascii_lowercase();
        let both = format!("{c} {r}");
        let has = |needle: &str| both.contains(needle);
        if c == "environment" || (c.starts_with("env") && (c.contains("fault") || c.contains("error"))) {
            return Self::Environment;
        }
        if c == "task_code" || c.contains("task_fault") || c.contains("taskcode") {
            return Self::TaskCode;
        }
        if has("command not found")
            || has("exit code: 127")
            || has("exit status 127")
            || has("exit 127")
            || has("no module named")
            || has("modulenotfounderror")
            || has("missing runner")
            || has("missing toolchain")
            || has("toolchain")
            || has("interpreter not found")
            || has("executable not found")
            || has("not installed")
        {
            return Self::Environment;
        }
        if has("baseline")
            || has("red on main")
            || has("red main")
            || has("baseline-red")
            || has("pre-existing")
            || has("pre existing")
            || has("fails on main")
            || has("failed on main")
            || has("main_test")
        {
            return Self::BaselineRedMain;
        }
        if c.contains("conflict") || r.contains("merge conflict") || r.contains("conflicting") {
            return Self::Conflict;
        }
        if c.contains("stale")
            || r.contains("stale")
            || r.contains("main moved")
            || r.contains("base moved")
            || r.contains("merge-head mismatch")
            || r.contains("merge head mismatch")
            || r.contains("superseded")
        {
            return Self::StaleBase;
        }
        if c.contains("audit") {
            if has("no verdict")
                || has("no_verdict")
                || has("without a verdict")
                || has("timeout")
                || has("timed out")
                || has("lazy")
                || has("truncated")
            {
                return Self::AuditNoVerdict;
            }
            return Self::TaskCode;
        }
        if c.contains("worker")
            || c.contains("infra")
            || has("checkout")
            || has("worker lost")
            || has("worker gone")
            || has("worker failed")
            || has("exec failed")
            || has("could not check out")
            || has("merge machinery")
        {
            return Self::WorkerInfra;
        }
        if c.contains("done_test")
            || c.contains("done-test")
            || c.contains("done test")
            || c.contains("check")
            || c.contains("test")
            || c.contains("failed")
            || c.contains("content")
            || c.contains("lint")
        {
            return Self::TaskCode;
        }
        Self::Unknown
    }
}

/// A persisted failure record on a task.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FailureInfo {
    pub class: FailureClass,
    /// The gate/controller cause token, e.g. `done_test_failed`, `conflict`, `worker_gone`.
    pub cause: String,
    /// A bounded human-readable reason (the gate reason or log tail summary).
    pub reason: String,
    /// When it was recorded, in milliseconds since the epoch.
    pub at: i64,
    /// The gate attempt id, when the record came from a gate attempt.
    pub attempt_id: Option<i64>,
}

impl FailureInfo {
    /// Builds a failure record, classifying `cause`/`reason` when `class` is `None`.
    #[must_use]
    pub fn now(cause: &str, reason: &str, at: i64, attempt_id: Option<i64>, class: Option<FailureClass>) -> Self {
        Self {
            class: class.unwrap_or_else(|| FailureClass::classify(cause, reason)),
            cause: cause.trim().chars().take(64).collect(),
            reason: reason.trim().chars().take(600).collect(),
            at,
            attempt_id,
        }
    }
}

/// The result of checking a task's done-test command: the safely normalized command (if any),
/// what changed, and the problems a model/owner can fix.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoneTestCheck {
    /// The command after safe normalization (for example bare `python` -> `python3`).
    pub command: String,
    /// The command before normalization, when it changed.
    pub normalized_from: Option<String>,
    /// What makes the command unusable; empty when it is actionable.
    pub problems: Vec<String>,
}

#[derive(Clone, Debug)]
struct ShellTok {
    text: String,
    start: usize,
    end: usize,
    op: bool,
}

fn basename(text: &str) -> &str {
    text.rsplit(['/', '\\']).next().unwrap_or(text)
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else { return false };
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// Tokenizes a small shell command enough to normalize program words and find placeholder
/// segments. Operators (`;`, `&&`, `||`, `|`, `&`, newlines, parentheses) are kept as
/// [`ShellTok::op`] separators; quotes and backslash escapes are respected.
fn char_at(text: &str, i: usize) -> Option<char> {
    text.get(i..).and_then(|rest| rest.chars().next())
}

fn shell_tokens(raw: &str) -> Result<Vec<ShellTok>, &'static str> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let len = raw.len();
    while i < len {
        let Some(ch) = char_at(raw, i) else { break };
        if ch.is_whitespace() {
            if ch == '\n' {
                out.push(ShellTok { text: "\n".into(), start: i, end: i + 1, op: true });
            }
            i += ch.len_utf8();
            continue;
        }
        if ch == '#' {
            while let Some(c) = char_at(raw, i) {
                if c == '\n' {
                    break;
                }
                i += c.len_utf8();
            }
            continue;
        }
        let head = raw.get(i..).unwrap_or_default();
        if head.starts_with("&&") || head.starts_with("||") {
            let op = raw.get(i..i + 2).unwrap_or_default().to_owned();
            out.push(ShellTok { text: op, start: i, end: i + 2, op: true });
            i += 2;
            continue;
        }
        if matches!(ch, ';' | '|' | '&' | '(' | ')') {
            out.push(ShellTok { text: ch.to_string(), start: i, end: i + ch.len_utf8(), op: true });
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        let mut text = String::new();
        let mut quote: Option<char> = None;
        while i < len {
            let Some(c) = char_at(raw, i) else { break };
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                    i += c.len_utf8();
                    continue;
                }
                if q == '"' && c == '\\' {
                    i += 1;
                    if let Some(e) = char_at(raw, i) {
                        text.push(e);
                        i += e.len_utf8();
                    }
                    continue;
                }
                text.push(c);
                i += c.len_utf8();
                continue;
            }
            if matches!(c, '\'' | '"') {
                quote = Some(c);
                i += c.len_utf8();
                continue;
            }
            if c == '\\' {
                i += 1;
                if let Some(e) = char_at(raw, i) {
                    text.push(e);
                    i += e.len_utf8();
                }
                continue;
            }
            if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')') {
                break;
            }
            text.push(c);
            i += c.len_utf8();
        }
        if quote.is_some() {
            return Err("an unterminated quote");
        }
        if i == start {
            if let Some(c) = char_at(raw, i) {
                i += c.len_utf8();
            } else {
                break;
            }
            continue;
        }
        out.push(ShellTok { text, start, end: i, op: false });
    }
    Ok(out)
}

fn shell_segments(toks: &[ShellTok]) -> Vec<Vec<&ShellTok>> {
    let mut segs = Vec::new();
    let mut cur: Vec<&ShellTok> = Vec::new();
    for t in toks {
        if t.op {
            if !cur.is_empty() {
                segs.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(t);
        }
    }
    if !cur.is_empty() {
        segs.push(cur);
    }
    segs
}

/// Replaces program tokens that are the bare `python` command with `python3`, preserving every
/// other byte of the command (quotes, flags, redirections).
fn normalize_python_tokens(raw: &str, toks: &[ShellTok]) -> (String, bool) {
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut expect_program = true;
    for t in toks {
        if t.op {
            expect_program = true;
            continue;
        }
        if expect_program {
            if is_env_assignment(&t.text) || matches!(basename(&t.text), "env" | "sudo" | "command" | "exec" | "time") {
                continue;
            }
            expect_program = false;
            if basename(&t.text) == "python" {
                let replacement = if let Some(pos) = t.text.rfind("python") {
                    let mut r = t.text.clone();
                    r.replace_range(pos..pos + 6, "python3");
                    r
                } else {
                    "python3".to_owned()
                };
                if raw.get(t.start..t.end) != Some(replacement.as_str()) {
                    replacements.push((t.start, t.end, replacement));
                }
            }
        }
    }
    if replacements.is_empty() {
        return (raw.to_owned(), false);
    }
    let mut out = String::with_capacity(raw.len() + replacements.len());
    let mut pos = 0usize;
    for (s, e, rep) in replacements {
        if let Some(prefix) = raw.get(pos..s) {
            out.push_str(prefix);
        }
        out.push_str(&rep);
        pos = e;
    }
    if let Some(rest) = raw.get(pos..) {
        out.push_str(rest);
    }
    (out, true)
}

fn is_tautology(args: &[&str]) -> bool {
    if let [a0, op, a2, ..] = args
        && matches!(*op, "-eq" | "=" | "==" | "!=" | "-ne")
        && a0 == a2
        && !a0.starts_with('$')
    {
        return true;
    }
    if let [flag, value] = args
        && *flag == "-n"
        && !value.is_empty()
        && !value.starts_with('$')
    {
        return true;
    }
    false
}

fn always_pass_code(code: &str) -> bool {
    let l = code.to_ascii_lowercase();
    if l.contains("placeholder") {
        return true;
    }
    let compact: String = l.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == "pass" || compact == "0" || compact == "1" {
        return true;
    }
    if compact.contains("asserttrue")
        || compact.contains("assert1==1")
        || compact.contains("assert(1==1)")
        || compact.contains("assert(1=1)")
    {
        return true;
    }
    if compact.contains("sys.exit(0)")
        || compact.contains("sys.exit(0if'")
        || compact.contains("sys.exit(0if\"")
        || compact.contains("exit(0)")
        || compact.contains("sys.exit()")
    {
        return true;
    }
    false
}

fn code_only_prints(code: &str) -> bool {
    let l = code.to_ascii_lowercase();
    if ["assert", "unittest", "raise", "exit(1", "sys.exit(1", "wasunsuccessful", "fail", "pytest"]
        .iter()
        .any(|w| l.contains(w))
    {
        return false;
    }
    l.trim().is_empty()
        || l.trim() == "pass"
        || l.contains("print(")
        || (l.contains("import ") && !l.contains("assert"))
}

/// The statement in `code` that Python cannot read where it stands: one with a block of its own
/// (`try`, `for`, `with`, …) after a `;` or a `:` on the same line. A command with it can never
/// pass, whatever the task does.
#[must_use]
pub fn python_misplaced_block(code: &str) -> Option<String> {
    const BLOCKS: [&str; 12] =
        ["if", "elif", "else", "for", "while", "try", "except", "finally", "with", "def", "class", "async"];
    let chars: Vec<char> = code.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let (mut i, mut depth, mut inside_line) = (0usize, 0usize, false);
    while let Some(c) = at(i) {
        match c {
            '\\' => i += 1,
            '#' => {
                while at(i + 1).is_some_and(|c| c != '\n') {
                    i += 1;
                }
            }
            '\'' | '"' => {
                let long = at(i + 1) == Some(c) && at(i + 2) == Some(c);
                let quote = if long { 3 } else { 1 };
                i += quote;
                while at(i).is_some() && !(0..quote).all(|n| at(i + n) == Some(c)) {
                    i += if at(i) == Some('\\') { 2 } else { 1 };
                }
                i += quote - 1;
                inside_line = false;
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            '\n' => inside_line = false,
            ';' | ':' if depth == 0 => inside_line = true,
            c if c.is_whitespace() => {}
            _ => {
                let word: String =
                    chars.iter().skip(i).take_while(|c| c.is_alphanumeric() || **c == '_').copied().collect();
                if inside_line && depth == 0 && BLOCKS.contains(&word.as_str()) {
                    return Some(word);
                }
                inside_line = false;
                i += word.chars().count().saturating_sub(1);
            }
        }
        i += 1;
    }
    None
}

fn analyze_shell(raw: &str, depth: u8) -> (bool, Vec<String>) {
    let toks = match shell_tokens(raw) {
        Ok(t) => t,
        Err(e) => return (false, vec![format!("`done_test` has {e}")]),
    };
    let segs = shell_segments(&toks);
    if segs.is_empty() {
        return (false, vec!["`done_test` is empty or only comments; give a test command".into()]);
    }
    let mut has_real = false;
    let mut problems: Vec<String> = Vec::new();
    let mut pytest = false;
    let mut placeholder_word = raw.to_ascii_lowercase().contains("placeholder");
    for seg in segs {
        let mut idx = 0usize;
        while let Some(tok) = seg.get(idx) {
            let w = tok.text.as_str();
            if is_env_assignment(w) || matches!(basename(w), "env" | "sudo" | "command" | "exec" | "time") {
                idx += 1;
            } else {
                break;
            }
        }
        let Some(prog_tok) = seg.get(idx) else { continue };
        let prog_raw = prog_tok.text.clone();
        let prog = basename(&prog_raw).to_ascii_lowercase();
        let args: Vec<String> = seg.iter().skip(idx.saturating_add(1)).map(|w| w.text.clone()).collect();
        let mut segment_placeholder: Option<String> = None;
        let mut segment_real = false;
        match prog.as_str() {
            "true" | ":" => segment_placeholder = Some(prog.clone()),
            "exit" => {
                if args.is_empty() || args.first().is_some_and(|a| a.trim() == "0") {
                    segment_placeholder = Some("exit 0".into());
                } else {
                    segment_real = true;
                }
            }
            "false" => {
                problems.push("`done_test` segment `false` always fails; give a test command that can pass".into());
            }
            "echo" | "printf" | "sleep" | "touch" | "mkdir" | "cd" | "pwd" | "ls" | "cat" | "head" | "tail" | "wc"
            | "date" | "uname" | "which" | "id" | "whoami" | "rm" | "cp" | "mv" | "chmod" | "tr" | "cut" | "sort"
            | "uniq" | "tee" => {}
            "test" | "[" | "[[" => {
                let mut a: Vec<&str> = args.iter().map(String::as_str).collect();
                if matches!(prog.as_str(), "[" | "[[") && a.last().is_some_and(|end| *end == "]" || *end == "]]") {
                    a.pop();
                }
                if is_tautology(&a) {
                    segment_placeholder = Some(format!("{prog} {}", a.join(" ")));
                } else if args.is_empty() {
                    problems.push(format!("`done_test` runs `{prog}` with no check"));
                } else {
                    segment_real = true;
                }
            }
            "pytest" | "py.test" => {
                pytest = true;
                segment_real = true;
            }
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => {
                if let Some(pos) = args.iter().position(|a| a == "-c") {
                    let code = args.get(pos + 1).cloned().unwrap_or_default();
                    if depth >= 2 {
                        segment_real = true;
                    } else {
                        let (r, ps) = analyze_shell(&code, depth + 1);
                        if r {
                            segment_real = true;
                        }
                        problems.extend(ps);
                    }
                } else if args.iter().any(|a| !a.starts_with('-')) {
                    segment_real = true;
                } else {
                    problems.push(format!(
                        "`done_test` runs `{prog}` interactively with no script; give a test script or command"
                    ));
                }
            }
            p if p == "python"
                || p == "python3"
                || (p.starts_with("python")
                    && p.strip_prefix("python")
                        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == '.'))) =>
            {
                if args.is_empty() {
                    problems.push(
                        "`done_test` runs the Python interpreter with no script or test; give a test command such as \
                         `python3 -m unittest ...` or a test file"
                            .into(),
                    );
                } else if let Some(pos) = args.iter().position(|a| a == "-c") {
                    let code = args.get(pos + 1).cloned().unwrap_or_default();
                    let l = code.to_ascii_lowercase();
                    if let Some(word) = python_misplaced_block(&code) {
                        problems.push(format!(
                            "`done_test` can never run: Python takes no `{word}` after a `;` or `:` on one line. Let \
                             the task add a test file, name it in `files`, and run that file here"
                        ));
                    }
                    if l.contains("placeholder") {
                        placeholder_word = true;
                        segment_placeholder = Some("python -c placeholder".into());
                    } else if always_pass_code(&code) {
                        segment_placeholder = Some("python -c ...".into());
                    } else if code_only_prints(&code) {
                        // Only prints/imports: no assertion, not a test.
                    } else {
                        segment_real = true;
                    }
                } else if let Some(pos) = args.iter().position(|a| a == "-m") {
                    let module = args.get(pos + 1).map_or("", String::as_str);
                    if module == "pytest" {
                        pytest = true;
                    }
                    if module.is_empty() {
                        problems.push("`done_test` has `-m` with no module".into());
                    } else {
                        segment_real = true;
                    }
                } else if args.iter().any(|a| !a.starts_with('-')) {
                    segment_real = true;
                } else {
                    problems.push(
                        "`done_test` runs the Python interpreter without a test script or module; give a test command"
                            .into(),
                    );
                }
            }
            _ => {
                const STANDALONE: &[&str] =
                    &["ctest", "tox", "nox", "jest", "vitest", "mocha", "rspec", "phpunit", "bats", "prove"];
                if STANDALONE.contains(&prog.as_str())
                    || !args.is_empty()
                    || prog_raw.contains('/')
                    || prog_raw.contains('.')
                {
                    segment_real = true;
                } else {
                    problems
                        .push(format!("`done_test` program `{prog_raw}` has no arguments; give a real test command"));
                }
            }
        }
        if let Some(label) = segment_placeholder {
            problems.push(format!(
                "`done_test` uses an always-pass placeholder (`{label}`); give a command that fails until the task is \
                 done"
            ));
        } else if segment_real {
            has_real = true;
        }
    }
    if placeholder_word {
        problems.push(
            "`done_test` looks like a placeholder; write a real test command that verifies the task's work".into(),
        );
    }
    if !has_real && !pytest && problems.is_empty() {
        problems.push(
            "`done_test` runs no test or verification command (it only prints, sleeps or always passes); give a \
             command that exercises the task's tests or artifacts and fails until the task is done"
                .into(),
        );
    }
    let mut seen = HashSet::new();
    problems.retain(|p| seen.insert(p.clone()));
    (has_real || pytest, problems)
}

/// Checks and safely normalizes a task's `done_test` command.
///
/// General rules (no project-specific names):
/// * a build task's command must be actionable: not empty/comments, not `true`/`:`/`exit 0`/
///   `echo`/`printf`/`sleep`/no-arg program, and not a constant `python -c "sys.exit(0)"`;
/// * bare `python` program words are normalized to `python3` (recorded in
///   [`DoneTestCheck::normalized_from`]);
/// * real test runners (including `pytest`/`py.test`/`python -m pytest`) count as actionable
///   work; workers install both `unittest` and `pytest`;
/// * placeholder markers in the command or inline code are rejected.
#[must_use]
pub fn check_done_test(kind: &str, command: &str) -> DoneTestCheck {
    let raw = command.trim();
    if raw.is_empty() {
        let problems = if kind == "research" {
            Vec::new()
        } else {
            vec!["a build task needs a `done_test`, a command that passes when it is done".to_owned()]
        };
        return DoneTestCheck { command: String::new(), normalized_from: None, problems };
    }
    let toks = match shell_tokens(raw) {
        Ok(t) => t,
        Err(e) => {
            return DoneTestCheck {
                command: raw.to_owned(),
                normalized_from: None,
                problems: vec![format!("`done_test` has {e}")],
            };
        }
    };
    let (command, changed) = normalize_python_tokens(raw, &toks);
    let (_, problems) = analyze_shell(&command, 0);
    DoneTestCheck { normalized_from: if changed { Some(raw.to_owned()) } else { None }, command, problems }
}

/// Caps and switches for helper tasks, also the `[project]` fields of the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperLimits {
    /// `project.helper_tasks` (default false): no tool offered, store refuses.
    pub enabled: bool,
    /// `project.max_children_per_task` (default 3): helper rows ever created for one parent
    /// (replaced rows count).
    pub max_children_per_task: u32,
    /// `project.max_open_children_per_task` (default 2): children of one parent in a state other
    /// than `merged`/`replaced`.
    pub max_open_children_per_task: u32,
    /// `project.max_helper_depth` (default 0): a task may spawn iff `spawn_depth <= max_helper_depth`.
    /// 0 = only top-level tasks spawn (no helper-of-helper); hard cap [`MAX_HELPER_DEPTH`].
    pub max_helper_depth: u8,
    /// `project.max_helper_tasks_per_run` (default 20): helper rows in the run, any state.
    pub max_helper_tasks_per_run: u32,
}

impl Default for HelperLimits {
    fn default() -> Self {
        Self {
            enabled: false,
            max_children_per_task: 3,
            max_open_children_per_task: 2,
            max_helper_depth: 0,
            max_helper_tasks_per_run: 20,
        }
    }
}

/// The hard cap on `max_helper_depth`.
pub const MAX_HELPER_DEPTH: u8 = 4;

/// A monotonic lease edit: each list replaces the current one only with a subset of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeasePatch {
    /// Replacement list, a subset of the current `files`.
    pub files: Option<Vec<String>>,
    /// Replacement list, a subset of the current `exclusive`.
    pub exclusive: Option<Vec<String>>,
    /// Replacement list, a subset of the current `reads`.
    pub reads: Option<Vec<String>>,
}

/// Scopes to remove from a task's lease, by exact entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeaseRelease {
    pub files: Vec<String>,
    pub exclusive: Vec<String>,
    pub reads: Vec<String>,
}

/// The lease after a successful `narrow_lease` or `release_lease`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseChange {
    pub lease_rev: u64,
    pub files: Vec<String>,
    pub exclusive: Vec<String>,
    pub reads: Vec<String>,
}

/// Why a lease edit was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LeaseProblem {
    #[error("there is no task {0} in this run")]
    NotFound(String),
    #[error("task {task} is {state}")]
    State { task: String, state: String },
    #[error("task {task} is at lease revision {current}, not {given}")]
    StaleRev { task: String, given: u64, current: u64 },
    #[error("`{entry}` is not inside the task's current {field} ({current})")]
    NotSubset { field: String, entry: String, current: String },
    #[error("`{entry}` is not in the task's {field}")]
    NotPresent { field: String, entry: String },
    #[error("releasing the last entry of `files` would turn a build task's lease into any file")]
    WouldWiden,
    #[error("`{entry}` is not a valid {field} entry: {why}")]
    InvalidEntry { field: String, entry: String, why: String },
    #[error("nothing to change: give at least one of files, exclusive or reads")]
    Empty,
}

/// Passed and failed tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCounts {
    pub passed: u32,
    pub failed: u32,
}

/// Who made the tasks that the project's outcomes need ([`TaskData::created_by`]): those that write a
/// test or the list of outcomes, and the pieces of work on the product.
pub const FOR_OUTCOMES: &str = "outcomes";
/// Who made the tasks of a project's first wave: each writes one document that finds something out or
/// plans, and one puts them together. Then each builds one part of that plan.
pub const FOR_PLAN: &str = "first-wave";
/// Who made a task from what the critic found on something finished.
pub const FOR_LOOKS: &str = "critic";
/// Who made a task from what a walk over the finished pages measured.
pub const FOR_PAGES: &str = "pages";

/// One task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRow {
    pub id: String,
    pub run_id: i64,
    pub seq: i64,
    pub cluster: String,
    pub title: String,
    pub kind: String,
    pub priority: String,
    pub state: TaskState,
    pub owner: Option<String>,
    pub updated_at: i64,
    pub deps: Vec<String>,
    pub data: TaskData,
}

impl TaskRow {
    /// The outcome whose test the task writes. Every other task of an outcome works on the product.
    #[must_use]
    pub fn writes_test(&self) -> Option<&str> {
        self.data.outcome.as_deref().filter(|_| self.kind == "research")
    }

    /// Whether the task reads the owner's brief and writes the list of outcomes.
    #[must_use]
    pub fn writes_list(&self) -> bool {
        self.kind == "research" && self.data.outcome.is_none() && self.data.created_by == FOR_OUTCOMES
    }

    /// Whether the task writes a document of the project's first wave, or the plan that is made of them.
    #[must_use]
    pub fn plans(&self) -> bool {
        self.kind == "research" && self.data.created_by == FOR_PLAN
    }

    /// Whether the task builds one part of the plan, as far as the first slice needs it.
    #[must_use]
    pub fn builds_slice(&self) -> bool {
        self.kind != "research" && self.data.created_by == FOR_PLAN
    }

    /// Whether the machine itself made the task as the next piece of work on an outcome. It sees to it
    /// when nobody gets on with it.
    #[must_use]
    pub fn own_piece(&self) -> bool {
        self.data.outcome.is_some() && self.kind != "research" && self.data.created_by == FOR_OUTCOMES
    }

    /// Whether the machine made the task from what it saw on something finished. It may be mistaken, so
    /// whoever works on it may end it by saying why nothing is to be done.
    #[must_use]
    pub fn suggested(&self) -> bool {
        [FOR_LOOKS, FOR_PAGES].contains(&self.data.created_by.as_str())
    }

    /// Whether the task writes a test or the list of outcomes: nothing of it gets into the product.
    #[must_use]
    pub fn aside(&self) -> bool {
        self.writes_test().is_some() || self.writes_list()
    }
}

/// A task to add. `deps` name tasks by id, or by the `key` of another task in the same batch.
#[derive(Clone, Debug, Default)]
pub struct NewTask {
    /// A name for this task within its batch, so others in the batch can depend on it.
    pub key: String,
    pub cluster: String,
    pub title: String,
    pub kind: String,
    pub priority: String,
    pub deps: Vec<String>,
    pub data: TaskData,
}

/// What a batch does besides adding its tasks, in the same transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchOptions {
    /// The task the batch replaces (a split): it becomes [`TaskState::Replaced`], and the tasks
    /// that waited on it wait on every task of the batch instead.
    pub replaces: Option<String>,
    /// A `meta` key set to the new ids (a JSON array) with the tasks, so a call repeated after
    /// a restart finds it and adds nothing twice.
    pub marker: Option<String>,
}

/// A task batch that cannot be added.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TaskProblem {
    #[error("task {0:?} depends on {1:?}, which is neither a task of this run nor in this batch")]
    UnknownDep(String, String),
    #[error("task {0:?} depends on {1:?}, which was replaced by other tasks; depend on those")]
    ReplacedDep(String, String),
    #[error("the dependencies form a cycle through {0:?}")]
    Cycle(String),
    #[error("{0} cannot be replaced: {1}")]
    NotReplaceable(String, String),
    #[error("task {0:?} depends on {1:?}, which is the task this batch replaces or waits on it")]
    WaitsOnReplaced(String, String),
    #[error("the run is done; it takes no new tasks")]
    RunDone,
    #[error("{0}")]
    Helper(String),
    #[error("task {0:?} has open helper tasks ({1}); close them before finishing or replacing it")]
    ChildrenOpen(String, String),
    /// The batch was refused by the flow/WIP or lease admission rules.
    #[error("{0}")]
    Admission(String),
}

/// Admission limits checked inside the add-tasks write transaction: gate WIP, per-cluster WIP
/// and born-blocked hard leases. Built from the controller's flow limits so concurrent planners
/// cannot race past a cap.
///
/// The gate admission rule is marginal: a batch with no newly-ready build tasks (`new_gate ==
/// 0`, e.g. research-only, waiting-only or dependency-waiting work) is never refused by the
/// gate cap; replaced tasks are excluded from the existing count and credit their freed slot
/// (including a paused task, so 1-for-1 replacement of a paused task is net-zero). A batch that
/// replaces tasks uses the bounded repair lane (`normal cap + repair_headroom`) when it adds
/// more ready work than it frees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdmissionPolicy {
    pub gate_wip_limit: u32,
    pub ready_headroom: u32,
    /// Extra WIP allowed for a batch that replaces tasks (split/reissue/repair) when it adds
    /// more ready work than the replaced tasks freed; 0 disables the extra lane.
    pub repair_headroom: u32,
    pub cluster_wip_per_agent: u32,
    /// `(cluster id, configured agents)` of the run's clusters.
    pub cluster_agents: Vec<(String, u32)>,
    pub lease_policy: LeasePolicy,
    pub reject_born_blocked: bool,
}

/// An in-place task packet amendment (used for repair/normalization without replace churn).
/// Lease fields are validated and bump `lease_rev`; `deps` are validated for existence and
/// cycles; `reset_send_backs`/`clear_failure` reset the failure counters/record; `requeue` moves
/// a paused/sent-back/ready/waiting task back to Ready (or Waiting when dependencies are open).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskAmend {
    pub title: Option<String>,
    pub description: Option<String>,
    pub contract: Option<String>,
    pub done_test: Option<String>,
    pub files: Option<Vec<String>>,
    pub reads: Option<Vec<String>>,
    pub exclusive: Option<Vec<String>>,
    pub deps: Option<Vec<String>>,
    pub priority: Option<String>,
    pub reset_send_backs: bool,
    pub clear_failure: bool,
    pub requeue: bool,
}

/// Why a task packet amendment was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AmendProblem {
    #[error("there is no task {0} in this run")]
    NotFound(String),
    #[error("task {task} is {state}; only ready, waiting, sent-back or paused tasks can be amended in place")]
    State { task: String, state: String },
    #[error("task {task} is at lease revision {current}, not {given}")]
    StaleRev { task: String, given: u64, current: u64 },
    #[error("{0}")]
    Invalid(String),
    #[error("task {task:?} depends on {dep:?}, which is not a task of this run")]
    UnknownDep { task: String, dep: String },
    #[error("task {task:?} depends on {dep:?}, which was replaced by other tasks")]
    ReplacedDep { task: String, dep: String },
    #[error("the dependencies of {0:?} would form a cycle")]
    Cycle(String),
}

/// Bounds for automatic paused-task recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryLimits {
    /// Most automatic in-place reissues/repair requests per task/lineage.
    pub max_reissues_per_lineage: u32,
    /// Do not touch a task paused more recently than this (0 = immediately eligible).
    pub paused_retry_after_ms: i64,
}

impl Default for RecoveryLimits {
    fn default() -> Self {
        Self { max_reissues_per_lineage: 2, paused_retry_after_ms: 0 }
    }
}

/// What the bounded paused-task recovery pass did (or recommends) for one task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// A paused task's done-test was normalized in place and the task requeued.
    Normalized { task: String, from: String, to: String },
    /// A paused task was requeued in place with its failure counters reset.
    Reissued { task: String, class: FailureClass, attempts: u32 },
    /// A paused task has a packet defect that needs a planner repair/replacement request.
    NeedsRepair { task: String, class: FailureClass, reason: String },
    /// A paused task is held by a baseline/infra condition; no automatic requeue is safe yet.
    Deferred { task: String, class: FailureClass },
    /// No safe automatic action remains (budget exhausted or invalid packet); alert the owner.
    Escalated { task: String, class: FailureClass, reason: String },
}

/// Why a task cannot be retired by the owner.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RetireProblem {
    #[error("{0} cannot be retired: {1}")]
    NotRetirable(String, String),
    #[error("{0} cannot be retired: the merge gate is checking it now ({1}); wait for the gate to finish first")]
    GateActive(String, String),
}

/// One gate check: its name and state, plus optional cache/shard data stored for later slices.
/// The state stays one of `"pass"`, `"fail"`, `"running"`, `"queued"`, `"skipped"`; none of the
/// new fields appears in the panel's DTOs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCheck {
    pub name: String,
    pub state: String,
    #[serde(default)]
    pub detail: String,
    /// The pass came from the gate cache; no shell command ran.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    /// For a sharded check: per-shard outcomes aggregated under this parent name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shards: Vec<GateCheck>,
    /// Measured wall time of the job(s), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// What passed at the first try, and on what kind of machine, as a tag. Whoever asks whether the
    /// same files pass the same command there has the answer ([`Store::passed_in_the_gate`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ran: String,
}

/// How a task's last finish-time preflight ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightState {
    #[default]
    Disabled,
    Passed,
    Failed,
    Unknown,
}

/// A finish-time preflight of the task's pushed head on a clean checkout, before the merge gate.
/// Its pass is advisory: only exact gate cache entries replace gate runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preflight {
    /// The pushed task branch head commit the preflight checked.
    pub head: String,
    /// The controller's merge-base of main and `head`; empty when they share no history.
    pub base: String,
    /// The controller's tree OID of `head`.
    pub tree: String,
    pub state: PreflightState,
    pub checks: Vec<GateCheck>,
    /// A short one-line summary (bounded).
    pub detail: String,
    /// The checks that fail on `base` as well: main was broken before this task.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub on_base: Vec<String>,
    pub at: i64,
}

/// One attempt to merge a task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateRow {
    pub id: i64,
    pub run_id: i64,
    pub task_id: String,
    pub entered_at: i64,
    pub started_at: Option<i64>,
    pub done_at: Option<i64>,
    pub state: GateState,
    pub checks: Vec<GateCheck>,
    pub reason: String,
    /// The commit that landed the task (for a batch landing, the combined batch head).
    pub commit_sha: Option<String>,
    /// The exact commit the row's checks, audit and task done-test covered (the attempt's
    /// individual merge candidate; differs from `commit_sha` after a batch landing).
    pub checks_commit_sha: Option<String>,
    /// The exact tree those checks covered (the attempt's individual merge tree).
    pub checks_tree_sha: Option<String>,
}

pub(crate) const TASK_COLS: &str = "id, run_id, seq, cluster, title, kind, priority, state, owner, updated_at, data";
/// [`Store::merged_tasks`]. The page is picked by id first: a sort over the rows themselves would
/// read every merged task's `data`, megabytes in a long run, to keep a few of them.
const MERGED_TASKS: &str = "SELECT id, run_id, seq, cluster, title, kind, priority, state, owner, updated_at, data
     FROM tasks WHERE id IN (SELECT id FROM tasks WHERE run_id = ?1 AND state = 'merged'
                             ORDER BY updated_at DESC, seq DESC LIMIT ?2 OFFSET ?3)
     ORDER BY updated_at DESC, seq DESC";
pub(crate) const GATE_COLS: &str = "id, run_id, task_id, entered_at, started_at, done_at, state, checks, reason, commit_sha, \
     checks_commit_sha, checks_tree_sha";

pub(crate) fn task_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        seq: r.get(2)?,
        cluster: r.get(3)?,
        title: r.get(4)?,
        kind: r.get(5)?,
        priority: r.get(6)?,
        state: r.get(7)?,
        owner: r.get(8)?,
        updated_at: r.get(9)?,
        deps: Vec::new(),
        data: json_column(r, 10)?,
    })
}

pub(crate) fn gate_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GateRow> {
    Ok(GateRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        task_id: r.get(2)?,
        entered_at: r.get(3)?,
        started_at: r.get(4)?,
        done_at: r.get(5)?,
        state: r.get(6)?,
        checks: json_column(r, 7)?,
        reason: r.get(8)?,
        commit_sha: r.get(9)?,
        checks_commit_sha: r.get(10)?,
        checks_tree_sha: r.get(11)?,
    })
}

fn encode(data: &TaskData) -> Result<String, StoreError> {
    serde_json::to_string(data).map_err(|_| StoreError::Encode("task data"))
}

/// Copies the lease fields of the stored row over an incoming snapshot, so lease edits made
/// while a commit or dispatch was in flight are never overwritten. Everything else stays from
/// `incoming`.
fn merge_lease_fields(stored: &TaskData, incoming: &mut TaskData) {
    incoming.files.clone_from(&stored.files);
    incoming.reads.clone_from(&stored.reads);
    incoming.exclusive.clone_from(&stored.exclusive);
    incoming.lease_mode = stored.lease_mode;
    incoming.lease_rev = stored.lease_rev;
    incoming.base_sha.clone_from(&stored.base_sha);
}

/// How a task's hard footprint reads in a helper refusal: its `files` plus `exclusive` scopes,
/// or `any file` for a non-research task with no `files`.
fn lease_text(kind: &str, data: &TaskData) -> String {
    let mut parts = data.files.clone();
    parts.extend(data.exclusive.iter().cloned());
    if parts.is_empty() {
        if kind == "research" { "no files".to_owned() } else { "any file".to_owned() }
    } else {
        parts.join(", ")
    }
}

/// The ids of agents of the run that are blocked at a helper barrier now: they own a running
/// task that has at least one open helper child. Such an agent cannot finish its task until the
/// child closes, so another parent must not count it as a free slot for a new helper.
fn barrier_blocked_agents(c: &rusqlite::Connection, run_id: i64) -> Result<HashSet<String>, StoreError> {
    let ids: Vec<String> = query_all(
        c,
        "SELECT a.id FROM agents a JOIN tasks t ON t.id = a.task_id AND t.run_id = a.run_id
         WHERE a.run_id = ?1 AND a.task_id IS NOT NULL AND t.state = 'running'
           AND EXISTS (SELECT 1 FROM tasks ch
                       WHERE ch.run_id = t.run_id AND json_valid(ch.data)
                         AND json_extract(ch.data, '$.parent') = t.id
                         AND ch.state NOT IN ('merged', 'replaced'))",
        [run_id],
        |r| r.get(0),
        ("prepare barrier-blocked agents", "list barrier-blocked agents"),
    )?;
    Ok(ids.into_iter().collect())
}

type LeaseRow = (String, i64, TaskState, String);

fn read_lease_row(c: &rusqlite::Connection, id: &str) -> Result<Option<LeaseRow>, StoreError> {
    query_one(
        c,
        "SELECT kind, run_id, state, data FROM tasks WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        "read a task's lease",
    )
}

/// States in which a task's lease scopes may still be narrowed or released. A task in the
/// merge gate holds its merge reservation until it merges or is sent back.
fn lease_editable(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::Ready | TaskState::Waiting | TaskState::Running | TaskState::SentBack | TaskState::Paused
    )
}

fn check_narrow(field: &str, old: &[String], new: &[String], kind: &str) -> Result<(), LeaseProblem> {
    for entry in new {
        valid_entry(field, entry).map_err(|why| LeaseProblem::InvalidEntry {
            field: field.to_owned(),
            entry: entry.clone(),
            why,
        })?;
    }
    if field == "files" {
        if new.is_empty() {
            if old.is_empty() || kind == "research" {
                return Ok(());
            }
            return Err(LeaseProblem::WouldWiden);
        }
        if old.is_empty() {
            // A non-research task with no `files` has the universal `Any` scope, so any concrete
            // list is a subset. A research task with no `files` has no write scope at all.
            if kind == "research" {
                return Err(LeaseProblem::NotSubset {
                    field: field.to_owned(),
                    entry: new.first().cloned().unwrap_or_default(),
                    current: String::new(),
                });
            }
            return Ok(());
        }
    } else if new.is_empty() {
        return Ok(());
    }
    for entry in new {
        let scope = Scope::of(entry);
        if !old.iter().any(|existing| scope.subset_of(&Scope::of(existing))) {
            return Err(LeaseProblem::NotSubset {
                field: field.to_owned(),
                entry: entry.clone(),
                current: old.join(", "),
            });
        }
    }
    Ok(())
}

fn write_lease(
    c: &rusqlite::Connection,
    id: &str,
    kind: &str,
    data: &mut TaskData,
    policy: LeasePolicy,
) -> Result<Result<LeaseChange, LeaseProblem>, StoreError> {
    data.lease_rev = data.lease_rev.saturating_add(1);
    let encoded = encode(data)?;
    let now = now_ms();
    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
        .ctx("update a task's lease")?;
    crate::claims::refresh_active(c, id, data, kind, policy)?;
    Ok(Ok(LeaseChange {
        lease_rev: data.lease_rev,
        files: data.files.clone(),
        exclusive: data.exclusive.clone(),
        reads: data.reads.clone(),
    }))
}

/// Where [`Store::finish_task`] put a finished task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishOutcome {
    /// Ended; the tasks that became ready (only when finishing to `Merged`).
    Done(Vec<String>),
    /// Not running under this owner (anymore): nothing changed.
    NotYours,
    /// Open helper tasks block the finish; `(id, state)` in sequence order.
    ChildrenOpen(Vec<(String, TaskState)>),
}

/// Where [`Store::finish_task`] puts a finished task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishTo {
    /// A build task: its work waits in the merge gate.
    Gate,
    /// A research task: its notes are its work, done now.
    Merged,
}

/// Queues a gate entry for a task. Returns the entry's id.
fn enter_gate(c: &rusqlite::Connection, run_id: i64, task: &str, now: i64) -> Result<i64, StoreError> {
    c.execute(
        "INSERT INTO gate (run_id, task_id, entered_at, state) VALUES (?1, ?2, ?3, 'queued')",
        params![run_id, task, now],
    )
    .ctx("enter the gate")?;
    Ok(c.last_insert_rowid())
}

/// Puts a task `owner` has running back in the queue, without an owner, in the same
/// statement that checks it. Returns whether it did. Its active claim is released in the same
/// write.
pub(crate) fn release(c: &rusqlite::Connection, task: &str, owner: &str) -> Result<bool, StoreError> {
    let now = now_ms();
    let n = c
        .execute(
            "UPDATE tasks SET state = 'ready', owner = NULL, updated_at = ?3
             WHERE id = ?1 AND owner = ?2 AND state = 'running'",
            params![task, owner, now],
        )
        .ctx("release a task")?;
    if n == 1 {
        crate::claims::deactivate(c, task, now)?;
    }
    Ok(n == 1)
}

/// Writes `failure` on a task and, with `pause`, holds an open one: no owner, no claim. Returns
/// whether there is such a task.
pub(crate) fn record_failure(
    c: &rusqlite::Connection,
    id: &str,
    failure: &FailureInfo,
    pause: bool,
) -> Result<bool, StoreError> {
    let row: Option<(TaskState, String)> = query_one(
        c,
        "SELECT state, data FROM tasks WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "read a task for a failure record",
    )?;
    let Some((state, raw)) = row else { return Ok(false) };
    let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
    data.last_failure = Some(failure.clone());
    data.recovery_escalated = false;
    let held = pause && state.is_open();
    if held {
        data.paused_at = Some(failure.at);
    }
    let now = now_ms();
    c.execute(
        "UPDATE tasks SET state = ?2, owner = CASE WHEN ?3 THEN NULL ELSE owner END, data = ?4,
             updated_at = ?5 WHERE id = ?1",
        params![id, if held { TaskState::Paused } else { state }, held, encode(&data)?, now],
    )
    .ctx("record a task failure")?;
    if held {
        crate::claims::deactivate(c, id, now)?;
    }
    Ok(true)
}

/// Makes ready every waiting task of the run whose dependencies are all merged. Returns them.
/// Shared by the task graph and the merge gate.
pub(crate) fn refresh_ready(c: &rusqlite::Connection, run_id: i64) -> Result<Vec<String>, StoreError> {
    query_all(
        c,
        "UPDATE tasks SET state = 'ready', updated_at = ?2 WHERE run_id = ?1 AND state = 'waiting'
         AND NOT EXISTS (SELECT 1 FROM task_deps d JOIN tasks t ON t.id = d.depends_on
                         WHERE d.task_id = tasks.id AND t.state <> 'merged')
         RETURNING id",
        params![run_id, now_ms()],
        |r| r.get(0),
        ("prepare ready tasks", "mark tasks ready"),
    )
}

/// Why `id` cannot be retired from `run_id`, if it cannot: the same checks [`Store::retire_task_with`]
/// makes in its write transaction, for callers that must refuse before ending a live session. With
/// `force`, an active gate attempt is not a problem: the forced retirement supersedes it.
fn retire_problem(
    c: &rusqlite::Connection,
    run_id: i64,
    id: &str,
    force: bool,
) -> Result<Option<RetireProblem>, StoreError> {
    let state: Option<TaskState> = query_one(
        c,
        "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
        params![id, run_id],
        |r| r.get(0),
        "read the task to retire",
    )?;
    let why = match state {
        None => "it is not a task of this run".to_owned(),
        Some(TaskState::Merged) => "it is merged".to_owned(),
        Some(TaskState::Replaced) => "it is replaced".to_owned(),
        Some(state) => {
            let open_children: Vec<(String, TaskState)> = query_all(
                c,
                "SELECT id, state FROM tasks
                 WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                   AND state NOT IN ('merged', 'replaced')
                 ORDER BY seq",
                params![run_id, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
                ("prepare open helper children", "list open helper children"),
            )?;
            if !open_children.is_empty() {
                let list: Vec<String> = open_children.iter().map(|(child, state)| format!("{child} {state}")).collect();
                return Ok(Some(RetireProblem::NotRetirable(
                    id.to_owned(),
                    format!("it has open helper tasks ({})", list.join(", ")),
                )));
            }
            if state == TaskState::Gate && !force {
                let open_gates: Vec<i64> = query_all(
                    c,
                    "SELECT id FROM gate WHERE run_id = ?1 AND task_id = ?2 AND state IN ('queued', 'checking')
                     ORDER BY id DESC",
                    params![run_id, id],
                    |r| r.get(0),
                    ("prepare open gate entries for a retirement", "list open gate entries"),
                )?;
                for gate_id in open_gates {
                    let active: Option<(i64, String)> = query_one(
                        c,
                        "SELECT id, state FROM gate_attempt
                         WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing')
                         ORDER BY id DESC LIMIT 1",
                        [gate_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                        "read a gate entry's active attempt",
                    )?;
                    if let Some((attempt_id, attempt_state)) = active {
                        return Ok(Some(RetireProblem::GateActive(
                            id.to_owned(),
                            format!("attempt {attempt_id} of entry {gate_id} is {attempt_state}"),
                        )));
                    }
                }
            }
            return Ok(None);
        }
    };
    Ok(Some(RetireProblem::NotRetirable(id.to_owned(), why)))
}

impl Store {
    /// Adds a batch of tasks, numbered `T-001` on, with their dependencies, which are tasks of
    /// the run or of the batch. Tasks with nothing to wait for start ready. Returns the new
    /// ids, in order.
    ///
    /// # Errors
    /// A dependency is unknown or forms a cycle, or the run is done (nothing is added), or the
    /// write failed.
    pub async fn add_tasks(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        self.add_tasks_with(run_id, tasks, BatchOptions::default()).await
    }

    /// Adds a batch of tasks as [`Store::add_tasks`] does and, in the same transaction, does
    /// what `options` asks: retires the task the batch replaces, sets the batch's marker.
    ///
    /// # Errors
    /// As [`Store::add_tasks`]; also when the task cannot be replaced or the batch waits on it
    /// (nothing is added).
    pub async fn add_tasks_with(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        let replaces = merge_replacements(&options, &[]);
        self.add_tasks_inner(run_id, tasks, options, replaces, None).await
    }

    /// Adds a batch like [`Store::add_tasks_with`], and inside the same write transaction checks
    /// the delta/lane-aware admission rules in [`AdmissionPolicy`]. Refusals add nothing.
    #[allow(clippy::too_many_arguments)]
    pub async fn add_tasks_checked(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
        lease_policy: LeasePolicy,
        gate_wip_limit: u32,
        ready_headroom: u32,
        cluster_wip_per_agent: u32,
        cluster_agents: &[(String, u32)],
        reject_born_blocked: bool,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        let admission = AdmissionPolicy {
            gate_wip_limit,
            ready_headroom,
            repair_headroom: 0,
            cluster_wip_per_agent,
            cluster_agents: cluster_agents.to_vec(),
            lease_policy,
            reject_born_blocked,
        };
        let replaces = merge_replacements(&options, &[]);
        self.add_tasks_inner(run_id, tasks, options, replaces, Some(admission)).await
    }

    /// Adds a batch that may replace several tasks (a split/reissue/repair) with one shared
    /// admission policy. `replaces` names every task retired in the same transaction; the tasks
    /// that waited on any of them wait on all new tasks instead, and replacement lineage
    /// (`TaskData::replaces`, `replaced_by`, `lineage_root`, `reissue_depth`) is recorded.
    ///
    /// # Errors
    /// As [`Store::add_tasks_with`]; an admission refusal is `Ok(Err(TaskProblem::Admission(_)))`.
    pub async fn add_tasks_with_admission(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
        replaces: Vec<String>,
        admission: AdmissionPolicy,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        let replaces = merge_replacements(&options, &replaces);
        self.add_tasks_inner(run_id, tasks, options, replaces, Some(admission)).await
    }

    async fn add_tasks_inner(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
        replaces: Vec<String>,
        admission: Option<AdmissionPolicy>,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        self.db
            .write(move |c| {
                // Checked with the write: a run done a moment ago never gets work again.
                if crate::runs::is_done(c, run_id)? {
                    return Ok(Err(TaskProblem::RunDone));
                }
                let next = crate::forget::last_task(c)? + 1;
                let ids: Vec<String> =
                    (0..tasks.len()).map(|i| format!("T-{:03}", next + i64::try_from(i).unwrap_or(0))).collect();
                let keys: HashMap<&str, &str> = tasks
                    .iter()
                    .zip(&ids)
                    .filter(|(t, _)| !t.key.is_empty())
                    .map(|(t, id)| (t.key.as_str(), id.as_str()))
                    .collect();
                // Check everything before writing anything: the batch's savepoint keeps what is
                // written before an `Ok(Err(..))`.
                let replacement = if replaces.is_empty() {
                    None
                } else {
                    if tasks.is_empty() {
                        let first = replaces.first().cloned().unwrap_or_default();
                        return Ok(Err(TaskProblem::NotReplaceable(first, "the batch is empty".into())));
                    }
                    match crate::oversight::replaceable_many(c, run_id, &replaces)? {
                        Ok(info) => Some(info),
                        Err(problem) => return Ok(Err(problem)),
                    }
                };
                let below: HashSet<String> =
                    replacement.as_ref().map(|r| r.below.clone()).unwrap_or_default();
                let mut resolved: Vec<Vec<String>> = Vec::with_capacity(tasks.len());
                for (t, id) in tasks.iter().zip(&ids) {
                    let mut deps = Vec::new();
                    for d in &t.deps {
                        let dep = if let Some(id) = keys.get(d.as_str()) {
                            (*id).to_owned()
                        } else {
                            let sql = "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2";
                            let state: Option<TaskState> =
                                query_one(c, sql, params![d, run_id], |r| r.get(0), "look up a dependency")?;
                            let problem: Option<fn(String, String) -> TaskProblem> = match state {
                                None => Some(TaskProblem::UnknownDep),
                                Some(TaskState::Replaced) => Some(TaskProblem::ReplacedDep),
                                Some(_) if below.contains(d) => Some(TaskProblem::WaitsOnReplaced),
                                Some(_) => None,
                            };
                            if let Some(problem) = problem {
                                return Ok(Err(problem(t.title.clone(), d.clone())));
                            }
                            d.clone()
                        };
                        if dep != *id && !deps.contains(&dep) {
                            deps.push(dep);
                        }
                    }
                    resolved.push(deps);
                }
                if let Some(at) = cycle(&ids, &resolved) {
                    return Ok(Err(TaskProblem::Cycle(at)));
                }
                if let Some(adm) = admission.as_ref()
                    && let Some(problem) =
                        admit_batch(c, run_id, &tasks, &ids, &resolved, &replaces, adm)?
                {
                    return Ok(Err(problem));
                }
                let now = now_ms();
                let mut encoded = Vec::with_capacity(tasks.len());
                let outcome = crate::outcomes::outcome_of(c, &replaces)?;
                for t in &tasks {
                    let mut data = t.data.clone();
                    data.outcome = data.outcome.or_else(|| outcome.clone());
                    if let Some(info) = &replacement {
                        data.replaces = replaces.clone();
                        data.lineage_root = Some(info.lineage_root.clone());
                        data.reissue_depth = info.reissue_depth;
                        data.auto_reissues = data.auto_reissues.max(info.auto_reissues);
                        data.repair_pending = false;
                    }
                    encoded.push((encode(&data)?, data.outcome));
                }
                for (i, ((t, id), (data, outcome))) in tasks.iter().zip(&ids).zip(&encoded).enumerate() {
                    c.execute(
                        "INSERT INTO tasks (id, run_id, seq, cluster, title, kind, priority, state, updated_at, data,
                                            outcome)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'waiting', ?8, ?9, ?10)",
                        params![
                            id,
                            run_id,
                            next + i64::try_from(i).unwrap_or(0),
                            t.cluster,
                            t.title,
                            t.kind,
                            t.priority,
                            now,
                            data,
                            outcome
                        ],
                    )
                    .ctx("insert a task")?;
                }
                for (id, deps) in ids.iter().zip(&resolved) {
                    for d in deps {
                        c.execute("INSERT INTO task_deps (task_id, depends_on) VALUES (?1, ?2)", params![id, d])
                            .ctx("insert a dependency")?;
                    }
                }
                if !replaces.is_empty() {
                    crate::oversight::retire_many(c, &replaces, &ids)?;
                }
                refresh_ready(c, run_id)?;
                if let Some(key) = &options.marker {
                    let value = serde_json::to_string(&ids).map_err(|_| StoreError::Encode("task ids"))?;
                    c.execute(
                        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                        params![key, value],
                    )
                    .ctx("mark a batch added")?;
                }
                Ok(Ok(ids))
            })
            .await
    }

    /// `parent`'s helper tasks, in sequence order. Helpers have no dependencies.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn children(&self, run_id: i64, parent: &str) -> Result<Vec<TaskRow>, StoreError> {
        let parent = parent.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS} FROM tasks
                         WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                         ORDER BY seq"
                    ),
                    params![run_id, parent],
                    task_from_row,
                    ("prepare helper children", "list helper children"),
                )
            })
            .await
    }

    /// Adds one helper task for `parent`, which `owner` runs now, in one write transaction:
    /// id, marker, caps, depth, disjoint lease and cluster capacity are all checked with the
    /// insert. Returns the new id, or the id the marker already recorded (replay).
    ///
    /// # Errors
    /// The write failed, or the stored marker is malformed.
    pub async fn add_helper_task(
        &self,
        run_id: i64,
        parent: &str,
        owner: &str,
        task: NewTask,
        limits: HelperLimits,
        marker: &str,
    ) -> Result<Result<String, TaskProblem>, StoreError> {
        let (parent, owner, marker) = (parent.to_owned(), owner.to_owned(), marker.to_owned());
        self.db
            .write(move |c| {
                // 1. Marker first: a repeat after a crash answers the id already recorded.
                if let Some(value) = query_one(
                    c,
                    "SELECT value FROM meta WHERE key = ?1",
                    [&marker],
                    |r| r.get::<_, String>(0),
                    "read a helper marker",
                )? {
                    let ids: Vec<String> =
                        serde_json::from_str(&value).map_err(|_| StoreError::Encode("helper marker"))?;
                    let Some(id) = ids.into_iter().next().filter(|id| !id.is_empty()) else {
                        return Err(StoreError::Encode("helper marker"));
                    };
                    return Ok(Ok(id));
                }
                // 2. Run done.
                if crate::runs::is_done(c, run_id)? {
                    return Ok(Err(TaskProblem::RunDone));
                }
                // 3. Parent row.
                let row: Option<(String, String, TaskState, Option<String>, String, String)> = query_one(
                    c,
                    "SELECT cluster, priority, state, owner, kind, data FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![parent, run_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                    "read the parent task for a helper",
                )?;
                let Some((cluster, parent_priority, state, parent_owner, parent_kind, parent_raw)) = row else {
                    return Ok(Err(TaskProblem::Helper(format!("task {parent} is not a task of this run"))));
                };
                if state != TaskState::Running || parent_owner.as_deref() != Some(owner.as_str()) {
                    return Ok(Err(TaskProblem::Helper(format!(
                        "task {parent} is not running under you; helpers can only be added while you work on it"
                    ))));
                }
                let parent_data: TaskData =
                    serde_json::from_str(&parent_raw).map_err(|_| StoreError::Encode("task data"))?;
                // 4. Switch.
                if !limits.enabled {
                    return Ok(Err(TaskProblem::Helper("helper tasks are off for this run".into())));
                }
                // 5. Depth: a task spawns iff its own depth <= max_helper_depth (hard cap 4).
                let max_depth = limits.max_helper_depth.min(MAX_HELPER_DEPTH);
                if parent_data.spawn_depth > max_depth {
                    return Ok(Err(TaskProblem::Helper(format!(
                        "task {parent} is a helper at depth {} and cannot spawn helpers (project.max_helper_depth = {})",
                        parent_data.spawn_depth, limits.max_helper_depth
                    ))));
                }
                // 6. Children of this parent, in sequence order.
                let children: Vec<(String, TaskState, String, String)> = query_all(
                    c,
                    "SELECT id, state, kind, data FROM tasks
                     WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                     ORDER BY seq",
                    params![run_id, parent],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    ("prepare helper children", "list helper children"),
                )?;
                let total = children.len();
                if u32::try_from(total).unwrap_or(u32::MAX) >= limits.max_children_per_task {
                    return Ok(Err(TaskProblem::Helper(format!(
                        "task {parent} already has {total} helper tasks (project.max_children_per_task = {})",
                        limits.max_children_per_task
                    ))));
                }
                let open: Vec<&(String, TaskState, String, String)> =
                    children.iter().filter(|(_, state, _, _)| state.is_open()).collect();
                if u32::try_from(open.len()).unwrap_or(u32::MAX) >= limits.max_open_children_per_task {
                    let list: Vec<String> = open.iter().map(|(id, state, _, _)| format!("{id} {state}")).collect();
                    return Ok(Err(TaskProblem::Helper(format!(
                        "task {parent} already has {} open helper tasks ({}) (project.max_open_children_per_task = {})",
                        open.len(),
                        list.join(", "),
                        limits.max_open_children_per_task
                    ))));
                }
                // 7. Per-run helper budget (replaced rows count: every helper row ever created).
                let run_helpers: i64 = query_value(
                    c,
                    "SELECT COUNT(*) FROM tasks
                     WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') IS NOT NULL",
                    [run_id],
                    |r| r.get(0),
                    "count helper tasks in the run",
                )?;
                if u64::try_from(run_helpers).unwrap_or(u64::MAX) >= u64::from(limits.max_helper_tasks_per_run) {
                    return Ok(Err(TaskProblem::Helper(format!(
                        "this run already has {run_helpers} helper tasks (project.max_helper_tasks_per_run = {})",
                        limits.max_helper_tasks_per_run
                    ))));
                }
                // 8. Kind and done-test rules in the store (defence in depth for anything the tool
                // checks). Helpers never take a model-supplied done_test, and build helpers stay
                // off until a trusted (allow-listed) done_test source exists (P0-03).
                match task.kind.as_str() {
                    "research" => {
                        if !task.data.done_test.trim().is_empty() {
                            return Ok(Err(TaskProblem::Helper(
                                "research helper tasks do not take a `done_test`; leave it empty".into(),
                            )));
                        }
                    }
                    "build" => {
                        if !task.data.done_test.trim().is_empty() {
                            return Ok(Err(TaskProblem::Helper(
                                "helpers do not take a model-supplied `done_test`; build helpers stay off until an \
                                 allow-listed done_test source exists"
                                    .into(),
                            )));
                        }
                        return Ok(Err(TaskProblem::Helper(
                            "build helper tasks are not enabled yet: no allow-listed done_test source exists".into(),
                        )));
                    }
                    other => {
                        return Ok(Err(TaskProblem::Helper(format!(
                            "the helper's `kind` must be `research` or `build`, not {other:?}"
                        ))));
                    }
                }
                // 9. Disjoint lease against the ancestor chain and open siblings. A research child
                // with no files/exclusive declares no lease; a non-research empty `files` is `Any`
                // and overlaps every non-read-only child (P0-01). W1's `exclusive` scopes join the
                // footprint on both sides.
                let child_lease = Lease::of_data(&task.data, &task.kind, LeasePolicy::Legacy);
                if !child_lease.read_only {
                    let child_text = lease_text(&task.kind, &task.data);
                    let mut ancestor = Some(parent.clone());
                    let mut seen: HashSet<String> = HashSet::new();
                    let mut hops = 0u8;
                    while let Some(id) = ancestor {
                        if !seen.insert(id.clone()) || hops > MAX_HELPER_DEPTH.saturating_add(1) {
                            break;
                        }
                        hops = hops.saturating_add(1);
                        let (kind, data) = if id == parent {
                            (parent_kind.clone(), parent_data.clone())
                        } else {
                            match read_lease_row(c, &id)? {
                                Some((kind, run, _, raw)) if run == run_id => {
                                    let data: TaskData = serde_json::from_str(&raw)
                                        .map_err(|_| StoreError::Encode("task data"))?;
                                    (kind, data)
                                }
                                _ => break,
                            }
                        };
                        let lease = Lease::of_data(&data, &kind, LeasePolicy::Legacy);
                        if hard_conflict(&child_lease, &lease) {
                            let label = if id == parent {
                                format!("{id}'s lease")
                            } else {
                                format!("ancestor {id}'s lease")
                            };
                            return Ok(Err(TaskProblem::Helper(format!(
                                "the helper's files ({child_text}) overlap {label} ({})",
                                lease_text(&kind, &data)
                            ))));
                        }
                        ancestor = data.parent.clone();
                    }
                    for (id, state, kind, raw) in &children {
                        if !state.is_open() {
                            continue;
                        }
                        let data: TaskData =
                            serde_json::from_str(raw).map_err(|_| StoreError::Encode("task data"))?;
                        let lease = Lease::of_data(&data, kind, LeasePolicy::Legacy);
                        if hard_conflict(&child_lease, &lease) {
                            return Ok(Err(TaskProblem::Helper(format!(
                                "the helper's files ({child_text}) overlap open helper {id}'s lease ({})",
                                lease_text(kind, &data)
                            ))));
                        }
                    }
                    // 9b. No other open non-read-only task of the run may hold a lease the helper's
                    // hard footprint conflicts with: a helper must never start already lease-blocked
                    // by another open task (for example two parents whose helpers cross leases).
                    let mut checked = seen;
                    checked.extend(children.iter().map(|(id, _, _, _)| id.clone()));
                    let others: Vec<(String, TaskState, String, String)> = query_all(
                        c,
                        "SELECT id, state, kind, data FROM tasks
                         WHERE run_id = ?1 AND state NOT IN ('merged', 'replaced')
                           AND id <> ?2 AND json_valid(data)
                         ORDER BY seq",
                        params![run_id, parent],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        ("prepare open tasks for a helper lease check", "list open tasks"),
                    )?;
                    for (id, state, kind, raw) in &others {
                        if checked.contains(id) {
                            continue;
                        }
                        let data: TaskData =
                            serde_json::from_str(raw).map_err(|_| StoreError::Encode("task data"))?;
                        let lease = Lease::of_data(&data, kind, LeasePolicy::Legacy);
                        if hard_conflict(&child_lease, &lease) {
                            return Ok(Err(TaskProblem::Helper(format!(
                                "the helper's files ({child_text}) overlap open task {id} ({state})'s lease ({})",
                                lease_text(kind, &data)
                            ))));
                        }
                    }
                }
                // 10. A place to run: another non-held agent of the cluster that is not itself
                // blocked at a helper barrier (P0-02 closes the two-parent / two-helper deadlock).
                let agents: Vec<(String, String)> = query_all(
                    c,
                    "SELECT id, state FROM agents
                     WHERE run_id = ?1 AND cluster = ?2 AND state NOT IN ('paused', 'stopped')",
                    params![run_id, cluster],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare cluster agents for a helper", "list cluster agents"),
                )?;
                let blocked = barrier_blocked_agents(c, run_id)?;
                let candidates: Vec<&str> = agents
                    .iter()
                    .filter(|(id, _)| id != &owner && !blocked.contains(id))
                    .map(|(id, _)| id.as_str())
                    .collect();
                if candidates.is_empty() {
                    let has_other = agents.iter().any(|(id, _)| id != &owner);
                    let why = if has_other {
                        "the other agents are running parents with open helpers".to_owned()
                    } else {
                        format!("only {owner}")
                    };
                    return Ok(Err(TaskProblem::Helper(format!(
                        "cluster `{cluster}` has no other agent available to run a helper ({why}); a helper would wait \
                         for you to finish and block your finish"
                    ))));
                }
                // 11. Insert with what the store decides: seq, id, cluster, priority, state and
                // the parent/depth fields. Deps are always empty (the caller's key/deps ignored).
                let next = crate::forget::last_task(c)? + 1;
                let id = format!("T-{next:03}");
                let priority = match parent_priority.as_str() {
                    "path" => "path",
                    "improve" => "improve",
                    _ => "normal",
                };
                let data = TaskData {
                    parent: Some(parent.clone()),
                    spawn_depth: parent_data.spawn_depth.saturating_add(1),
                    ..task.data
                };
                let encoded = encode(&data)?;
                let now = now_ms();
                c.execute(
                    "INSERT INTO tasks (id, run_id, seq, cluster, title, kind, priority, state, updated_at, data)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'ready', ?8, ?9)",
                    params![id, run_id, next, cluster, task.title, task.kind, priority, now, encoded],
                )
                .ctx("insert a helper task")?;
                // 12. Marker in the same write.
                let value = serde_json::to_string(&[&id]).map_err(|_| StoreError::Encode("task ids"))?;
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![marker, value],
                )
                .ctx("mark a helper added")?;
                Ok(Ok(id))
            })
            .await
    }

    /// The run's tasks with their dependencies, in id order.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn tasks(&self, run_id: i64) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 ORDER BY seq"),
                    [run_id],
                    task_from_row,
                    ("prepare tasks", "list tasks"),
                )?;
                let deps: Vec<(String, String)> = query_all(
                    c,
                    "SELECT d.task_id, d.depends_on FROM task_deps d JOIN tasks t ON t.id = d.task_id WHERE t.run_id = ?1
                     ORDER BY d.depends_on",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare dependencies", "list dependencies"),
                )?;
                let mut by_id: HashMap<String, Vec<String>> = HashMap::new();
                for (t, d) in deps {
                    by_id.entry(t).or_default().push(d);
                }
                for t in &mut tasks {
                    t.deps = by_id.remove(&t.id).unwrap_or_default();
                }
                Ok(tasks)
            })
            .await
    }

    /// The names of the run's tasks that ended (merged or replaced) at `before` or earlier.
    ///
    /// # Errors
    /// The read failed.
    pub async fn tasks_over(&self, run_id: i64, before: i64) -> Result<HashSet<String>, StoreError> {
        let ids: Vec<String> = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT id FROM tasks WHERE run_id = ?1 AND state IN ('merged', 'replaced') AND updated_at <= ?2",
                    params![run_id, before],
                    |r| r.get(0),
                    ("prepare ended tasks", "list ended tasks"),
                )
            })
            .await?;
        Ok(ids.into_iter().collect())
    }

    /// The run's tasks that are still open (neither merged nor replaced), in plan order, with
    /// their dependencies. A long run is nearly all closed tasks, so what runs on a timer or on
    /// each event reads these rather than [`Self::tasks`].
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn open_tasks(&self, run_id: i64) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                // The states named one by one, and `+seq`: SQLite then uses the index on (run_id, state),
                // which skips the closed tasks, and not the one in plan order, which walks them all.
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1
                         AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back') ORDER BY +seq"
                    ),
                    [run_id],
                    task_from_row,
                    ("prepare open tasks", "list open tasks"),
                )?;
                for t in &mut tasks {
                    t.deps = query_all(
                        c,
                        "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                        [&t.id],
                        |r| r.get(0),
                        ("prepare dependencies", "list dependencies"),
                    )?;
                }
                Ok(tasks)
            })
            .await
    }

    /// The run's merged tasks, the last merged first, with their dependencies: `limit` of them
    /// after the first `offset`.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn merged_tasks(&self, run_id: i64, offset: u32, limit: u32) -> Result<Vec<TaskRow>, StoreError> {
        self.db
            .read(move |c| {
                let mut tasks: Vec<TaskRow> = query_all(
                    c,
                    MERGED_TASKS,
                    params![run_id, limit, offset],
                    task_from_row,
                    ("prepare merged tasks", "list merged tasks"),
                )?;
                for t in &mut tasks {
                    t.deps = query_all(
                        c,
                        "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                        [&t.id],
                        |r| r.get(0),
                        ("prepare dependencies", "list dependencies"),
                    )?;
                }
                Ok(tasks)
            })
            .await
    }

    /// One task with its dependencies.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn task(&self, id: &str) -> Result<Option<TaskRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                let Some(mut t) = query_one(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1"),
                    [&id],
                    task_from_row,
                    "read a task",
                )?
                else {
                    return Ok(None);
                };
                t.deps = query_all(
                    c,
                    "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                    [&id],
                    |r| r.get(0),
                    ("prepare deps", "read deps"),
                )?;
                Ok(Some(t))
            })
            .await
    }

    /// Gives a ready (or sent back) task to `agent`, if it still is: two dispatchers never
    /// give one task twice. Returns whether it did.
    ///
    /// # Errors
    /// The write failed.
    pub async fn claim_task(&self, id: &str, agent: &str, data: TaskData) -> Result<bool, StoreError> {
        let (id, agent) = (id.to_owned(), agent.to_owned());
        let data = encode(&data)?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE tasks SET state = 'running', owner = ?2, data = ?3, updated_at = ?4
                         WHERE id = ?1 AND state IN ('ready', 'sent_back')",
                        params![id, agent, data, now_ms()],
                    )
                    .ctx("claim a task")?;
                Ok(n == 1)
            })
            .await
    }

    /// Puts a task `owner` has running back in the queue, without an owner. A task that moved
    /// on (another owner, or no longer running) is left alone. Returns whether it went back.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_task(&self, id: &str, owner: &str) -> Result<bool, StoreError> {
        let (id, owner) = (id.to_owned(), owner.to_owned());
        self.db.write(move |c| release(c, &id, &owner)).await
    }

    /// Puts every running task of the run that no agent holds (its owner is gone, or its
    /// owner's task is another one) back in the queue, without an owner. Returns their ids.
    /// Their active claims are released in the same write.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_unheld_tasks(&self, run_id: i64) -> Result<Vec<String>, StoreError> {
        self.db
            .write(move |c| {
                let now = now_ms();
                let ids: Vec<String> = query_all(
                    c,
                    "UPDATE tasks SET state = 'ready', owner = NULL, updated_at = ?2
                     WHERE run_id = ?1 AND state = 'running'
                       AND (owner IS NULL OR NOT EXISTS (
                           SELECT 1 FROM agents a WHERE a.id = tasks.owner AND a.task_id = tasks.id))
                     RETURNING id",
                    params![run_id, now],
                    |r| r.get(0),
                    ("prepare unheld tasks", "release unheld running tasks"),
                )?;
                for id in &ids {
                    crate::claims::deactivate(c, id, now)?;
                }
                Ok(ids)
            })
            .await
    }

    /// Whether `id` of `run_id` can be retired right now, and why not: the same checks
    /// [`Store::retire_task_with`] makes in its write transaction. Lets an owner handler refuse before
    /// stopping the task's live owner session. With `force`, a task in the gate with an active
    /// attempt is allowed: the forced retirement supersedes the attempt instead of refusing.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn retire_check_with(
        &self,
        run_id: i64,
        id: &str,
        force: bool,
    ) -> Result<Option<RetireProblem>, StoreError> {
        let id = id.to_owned();
        self.db.read(move |c| retire_problem(c, run_id, &id, force)).await
    }

    /// [`Store::retire_check_with`] without `force`: an active gate attempt refuses the retirement.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn retire_check(&self, run_id: i64, id: &str) -> Result<Option<RetireProblem>, StoreError> {
        self.retire_check_with(run_id, id, false).await
    }

    /// Retires one task of `run_id` by owner request, in one write transaction. Unknown tasks,
    /// merged or replaced tasks and tasks with open helper children are refused; a task in the
    /// gate whose entry has an active attempt is refused too unless `force` is true, leaving the
    /// live attempt alone. A queued gate entry is withdrawn as `sent_back` with the owner's
    /// reason; the task's dependents stop waiting on it and become ready when nothing else
    /// blocks them; the task becomes `replaced` with no owner and its active claim is
    /// deactivated. Task data, history and gate attempts are kept.
    ///
    /// # Errors
    /// The write failed. A refused retirement is `Ok(Err(RetireProblem))` with nothing written.
    pub async fn retire_task(
        &self,
        run_id: i64,
        id: &str,
        reason: &str,
    ) -> Result<Result<TaskRow, RetireProblem>, StoreError> {
        self.retire_task_with(run_id, id, reason, false).await
    }

    /// [`Store::retire_task`] with the owner's `force` option. With `force`, a task in the gate
    /// whose open entry has active attempts is retired in the same transaction: every open entry
    /// is withdrawn as `sent_back`, and each active attempt (`running`, `ready`, `landing`) of
    /// those entries becomes terminal `superseded` with cause `retired`, the owner's reason in
    /// its reason, `ended_at` set and `dir_clean = 0` so the existing cleanup picks its checkout
    /// up later. Attempt history is never deleted; the caller is responsible for abandoning the
    /// attempts' workers' execs and deleting their gate branches under the landing lock.
    ///
    /// # Errors
    /// The write failed. A refused retirement is `Ok(Err(RetireProblem))` with nothing written.
    pub async fn retire_task_with(
        &self,
        run_id: i64,
        id: &str,
        reason: &str,
        force: bool,
    ) -> Result<Result<TaskRow, RetireProblem>, StoreError> {
        let (id, reason) = (id.to_owned(), reason.trim().to_owned());
        self.db
            .write(move |c| {
                if let Some(problem) = retire_problem(c, run_id, &id, force)? {
                    return Ok(Err(problem));
                }
                let state: TaskState = query_one(
                    c,
                    "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![id, run_id],
                    |r| r.get(0),
                    "read the task to retire",
                )?
                .ok_or(StoreError::Refused("the task to retire disappeared"))?;
                let now = now_ms();
                if state == TaskState::Gate {
                    let gate_reason = if reason.is_empty() {
                        "retired by owner".to_owned()
                    } else {
                        format!("retired by owner: {reason}")
                    };
                    let open_gates: Vec<i64> = query_all(
                        c,
                        "SELECT id FROM gate WHERE run_id = ?1 AND task_id = ?2 AND state IN ('queued', 'checking')
                         ORDER BY id",
                        params![run_id, id],
                        |r| r.get(0),
                        ("prepare open gate entries for a retirement", "list open gate entries"),
                    )?;
                    for gate_id in open_gates {
                        if force {
                            c.execute(
                                "UPDATE gate_attempt
                                 SET state = 'superseded', cause = 'retired', reason = ?2,
                                     ended_at = ?3, dir_clean = 0
                                 WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing')",
                                params![gate_id, gate_reason, now],
                            )
                            .ctx("supersede an active gate attempt for a retirement")?;
                        }
                        c.execute(
                            "UPDATE gate SET state = 'sent_back', reason = ?2,
                                 started_at = COALESCE(started_at, ?3), done_at = ?3
                             WHERE id = ?1 AND state IN ('queued', 'checking')",
                            params![gate_id, gate_reason, now],
                        )
                        .ctx("withdraw a retired task's gate entry")?;
                        c.execute("DELETE FROM meta WHERE key = ?1", [format!("gate_progress.{gate_id}")])
                            .ctx("drop retired gate progress")?;
                    }
                }
                c.execute("DELETE FROM task_deps WHERE depends_on = ?1", [&id])
                    .ctx("unlink a retired task's dependents")?;
                c.execute(
                    "UPDATE tasks SET state = 'replaced', owner = NULL, updated_at = ?2 WHERE id = ?1 AND run_id = ?3",
                    params![id, now, run_id],
                )
                .ctx("retire a task")?;
                crate::claims::deactivate(c, &id, now)?;
                refresh_ready(c, run_id)?;
                let mut row = query_one(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1 AND run_id = ?2"),
                    params![id, run_id],
                    task_from_row,
                    "read a retired task",
                )?
                .ok_or(StoreError::Refused("the retired task disappeared"))?;
                row.deps = query_all(
                    c,
                    "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                    [&id],
                    |r| r.get(0),
                    ("prepare deps", "read deps"),
                )?;
                Ok(Ok(row))
            })
            .await
    }

    /// Retires a task that nobody works on, for the planner and the overseer, and returns the owner
    /// it had. What [`Self::retire_task`] refuses is refused here too, and so are a task its agent
    /// works on, one in the gate, and one that open tasks wait for. A running task whose agent is
    /// paused or stopped is not worked on. One transaction checks and retires, so
    /// the dispatcher cannot hand the task out in between.
    ///
    /// # Errors
    /// The write failed. A refused retirement is `Ok(Err(RetireProblem))` with nothing written.
    pub async fn retire_unused_task(
        &self,
        run_id: i64,
        id: &str,
    ) -> Result<Result<Option<String>, RetireProblem>, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                if let Some(problem) = retire_problem(c, run_id, &id, false)? {
                    return Ok(Err(problem));
                }
                let (state, owner): (TaskState, Option<String>) = query_one(
                    c,
                    "SELECT state, owner FROM tasks WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read the task to retire",
                )?
                .ok_or(StoreError::Refused("the task to retire disappeared"))?;
                let waiting: Vec<String> = query_all(
                    c,
                    "SELECT id FROM tasks WHERE state NOT IN ('merged', 'replaced')
                       AND (id IN (SELECT task_id FROM task_deps WHERE depends_on = ?1)
                            OR id = (SELECT json_extract(data, '$.parent') FROM tasks WHERE id = ?1))
                     ORDER BY seq",
                    [&id],
                    |r| r.get(0),
                    ("prepare the waiting tasks", "list the waiting tasks"),
                )?;
                let held: bool = query_one(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM agents WHERE id = ?1 AND state IN ('paused', 'stopped'))",
                    [&owner],
                    |r| r.get(0),
                    "read the agent of the task to retire",
                )?
                .unwrap_or(false);
                let why = match state {
                    TaskState::Running if !held => "an agent is working on it".to_owned(),
                    TaskState::Gate => "its work is in the merge gate".to_owned(),
                    _ if !waiting.is_empty() => format!("other tasks wait for it ({})", waiting.join(", ")),
                    _ => {
                        let now = now_ms();
                        c.execute(
                            "UPDATE tasks SET state = 'replaced', owner = NULL, updated_at = ?2 WHERE id = ?1",
                            params![id, now],
                        )
                        .ctx("retire a task")?;
                        crate::claims::deactivate(c, &id, now)?;
                        return Ok(Ok(owner));
                    }
                };
                Ok(Err(RetireProblem::NotRetirable(id, why)))
            })
            .await
    }

    /// Ends `owner`'s work on its running task with `data`, in one transaction: a build task
    /// enters the merge gate (`Done` with no ready tasks), a research task is merged (`Done`
    /// with the tasks that became ready). `NotYours`, and nothing changes, when the task is not
    /// running under `owner` in this run any more. `ChildrenOpen` lists the open helper tasks
    /// blocking the finish; nothing is written then either.
    ///
    /// The stored row's lease fields (`files`, `reads`, `exclusive`, `lease_mode`, `lease_rev`,
    /// `base_sha`) win over the incoming copy, so a lease narrowed or released while the commit
    /// ran is kept. Under a policy that makes the task serial (`Legacy` always, or an
    /// `Optimistic` row under the optimistic policy), its changed files are checked against
    /// that merged lease in the same transaction; files outside it are refused
    /// (`StoreError::LeaseOutside`).
    ///
    /// # Errors
    /// The data cannot be encoded, the commit files are outside a serial task's stored lease, or
    /// the write failed.
    pub async fn finish_task(
        &self,
        run_id: i64,
        id: &str,
        owner: &str,
        data: &TaskData,
        to: FinishTo,
        policy: LeasePolicy,
    ) -> Result<FinishOutcome, StoreError> {
        let (id, owner, mut incoming) = (id.to_owned(), owner.to_owned(), data.clone());
        let state = match to {
            FinishTo::Gate => TaskState::Gate,
            FinishTo::Merged => TaskState::Merged,
        };
        self.db
            .write(move |c| {
                let now = now_ms();
                let Some((actual_owner, actual_state, kind, raw)) = query_one(
                    c,
                    "SELECT owner, state, kind, data FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![id, run_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, TaskState>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                    "read the task being finished",
                )?
                else {
                    return Ok(FinishOutcome::NotYours);
                };
                if actual_owner.as_deref() != Some(owner.as_str()) || actual_state != TaskState::Running {
                    return Ok(FinishOutcome::NotYours);
                }
                // The parent finish barrier: no write while any helper child is open.
                let open: Vec<(String, TaskState)> = query_all(
                    c,
                    "SELECT id, state FROM tasks
                     WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                       AND state NOT IN ('merged', 'replaced')
                     ORDER BY seq",
                    params![run_id, id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare open helper children", "list open helper children"),
                )?;
                if !open.is_empty() {
                    return Ok(FinishOutcome::ChildrenOpen(open));
                }
                let stored: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                merge_lease_fields(&stored, &mut incoming);
                // The effective mode, not the stored `lease_mode` alone: under `Legacy` every
                // row is serial, including an explicit `optimistic` row (the kill switch). The
                // check runs on the merged row inside this write, so a concurrent narrow or
                // release cannot bypass it.
                let lease = Lease::of_data(&incoming, &kind, policy);
                if lease.mode == LeaseMode::Serial {
                    let outside: Vec<&str> = incoming
                        .actual_files
                        .iter()
                        .filter(|file| !Lease::declares_file(&incoming, &kind, policy, file))
                        .map(String::as_str)
                        .collect();
                    if !outside.is_empty() {
                        return Err(StoreError::LeaseOutside { files: outside.join(", ") });
                    }
                }
                let data = encode(&incoming)?;
                let n = c
                    .execute(
                        "UPDATE tasks SET state = ?3, data = ?4, updated_at = ?5
                         WHERE id = ?1 AND owner = ?2 AND state = 'running'",
                        params![id, owner, state, data, now],
                    )
                    .ctx("finish a task")?;
                if n == 0 {
                    return Ok(FinishOutcome::NotYours);
                }
                match to {
                    FinishTo::Gate => {
                        enter_gate(c, run_id, &id, now)?;
                        Ok(FinishOutcome::Done(Vec::new()))
                    }
                    FinishTo::Merged => {
                        crate::claims::deactivate(c, &id, now)?;
                        refresh_ready(c, run_id).map(FinishOutcome::Done)
                    }
                }
            })
            .await
    }

    /// Records a preflight on a task that is still `running` under `owner`, using `json_set` so
    /// concurrent changes to other `TaskData` fields are never overwritten. Returns whether the
    /// row was updated (false when the task moved on or belongs to another owner).
    ///
    /// # Errors
    /// The preflight cannot be encoded, or the write failed.
    pub async fn record_preflight(&self, id: &str, owner: &str, preflight: &Preflight) -> Result<bool, StoreError> {
        let (id, owner) = (id.to_owned(), owner.to_owned());
        let json = serde_json::to_string(preflight).map_err(|_| StoreError::Encode("preflight"))?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE tasks SET data = json_set(data, '$.preflight', json(?2)), updated_at = ?3
                         WHERE id = ?1 AND state = 'running' AND owner = ?4",
                        params![id, json, now_ms(), owner],
                    )
                    .ctx("record a preflight")?;
                Ok(n > 0)
            })
            .await
    }

    /// Remembers the skills an agent was given for a task, [`TaskData::skills`]. No other field of it
    /// changes.
    ///
    /// # Errors
    /// The names cannot be encoded, or the write failed.
    pub async fn set_task_skills(&self, id: &str, skills: &[String]) -> Result<(), StoreError> {
        let skills = serde_json::to_string(skills).map_err(|_| StoreError::Encode("a task's skills"))?;
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE tasks SET data = json_set(data, '$.skills', json(?2)) WHERE id = ?1",
                    params![id, skills],
                )
                .ctx("remember a task's skills")?;
                Ok(())
            })
            .await
    }

    /// Says how many outcomes that worked wait for a task, [`TaskData::mends`]. No other field of it
    /// changes, nor when it was last touched.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_task_mends(&self, id: &str, mends: u32) -> Result<(), StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute("UPDATE tasks SET data = json_set(data, '$.mends', ?2) WHERE id = ?1", params![id, mends])
                    .ctx("say what a task mends")?;
                Ok(())
            })
            .await
    }

    /// Remembers that an agent opened a skill for a task, [`TaskData::skills_opened`], unless the task
    /// has it already. No other field of it changes.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_opened_skill(&self, id: &str, skill: &str) -> Result<(), StoreError> {
        let (id, skill) = (id.to_owned(), skill.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE tasks SET data = json_set(data, '$.skills_opened',
                         json_insert(coalesce(json_extract(data, '$.skills_opened'), '[]'), '$[#]', ?2))
                     WHERE id = ?1
                       AND NOT EXISTS (SELECT 1 FROM json_each(data, '$.skills') WHERE value = ?2)
                       AND NOT EXISTS (SELECT 1 FROM json_each(data, '$.skills_opened') WHERE value = ?2)",
                    params![id, skill],
                )
                .ctx("remember an opened skill")?;
                Ok(())
            })
            .await
    }

    /// Sets [`TaskData::base_sha`] when it differs; does not bump `lease_rev`. Returns whether
    /// it changed. The read and write are one transaction, preserving every other field.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn set_task_base_sha(&self, id: &str, sha: &str) -> Result<bool, StoreError> {
        let (id, sha) = (id.to_owned(), sha.to_owned());
        self.db
            .write(move |c| {
                let Some(raw) = query_one(
                    c,
                    "SELECT data FROM tasks WHERE id = ?1",
                    [&id],
                    |r| r.get::<_, String>(0),
                    "read a task for its base sha",
                )?
                else {
                    return Ok(false);
                };
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if data.base_sha == sha {
                    return Ok(false);
                }
                data.base_sha = sha;
                let encoded = encode(&data)?;
                c.execute("UPDATE tasks SET data = ?2 WHERE id = ?1", params![id, encoded])
                    .ctx("set a task's base sha")?;
                Ok(true)
            })
            .await
    }

    /// One-shot migration for a run started under `lease_model = "optimistic"`: every
    /// non-terminal, non-research task still stored as `serial` becomes `optimistic` and has its
    /// `lease_rev` bumped (so planner/overseer compare-and-set tokens go stale). `files` is left
    /// untouched: it becomes write intent. The `lease_migration.<run_id>` marker is written in
    /// the same transaction, so a crash can neither rerun the conversion nor convert a task
    /// later created explicitly `serial`. Returns the migrated ids, or `None` when the marker
    /// was already present (the migration ran in an earlier start).
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn migrate_leases_to_optimistic(&self, run_id: i64) -> Result<Option<Vec<String>>, StoreError> {
        self.db
            .write(move |c| {
                let marker = format!("lease_migration.{run_id}");
                let seen = query_one(
                    c,
                    "SELECT value FROM meta WHERE key = ?1",
                    [&marker],
                    |r| r.get::<_, String>(0),
                    "read the lease migration marker",
                )?;
                if seen.is_some() {
                    return Ok(None);
                }
                let rows: Vec<(String, String, String)> = query_all(
                    c,
                    "SELECT id, kind, data FROM tasks
                     WHERE run_id = ?1 AND kind <> 'research'
                       AND state IN ('ready', 'waiting', 'running', 'sent_back', 'paused', 'gate')
                     ORDER BY seq",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ("prepare tasks to migrate", "list tasks to migrate"),
                )?;
                let now = now_ms();
                let mut migrated = Vec::new();
                for (id, kind, raw) in rows {
                    let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                    if data.lease_mode != LeaseMode::Serial {
                        continue;
                    }
                    data.lease_mode = LeaseMode::Optimistic;
                    data.lease_rev = data.lease_rev.saturating_add(1);
                    let encoded = encode(&data)?;
                    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
                        .ctx("migrate a task's lease")?;
                    crate::claims::refresh_active(c, &id, &data, &kind, LeasePolicy::Optimistic)?;
                    migrated.push(id);
                }
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, 'optimistic')
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [&marker],
                )
                .ctx("write the lease migration marker")?;
                Ok(Some(migrated))
            })
            .await
    }

    /// Narrows one task's declared scopes monotonically: each replacement list must be a subset
    /// of the current list, checked with the shared lease algebra under compare-and-set on
    /// `lease_rev`. Allowed while the task is `ready`, `waiting`, `running`, `sent_back` or
    /// `paused`; a task in the merge gate, merged or replaced holds its lease.
    ///
    /// # Errors
    /// The write failed. A refused edit is `Ok(Err(LeaseProblem))` with nothing written.
    pub async fn narrow_lease(
        &self,
        run_id: i64,
        id: &str,
        expected_rev: u64,
        patch: &LeasePatch,
        policy: LeasePolicy,
    ) -> Result<Result<LeaseChange, LeaseProblem>, StoreError> {
        let (id, patch) = (id.to_owned(), patch.clone());
        self.db
            .write(move |c| {
                let Some((kind, task_run, state, raw)) = read_lease_row(c, &id)? else {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                };
                if task_run != run_id {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                }
                if !lease_editable(state) {
                    return Ok(Err(LeaseProblem::State { task: id, state: state.as_str().to_owned() }));
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if data.lease_rev != expected_rev {
                    return Ok(Err(LeaseProblem::StaleRev { task: id, given: expected_rev, current: data.lease_rev }));
                }
                if patch.files.is_none() && patch.exclusive.is_none() && patch.reads.is_none() {
                    return Ok(Err(LeaseProblem::Empty));
                }
                if let Some(new) = &patch.files
                    && let Err(problem) = check_narrow("files", &data.files, new, &kind)
                {
                    return Ok(Err(problem));
                }
                if let Some(new) = &patch.exclusive
                    && let Err(problem) = check_narrow("exclusive", &data.exclusive, new, &kind)
                {
                    return Ok(Err(problem));
                }
                if let Some(new) = &patch.reads
                    && let Err(problem) = check_narrow("reads", &data.reads, new, &kind)
                {
                    return Ok(Err(problem));
                }
                if let Some(new) = &patch.files {
                    data.files.clone_from(new);
                }
                if let Some(new) = &patch.exclusive {
                    data.exclusive.clone_from(new);
                }
                if let Some(new) = &patch.reads {
                    data.reads.clone_from(new);
                }
                write_lease(c, &id, &kind, &mut data, policy)
            })
            .await
    }

    /// Releases declared scopes by exact entry: each named entry must be present in the
    /// matching list and is removed. A build task must keep at least one `files` entry (an
    /// empty build list would become the universal any-file lease).
    ///
    /// # Errors
    /// The write failed. A refused edit is `Ok(Err(LeaseProblem))` with nothing written.
    pub async fn release_lease(
        &self,
        run_id: i64,
        id: &str,
        expected_rev: u64,
        release: &LeaseRelease,
        policy: LeasePolicy,
    ) -> Result<Result<LeaseChange, LeaseProblem>, StoreError> {
        let (id, release) = (id.to_owned(), release.clone());
        self.db
            .write(move |c| {
                let Some((kind, task_run, state, raw)) = read_lease_row(c, &id)? else {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                };
                if task_run != run_id {
                    return Ok(Err(LeaseProblem::NotFound(id)));
                }
                if !lease_editable(state) {
                    return Ok(Err(LeaseProblem::State { task: id, state: state.as_str().to_owned() }));
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if data.lease_rev != expected_rev {
                    return Ok(Err(LeaseProblem::StaleRev { task: id, given: expected_rev, current: data.lease_rev }));
                }
                if release.files.is_empty() && release.exclusive.is_empty() && release.reads.is_empty() {
                    return Ok(Err(LeaseProblem::Empty));
                }
                for (field, old, drop) in [
                    ("files", &data.files, &release.files),
                    ("exclusive", &data.exclusive, &release.exclusive),
                    ("reads", &data.reads, &release.reads),
                ] {
                    for entry in drop {
                        if !old.contains(entry) {
                            return Ok(Err(LeaseProblem::NotPresent { field: field.to_owned(), entry: entry.clone() }));
                        }
                    }
                }
                if kind != "research" && !data.files.is_empty() {
                    let left = data.files.iter().filter(|f| !release.files.contains(f)).count();
                    if left == 0 {
                        return Ok(Err(LeaseProblem::WouldWiden));
                    }
                }
                data.files.retain(|f| !release.files.contains(f));
                data.exclusive.retain(|e| !release.exclusive.contains(e));
                data.reads.retain(|r| !release.reads.contains(r));
                write_lease(c, &id, &kind, &mut data, policy)
            })
            .await
    }

    /// Moves a task to `state`, keeping or clearing its owner. Merging makes its dependents
    /// ready; returns the tasks that became ready. A state that no longer holds a lease
    /// (`ready`, `waiting`, `paused`, `merged`, `replaced`) releases the task's active claim in
    /// the same write.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_task_state(
        &self,
        id: &str,
        state: TaskState,
        owner: Option<Option<&str>>,
    ) -> Result<Vec<String>, StoreError> {
        let id = id.to_owned();
        let (set_owner, owner) = match owner {
            Some(o) => (true, o.map(str::to_owned)),
            None => (false, None),
        };
        self.db
            .write(move |c| {
                let now = now_ms();
                let run_id: Option<i64> = query_one(
                    c,
                    "UPDATE tasks SET state = ?2, owner = CASE WHEN ?3 THEN ?4 ELSE owner END, updated_at = ?5
                     WHERE id = ?1 RETURNING run_id",
                    params![id, state, set_owner, owner, now],
                    |r| r.get(0),
                    "set a task's state",
                )?;
                let Some(run) = run_id else { return Ok(Vec::new()) };
                if !matches!(state, TaskState::Running | TaskState::Gate | TaskState::SentBack) {
                    crate::claims::deactivate(c, &id, now)?;
                }
                if state == TaskState::Merged { refresh_ready(c, run) } else { Ok(Vec::new()) }
            })
            .await
    }

    /// Replaces a task's data. Any active claim is released in the same write: the new data
    /// may change the lease fields without the compare-and-set the lease tools use.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_task_data(&self, id: &str, data: &TaskData) -> Result<(), StoreError> {
        let id = id.to_owned();
        let data = encode(data)?;
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, data, now])
                    .ctx("set task data")?;
                crate::claims::deactivate(c, &id, now)
            })
            .await
    }

    /// # Errors
    /// The write failed.
    pub async fn set_task_priority(&self, id: &str, priority: &str) -> Result<bool, StoreError> {
        let (id, priority) = (id.to_owned(), priority.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE tasks SET priority = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, priority, now_ms()],
                )
                .ctx("set a task's priority")
                .map(|n| n == 1)
            })
            .await
    }

    /// Marks or clears a task's pending split/reissue repair flag. While pending, dispatch skips
    /// the task (it is not paused and not re-dispatched before the replacement is accepted).
    /// Setting the flag on a `Running` task releases it to `Ready` with no owner (the overseer
    /// has already taken it off its agent); other states are kept. Returns whether the task was
    /// updated; gate/merged/replaced tasks cannot be marked pending.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn set_task_repair_pending(&self, id: &str, pending: bool) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let Some((kind, _run, state, raw)) = read_lease_row(c, &id)? else { return Ok(false) };
                if pending && matches!(state, TaskState::Gate | TaskState::Merged | TaskState::Replaced) {
                    return Ok(false);
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                let mut next_state = state;
                let mut clear_owner = false;
                if pending && state == TaskState::Running {
                    next_state = TaskState::Ready;
                    clear_owner = true;
                }
                data.repair_pending = pending;
                if !pending {
                    data.recovery_escalated = false;
                }
                let encoded = encode(&data)?;
                let now = now_ms();
                if clear_owner {
                    c.execute(
                        "UPDATE tasks SET state = ?2, owner = NULL, data = ?3, updated_at = ?4 WHERE id = ?1",
                        params![id, next_state, encoded, now],
                    )
                    .ctx("mark a task for repair")?;
                    crate::claims::deactivate(c, &id, now)?;
                } else if !pending {
                    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
                        .ctx("clear a task's repair marker")?;
                    let _ = kind;
                    if let Some(run) = query_one(
                        c,
                        "SELECT run_id FROM tasks WHERE id = ?1",
                        [&id],
                        |r| r.get::<_, i64>(0),
                        "read a task's run for repair",
                    )? {
                        refresh_ready(c, run)?;
                    }
                } else {
                    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
                        .ctx("mark a task for repair")?;
                }
                Ok(true)
            })
            .await
    }

    /// Holds a task back from dispatch while a planner writes its replacement, unless an agent has
    /// it or it is past that: a running task, one in the gate and a closed one stay as they are,
    /// unlike with [`Self::set_task_repair_pending`]. Returns whether the task is held.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn hold_for_repair(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let Some((_, _, state, raw)) = read_lease_row(c, &id)? else { return Ok(false) };
                if matches!(state, TaskState::Running | TaskState::Gate | TaskState::Merged | TaskState::Replaced) {
                    return Ok(false);
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if !data.repair_pending {
                    data.repair_pending = true;
                    c.execute(
                        "UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1",
                        params![id, encode(&data)?, now_ms()],
                    )
                    .ctx("hold a task for repair")?;
                }
                Ok(true)
            })
            .await
    }

    /// Counts one automatic reissue/repair request for a task (bounded lineage recovery).
    /// Returns the new count, or `None` when the task does not exist.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn count_auto_reissue(&self, id: &str) -> Result<Option<u32>, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let Some(raw) = query_one(
                    c,
                    "SELECT data FROM tasks WHERE id = ?1",
                    [&id],
                    |r| r.get::<_, String>(0),
                    "read a task for an auto reissue",
                )?
                else {
                    return Ok(None);
                };
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                data.auto_reissues = data.auto_reissues.saturating_add(1);
                let encoded = encode(&data)?;
                c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now_ms()])
                    .ctx("count an auto reissue")?;
                Ok(Some(data.auto_reissues))
            })
            .await
    }

    /// Amends a task's packet in place (no new row): title/description/contract/done_test/files/
    /// reads/exclusive/deps/priority, with compare-and-set on `lease_rev` when given. Allowed
    /// for `Ready`, `Waiting`, `SentBack` and `Paused` tasks (never `Running`, `Gate`, `Merged`
    /// or `Replaced`). Lease field changes bump `lease_rev`; dependencies are checked for
    /// existence, replacement and cycles; `requeue` moves the task back to `Ready`/`Waiting`,
    /// clears its repair/failure state and resets its send-back counters. Refusals write nothing.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn amend_task(
        &self,
        run_id: i64,
        id: &str,
        expected_rev: Option<u64>,
        amend: &TaskAmend,
        policy: LeasePolicy,
    ) -> Result<Result<TaskRow, AmendProblem>, StoreError> {
        let (id, amend) = (id.to_owned(), amend.clone());
        self.db
            .write(move |c| {
                let Some((kind, task_run, state, raw)) = read_lease_row(c, &id)? else {
                    return Ok(Err(AmendProblem::NotFound(id)));
                };
                if task_run != run_id {
                    return Ok(Err(AmendProblem::NotFound(id)));
                }
                if !matches!(
                    state,
                    TaskState::Ready | TaskState::Waiting | TaskState::SentBack | TaskState::Paused
                ) {
                    return Ok(Err(AmendProblem::State { task: id, state: state.as_str().to_owned() }));
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if let Some(given) = expected_rev
                    && data.lease_rev != given
                {
                    return Ok(Err(AmendProblem::StaleRev { task: id, given, current: data.lease_rev }));
                }
                let mut title = query_one(
                    c,
                    "SELECT title FROM tasks WHERE id = ?1",
                    [&id],
                    |r| r.get::<_, String>(0),
                    "read a task title for an amendment",
                )?
                .unwrap_or_default();
                if let Some(t) = &amend.title {
                    let t = t.trim();
                    if t.is_empty() {
                        return Ok(Err(AmendProblem::Invalid("`title` is empty".into())));
                    }
                    if t.chars().any(char::is_control) {
                        return Ok(Err(AmendProblem::Invalid(
                            "`title` must be one line, without line breaks or control characters".into(),
                        )));
                    }
                    title = t.to_owned();
                }
                if let Some(d) = &amend.description {
                    data.description.clone_from(d);
                }
                if let Some(ct) = &amend.contract {
                    data.contract.clone_from(ct);
                }
                if let Some(dt) = &amend.done_test {
                    let dt = dt.trim();
                    if kind == "build" && dt.is_empty() {
                        return Ok(Err(AmendProblem::Invalid(
                            "a build task needs a non-empty `done_test`".into(),
                        )));
                    }
                    data.done_test = dt.to_owned();
                }
                if let Some(files) = &amend.files {
                    if kind != "research" && files.is_empty() {
                        return Ok(Err(AmendProblem::Invalid(
                            "a build task needs `files`, the globs of the files it may change".into(),
                        )));
                    }
                    for entry in files {
                        if entry.trim().starts_with("resource:") {
                            return Ok(Err(AmendProblem::Invalid(format!(
                                "`files` names paths; put shared resources in `exclusive` ({entry:?})"
                            ))));
                        }
                        if let Err(e) = valid_entry("files", entry) {
                            return Ok(Err(AmendProblem::Invalid(e)));
                        }
                    }
                    data.files.clone_from(files);
                }
                if let Some(reads) = &amend.reads {
                    for entry in reads {
                        if let Err(e) = valid_entry("reads", entry) {
                            return Ok(Err(AmendProblem::Invalid(e)));
                        }
                    }
                    data.reads.clone_from(reads);
                }
                if let Some(exclusive) = &amend.exclusive {
                    for entry in exclusive {
                        if let Err(e) = valid_entry("exclusive", entry) {
                            return Ok(Err(AmendProblem::Invalid(e)));
                        }
                    }
                    data.exclusive.clone_from(exclusive);
                }
                let mut priority: Option<String> = None;
                if let Some(p) = &amend.priority {
                    if !matches!(p.as_str(), "path" | "normal" | "improve") {
                        return Ok(Err(AmendProblem::Invalid(format!(
                            "`priority` must be one of path, normal, improve, not {p:?}"
                        ))));
                    }
                    priority = Some(p.clone());
                }
                let mut new_deps: Option<Vec<String>> = None;
                if let Some(deps) = &amend.deps {
                    let mut out = Vec::new();
                    for d in deps {
                        let d = d.trim();
                        if d.is_empty() {
                            continue;
                        }
                        if d == id {
                            return Ok(Err(AmendProblem::Cycle(id)));
                        }
                        let dep_state: Option<TaskState> = query_one(
                            c,
                            "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
                            params![d, run_id],
                            |r| r.get(0),
                            "look up an amended dependency",
                        )?;
                        match dep_state {
                            None => {
                                return Ok(Err(AmendProblem::UnknownDep { task: id.clone(), dep: d.to_owned() }));
                            }
                            Some(TaskState::Replaced) => {
                                return Ok(Err(AmendProblem::ReplacedDep { task: id.clone(), dep: d.to_owned() }));
                            }
                            Some(_) => {}
                        }
                        let cycles: Option<i64> = query_one(
                            c,
                            "WITH RECURSIVE chain (id) AS (
                                 SELECT ?1 UNION SELECT d.depends_on FROM task_deps d JOIN chain ch ON d.task_id = ch.id
                             )
                             SELECT 1 FROM chain WHERE id = ?2 LIMIT 1",
                            params![d, id],
                            |r| r.get(0),
                            "check an amended dependency for a cycle",
                        )?;
                        if cycles.is_some() {
                            return Ok(Err(AmendProblem::Cycle(id.clone())));
                        }
                        if !out.iter().any(|existing| existing == d) {
                            out.push(d.to_owned());
                        }
                    }
                    new_deps = Some(out);
                }
                if let Some(deps) = &new_deps {
                    c.execute("DELETE FROM task_deps WHERE task_id = ?1", [&id])
                        .ctx("replace a task's dependencies")?;
                    for d in deps {
                        c.execute("INSERT INTO task_deps (task_id, depends_on) VALUES (?1, ?2)", params![id, d])
                            .ctx("insert an amended dependency")?;
                    }
                }
                let lease_changed =
                    amend.files.is_some() || amend.reads.is_some() || amend.exclusive.is_some();
                if lease_changed {
                    data.lease_rev = data.lease_rev.saturating_add(1);
                }
                data.repair_pending = false;
                if amend.reset_send_backs || amend.requeue {
                    data.send_backs = 0;
                    data.conflict_send_backs = 0;
                }
                if amend.clear_failure || amend.requeue {
                    data.last_failure = None;
                    data.paused_at = None;
                    data.recovery_escalated = false;
                }
                let mut next_state = state;
                let mut clear_owner = false;
                if new_deps.is_some() && !amend.requeue && next_state == TaskState::Ready {
                    let open_deps: i64 = query_value(
                        c,
                        "SELECT COUNT(*) FROM task_deps d JOIN tasks t ON t.id = d.depends_on
                         WHERE d.task_id = ?1 AND t.state <> 'merged'",
                        [&id],
                        |r| r.get(0),
                        "count open dependencies after an amendment",
                    )?;
                    if open_deps > 0 {
                        next_state = TaskState::Waiting;
                    }
                }
                if amend.requeue {
                    let open_deps: i64 = query_value(
                        c,
                        "SELECT COUNT(*) FROM task_deps d JOIN tasks t ON t.id = d.depends_on
                         WHERE d.task_id = ?1 AND t.state <> 'merged'",
                        [&id],
                        |r| r.get(0),
                        "count open dependencies after an amendment",
                    )?;
                    next_state = if open_deps == 0 { TaskState::Ready } else { TaskState::Waiting };
                    clear_owner = true;
                }
                let encoded = encode(&data)?;
                let now = now_ms();
                if let Some(priority) = &priority {
                    c.execute(
                        "UPDATE tasks SET title = ?2, priority = ?3, state = ?4, owner = CASE WHEN ?5 THEN NULL ELSE owner END,
                             data = ?6, updated_at = ?7 WHERE id = ?1",
                        params![id, title, priority, next_state, clear_owner, encoded, now],
                    )
                    .ctx("amend a task")?;
                } else {
                    c.execute(
                        "UPDATE tasks SET title = ?2, state = ?3, owner = CASE WHEN ?4 THEN NULL ELSE owner END,
                             data = ?5, updated_at = ?6 WHERE id = ?1",
                        params![id, title, next_state, clear_owner, encoded, now],
                    )
                    .ctx("amend a task")?;
                }
                if clear_owner {
                    crate::claims::deactivate(c, &id, now)?;
                } else {
                    crate::claims::refresh_active(c, &id, &data, &kind, policy)?;
                }
                refresh_ready(c, run_id)?;
                let mut row = query_one(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1 AND run_id = ?2"),
                    params![id, run_id],
                    task_from_row,
                    "read an amended task",
                )?
                .ok_or(StoreError::Refused("the amended task disappeared"))?;
                row.deps = query_all(
                    c,
                    "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                    [&id],
                    |r| r.get(0),
                    ("prepare amended deps", "read amended deps"),
                )?;
                Ok(Ok(row))
            })
            .await
    }

    /// Records a classified failure on a task and optionally pauses it (with `paused_at` and no
    /// owner). This is the data hook gate classification feeds: gate code can call it with the
    /// attempt's cause/reason and then use [`FailureClass::charges_send_back`] to decide whether
    /// the send-back budget is charged. Returns the stored failure record, or `None` when the
    /// task is not in the run.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn mark_task_failure(
        &self,
        run_id: i64,
        id: &str,
        cause: &str,
        reason: &str,
        at: i64,
        attempt_id: Option<i64>,
        pause: bool,
        class: Option<FailureClass>,
    ) -> Result<Option<FailureInfo>, StoreError> {
        let (id, cause, reason) = (id.to_owned(), cause.to_owned(), reason.to_owned());
        self.db
            .write(move |c| {
                let ours: i64 = query_value(
                    c,
                    "SELECT COUNT(*) FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![id, run_id],
                    |r| r.get(0),
                    "look for a task to record a failure of",
                )?;
                let failure = FailureInfo::now(&cause, &reason, at, attempt_id, class);
                Ok((ours > 0 && record_failure(c, &id, &failure, pause)?).then_some(failure))
            })
            .await
    }

    /// Bounded automatic recovery for paused tasks. Each paused task is classified from its
    /// stored [`FailureInfo`] (or from its packet when no failure was recorded):
    /// * a fixable environment defect is normalized in place and requeued;
    /// * a valid packet whose class is auto-requeueable is requeued in place with counters reset,
    ///   bounded by `limits.max_reissues_per_lineage`;
    /// * a bad packet that cannot be normalized becomes [`RecoveryAction::NeedsRepair`] for a
    ///   planner reissue/repair request;
    /// * baseline/infra faults are [`RecoveryAction::Deferred`] (no automatic requeue);
    /// * exhausted budgets or unfixable packets are escalated once.
    ///
    /// Tasks with open helpers, an outstanding repair request, a recent `paused_at` or an
    /// existing escalation are left untouched.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn recover_paused_tasks(
        &self,
        run_id: i64,
        limits: &RecoveryLimits,
        now: i64,
        policy: LeasePolicy,
    ) -> Result<Vec<RecoveryAction>, StoreError> {
        let limits = *limits;
        self.db
            .write(move |c| {
                let rows: Vec<TaskRow> = query_all(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 AND state = 'paused' ORDER BY seq"),
                    [run_id],
                    task_from_row,
                    ("prepare paused tasks for recovery", "list paused tasks for recovery"),
                )?;
                let mut actions = Vec::new();
                for mut row in rows {
                    let data = &mut row.data;
                    if data.repair_pending || data.recovery_escalated {
                        continue;
                    }
                    if let Some(paused_at) = data.paused_at
                        && limits.paused_retry_after_ms > 0
                        && now.saturating_sub(paused_at) < limits.paused_retry_after_ms
                    {
                        continue;
                    }
                    let open_children: i64 = query_value(
                        c,
                        "SELECT COUNT(*) FROM tasks
                         WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                           AND state NOT IN ('merged', 'replaced')",
                        params![run_id, row.id],
                        |r| r.get(0),
                        "count open helper children of a paused task",
                    )?;
                    if open_children > 0 {
                        continue;
                    }
                    let stored_class = data.last_failure.as_ref().or(data.held_for.last()).map(|f| f.class);
                    // Not every task has a done-test: those of the machine's own have none.
                    let packet = if data.done_test.trim().is_empty() {
                        DoneTestCheck::default()
                    } else {
                        check_done_test(&row.kind, &data.done_test)
                    };
                    let class = stored_class.unwrap_or_else(|| {
                        if row.kind == "build" && (!packet.problems.is_empty() || packet.normalized_from.is_some()) {
                            FailureClass::Environment
                        } else {
                            FailureClass::Unknown
                        }
                    });
                    if matches!(class, FailureClass::BaselineRedMain | FailureClass::WorkerInfra) {
                        actions.push(RecoveryAction::Deferred { task: row.id.clone(), class });
                        continue;
                    }
                    let budget_left = data.auto_reissues < limits.max_reissues_per_lineage;
                    if !packet.problems.is_empty() {
                        let reason = packet.problems.join("; ");
                        if budget_left {
                            actions.push(RecoveryAction::NeedsRepair {
                                task: row.id.clone(),
                                class: FailureClass::Environment,
                                reason,
                            });
                        } else {
                            data.recovery_escalated = true;
                            let encoded = encode(data)?;
                            c.execute(
                                "UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1",
                                params![row.id, encoded, now],
                            )
                            .ctx("escalate a paused task")?;
                            actions.push(RecoveryAction::Escalated {
                                task: row.id.clone(),
                                class: FailureClass::Environment,
                                reason: format!("automatic repair budget exhausted: {reason}"),
                            });
                        }
                        continue;
                    }
                    if !budget_left {
                        data.recovery_escalated = true;
                        let encoded = encode(data)?;
                        c.execute(
                            "UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1",
                            params![row.id, encoded, now],
                        )
                        .ctx("escalate a paused task")?;
                        actions.push(RecoveryAction::Escalated {
                            task: row.id.clone(),
                            class,
                            reason: format!(
                                "automatic reissue budget exhausted ({} of {})",
                                data.auto_reissues, limits.max_reissues_per_lineage
                            ),
                        });
                        continue;
                    }
                    if !class.auto_requeueable() {
                        actions.push(RecoveryAction::Deferred { task: row.id.clone(), class });
                        continue;
                    }
                    let from = data.done_test.clone();
                    data.done_test.clone_from(&packet.command);
                    data.auto_reissues = data.auto_reissues.saturating_add(1);
                    data.send_backs = 0;
                    data.conflict_send_backs = 0;
                    data.last_failure = None;
                    data.paused_at = None;
                    data.repair_pending = false;
                    data.recovery_escalated = false;
                    data.worked_by = query_all(
                        c,
                        "SELECT DISTINCT agent_id FROM agent_sessions WHERE task_id = ?1 ORDER BY agent_id",
                        [&row.id],
                        |r| r.get(0),
                        ("prepare who worked on a task", "list who worked on a task"),
                    )?;
                    let open_deps: i64 = query_value(
                        c,
                        "SELECT COUNT(*) FROM task_deps d JOIN tasks t ON t.id = d.depends_on
                         WHERE d.task_id = ?1 AND t.state <> 'merged'",
                        [&row.id],
                        |r| r.get(0),
                        "count open dependencies of a recovered task",
                    )?;
                    let next_state = if open_deps == 0 { TaskState::Ready } else { TaskState::Waiting };
                    let encoded = encode(data)?;
                    c.execute(
                        "UPDATE tasks SET state = ?2, owner = NULL, data = ?3, updated_at = ?4 WHERE id = ?1",
                        params![row.id, next_state, encoded, now],
                    )
                    .ctx("recover a paused task")?;
                    crate::claims::refresh_active(c, &row.id, data, &row.kind, policy)?;
                    if packet.normalized_from.is_some() {
                        actions.push(RecoveryAction::Normalized {
                            task: row.id.clone(),
                            from,
                            to: data.done_test.clone(),
                        });
                    } else {
                        actions.push(RecoveryAction::Reissued {
                            task: row.id.clone(),
                            class,
                            attempts: data.auto_reissues,
                        });
                    }
                }
                refresh_ready(c, run_id)?;
                Ok(actions)
            })
            .await
    }

    // ---- the merge gate -----------------------------------------------------------------------

    /// Puts a task in the gate's queue and the task in state `gate`.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_enter(&self, run_id: i64, task_id: &str) -> Result<i64, StoreError> {
        let task = task_id.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute("UPDATE tasks SET state = 'gate', updated_at = ?2 WHERE id = ?1", params![task, now])
                    .ctx("move a task to the gate")?;
                enter_gate(c, run_id, &task, now)
            })
            .await
    }

    /// The gate entry to work on: one that was checking when the controller stopped, else the
    /// oldest queued.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_next(&self, run_id: i64) -> Result<Option<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!(
                        "SELECT {GATE_COLS} FROM gate WHERE run_id = ?1 AND state IN ('checking', 'queued')
                         ORDER BY state = 'queued', id LIMIT 1"
                    ),
                    [run_id],
                    gate_from_row,
                    "next gate entry",
                )
            })
            .await
    }

    /// Updates a gate entry's state, checks, reason and commit.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn gate_update(
        &self,
        id: i64,
        state: GateState,
        checks: &[GateCheck],
        reason: &str,
        commit: Option<&str>,
    ) -> Result<(), StoreError> {
        let checks = serde_json::to_string(checks).map_err(|_| StoreError::Encode("gate checks"))?;
        let (reason, commit) = (reason.to_owned(), commit.map(str::to_owned));
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE gate SET state = ?2, checks = ?3, reason = ?4, commit_sha = COALESCE(?5, commit_sha),
                         started_at = CASE WHEN ?2 = 'checking' THEN COALESCE(started_at, ?6) ELSE started_at END,
                         done_at = CASE WHEN ?2 IN ('merged', 'sent_back') THEN ?6 ELSE done_at END
                     WHERE id = ?1",
                    params![id, state, checks, reason, commit, now],
                )
                .ctx("update a gate entry")
                .map(drop)
            })
            .await
    }

    /// The run's gate entries, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_rows(&self, run_id: i64, limit: u32) -> Result<Vec<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {GATE_COLS} FROM gate WHERE run_id = ?1 ORDER BY id DESC LIMIT ?2"),
                    params![run_id, limit],
                    gate_from_row,
                    ("prepare gate rows", "list gate rows"),
                )
            })
            .await
    }

    /// Merged and sent-back entries since `since_ms`.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_counts(&self, run_id: i64, since_ms: i64) -> Result<(u32, u32), StoreError> {
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COALESCE(SUM(state = 'merged'), 0), COALESCE(SUM(state = 'sent_back'), 0) FROM gate
                     WHERE run_id = ?1 AND done_at >= ?2",
                    params![run_id, since_ms],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "count gate results",
                )
            })
            .await
    }
}

/// Checks the flow/WIP and born-blocked lease admission rules for a batch inside its write
/// transaction. Returns the refusal, or `None` when the batch may be inserted.
/// Merges `options.replaces` with extra replacement targets, trimming and de-duplicating while
/// preserving order.
fn merge_replacements(options: &BatchOptions, replaces: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(old) = &options.replaces {
        let old = old.trim();
        if !old.is_empty() {
            out.push(old.to_owned());
        }
    }
    for old in replaces {
        let old = old.trim();
        if !old.is_empty() && !out.iter().any(|existing| existing == old) {
            out.push(old.to_owned());
        }
    }
    out
}

/// Checks the flow/WIP and born-blocked lease admission rules for a batch inside its write
/// transaction. Returns the refusal, or `None` when the batch may be inserted.
///
/// The gate and cluster caps are delta-aware: the replaced tasks are excluded from the existing
/// counts and credit their freed WIP (including a paused replaced task, so replacing paused work
/// 1-for-1 is net-zero); batches that add no ready work (`new_gate == 0`) are never refused by a
/// full gate; replacement batches may use the bounded repair lane up to `cap + repair_headroom`;
/// and a batch that does not worsen an already-over-cap graph (`delta <= 0`) is admitted.
fn admit_batch(
    c: &rusqlite::Connection,
    run_id: i64,
    tasks: &[NewTask],
    ids: &[String],
    resolved: &[Vec<String>],
    replaces: &[String],
    adm: &AdmissionPolicy,
) -> Result<Option<TaskProblem>, StoreError> {
    let rows: Vec<TaskRow> = query_all(
        c,
        &format!("SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 ORDER BY seq"),
        [run_id],
        task_from_row,
        ("prepare tasks for admission", "list tasks for admission"),
    )?;
    let paused: HashSet<String> = query_all(
        c,
        "SELECT id FROM agents WHERE run_id = ?1 AND state IN ('paused', 'stopped')",
        [run_id],
        |r| r.get(0),
        ("prepare paused agents for admission", "list paused agents for admission"),
    )?
    .into_iter()
    .collect();
    let targets: HashSet<&str> = replaces.iter().map(String::as_str).collect();
    let state_by_id: HashMap<&str, TaskState> = rows.iter().map(|r| (r.id.as_str(), r.state)).collect();
    let batch_ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    // A new task is inserted `waiting` and only becomes `ready` when all its dependencies are
    // already merged; dependencies inside the batch keep it waiting.
    let will_be_ready: Vec<bool> = resolved
        .iter()
        .map(|deps| {
            deps.iter()
                .all(|d| !batch_ids.contains(d.as_str()) && state_by_id.get(d.as_str()) == Some(&TaskState::Merged))
        })
        .collect();
    let replaced: Vec<&TaskRow> = rows.iter().filter(|r| targets.contains(r.id.as_str())).collect();
    let active: Vec<&TaskRow> = rows
        .iter()
        .filter(|r| !targets.contains(r.id.as_str()) && !matches!(r.state, TaskState::Merged | TaskState::Replaced))
        .collect();
    let repair_build = !replaces.is_empty() && replaced.iter().any(|r| r.kind != "research");

    // Gate WIP admission: build tasks in Ready + Running + Gate + SentBack. Replaced tasks free
    // their slot (a paused target also credits one, so replacing a paused task with one ready
    // task is net-zero); only an actual increase in ready build work can be refused.
    let gate_cap = adm.gate_wip_limit.saturating_add(adm.ready_headroom);
    if gate_cap > 0 {
        let existing_gate = active
            .iter()
            .filter(|r| {
                r.kind != "research"
                    && matches!(r.state, TaskState::Ready | TaskState::Running | TaskState::Gate | TaskState::SentBack)
            })
            .count();
        let new_gate = tasks.iter().zip(&will_be_ready).filter(|(t, ready)| **ready && t.kind != "research").count();
        let freed_gate = replaced
            .iter()
            .filter(|r| {
                r.kind != "research"
                    && matches!(
                        r.state,
                        TaskState::Ready
                            | TaskState::Running
                            | TaskState::Gate
                            | TaskState::SentBack
                            | TaskState::Paused
                    )
            })
            .count();
        let worsens = new_gate > freed_gate;
        let effective_cap = if repair_build { gate_cap.saturating_add(adm.repair_headroom) } else { gate_cap };
        if new_gate > 0
            && worsens
            && existing_gate.saturating_add(new_gate) > usize::try_from(effective_cap).unwrap_or(usize::MAX)
        {
            let queue: i64 = query_value(
                c,
                "SELECT COUNT(*) FROM gate WHERE run_id = ?1 AND state IN ('queued', 'checking')",
                [run_id],
                |r| r.get(0),
                "count the gate queue",
            )?;
            let after = existing_gate.saturating_add(new_gate).saturating_sub(freed_gate);
            let after = u32::try_from(after).unwrap_or(u32::MAX);
            return Ok(Some(TaskProblem::Admission(format!(
                "gate WIP is full: {existing_gate} build task(s) are ready, running, in the gate or sent back (gate \
                 queue {queue}), this batch adds {new_gate} ready build task(s) and frees {freed_gate} replaced \
                 task(s); the cap is {effective_cap} and {} slot(s) remain. Add fewer ready build tasks (or make \
                 them depend on open work so they wait) and call add_tasks again",
                effective_cap.saturating_sub(after)
            ))));
        }
    }

    // Per-cluster WIP cap: Ready + Running + Gate + SentBack, all kinds. Added tasks count only
    // when they become ready; replaced tasks free their slot (paused included) and a repair
    // batch may use the bounded repair headroom. A batch that adds nothing is never refused.
    if adm.cluster_wip_per_agent > 0 {
        let mut caps: Vec<(&str, u32)> = adm
            .cluster_agents
            .iter()
            .filter(|(_, agents)| *agents > 0)
            .map(|(id, agents)| (id.as_str(), agents.saturating_mul(adm.cluster_wip_per_agent)))
            .collect();
        caps.sort_unstable();
        for (cluster, cap) in caps {
            let existing = active
                .iter()
                .filter(|r| {
                    r.cluster == cluster
                        && matches!(
                            r.state,
                            TaskState::Ready | TaskState::Running | TaskState::Gate | TaskState::SentBack
                        )
                })
                .count();
            let added = tasks.iter().zip(&will_be_ready).filter(|(t, ready)| **ready && t.cluster == cluster).count();
            let freed = replaced
                .iter()
                .filter(|r| {
                    r.cluster == cluster
                        && matches!(
                            r.state,
                            TaskState::Ready
                                | TaskState::Running
                                | TaskState::Gate
                                | TaskState::SentBack
                                | TaskState::Paused
                        )
                })
                .count();
            let worsens = added > freed;
            let cluster_repair = !replaces.is_empty() && replaced.iter().any(|r| r.cluster == cluster);
            let effective_cap = if cluster_repair { cap.saturating_add(adm.repair_headroom) } else { cap };
            if added > 0
                && worsens
                && existing.saturating_add(added) > usize::try_from(effective_cap).unwrap_or(usize::MAX)
            {
                let after = existing.saturating_add(added).saturating_sub(freed);
                let after = u32::try_from(after).unwrap_or(u32::MAX);
                return Ok(Some(TaskProblem::Admission(format!(
                    "cluster `{cluster}` is at its WIP cap: {existing} task(s) are ready, running, in the gate or sent \
                     back, this batch adds {added} and frees {freed} replaced task(s); the cap is {effective_cap} and \
                     {} slot(s) remain. Add fewer tasks for `{cluster}` or make them wait on open work",
                    effective_cap.saturating_sub(after)
                ))));
            }
        }
    }
    // Born-blocked rule: a new Ready task must not hard-conflict with a Running/Gate/SentBack
    // holder (or another ready task in the batch), unless the overlap is optimistic write intent
    // (no hard scope) or the new task declares a dependency that makes it wait.
    if adm.reject_born_blocked {
        struct Holder<'a> {
            row: &'a TaskRow,
            lease: Lease,
        }
        let mut holders: Vec<Holder<'_>> = Vec::new();
        for r in &active {
            if !matches!(r.state, TaskState::Running | TaskState::Gate | TaskState::SentBack) {
                continue;
            }
            if r.state == TaskState::Running && r.owner.as_deref().is_some_and(|o| paused.contains(o)) {
                continue;
            }
            let lease = Lease::of_data(&r.data, &r.kind, adm.lease_policy);
            if !lease.read_only {
                holders.push(Holder { row: r, lease });
            }
        }
        let mut new_ready: Vec<(&NewTask, Lease)> = Vec::new();
        for (i, t) in tasks.iter().enumerate() {
            if !will_be_ready.get(i).copied().unwrap_or(false) {
                continue;
            }
            let lease = Lease::of_data(&t.data, &t.kind, adm.lease_policy);
            if lease.hard.is_empty() {
                continue;
            }
            let label = if t.key.trim().is_empty() {
                t.title.trim().to_owned()
            } else {
                format!("{} ({})", t.key.trim(), t.title.trim())
            };
            for h in &holders {
                if hard_conflict(&h.lease, &lease) {
                    return Ok(Some(TaskProblem::Admission(format!(
                        "task {label:?} would start lease-blocked by {} ({}, cluster `{}`, lease {}); add a dependency \
                         on {} so it waits, or narrow `files` ({}) to disjoint paths",
                        h.row.id,
                        h.row.state,
                        h.row.cluster,
                        lease_text(&h.row.kind, &h.row.data),
                        h.row.id,
                        lease_text(&t.kind, &t.data)
                    ))));
                }
            }
            for (prev, prev_lease) in &new_ready {
                if hard_conflict(prev_lease, &lease) {
                    let prev_label = if prev.key.trim().is_empty() {
                        prev.title.trim().to_owned()
                    } else {
                        format!("{} ({})", prev.key.trim(), prev.title.trim())
                    };
                    return Ok(Some(TaskProblem::Admission(format!(
                        "task {label:?} would start lease-blocked by task {prev_label:?} in the same batch (lease {}); \
                         add a dependency on it so it waits, or make `files` disjoint",
                        lease_text(&prev.kind, &prev.data)
                    ))));
                }
            }
            new_ready.push((t, lease));
        }
    }
    Ok(None)
}

/// A task on a dependency cycle, if there is one (Kahn's algorithm, without recursion). Tasks
/// that already exist come to depend on new ones only when the batch replaces a task, and then
/// the batch cannot wait on what waits on that task: only the batch can form a cycle.
fn cycle(ids: &[String], deps: &[Vec<String>]) -> Option<String> {
    let index: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
    let mut waiting_on = vec![0usize; ids.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); ids.len()];
    for (i, ds) in deps.iter().enumerate() {
        for d in ds {
            if let Some(&j) = index.get(d.as_str()) {
                if let Some(w) = waiting_on.get_mut(i) {
                    *w += 1;
                }
                if let Some(list) = dependents.get_mut(j) {
                    list.push(i);
                }
            }
        }
    }
    let mut free: Vec<usize> = (0..ids.len()).filter(|&i| waiting_on.get(i) == Some(&0)).collect();
    while let Some(j) = free.pop() {
        for &i in dependents.get(j).map(Vec::as_slice).unwrap_or_default() {
            if let Some(w) = waiting_on.get_mut(i) {
                *w -= 1;
                if *w == 0 {
                    free.push(i);
                }
            }
        }
    }
    waiting_on.iter().position(|&w| w > 0).and_then(|i| ids.get(i).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    fn task(key: &str, deps: &[&str]) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("task {key}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            data: TaskData { done_test: "pytest".into(), ..TaskData::default() },
        }
    }

    #[tokio::test]
    async fn open_tasks_leaves_out_the_closed_ones_and_names_every_open_state() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"]), task("c", &["a", "b"])]).await.unwrap().unwrap();
        let all = s.tasks(run).await.unwrap();
        assert_eq!(s.open_tasks(run).await.unwrap(), all, "the same rows, dependencies included");
        let ids = |tasks: Vec<TaskRow>| tasks.into_iter().map(|t| t.id).collect::<Vec<_>>();
        for state in ["waiting", "ready", "running", "gate", "paused", "sent_back", "merged", "replaced"] {
            // Every state the enum knows is either named by the query or closed.
            s.db.write(move |c| {
                c.execute("UPDATE tasks SET state = ?1 WHERE id = 'T-001'", [state]).ctx("set a state")
            })
            .await
            .unwrap();
            let closed =
                matches!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Merged | TaskState::Replaced);
            assert_eq!(ids(s.open_tasks(run).await.unwrap()).contains(&"T-001".to_owned()), !closed, "{state}");
        }
        let plan: Vec<String> =
            s.db.read(move |c| {
                query_all(
                    c,
                    "EXPLAIN QUERY PLAN SELECT data FROM tasks WHERE run_id = 1
                     AND state IN ('waiting', 'ready', 'running', 'gate', 'paused', 'sent_back') ORDER BY +seq",
                    [],
                    |r| r.get(3),
                    ("prepare a plan", "read a plan"),
                )
            })
            .await
            .unwrap();
        assert!(plan.iter().any(|l| l.contains("tasks_by_run (run_id=? AND state=?)")), "{plan:?}");
    }

    #[tokio::test]
    async fn merged_tasks_come_last_merged_first_a_page_at_a_time() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let batch = vec![task("a", &[]), task("b", &["a"]), task("c", &["a", "b"]), task("d", &[]), task("e", &[])];
        s.add_tasks(run, batch).await.unwrap().unwrap();
        s.db.write(|c| {
            for (id, state, at) in
                [("T-001", "merged", 30), ("T-002", "merged", 10), ("T-003", "merged", 30), ("T-004", "replaced", 40)]
            {
                c.execute("UPDATE tasks SET state = ?2, updated_at = ?3 WHERE id = ?1", params![id, state, at])
                    .ctx("set a state")?;
            }
            Ok(())
        })
        .await
        .unwrap();
        let over = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<HashSet<_>>();
        assert_eq!(s.tasks_over(run, 30).await.unwrap(), over(&["T-001", "T-002", "T-003"]));
        assert_eq!(s.tasks_over(run, 29).await.unwrap(), over(&["T-002"]), "those that ended by then");
        let page = async |offset, limit| s.merged_tasks(run, offset, limit).await.unwrap();
        let ids = |tasks: &[TaskRow]| tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        let all = page(0, 10).await;
        assert_eq!(ids(&all), ["T-003", "T-001", "T-002"], "the last merged first, then the last planned");
        assert_eq!(all[0], s.task("T-003").await.unwrap().unwrap(), "the same row, dependencies included");
        assert_eq!(ids(&page(1, 1).await), ["T-001"]);
        assert!(page(3, 10).await.is_empty());
        assert!(s.merged_tasks(run + 1, 0, 10).await.unwrap().is_empty());
        let plan: Vec<String> =
            s.db.read(|c| {
                query_all(
                    c,
                    &format!("EXPLAIN QUERY PLAN {MERGED_TASKS}"),
                    params![1, 10, 0],
                    |r| r.get(3),
                    ("prepare a plan", "read a plan"),
                )
            })
            .await
            .unwrap();
        assert!(plan.iter().any(|l| l.contains("tasks_by_run (run_id=? AND state=?)")), "{plan:?}");
        assert!(!plan.iter().any(|l| l.starts_with("SCAN tasks")), "{plan:?}");
    }

    #[tokio::test]
    async fn a_batch_is_numbered_and_only_free_tasks_start_ready() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let ids = s
            .add_tasks(run, vec![task("model", &[]), task("api", &["model"]), task("cli", &["model", "api"])])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-001", "T-002", "T-003"]);
        let tasks = s.tasks(run).await.unwrap();
        let states: Vec<_> = tasks.iter().map(|t| t.state).collect();
        assert_eq!(states, [TaskState::Ready, TaskState::Waiting, TaskState::Waiting]);
        assert_eq!(tasks[2].deps, ["T-001", "T-002"]);
        let more = s.add_tasks(run, vec![task("", &["T-001"])]).await.unwrap().unwrap();
        assert_eq!(more, ["T-004"], "numbers go on; existing ids work as dependencies");
    }

    #[tokio::test]
    async fn bad_batches_add_nothing() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let e = s.add_tasks(run, vec![task("a", &["nope"])]).await.unwrap().unwrap_err();
        assert!(matches!(e, TaskProblem::UnknownDep(_, d) if d == "nope"));
        let e = s.add_tasks(run, vec![task("a", &["b"]), task("b", &["a"])]).await.unwrap().unwrap_err();
        assert!(matches!(e, TaskProblem::Cycle(_)));
        assert!(s.tasks(run).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn admission_refuses_gate_cluster_wip_and_born_blocked_batches_atomically() {
        let files = |keys: &[&str]| -> Vec<NewTask> {
            keys.iter()
                .map(|k| {
                    let mut t = task(k, &[]);
                    t.data.files = vec![format!("src/{k}.rs")];
                    t
                })
                .collect()
        };

        // Gate WIP cap = 2 + ready_headroom 1 = 3 build tasks; the fourth is refused atomically.
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let ok = s
            .add_tasks_checked(
                run,
                files(&["a", "b", "c"]),
                BatchOptions::default(),
                LeasePolicy::Legacy,
                2,
                1,
                0,
                &[],
                false,
            )
            .await
            .unwrap();
        assert!(ok.is_ok());
        let refused = s
            .add_tasks_checked(run, files(&["d"]), BatchOptions::default(), LeasePolicy::Legacy, 2, 1, 0, &[], false)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full") && m.contains("cap is 3")),
            "{refused}"
        );
        assert_eq!(s.tasks(run).await.unwrap().len(), 3, "the refused batch added nothing");

        // Per-cluster WIP cap = 1 configured agent * 1.
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let agents = [("build".to_owned(), 1u32)];
        let ok = s
            .add_tasks_checked(
                run,
                files(&["a"]),
                BatchOptions::default(),
                LeasePolicy::Legacy,
                100,
                0,
                1,
                &agents,
                false,
            )
            .await
            .unwrap();
        assert!(ok.is_ok());
        let refused = s
            .add_tasks_checked(
                run,
                files(&["b", "c"]),
                BatchOptions::default(),
                LeasePolicy::Legacy,
                100,
                0,
                1,
                &agents,
                false,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::Admission(m) if m.contains("cluster `build` is at its WIP cap") && m.contains("cap is 1")),
            "{refused}"
        );
        assert_eq!(s.tasks(run).await.unwrap().len(), 1);

        // Born-blocked: a ready task whose hard lease overlaps a Running holder is refused;
        // the same task under optimistic write intent is allowed.
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let mut holder = task("holder", &[]);
        holder.data.files = vec!["src/**".into()];
        s.add_tasks(run, vec![holder]).await.unwrap().unwrap();
        s.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();
        let mut blocked = task("blocked", &[]);
        blocked.data.files = vec!["src/a.rs".into()];
        let refused = s
            .add_tasks_checked(
                run,
                vec![blocked.clone()],
                BatchOptions::default(),
                LeasePolicy::Legacy,
                100,
                0,
                0,
                &[],
                true,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::Admission(m) if m.contains("would start lease-blocked by T-001") && m.contains("running") && m.contains("cluster `build`")),
            "{refused}"
        );
        let mut oke = blocked;
        oke.title = "optimistic".into();
        oke.data.lease_mode = LeaseMode::Optimistic;
        let ok = s
            .add_tasks_checked(run, vec![oke], BatchOptions::default(), LeasePolicy::Optimistic, 100, 0, 0, &[], true)
            .await
            .unwrap();
        assert!(ok.is_ok());
    }

    fn build_admission(
        gate_wip_limit: u32,
        ready_headroom: u32,
        repair_headroom: u32,
        cluster_wip_per_agent: u32,
        cluster_agents: Vec<(String, u32)>,
    ) -> AdmissionPolicy {
        AdmissionPolicy {
            gate_wip_limit,
            ready_headroom,
            repair_headroom,
            cluster_wip_per_agent,
            cluster_agents,
            lease_policy: LeasePolicy::Legacy,
            reject_born_blocked: false,
        }
    }

    fn build(keys: &[&str]) -> Vec<NewTask> {
        keys.iter()
            .map(|k| {
                let mut t = task(k, &[]);
                t.data.files = vec![format!("src/{k}.rs")];
                t
            })
            .collect()
    }

    fn research(key: &str) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("research {key}"),
            kind: "research".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData::default(),
        }
    }

    #[tokio::test]
    async fn admission_is_delta_aware_for_research_waiting_replacements_and_paused_tasks() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        // Normal cap = 2 + 1 = 3, repair lane +1 = 4.
        let policy = build_admission(2, 1, 1, 0, Vec::new());
        let ids = s
            .add_tasks_with_admission(run, build(&["a", "b", "c"]), BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-001", "T-002", "T-003"]);
        let refused = s
            .add_tasks_with_admission(run, build(&["d"]), BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full") && m.contains("cap is 3")),
            "{refused}"
        );
        assert_eq!(s.tasks(run).await.unwrap().len(), 3, "a refused batch adds nothing");

        // While the gate is full, research-only and non-ready (waiting) batches are admitted.
        let research_ids = s
            .add_tasks_with_admission(run, vec![research("r")], BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(research_ids, ["T-004"]);
        let mut waiting = build(&["w"]);
        waiting[0].deps = vec!["T-001".into()];
        let waiting_ids = s
            .add_tasks_with_admission(run, waiting, BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting_ids, ["T-005"]);
        assert_eq!(s.task("T-005").await.unwrap().unwrap().state, TaskState::Waiting);
        // A batch mixing one ready build task with waiting/research work is still over cap.
        let mut mixed = vec![research("r2"), build(&["m"]).remove(0)];
        mixed[1].deps = Vec::new();
        let refused = s
            .add_tasks_with_admission(run, mixed, BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");

        // Pausing one task frees its gate slot; replacing it 1-for-1 is net-zero and admitted
        // even with no repair headroom. Its lineage is recorded and nothing is paused first.
        s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
        let ids = s
            .add_tasks_with_admission(
                run,
                build(&["p1"]),
                BatchOptions::default(),
                vec!["T-001".into()],
                policy.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-006"]);
        let old = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(old.state, TaskState::Replaced);
        assert_eq!(old.data.replaced_by, ["T-006"]);
        let new = s.task("T-006").await.unwrap().unwrap();
        assert_eq!(new.data.replaces, ["T-001"]);
        assert_eq!(new.data.lineage_root.as_deref(), Some("T-001"));
        assert_eq!(new.data.reissue_depth, 1);
        // The dependent of the replaced task now waits on the replacement.
        assert_eq!(s.task("T-005").await.unwrap().unwrap().deps, ["T-006"]);

        // A split of a paused task into two ready tasks needs repair headroom (existing ready 2,
        // paused target freed 1 -> delta 1; cap 3 + 1 = 4, after = 4). With no repair headroom
        // it is refused atomically; with the bounded repair lane it is admitted.
        s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
        let strict = build_admission(2, 1, 0, 0, Vec::new());
        let refused = s
            .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-002".into()], strict)
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Paused, "refusal writes nothing");
        let ids = s
            .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-002".into()], policy)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-007", "T-008"]);
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Replaced);

        // An already-over-cap graph never refuses a pure net-zero replacement or a batch that
        // adds no ready work, while a worsening normal add and a worsening split are refused.
        let (_d, s) = store().await;
        let run = s.current_run("q").await.unwrap().id;
        s.add_tasks(run, build(&["a", "b", "c", "d", "e"])).await.unwrap().unwrap();
        let policy = build_admission(2, 1, 1, 0, Vec::new());
        let refused = s
            .add_tasks_with_admission(run, build(&["x"]), BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");
        assert!(
            s.add_tasks_with_admission(run, vec![research("r")], BatchOptions::default(), vec![], policy.clone())
                .await
                .unwrap()
                .is_ok()
        );
        s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
        assert!(
            s.add_tasks_with_admission(
                run,
                build(&["replace"]),
                BatchOptions::default(),
                vec!["T-001".into()],
                policy.clone()
            )
            .await
            .unwrap()
            .is_ok(),
            "net-zero replacement of a paused task is admitted even over cap"
        );
        s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
        let refused = s
            .add_tasks_with_admission(
                run,
                build(&["split1", "split2"]),
                BatchOptions::default(),
                vec!["T-002".into()],
                policy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");
    }

    #[tokio::test]
    async fn cluster_wip_admission_is_delta_aware_and_uses_the_repair_lane() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let agents = vec![("build".to_owned(), 1u32)];
        let policy = build_admission(100, 0, 1, 1, agents);
        s.add_tasks_with_admission(run, build(&["a"]), BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap();
        let refused = s
            .add_tasks_with_admission(run, build(&["b"]), BatchOptions::default(), vec![], policy.clone())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::Admission(m) if m.contains("cluster `build` is at its WIP cap") && m.contains("cap is 1")),
            "{refused}"
        );
        // Waiting work adds no cluster WIP and is admitted even at the cap.
        let mut waiting = build(&["w"]);
        waiting[0].deps = vec!["T-001".into()];
        assert!(
            s.add_tasks_with_admission(run, waiting, BatchOptions::default(), vec![], policy.clone())
                .await
                .unwrap()
                .is_ok()
        );
        // Replacing a paused task 1-for-1 is net-zero; a 1->2 split uses the repair headroom.
        s.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
        let ids = s
            .add_tasks_with_admission(
                run,
                build(&["one"]),
                BatchOptions::default(),
                vec!["T-001".into()],
                policy.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-003"]);
        let strict = build_admission(100, 0, 0, 1, vec![("build".to_owned(), 1u32)]);
        s.set_task_state("T-003", TaskState::Paused, None).await.unwrap();
        let refused = s
            .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-003".into()], strict)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::Admission(m) if m.contains("cluster `build` is at its WIP cap")),
            "{refused}"
        );
        let ids = s
            .add_tasks_with_admission(run, build(&["s1", "s2"]), BatchOptions::default(), vec!["T-003".into()], policy)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-004", "T-005"]);
    }

    #[tokio::test]
    async fn concurrent_admission_batches_are_serialized() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let policy = build_admission(2, 0, 0, 0, Vec::new());
        let (a, b) = (s.clone(), s.clone());
        let (pa, pb) = (policy.clone(), policy.clone());
        let (first, second) = tokio::join!(
            a.add_tasks_with_admission(run, build(&["a1", "a2"]), BatchOptions::default(), vec![], pa),
            b.add_tasks_with_admission(run, build(&["b1", "b2"]), BatchOptions::default(), vec![], pb),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        let failures = [&first, &second].into_iter().filter(|r| r.is_err()).count();
        assert_eq!(failures, 1, "one concurrent batch wins and the other is refused");
        assert_eq!(s.tasks(run).await.unwrap().len(), 2, "only the winning batch was added");
        // Two concurrent splits of the same paused task: exactly one replaces it.
        let paused = s.tasks(run).await.unwrap()[0].id.clone();
        s.set_task_state(&paused, TaskState::Paused, None).await.unwrap();
        let (a, b) = (s.clone(), s.clone());
        let (pa, pb) = (policy.clone(), policy.clone());
        let target = paused.clone();
        let (first, second) = tokio::join!(
            a.add_tasks_with_admission(run, build(&["x"]), BatchOptions::default(), vec![target.clone()], pa),
            b.add_tasks_with_admission(run, build(&["y"]), BatchOptions::default(), vec![target], pb),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        let failures = [&first, &second].into_iter().filter(|r| r.is_err()).count();
        assert_eq!(failures, 1, "one split wins and the other is refused: {first:?} {second:?}");
        assert_eq!(s.task(&paused).await.unwrap().unwrap().state, TaskState::Replaced);
    }

    #[test]
    fn done_test_validation_normalizes_python_and_rejects_placeholders_and_empty_work() {
        let ok = check_done_test("build", "python -m unittest tests.test_a");
        assert_eq!(ok.command, "python3 -m unittest tests.test_a");
        assert_eq!(ok.normalized_from.as_deref(), Some("python -m unittest tests.test_a"));
        assert!(ok.problems.is_empty(), "{:?}", ok.problems);
        for good in [
            "python3 -m unittest discover -s tests",
            "cargo test --lib",
            "sh scripts/test.sh",
            "grep -q ok result.txt",
            "pytest tests/test_a.py",
            "python3 -m pytest tests/test_a.py",
        ] {
            let c = check_done_test("build", good);
            assert!(c.problems.is_empty(), "{good}: {:?}", c.problems);
        }
        for bad in [
            "",
            "true",
            ":",
            "exit 0",
            "echo ok",
            "printf 'ok'",
            "sleep 1",
            "test 1 -eq 1",
            "python -c \"import sys; sys.exit(0)\"",
            "python3 -c \"import unittest; assert True\"",
            "python3 -c \"import sys; sys.exit(0 if 'T-2698 reissue placeholder' else 1)\"",
            "python3 -c \"print('ok')\"",
            "python3",
            "sh -c true",
            "# nothing",
        ] {
            let c = check_done_test("build", bad);
            assert!(!c.problems.is_empty(), "{bad:?} was accepted: {c:?}");
        }
        assert!(check_done_test("research", "").problems.is_empty());
    }

    #[test]
    fn a_done_test_python_cannot_read_is_refused_and_one_it_can_is_not() {
        for (bad, word) in [
            ("import time; time.sleep(2); try: r = get('x'); assert r finally: stop()", "try"),
            ("import a; for x in a.all(): assert x", "for"),
            ("for x in (1, 2): if x: check(x)", "if"),
            ("a = 'it; try: x'; with open(a) as f: f.read()", "with"),
        ] {
            assert_eq!(python_misplaced_block(bad).as_deref(), Some(word), "{bad}");
            let c = check_done_test("build", &format!("python3 -c \"{bad}\""));
            assert!(c.problems.iter().any(|p| p.contains("can never run")), "{bad}: {:?}", c.problems);
        }
        for good in [
            "import a; assert a.f() == 1",
            "import a\nfor x in a.all():\n    assert x\ntry:\n    a.g()\nfinally:\n    a.stop()",
            "for x in (1, 2): assert x; check(x)",
            "import a; assert [x for x in a.all() if x]; y = a.b if a.c else a.d",
            "import a; s = 'b; try: c'; assert a.f(s)  # d; for e",
            "import a; d = {'k': 1}; f = lambda x: x + 1; assert f(d['k']) == 2",
            "import a; formats = 1; assert a.f(formats); trying = 2; assert trying",
            "import a; s = '''b'; if c'''; assert a.f(s[1:])",
        ] {
            assert_eq!(python_misplaced_block(good), None, "{good}");
        }
    }

    /// What it was held for and who worked on it are known when it is handed out again.
    #[tokio::test]
    async fn a_held_task_is_handed_out_again_with_what_is_known_of_it() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let id = s.add_tasks(run, vec![leased_task("a", "build", &["src/a.py"], &[], &[])]).await.unwrap().unwrap();
        for agent in ["builder-01", "builder-02"] {
            let new = crate::NewAgent { id: agent.into(), run_id: run, cluster: "core".into(), role: "builder".into() };
            s.upsert_agent(new).await.unwrap();
            s.start_agent_session(agent, "task", Some(&id[0]), "packet").await.unwrap();
        }
        let held = FailureInfo::now("conflict", "both changed a.py", 5, Some(7), Some(FailureClass::Conflict));
        let data =
            TaskData { send_backs: 3, held_for: vec![held.clone()], ..s.task(&id[0]).await.unwrap().unwrap().data };
        s.set_task_data(&id[0], &data).await.unwrap();
        s.set_task_state(&id[0], TaskState::Paused, None).await.unwrap();
        let limits = RecoveryLimits { max_reissues_per_lineage: 2, paused_retry_after_ms: 0 };
        let actions = s.recover_paused_tasks(run, &limits, now_ms(), LeasePolicy::Legacy).await.unwrap();
        assert!(
            matches!(actions.as_slice(), [RecoveryAction::Reissued { class: FailureClass::Conflict, .. }]),
            "{actions:?}"
        );
        let task = s.task(&id[0]).await.unwrap().unwrap();
        assert_eq!((task.state, task.data.send_backs), (TaskState::Ready, 0));
        assert_eq!(
            (task.data.held_for, task.data.worked_by),
            (vec![held], vec!["builder-01".into(), "builder-02".into()])
        );
    }

    #[tokio::test]
    async fn amend_and_bounded_recovery_repair_paused_tasks() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let mut first = leased_task("a", "build", &["src/a.py"], &[], &["tests/test_a.py"]);
        first.data.done_test = "python -m unittest tests.test_a".into();
        let mut second = leased_task("b", "build", &["src/b.py"], &[], &[]);
        second.deps = vec!["a".into()];
        let ids = s.add_tasks(run, vec![first, second]).await.unwrap().unwrap();
        assert_eq!(ids, ["T-001", "T-002"]);
        let now = 1_000_000;
        let failure = s
            .mark_task_failure(
                run,
                "T-001",
                "done_test_failed",
                "bash: line 1: python: command not found",
                now,
                Some(7),
                true,
                None,
            )
            .await
            .unwrap()
            .expect("failure recorded");
        assert_eq!(failure.class, FailureClass::Environment);
        assert!(!failure.class.charges_send_back(), "environment faults do not charge the task budget");
        let paused = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (paused.state, paused.owner.as_deref(), paused.data.paused_at),
            (TaskState::Paused, None, Some(now))
        );
        assert_eq!(paused.data.last_failure.as_ref().map(|f| f.class), Some(FailureClass::Environment));

        let limits = RecoveryLimits { max_reissues_per_lineage: 2, paused_retry_after_ms: 0 };
        let actions = s.recover_paused_tasks(run, &limits, now + 1, LeasePolicy::Legacy).await.unwrap();
        assert!(
            matches!(actions.as_slice(), [RecoveryAction::Normalized { task, from, to }] if task == "T-001" && from.contains("python -m") && to.contains("python3 -m")),
            "{actions:?}"
        );
        let repaired = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((repaired.state, repaired.data.send_backs, repaired.data.auto_reissues), (TaskState::Ready, 0, 1));
        assert_eq!(repaired.data.done_test, "python3 -m unittest tests.test_a");
        assert!(repaired.data.last_failure.is_none());
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Waiting);

        // A task-code fault is requeued in place within budget, then escalated once exhausted.
        s.mark_task_failure(run, "T-001", "done_test_failed", "assertion failed in test_a", now, None, true, None)
            .await
            .unwrap();
        let actions = s.recover_paused_tasks(run, &limits, now + 2, LeasePolicy::Legacy).await.unwrap();
        assert!(
            matches!(actions.as_slice(), [RecoveryAction::Reissued { task, class: FailureClass::TaskCode, attempts: 2 }] if task == "T-001"),
            "{actions:?}"
        );
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Ready);
        s.mark_task_failure(run, "T-001", "done_test_failed", "assertion failed again", now, None, true, None)
            .await
            .unwrap();
        let actions = s.recover_paused_tasks(run, &limits, now + 3, LeasePolicy::Legacy).await.unwrap();
        assert!(
            matches!(actions.as_slice(), [RecoveryAction::Escalated { task, .. }] if task == "T-001"),
            "{actions:?}"
        );
        let escalated = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(escalated.state, TaskState::Paused);
        assert!(escalated.data.recovery_escalated);
        assert!(
            s.recover_paused_tasks(run, &limits, now + 4, LeasePolicy::Legacy).await.unwrap().is_empty(),
            "escalates once"
        );

        // Baseline faults are deferred, not requeued.
        mark_paused(&s, run, "T-002", "ci", "baseline red on main", now).await;
        let actions = s.recover_paused_tasks(run, &limits, now + 5, LeasePolicy::Legacy).await.unwrap();
        assert!(
            matches!(actions.as_slice(), [RecoveryAction::Deferred { task, class: FailureClass::BaselineRedMain }] if task == "T-002"),
            "{actions:?}"
        );
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Paused);

        // A task of the machine's own has no done-test, and nothing is wrong with that.
        let mut own = leased_task("own", "build", &[], &[], &[]);
        own.data.done_test.clear();
        let own = s.add_tasks(run, vec![own]).await.unwrap().unwrap().remove(0);
        mark_paused(&s, run, &own, "audit", "the page says nothing", now + 5).await;
        let actions = s.recover_paused_tasks(run, &limits, now + 6, LeasePolicy::Legacy).await.unwrap();
        assert!(
            actions.iter().any(|a| matches!(a, RecoveryAction::Reissued { task, .. } if *task == own)),
            "{actions:?}"
        );

        // A bad packet that cannot be normalized asks for a planner repair, bounded by budget,
        // and an in-place amend with `requeue` repairs it and unblocks dependents after merging.
        let mut bad = leased_task("bad", "build", &["src/bad.py"], &[], &[]);
        bad.data.done_test = "python -c \"print('ok')\"".into();
        let bad_id = s.add_tasks(run, vec![bad]).await.unwrap().unwrap().remove(0);
        mark_paused(&s, run, &bad_id, "done_test_failed", "No module named pytest", now + 6).await;
        let mut limits2 = limits;
        limits2.max_reissues_per_lineage = 1;
        let actions = s.recover_paused_tasks(run, &limits2, now + 7, LeasePolicy::Legacy).await.unwrap();
        let needs = actions
            .iter()
            .find(|a| matches!(a, RecoveryAction::NeedsRepair { task, .. } if task == &bad_id))
            .unwrap_or_else(|| panic!("{actions:?}"));
        assert!(matches!(needs, RecoveryAction::NeedsRepair { class: FailureClass::Environment, .. }));
        assert_eq!(s.task(&bad_id).await.unwrap().unwrap().state, TaskState::Paused);
        s.count_auto_reissue(&bad_id).await.unwrap();
        let actions = s.recover_paused_tasks(run, &limits2, now + 8, LeasePolicy::Legacy).await.unwrap();
        assert!(
            actions.iter().any(|a| matches!(a, RecoveryAction::Escalated { task, .. } if task == &bad_id)),
            "{actions:?}"
        );
        let amended = s
            .amend_task(
                run,
                &bad_id,
                None,
                &TaskAmend {
                    done_test: Some("python3 -m unittest tests.test_bad".into()),
                    requeue: true,
                    ..TaskAmend::default()
                },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(amended.state, TaskState::Ready);
        assert_eq!(amended.data.done_test, "python3 -m unittest tests.test_bad");
        assert!(!amended.data.recovery_escalated);
        assert!(amended.data.last_failure.is_none());
        // Stale revision, cycle and illegal states are refused without writing.
        let stale = s
            .amend_task(
                run,
                &bad_id,
                Some(amended.data.lease_rev + 9),
                &TaskAmend { description: Some("x".into()), ..TaskAmend::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(stale, AmendProblem::StaleRev { .. }), "{stale:?}");
        let cyc = s
            .amend_task(
                run,
                "T-001",
                None,
                &TaskAmend { deps: Some(vec!["T-002".into()]), ..TaskAmend::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(cyc, AmendProblem::Cycle(_)), "{cyc:?}");
        s.set_task_state(&bad_id, TaskState::Merged, None).await.unwrap();
        let state =
            s.amend_task(run, &bad_id, None, &TaskAmend::default(), LeasePolicy::Legacy).await.unwrap().unwrap_err();
        assert!(matches!(state, AmendProblem::State { .. }), "{state:?}");
    }

    async fn mark_paused(s: &Store, run: i64, id: &str, cause: &str, reason: &str, at: i64) {
        s.mark_task_failure(run, id, cause, reason, at, None, true, None).await.unwrap();
        assert_eq!(s.task(id).await.unwrap().unwrap().state, TaskState::Paused);
    }

    #[tokio::test]
    async fn a_hold_for_repair_leaves_a_running_task_and_its_agent_alone() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
        for id in ["T-001", "T-002"] {
            assert!(s.hold_for_repair(id).await.unwrap(), "a ready and a waiting task are held");
            assert!(s.task(id).await.unwrap().unwrap().data.repair_pending);
            assert!(s.set_task_repair_pending(id, false).await.unwrap());
        }
        assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
        assert!(!s.hold_for_repair("T-001").await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (t.state, t.owner.as_deref(), t.data.repair_pending),
            (TaskState::Running, Some("builder-01"), false)
        );
        s.gate_enter(run, "T-001").await.unwrap();
        assert!(!s.hold_for_repair("T-001").await.unwrap(), "work in the gate goes on");
        assert!(!s.hold_for_repair("T-099").await.unwrap());
    }

    #[tokio::test]
    async fn only_a_task_nobody_works_on_or_waits_for_is_retired_as_unused() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"]), task("c", &[])]).await.unwrap().unwrap();
        let why = async |id: &str| s.retire_unused_task(run, id).await.unwrap().unwrap_err().to_string();
        assert!(why("T-001").await.contains("other tasks wait for it (T-002)"));
        assert_eq!(s.retire_unused_task(run, "T-002").await.unwrap(), Ok(None));
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Replaced);
        assert!(why("T-002").await.contains("it is replaced"));

        assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
        assert!(why("T-001").await.contains("an agent is working on it"));
        s.gate_enter(run, "T-001").await.unwrap();
        assert!(why("T-001").await.contains("its work is in the merge gate"), "a queued entry is work too");
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate, "nothing is written");

        assert!(s.claim_task("T-003", "builder-02", TaskData::default()).await.unwrap());
        s.set_task_state("T-003", TaskState::Paused, None).await.unwrap();
        assert_eq!(s.retire_unused_task(run, "T-003").await.unwrap(), Ok(Some("builder-02".to_owned())));
        assert_eq!(s.task("T-003").await.unwrap().unwrap().owner, None);
    }

    #[tokio::test]
    async fn repair_pending_releases_a_running_task_without_pausing_it() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![leased_task("a", "build", &["src/a.rs"], &[], &[])]).await.unwrap().unwrap();
        s.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();
        assert!(s.set_task_repair_pending("T-001", true).await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.owner), (TaskState::Ready, None), "ready with no owner, never paused");
        assert!(t.data.repair_pending);
        assert!(s.set_task_repair_pending("T-001", false).await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(t.state, TaskState::Ready);
        assert!(!t.data.repair_pending);
        s.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
        assert!(!s.set_task_repair_pending("T-001", true).await.unwrap(), "gate tasks are not held for repair");
    }

    #[tokio::test]
    async fn claiming_is_once_and_merging_frees_dependents() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
        let data = TaskData { branch: "task/T-001".into(), ..TaskData::default() };
        assert!(s.claim_task("T-001", "builder-01", data.clone()).await.unwrap());
        assert!(!s.claim_task("T-001", "builder-02", data).await.unwrap(), "no double claim");
        assert!(!s.claim_task("T-002", "builder-02", TaskData::default()).await.unwrap(), "not ready yet");
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (t.state, t.owner.as_deref(), t.data.branch.as_str()),
            (TaskState::Running, Some("builder-01"), "task/T-001")
        );
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate);
        let next = s.gate_next(run).await.unwrap().unwrap();
        assert_eq!((next.id, next.state), (gate, GateState::Queued));
        let checks = vec![GateCheck { name: "Unit".into(), state: "pass".into(), ..GateCheck::default() }];
        s.gate_update(gate, GateState::Checking, &checks, "", None).await.unwrap();
        s.gate_update(gate, GateState::Merged, &checks, "", Some("abc123")).await.unwrap();
        let ready = s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
        assert_eq!(ready, ["T-002"]);
        assert!(s.gate_next(run).await.unwrap().is_none());
        let rows = s.gate_rows(run, 10).await.unwrap();
        assert_eq!((rows[0].state, rows[0].commit_sha.as_deref()), (GateState::Merged, Some("abc123")));
        assert!(rows[0].started_at.is_some() && rows[0].done_at.is_some());
        assert_eq!(s.gate_counts(run, 0).await.unwrap(), (1, 0));
    }

    fn agent(id: &str, run_id: i64) -> crate::NewAgent {
        crate::NewAgent { id: id.into(), run_id, cluster: "build".into(), role: "builder".into() }
    }

    #[tokio::test]
    async fn dispatch_claims_and_gives_the_task_to_the_agent_in_one_write() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
        let data =
            TaskData { branch: "task/T-001".into(), claims: 1, worker: Some("w-1".into()), ..TaskData::default() };
        assert!(s.dispatch_task("T-001", "builder-01", "w-1", data.clone()).await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!(
            (t.state, t.owner.as_deref(), t.data.claims),
            (TaskState::Running, Some("builder-01"), 1),
            "the task is claimed"
        );
        assert_eq!(
            (a.task_id.as_deref(), a.worker_id.as_deref()),
            (Some("T-001"), Some("w-1")),
            "and the agent holds it on its worker"
        );
        assert!(!s.dispatch_task("T-001", "builder-01", "w-1", data).await.unwrap(), "no double claim");
        assert!(!s.dispatch_task("T-002", "builder-01", "w-1", TaskData::default()).await.unwrap(), "not ready yet");
    }

    #[tokio::test]
    async fn dispatch_refuses_a_paused_stopped_busy_or_missing_agent_and_leaves_the_task_ready() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        let data =
            TaskData { branch: "task/T-001".into(), claims: 1, worker: Some("w-1".into()), ..TaskData::default() };
        let ready = |s: &Store| {
            let data = data.clone();
            let s = s.clone();
            async move { s.dispatch_task("T-001", "builder-01", "w-1", data).await.unwrap() }
        };
        assert!(!s.dispatch_task("T-001", "builder-99", "w-1", data.clone()).await.unwrap(), "no such agent");
        s.set_agent_hold("builder-01", crate::AgentState::Paused, "Paused by the owner.").await.unwrap();
        assert!(!ready(&s).await, "a paused agent");
        s.set_agent_hold("builder-01", crate::AgentState::Stopped, "Stopped by the owner.").await.unwrap();
        assert!(!ready(&s).await, "a stopped agent");
        s.set_agent_hold("builder-01", crate::AgentState::Idle, "").await.unwrap();
        s.set_agent_work("builder-01", Some("T-009"), Some("w-1")).await.unwrap();
        assert!(!ready(&s).await, "an agent that already holds a task");
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (t.state, t.owner.as_deref(), t.data.claims),
            (TaskState::Ready, None, 0),
            "the task is left ready, not claimed"
        );
        s.set_agent_work("builder-01", None, None).await.unwrap();
        assert!(ready(&s).await, "an idle agent without a task");
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    }

    #[tokio::test]
    async fn running_tasks_no_agent_holds_go_back_to_the_queue() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        for id in ["builder-01", "builder-02"] {
            s.upsert_agent(agent(id, run)).await.unwrap();
        }
        s.add_tasks(run, vec![task("a", &[]), task("b", &[]), task("c", &[])]).await.unwrap().unwrap();
        // T-001: the old two-write path crashed after the claim: running, but no agent holds it.
        assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
        // T-002: claimed and given to its agent in one write: it stays where it is.
        assert!(s.dispatch_task("T-002", "builder-02", "w-1", TaskData::default()).await.unwrap());
        // T-003: running under a builder that holds another task.
        assert!(s.claim_task("T-003", "builder-02", TaskData::default()).await.unwrap());
        let mut released = s.release_unheld_tasks(run).await.unwrap();
        released.sort();
        assert_eq!(released, ["T-001", "T-003"]);
        for id in ["T-001", "T-003"] {
            let t = s.task(id).await.unwrap().unwrap();
            assert_eq!((t.state, t.owner.as_deref()), (TaskState::Ready, None), "{id} is back in the queue");
        }
        let t = s.task("T-002").await.unwrap().unwrap();
        let a = s.agent("builder-02").await.unwrap().unwrap();
        assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-02")));
        assert_eq!(a.task_id.as_deref(), Some("T-002"));
        assert!(
            s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap(),
            "a recovered task is claimed again"
        );
    }

    #[tokio::test]
    async fn only_the_owner_of_a_running_task_finishes_it() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
        let done = TaskData { send_backs: 1, ..TaskData::default() };
        assert_eq!(
            s.finish_task(run, "T-001", "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::NotYours,
            "ready"
        );
        s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap();
        assert_eq!(
            s.finish_task(run, "T-001", "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::NotYours
        );
        assert!(s.gate_next(run).await.unwrap().is_none(), "nothing entered the gate");
        assert_eq!(
            s.finish_task(run, "T-001", "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::Done(Vec::new())
        );
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.data.send_backs), (TaskState::Gate, 1));
        assert_eq!(s.gate_next(run).await.unwrap().unwrap().task_id, "T-001");
        assert_eq!(
            s.finish_task(run, "T-001", "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::NotYours,
            "once"
        );

        // A research task is merged at once, and frees its dependents.
        s.add_tasks(run, vec![task("r", &[]), task("after", &["r"])]).await.unwrap().unwrap();
        s.claim_task("T-003", "research-01", TaskData::default()).await.unwrap();
        let ready =
            s.finish_task(run, "T-003", "research-01", &done, FinishTo::Merged, LeasePolicy::Legacy).await.unwrap();
        assert_eq!(ready, FinishOutcome::Done(vec!["T-004".to_owned()]));
        assert_eq!(s.task("T-003").await.unwrap().unwrap().state, TaskState::Merged);
    }

    #[tokio::test]
    async fn an_entry_checking_when_the_controller_stopped_comes_first() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &[])]).await.unwrap().unwrap();
        let first = s.gate_enter(run, "T-001").await.unwrap();
        let second = s.gate_enter(run, "T-002").await.unwrap();
        s.gate_update(second, GateState::Checking, &[], "", None).await.unwrap();
        assert_eq!(s.gate_next(run).await.unwrap().unwrap().id, second);
        s.gate_update(second, GateState::SentBack, &[], "conflict", None).await.unwrap();
        assert_eq!(s.gate_next(run).await.unwrap().unwrap().id, first);
    }

    #[tokio::test]
    async fn sent_back_tasks_can_be_claimed_again_and_priority_changes() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap();
        s.set_task_state("T-001", TaskState::SentBack, None).await.unwrap();
        assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
        s.set_task_state("T-001", TaskState::Ready, Some(None)).await.unwrap();
        assert_eq!(s.task("T-001").await.unwrap().unwrap().owner, None);
        assert!(s.set_task_priority("T-001", "path").await.unwrap());
        assert!(!s.set_task_priority("T-999", "path").await.unwrap());
    }

    fn leased_task(key: &str, kind: &str, files: &[&str], exclusive: &[&str], reads: &[&str]) -> NewTask {
        let list = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: format!("task {key}"),
            kind: kind.into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                done_test: "pytest".into(),
                files: list(files),
                exclusive: list(exclusive),
                reads: list(reads),
                ..TaskData::default()
            },
        }
    }

    #[tokio::test]
    async fn narrow_lease_cas_rejects_stale_rev_and_non_subsets() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(
            run,
            vec![
                leased_task(
                    "a",
                    "build",
                    &["docs/research/*.md", "src/**"],
                    &["resource:db", "migrations/**"],
                    &["docs/**"],
                ),
                leased_task("empty", "build", &[], &[], &[]),
                leased_task("r", "research", &["docs/research/*.md"], &[], &[]),
                leased_task("rempty", "research", &[], &[], &[]),
            ],
        )
        .await
        .unwrap()
        .unwrap();

        // Stale revision and invalid entries.
        let stale = s
            .narrow_lease(
                run,
                "T-001",
                7,
                &LeasePatch { files: Some(vec!["src/a.rs".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(stale, LeaseProblem::StaleRev { current: 0, given: 7, .. }), "{stale:?}");
        let empty =
            s.narrow_lease(run, "T-001", 0, &LeasePatch::default(), LeasePolicy::Legacy).await.unwrap().unwrap_err();
        assert_eq!(empty, LeaseProblem::Empty);
        let invalid = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch { files: Some(vec!["resource:db".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(invalid, LeaseProblem::InvalidEntry { ref field, .. } if field == "files"), "{invalid:?}");

        // A concrete file inside the old glob is a subset; a different suffix or path is not.
        let non_subset = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch { files: Some(vec!["docs/research/topic.txt".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(non_subset, LeaseProblem::NotSubset { ref entry, .. } if entry == "docs/research/topic.txt"));
        let too_wide = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch { files: Some(vec!["docs/**".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(too_wide, LeaseProblem::NotSubset { .. }));
        let resource_swap = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch { exclusive: Some(vec!["resource:cache".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(resource_swap, LeaseProblem::NotSubset { ref field, .. } if field == "exclusive"));

        let change = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch {
                    files: Some(vec!["docs/research/topic.md".into(), "src/lib.rs".into()]),
                    exclusive: Some(vec!["resource:db".into()]),
                    reads: Some(vec!["docs/spec.md".into()]),
                },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(change.lease_rev, 1);
        assert_eq!(change.files, ["docs/research/topic.md", "src/lib.rs"]);
        let stored = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((stored.data.lease_rev, stored.data.exclusive.len()), (1, 1));
        let old_rev = s
            .narrow_lease(
                run,
                "T-001",
                0,
                &LeasePatch { files: Some(vec!["src/lib.rs".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(old_rev, LeaseProblem::StaleRev { current: 1, given: 0, .. }));

        // Emptying `files` on a build task would make it any-file; a research task may become read-only.
        let widen = s
            .narrow_lease(
                run,
                "T-001",
                1,
                &LeasePatch { files: Some(vec![]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(widen, LeaseProblem::WouldWiden);
        // An empty new list on a build task whose old list is already empty is a no-op.
        let noop = s
            .narrow_lease(
                run,
                "T-002",
                0,
                &LeasePatch { files: Some(vec![]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(noop.files.is_empty());
        // A universal old build lease (files: []) accepts any concrete narrowing.
        let universal = s
            .narrow_lease(
                run,
                "T-002",
                1,
                &LeasePatch { files: Some(vec!["src/a.rs".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(universal.files, ["src/a.rs"]);
        let research_empty = s
            .narrow_lease(
                run,
                "T-003",
                0,
                &LeasePatch { files: Some(vec![]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(research_empty.files.is_empty());
        let research_widen = s
            .narrow_lease(
                run,
                "T-004",
                0,
                &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(research_widen, LeaseProblem::NotSubset { .. }));

        // Gate, merged and replaced tasks hold their lease.
        s.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
        let state = s
            .narrow_lease(
                run,
                "T-001",
                1,
                &LeasePatch { reads: Some(vec![]), ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(state, LeaseProblem::State { ref state, .. } if state == "gate"), "{state:?}");
        assert!(matches!(
            s.narrow_lease(run, "T-404", 0, &LeasePatch { reads: Some(vec![]), ..Default::default() }, LeasePolicy::Legacy)
                .await
                .unwrap()
                .unwrap_err(),
            LeaseProblem::NotFound(id) if id == "T-404"
        ));
    }

    #[tokio::test]
    async fn release_lease_removes_entries_keeps_build_files_non_empty() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(
            run,
            vec![
                leased_task("a", "build", &["src/a.rs", "docs/a.md"], &["resource:db", "migrations/**"], &["docs/**"]),
                leased_task("r", "research", &["docs/a.md"], &[], &[]),
            ],
        )
        .await
        .unwrap()
        .unwrap();
        let missing = s
            .release_lease(
                run,
                "T-001",
                0,
                &LeaseRelease { files: vec!["src/nope.rs".into()], ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(missing, LeaseProblem::NotPresent { ref field, .. } if field == "files"));
        let empty =
            s.release_lease(run, "T-001", 0, &LeaseRelease::default(), LeasePolicy::Legacy).await.unwrap().unwrap_err();
        assert_eq!(empty, LeaseProblem::Empty);
        let widened = s
            .release_lease(
                run,
                "T-001",
                0,
                &LeaseRelease { files: vec!["src/a.rs".into(), "docs/a.md".into()], ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(widened, LeaseProblem::WouldWiden);
        let change = s
            .release_lease(
                run,
                "T-001",
                0,
                &LeaseRelease {
                    files: vec!["docs/a.md".into()],
                    exclusive: vec!["resource:db".into()],
                    reads: vec!["docs/**".into()],
                },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(change.lease_rev, 1);
        assert_eq!(
            (change.files.as_slice(), change.exclusive.as_slice(), change.reads.len()),
            (&["src/a.rs".to_owned()][..], &["migrations/**".to_owned()][..], 0)
        );
        // A research task's last file may go: it becomes read-only.
        let research = s
            .release_lease(
                run,
                "T-002",
                0,
                &LeaseRelease { files: vec!["docs/a.md".into()], ..Default::default() },
                LeasePolicy::Legacy,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(research.files.is_empty());
    }

    #[tokio::test]
    async fn finish_keeps_a_lease_narrowed_while_the_commit_ran_and_refuses_outside_files() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![leased_task("a", "build", &["docs/**"], &[], &[])]).await.unwrap().unwrap();
        let claimed = TaskData { branch: "task/T-001".into(), files: vec!["docs/**".into()], ..TaskData::default() };
        assert!(s.claim_task("T-001", "builder-01", claimed).await.unwrap());
        s.narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
        // The stale finish snapshot still says docs/**; the stored narrowed lease wins.
        let stale = TaskData {
            branch: "task/T-001".into(),
            files: vec!["docs/**".into()],
            actual_files: vec!["docs/a.md".into()],
            ..TaskData::default()
        };
        assert_eq!(
            s.finish_task(run, "T-001", "builder-01", &stale, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::Done(Vec::new())
        );
        let stored = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (stored.data.files.clone(), stored.data.lease_rev, stored.data.actual_files.clone()),
            (vec!["docs/a.md".to_owned()], 1, vec!["docs/a.md".to_owned()])
        );

        // A serial commit outside the merged lease is refused inside the transaction.
        s.add_tasks(run, vec![leased_task("b", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap();
        let claimed = TaskData { branch: "task/T-002".into(), files: vec!["src/**".into()], ..TaskData::default() };
        assert!(s.claim_task("T-002", "builder-01", claimed).await.unwrap());
        s.narrow_lease(
            run,
            "T-002",
            0,
            &LeasePatch { files: Some(vec!["src/a.rs".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
        let outside = TaskData {
            branch: "task/T-002".into(),
            files: vec!["src/**".into()],
            actual_files: vec!["src/b.rs".into()],
            ..TaskData::default()
        };
        let err =
            s.finish_task(run, "T-002", "builder-01", &outside, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap_err();
        assert!(matches!(err, StoreError::LeaseOutside { ref files } if files == "src/b.rs"), "{err:?}");
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Running);
        let entries = s.gate_rows(run, 10).await.unwrap();
        assert!(entries.iter().all(|g| g.task_id != "T-002"), "no gate row for the refused finish");
    }

    #[tokio::test]
    async fn finish_task_enforces_the_effective_serial_mode_under_the_legacy_policy() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![leased_task("a", "build", &["docs/**"], &["migrations/**"], &[])])
            .await
            .unwrap()
            .unwrap();
        let claimed = TaskData {
            branch: "task/T-001".into(),
            files: vec!["docs/**".into()],
            exclusive: vec!["migrations/**".into()],
            lease_mode: LeaseMode::Optimistic,
            ..TaskData::default()
        };
        assert!(s.claim_task("T-001", "builder-01", claimed).await.unwrap());
        // A planner/overseer narrows files and releases the exclusive scope while the commit runs.
        s.narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["docs/a.md".into()]), exclusive: Some(vec![]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
        // The stale finish snapshot still carries the wide lease; the stored optimistic row is
        // serial under Legacy, so the merged narrowed lease rejects the outside files.
        let stale = TaskData {
            branch: "task/T-001".into(),
            files: vec!["docs/**".into()],
            exclusive: vec!["migrations/**".into()],
            lease_mode: LeaseMode::Optimistic,
            actual_files: vec!["docs/b.md".into(), "migrations/001.sql".into()],
            ..TaskData::default()
        };
        let err =
            s.finish_task(run, "T-001", "builder-01", &stale, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap_err();
        assert!(matches!(err, StoreError::LeaseOutside { ref files } if files == "docs/b.md, migrations/001.sql"));
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Running);
        assert!(s.gate_rows(run, 10).await.unwrap().is_empty());

        // Under the optimistic policy the same stored row is optimistic and enters the gate.
        let allowed = TaskData { actual_files: vec!["docs/b.md".into()], ..stale.clone() };
        assert_eq!(
            s.finish_task(run, "T-001", "builder-01", &allowed, FinishTo::Gate, LeasePolicy::Optimistic).await.unwrap(),
            FinishOutcome::Done(Vec::new())
        );
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (t.state, t.data.files.clone(), t.data.exclusive.clone(), t.data.lease_mode),
            (TaskState::Gate, vec!["docs/a.md".to_owned()], Vec::new(), LeaseMode::Optimistic)
        );
    }

    #[tokio::test]
    async fn dispatch_task_keeps_a_lease_narrowed_after_the_dispatcher_snapshot() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.add_tasks(run, vec![leased_task("a", "build", &["docs/**"], &[], &[])]).await.unwrap().unwrap();
        s.narrow_lease(
            run,
            "T-001",
            0,
            &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
        // The dispatcher's snapshot still carries the old wide lease and revision.
        let snapshot = TaskData {
            branch: "task/T-001".into(),
            worker: Some("w-1".into()),
            claims: 1,
            files: vec!["docs/**".into()],
            ..TaskData::default()
        };
        assert!(s.dispatch_task("T-001", "builder-01", "w-1", snapshot).await.unwrap());
        let stored = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((stored.data.files.clone(), stored.data.lease_rev), (vec!["docs/a.md".to_owned()], 1));
        assert_eq!(stored.data.claims, 1, "the dispatcher's own fields are written");
    }

    #[tokio::test]
    async fn set_task_base_sha_changes_once_and_preserves_the_rest() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![leased_task("a", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap();
        assert!(s.set_task_base_sha("T-001", "1a2b3c4d5e").await.unwrap());
        assert!(!s.set_task_base_sha("T-001", "1a2b3c4d5e").await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (t.data.base_sha.as_str(), t.data.files.as_slice(), t.data.lease_rev),
            ("1a2b3c4d5e", &["src/**".to_owned()][..], 0)
        );
        assert!(!s.set_task_base_sha("T-404", "abc").await.unwrap());
    }

    #[test]
    fn gate_check_reads_rows_without_the_new_fields_and_round_trips_them() {
        let old: GateCheck = serde_json::from_str(r#"{"name":"unit","state":"pass"}"#).unwrap();
        assert_eq!((old.name.as_str(), old.state.as_str(), old.detail.as_str()), ("unit", "pass", ""));
        assert!(old.shards.is_empty() && !old.cached && old.duration_ms.is_none());
        let text = serde_json::to_string(&old).unwrap();
        assert_eq!(text, r#"{"name":"unit","state":"pass","detail":""}"#, "default new fields are skipped");
        let check = GateCheck {
            name: "unit".into(),
            state: "pass".into(),
            detail: "5 passed".into(),
            cached: true,
            shards: vec![GateCheck {
                name: "unit-1".into(),
                state: "pass".into(),
                duration_ms: Some(12),
                ..GateCheck::default()
            }],
            duration_ms: Some(30),
            ran: "0123456789abcdef".into(),
        };
        let json = serde_json::to_string(&check).unwrap();
        assert_eq!(serde_json::from_str::<GateCheck>(&json).unwrap(), check);
        assert!(json.contains(r#""cached":true"#) && json.contains(r#""duration_ms":30"#));
    }

    #[test]
    fn preflight_is_optional_on_old_task_data_and_round_trips() {
        let old: TaskData = serde_json::from_str(r#"{"done_test":"pytest"}"#).unwrap();
        assert!(old.preflight.is_none());
        let pf = Preflight {
            head: "a".repeat(40),
            base: "b".repeat(40),
            tree: "c".repeat(40),
            state: PreflightState::Failed,
            checks: vec![GateCheck {
                name: "unit".into(),
                state: "fail".into(),
                detail: "bad".into(),
                ..GateCheck::default()
            }],
            detail: "check `unit` failed".into(),
            on_base: vec!["lint".into()],
            at: 42,
        };
        let data = TaskData { preflight: Some(pf.clone()), ..TaskData::default() };
        let text = serde_json::to_string(&data).unwrap();
        let back: TaskData = serde_json::from_str(&text).unwrap();
        assert_eq!(back.preflight, Some(pf));
    }

    #[tokio::test]
    async fn record_preflight_only_updates_the_running_owner() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        let data =
            TaskData { result: Some(serde_json::json!({"summary":"keep"})), send_backs: 2, ..TaskData::default() };
        assert!(s.claim_task("T-001", "builder-01", data).await.unwrap());
        let pf = Preflight {
            state: PreflightState::Failed,
            detail: "check `unit` failed".into(),
            at: 5,
            ..Preflight::default()
        };
        assert!(!s.record_preflight("T-001", "builder-02", &pf).await.unwrap(), "another owner is refused");
        assert!(s.task("T-001").await.unwrap().unwrap().data.preflight.is_none());
        assert!(s.record_preflight("T-001", "builder-01", &pf).await.unwrap());
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(t.data.preflight, Some(pf.clone()));
        assert_eq!(t.data.result, Some(serde_json::json!({"summary":"keep"})), "other fields stay intact");
        assert_eq!(t.data.send_backs, 2);
        s.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
        let later = Preflight { detail: "later".into(), ..pf.clone() };
        assert!(!s.record_preflight("T-001", "builder-01", &later).await.unwrap(), "a task in the gate is not updated");
        assert_eq!(s.task("T-001").await.unwrap().unwrap().data.preflight, Some(pf));
    }

    fn helper_limits() -> HelperLimits {
        HelperLimits { enabled: true, ..HelperLimits::default() }
    }

    fn helper_new(title: &str, files: &[&str]) -> NewTask {
        NewTask {
            key: "ignored".into(),
            cluster: "ignored".into(),
            title: title.into(),
            kind: "research".into(),
            priority: "improve".into(),
            deps: vec!["T-404".into()],
            data: TaskData {
                description: format!("{title} description"),
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                created_by: "builder-01".into(),
                ..TaskData::default()
            },
        }
    }

    async fn running_parent(s: &Store, run: i64, owner: &str, files: &[&str], priority: &str) -> String {
        let mut t = leased_task("parent", "build", files, &[], &[]);
        t.priority = priority.into();
        let id = s.add_tasks(run, vec![t]).await.unwrap().unwrap().remove(0);
        claim(s, &id, owner).await;
        id
    }

    async fn claim(s: &Store, id: &str, owner: &str) {
        let data = s.task(id).await.unwrap().unwrap().data;
        assert!(s.claim_task(id, owner, data).await.unwrap(), "claim {id}");
    }

    #[tokio::test]
    async fn a_helper_is_added_ready_with_parent_depth_priority_and_marker_in_one_write() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "path").await;

        let marker = "exec:builder-01.1.3.1";
        let mut helper = helper_new("Check the API limits", &["docs/**"]);
        helper.data.done_test = String::new();
        let id = s
            .add_helper_task(run, &parent, "builder-01", helper.clone(), helper_limits(), marker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, "T-002");
        let t = s.task("T-002").await.unwrap().unwrap();
        assert_eq!(
            (t.state, t.cluster.as_str(), t.priority.as_str(), t.kind.as_str()),
            (TaskState::Ready, "build", "path", "research")
        );
        assert_eq!(t.data.parent.as_deref(), Some(parent.as_str()));
        assert_eq!(t.data.spawn_depth, 1);
        assert!(t.deps.is_empty(), "caller deps are ignored");
        assert_eq!(t.data.files, ["docs/**"]);
        assert_eq!(t.data.created_by, "builder-01");
        assert_eq!(t.data.description, "Check the API limits description");
        assert_eq!(s.meta(marker).await.unwrap().as_deref(), Some(r#"["T-002"]"#));

        // Replaying the marker returns the same id and adds nothing.
        let again = s.add_helper_task(run, &parent, "builder-01", helper, helper_limits(), marker).await.unwrap();
        assert_eq!(again.unwrap(), "T-002");
        assert_eq!(s.tasks(run).await.unwrap().len(), 2);

        // A done run refuses new helpers (the marker above still replays first).
        s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
        s.set_task_state(&parent, TaskState::Merged, None).await.unwrap();
        assert!(matches!(s.finish_run(run, None, "done").await.unwrap(), crate::RunEnd::Done(_)));
        let refused = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Late", &[]), helper_limits(), "exec:late")
            .await
            .unwrap();
        assert_eq!(refused.unwrap_err(), TaskProblem::RunDone);
    }

    #[tokio::test]
    async fn helper_caps_depth_and_switch_are_enforced_in_the_write() {
        // Switch off.
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let off = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Off", &[]), HelperLimits::default(), "m0")
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&off, TaskProblem::Helper(m) if m.contains("off")), "{off}");

        // max_children_per_task counts every helper row, merged or not.
        let mut lim = helper_limits();
        lim.max_children_per_task = 1;
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("One", &[]), lim, "m1").await.unwrap().unwrap(),
            "T-002"
        );
        s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
        let err = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Two", &[]), lim, "m2")
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("max_children_per_task")), "{err}");

        // max_open_children_per_task: a merged child frees an open slot; a replaced child does not
        // count as open but still counts toward max_children_per_task.
        let (_d2, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let lim = helper_limits();
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("H1", &[]), lim, "a").await.unwrap().unwrap(),
            "T-002"
        );
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("H2", &[]), lim, "b").await.unwrap().unwrap(),
            "T-003"
        );
        let err =
            s.add_helper_task(run, &parent, "builder-01", helper_new("H3", &[]), lim, "c").await.unwrap().unwrap_err();
        assert!(
            matches!(&err, TaskProblem::Helper(m) if m.contains("max_open_children_per_task") && m.contains("T-002 running") || m.contains("T-002 ready")),
            "{err}"
        );
        s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("H3", &[]), lim, "c").await.unwrap().unwrap(),
            "T-004"
        );
        s.set_task_state("T-003", TaskState::Replaced, None).await.unwrap();
        s.set_task_state("T-004", TaskState::Replaced, None).await.unwrap();
        let err =
            s.add_helper_task(run, &parent, "builder-01", helper_new("H4", &[]), lim, "d").await.unwrap().unwrap_err();
        assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("max_children_per_task")), "{err}");

        // max_helper_tasks_per_run.
        let (_d3, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let mut lim = helper_limits();
        lim.max_helper_tasks_per_run = 1;
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("H1", &[]), lim, "r1").await.unwrap().unwrap(),
            "T-002"
        );
        let err =
            s.add_helper_task(run, &parent, "builder-01", helper_new("H2", &[]), lim, "r2").await.unwrap().unwrap_err();
        assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("max_helper_tasks_per_run")), "{err}");

        // Depth: a depth-1 helper cannot spawn with max_helper_depth = 0; with 1 the child is depth 2.
        let (_d4, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let child = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Depth 1", &[]), helper_limits(), "d1")
            .await
            .unwrap()
            .unwrap();
        assert!(s.claim_task(&child, "builder-01", s.task(&child).await.unwrap().unwrap().data).await.unwrap());
        let err = s
            .add_helper_task(run, &child, "builder-01", helper_new("Depth 2 off", &[]), helper_limits(), "d2off")
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&err, TaskProblem::Helper(m) if m.contains("depth 1") && m.contains("max_helper_depth")),
            "{err}"
        );
        let mut lim = helper_limits();
        lim.max_helper_depth = 1;
        let grandchild = s
            .add_helper_task(run, &child, "builder-01", helper_new("Depth 2", &[]), lim, "d2on")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.task(&grandchild).await.unwrap().unwrap().data.spawn_depth, 2);

        // Parent state and ownership: Ready, Gate or another owner is refused.
        let (_d5, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let ready =
            s.add_tasks(run, vec![leased_task("r", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap().remove(0);
        let err = s
            .add_helper_task(run, &ready, "builder-01", helper_new("No", &[]), helper_limits(), "s1")
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("not running under you")), "{err}");
        assert!(s.claim_task(&ready, "builder-01", s.task(&ready).await.unwrap().unwrap().data).await.unwrap());
        let err = s
            .add_helper_task(run, &ready, "builder-02", helper_new("No", &[]), helper_limits(), "s2")
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("not running under you")), "{err}");
        s.set_task_state(&ready, TaskState::Gate, None).await.unwrap();
        let err = s
            .add_helper_task(run, &ready, "builder-01", helper_new("No", &[]), helper_limits(), "s3")
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&err, TaskProblem::Helper(m) if m.contains("not running under you")), "{err}");
    }

    #[tokio::test]
    async fn a_helper_lease_must_be_disjoint_from_ancestors_and_open_siblings() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
        let overlap = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Overlap", &["src/a/x.py"]), helper_limits(), "l1")
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&overlap, TaskProblem::Helper(m) if m.contains(&parent) && m.contains("src/a/**")),
            "{overlap}"
        );
        let sibling = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Disjoint", &["src/b/**"]), helper_limits(), "l2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sibling, "T-002");
        let sibling_overlap = s
            .add_helper_task(
                run,
                &parent,
                "builder-01",
                helper_new("Sibling overlap", &["src/b/c.py"]),
                helper_limits(),
                "l3",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&sibling_overlap, TaskProblem::Helper(m) if m.contains("open helper T-002") && m.contains("src/b/**")),
            "{sibling_overlap}"
        );
        // Research helper with no files declares no lease, so any parent is fine.
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("Notes", &[]), helper_limits(), "l4")
                .await
                .unwrap()
                .unwrap(),
            "T-003"
        );
        // Once the overlapping sibling merged, its files may be reused.
        s.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("Reuse", &["src/b/**"]), helper_limits(), "l5")
                .await
                .unwrap()
                .unwrap(),
            "T-004"
        );

        // Nested: a grandchild must be disjoint from its grandparent too.
        let (_d2, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let top = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
        let mut nested_limits = helper_limits();
        nested_limits.max_helper_depth = 1;
        let mid = s
            .add_helper_task(run, &top, "builder-01", helper_new("Mid", &["src/b/**"]), nested_limits, "n1")
            .await
            .unwrap()
            .unwrap();
        assert!(s.claim_task(&mid, "builder-01", s.task(&mid).await.unwrap().unwrap().data).await.unwrap());
        let nested = s
            .add_helper_task(run, &mid, "builder-01", helper_new("Grandchild", &["src/a/x.py"]), nested_limits, "n2")
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&nested, TaskProblem::Helper(m) if m.contains(&top) && m.contains("src/a/**")), "{nested}");
        // A child disjoint from both ancestors is allowed.
        let good = s
            .add_helper_task(run, &mid, "builder-01", helper_new("Grandchild ok", &["docs/**"]), nested_limits, "n3")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(good, "T-003");

        // P0-01: a non-research parent with empty `files` is the universal any-file lease.
        let (_d3, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let any_parent = running_parent(&s, run, "builder-01", &[], "normal").await;
        let any_err = s
            .add_helper_task(
                run,
                &any_parent,
                "builder-01",
                helper_new("Against any", &["src/a.rs"]),
                helper_limits(),
                "a1",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&any_err, TaskProblem::Helper(m) if m.contains(&any_parent) && m.contains("any file")),
            "{any_err}"
        );
        // An open non-research sibling with empty files (a legacy/build helper row) is any-file
        // and overlaps a child with files.
        let (_d3b, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["docs/**"], "normal").await;
        let sibling_task = leased_task("sib", "build", &[], &[], &[]);
        let mut sibling_data = sibling_task.data;
        sibling_data.parent = Some(parent.clone());
        sibling_data.spawn_depth = 1;
        let sib = s
            .add_tasks(
                run,
                vec![NewTask {
                    key: "sib".into(),
                    cluster: "build".into(),
                    title: "Any sibling".into(),
                    kind: "build".into(),
                    priority: "normal".into(),
                    deps: Vec::new(),
                    data: sibling_data,
                }],
            )
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        let sib_err = s
            .add_helper_task(
                run,
                &parent,
                "builder-01",
                helper_new("Against sibling", &["src/a.rs"]),
                helper_limits(),
                "a2",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&sib_err, TaskProblem::Helper(m) if m.contains(&sib) && m.contains("open helper") && m.contains("any file")),
            "{sib_err}"
        );

        // A read-only research parent accepts a child with files.
        let (_d4, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let research =
            s.add_tasks(run, vec![leased_task("r", "research", &[], &[], &[])]).await.unwrap().unwrap().remove(0);
        assert!(s.claim_task(&research, "builder-01", s.task(&research).await.unwrap().unwrap().data).await.unwrap());
        assert_eq!(
            s.add_helper_task(run, &research, "builder-01", helper_new("Files ok", &["src/**"]), helper_limits(), "r1")
                .await
                .unwrap()
                .unwrap(),
            "T-002"
        );

        // W1 exclusive scopes join the footprint on both sides.
        let (_d5, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = s
            .add_tasks(run, vec![leased_task("p", "build", &["docs/**"], &["migrations/**", "resource:db"], &[])])
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        assert!(s.claim_task(&parent, "builder-01", s.task(&parent).await.unwrap().unwrap().data).await.unwrap());
        let excl = s
            .add_helper_task(
                run,
                &parent,
                "builder-01",
                helper_new("Exclusive overlap", &["migrations/001.sql"]),
                helper_limits(),
                "x1",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&excl, TaskProblem::Helper(m) if m.contains(&parent) && m.contains("migrations/**")),
            "{excl}"
        );
    }

    #[tokio::test]
    async fn a_helper_lease_must_be_disjoint_from_every_other_open_task() {
        // P1-1: two running parents, two helpers and one idle agent. The barrier guard alone
        // cannot see the cross-parent lease cycle, so the store refuses any helper whose lease
        // overlaps another open task of the run.
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        for id in ["builder-01", "builder-02", "builder-03"] {
            s.upsert_agent(agent(id, run)).await.unwrap();
        }
        let p1 = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
        let p2 = running_parent(&s, run, "builder-02", &["src/b/**"], "normal").await;
        s.set_agent_work("builder-01", Some(&p1), None).await.unwrap();
        s.set_agent_work("builder-02", Some(&p2), None).await.unwrap();
        s.set_agent_activity("builder-01", crate::AgentState::Thinking, "").await.unwrap();
        s.set_agent_activity("builder-02", crate::AgentState::Thinking, "").await.unwrap();
        let h1 = s
            .add_helper_task(
                run,
                &p1,
                "builder-01",
                helper_new("Crosses P2", &["src/b/x.py"]),
                helper_limits(),
                "cross1",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&h1, TaskProblem::Helper(m) if m.contains(&p2) && m.contains("open task") && m.contains("src/b/**")),
            "{h1}"
        );
        let h2 = s
            .add_helper_task(
                run,
                &p2,
                "builder-02",
                helper_new("Crosses P1", &["src/a/y.py"]),
                helper_limits(),
                "cross2",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&h2, TaskProblem::Helper(m) if m.contains(&p1) && m.contains("open task") && m.contains("src/a/**")),
            "{h2}"
        );
        // Disjoint helpers are accepted, one per parent, with the third agent idle.
        let good1 = s
            .add_helper_task(run, &p1, "builder-01", helper_new("H1", &["docs/a.md"]), helper_limits(), "cross3")
            .await
            .unwrap()
            .unwrap();
        let good2 = s
            .add_helper_task(run, &p2, "builder-02", helper_new("H2", &["docs/b.md"]), helper_limits(), "cross4")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((good1.as_str(), good2.as_str()), ("T-003", "T-004"));
        // A new helper whose lease overlaps the other parent's open helper is refused too.
        let overlap = s
            .add_helper_task(
                run,
                &p1,
                "builder-01",
                helper_new("Cross parent helper", &["docs/b.md"]),
                helper_limits(),
                "cross5",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&overlap, TaskProblem::Helper(m) if m.contains(&good2) && m.contains("open task")),
            "{overlap}"
        );
        // Even a paused non-parent open task holds its lease footprint for the helper guard.
        s.set_task_state(&p2, TaskState::Paused, None).await.unwrap();
        let paused_refusal = s
            .add_helper_task(
                run,
                &p1,
                "builder-01",
                helper_new("Crosses paused P2", &["src/b/z.py"]),
                helper_limits(),
                "cross6",
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&paused_refusal, TaskProblem::Helper(m) if m.contains(&p2) && m.contains("paused")),
            "{paused_refusal}"
        );
    }

    #[tokio::test]
    async fn helpers_need_another_available_agent_in_the_cluster() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let only = s
            .add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g1")
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&only, TaskProblem::Helper(m) if m.contains("no other agent") && m.contains("only builder-01")),
            "{only}"
        );
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        s.set_agent_hold("builder-02", crate::AgentState::Paused, "held").await.unwrap();
        assert!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g2")
                .await
                .unwrap()
                .is_err()
        );
        s.set_agent_hold("builder-02", crate::AgentState::Stopped, "stopped").await.unwrap();
        assert!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g3")
                .await
                .unwrap()
                .is_err()
        );
        // Another cluster's idle agent does not count.
        s.upsert_agent(crate::NewAgent {
            id: "research-01".into(),
            run_id: run,
            cluster: "study".into(),
            role: "researcher".into(),
        })
        .await
        .unwrap();
        assert!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("No one", &[]), helper_limits(), "g4")
                .await
                .unwrap()
                .is_err()
        );
        // A second non-held agent in the same cluster does.
        s.set_agent_hold("builder-02", crate::AgentState::Idle, "").await.unwrap();
        s.set_agent_activity("builder-02", crate::AgentState::Thinking, "").await.unwrap();
        assert_eq!(
            s.add_helper_task(run, &parent, "builder-01", helper_new("Yes", &[]), helper_limits(), "g5")
                .await
                .unwrap()
                .unwrap(),
            "T-002"
        );

        // P0-02: two running parents with their own open helpers must not both reserve the other
        // agent as a helper slot (the two-parent / two-helper deadlock).
        let (_d2, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let p1 = running_parent(&s, run, "builder-01", &["src/a/**"], "normal").await;
        let p2 = running_parent(&s, run, "builder-02", &["src/b/**"], "normal").await;
        s.set_agent_work("builder-01", Some(&p1), None).await.unwrap();
        s.set_agent_work("builder-02", Some(&p2), None).await.unwrap();
        s.set_agent_activity("builder-01", crate::AgentState::Thinking, "").await.unwrap();
        s.set_agent_activity("builder-02", crate::AgentState::Thinking, "").await.unwrap();
        let h1 = s
            .add_helper_task(run, &p1, "builder-01", helper_new("H1", &[]), helper_limits(), "dead1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h1, "T-003");
        // builder-01's agent is now blocked at its barrier with T-003 open: builder-02 has no slot.
        let dead = s
            .add_helper_task(run, &p2, "builder-02", helper_new("H2", &[]), helper_limits(), "dead2")
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(&dead, TaskProblem::Helper(m) if m.contains("no other agent")), "{dead}");
        s.set_task_state(&h1, TaskState::Merged, None).await.unwrap();
        assert_eq!(
            s.add_helper_task(run, &p2, "builder-02", helper_new("H2", &[]), helper_limits(), "dead2")
                .await
                .unwrap()
                .unwrap(),
            "T-004"
        );
    }

    #[tokio::test]
    async fn finishing_a_parent_with_open_helpers_is_refused_until_they_close() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let child = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "f1")
            .await
            .unwrap()
            .unwrap();
        let done = TaskData::default();
        let blocked =
            s.finish_task(run, &parent, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap();
        assert_eq!(blocked, FinishOutcome::ChildrenOpen(vec![(child.clone(), TaskState::Ready)]));
        assert_eq!(s.task(&parent).await.unwrap().unwrap().state, TaskState::Running, "no write on refusal");
        assert!(s.gate_rows(run, 10).await.unwrap().is_empty());
        // A research helper itself has no children and finishes merged.
        assert!(s.claim_task(&child, "builder-02", s.task(&child).await.unwrap().unwrap().data).await.unwrap());
        let helper_done =
            s.finish_task(run, &child, "builder-02", &done, FinishTo::Merged, LeasePolicy::Legacy).await.unwrap();
        assert_eq!(helper_done, FinishOutcome::Done(Vec::new()));
        let finished =
            s.finish_task(run, &parent, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap();
        assert_eq!(finished, FinishOutcome::Done(Vec::new()));
        assert_eq!(s.task(&parent).await.unwrap().unwrap().state, TaskState::Gate);

        // A Replaced child closes the barrier too.
        let (_d2, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let child = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "f2")
            .await
            .unwrap()
            .unwrap();
        s.set_task_state(&child, TaskState::Replaced, None).await.unwrap();
        assert_eq!(
            s.finish_task(run, &parent, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::Done(Vec::new())
        );

        // Non-parents are unchanged, and a wrong owner is NotYours.
        let (_d3, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        let plain = s
            .add_tasks(run, vec![leased_task("plain", "build", &["src/**"], &[], &[])])
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        assert!(s.claim_task(&plain, "builder-01", s.task(&plain).await.unwrap().unwrap().data).await.unwrap());
        assert_eq!(
            s.finish_task(run, &plain, "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::NotYours
        );
        assert_eq!(
            s.finish_task(run, &plain, "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::Done(Vec::new())
        );

        // The barrier follows the task id across reassign and restart-like release/re-claim.
        let (_d4, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let child = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "f3")
            .await
            .unwrap()
            .unwrap();
        s.set_task_state(&parent, TaskState::Running, Some(Some("builder-02"))).await.unwrap();
        assert_eq!(
            s.finish_task(run, &parent, "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::ChildrenOpen(vec![(child.clone(), TaskState::Ready)])
        );
        let released = s.release_unheld_tasks(run).await.unwrap();
        assert!(released.contains(&parent));
        assert!(s.claim_task(&parent, "builder-02", s.task(&parent).await.unwrap().unwrap().data).await.unwrap());
        assert_eq!(
            s.finish_task(run, &parent, "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::ChildrenOpen(vec![(child, TaskState::Ready)])
        );
    }

    #[tokio::test]
    async fn a_task_with_open_children_cannot_be_replaced() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let child = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "r1")
            .await
            .unwrap()
            .unwrap();
        s.set_task_state(&parent, TaskState::Paused, None).await.unwrap();
        let refused = s
            .add_tasks_with(
                run,
                vec![task("piece", &[])],
                BatchOptions { replaces: Some(parent.clone()), marker: None },
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&refused, TaskProblem::NotReplaceable(id, why) if id == &parent && why.contains(&child) && why.contains("open helper")),
            "{refused}"
        );
        assert_eq!(s.tasks(run).await.unwrap().len(), 2, "a refused split adds nothing");
        s.set_task_state(&child, TaskState::Merged, None).await.unwrap();
        let pieces = s
            .add_tasks_with(
                run,
                vec![task("piece", &[])],
                BatchOptions { replaces: Some(parent.clone()), marker: None },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pieces, ["T-003"]);
        assert_eq!(s.task(&parent).await.unwrap().unwrap().state, TaskState::Replaced);
    }

    #[tokio::test]
    async fn retiring_a_task_frees_its_dependents_and_keeps_the_task_row() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[]), task("b", &["a"]), task("c", &["b"])]).await.unwrap().unwrap();
        let before = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Waiting);
        let retired = s.retire_task(run, "T-001", "  duplicate  ").await.unwrap().unwrap();
        assert_eq!(
            (retired.id.as_str(), retired.state, retired.owner.as_deref()),
            ("T-001", TaskState::Replaced, None)
        );
        assert_eq!(retired.data.done_test, before.data.done_test, "task data is kept");
        assert!(retired.updated_at >= before.updated_at);
        let b = s.task("T-002").await.unwrap().unwrap();
        assert_eq!((b.state, b.deps), (TaskState::Ready, Vec::new()), "the waiting dependent no longer waits");
        let c = s.task("T-003").await.unwrap().unwrap();
        assert_eq!(
            (c.state, c.deps),
            (TaskState::Waiting, vec!["T-002".to_owned()]),
            "transitive dependents still wait"
        );
        assert_eq!(s.tasks(run).await.unwrap().len(), 3, "rows are never deleted");
        let problem = s.retire_check(run, "T-001").await.unwrap().expect("refused");
        assert!(
            matches!(&problem, RetireProblem::NotRetirable(id, why) if id == "T-001" && why == "it is replaced"),
            "{problem}"
        );
    }

    #[tokio::test]
    async fn retiring_a_queued_gate_task_withdraws_the_entry_and_releases_the_claim() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.add_tasks(run, vec![leased_task("a", "build", &["src/**"], &[], &[]), task("b", &["a"])])
            .await
            .unwrap()
            .unwrap();
        let data = TaskData {
            branch: "task/T-001".into(),
            worker: Some("w-1".into()),
            files: vec!["src/**".into()],
            claims: 1,
            ..TaskData::default()
        };
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", data.clone(), LeasePolicy::Legacy).await.unwrap(),
            crate::DispatchOutcome::Claimed
        );
        assert_eq!(
            s.finish_task(run, "T-001", "builder-01", &data, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::Done(Vec::new())
        );
        assert_eq!(s.claim_rows(run).await.unwrap().len(), 1, "the gate holds the claim");
        let gate = s.gate_rows(run, 10).await.unwrap().remove(0);
        assert_eq!((gate.task_id.as_str(), gate.state, gate.done_at), ("T-001", GateState::Queued, None));

        let retired = s.retire_task(run, "T-001", "stale gate task").await.unwrap().unwrap();
        assert_eq!((retired.state, retired.owner), (TaskState::Replaced, None));
        assert_eq!(retired.data.branch, "task/T-001", "task data is kept");
        let gate = s.gate_row(gate.id).await.unwrap().unwrap();
        assert_eq!((gate.state, gate.done_at.is_some()), (GateState::SentBack, true));
        assert!(gate.reason.contains("retired by owner") && gate.reason.contains("stale gate task"), "{}", gate.reason);
        assert!(s.gate_open_entries(run).await.unwrap().is_empty(), "the entry left the open queue");
        assert!(s.gate_waiting_entries(run).await.unwrap().is_empty());
        assert!(s.gate_next(run).await.unwrap().is_none());
        assert!(s.claim_rows(run).await.unwrap().is_empty(), "the active claim is released");
        let b = s.task("T-002").await.unwrap().unwrap();
        assert_eq!((b.state, b.deps), (TaskState::Ready, Vec::new()));
        assert_eq!(s.tasks(run).await.unwrap().len(), 2, "no row is deleted");
    }

    #[tokio::test]
    async fn retiring_a_gate_task_refuses_an_active_attempt_without_changing_it() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        let no = s.gate_attempt_next_no(gate).await.unwrap();
        let attempt = s
            .claim_gate_attempt(gate, no, 0, "w-1", "dir", "gate/T-001", "fp", "", crate::AttemptCarry::default())
            .await
            .unwrap()
            .expect("claimed");
        let before_task = s.task("T-001").await.unwrap().unwrap();
        let before_gate = s.gate_row(gate).await.unwrap().unwrap();
        for state in ["running", "ready", "landing"] {
            if state == "ready" {
                assert!(
                    s.attempt_ready(attempt.id, &[], None, None, None, &crate::AttemptTimings::default())
                        .await
                        .unwrap()
                );
            } else if state == "landing" {
                assert!(s.attempt_landing(attempt.id).await.unwrap());
            }
            let check = s.retire_check(run, "T-001").await.unwrap().expect("refused");
            assert!(
                matches!(&check, RetireProblem::GateActive(id, why) if id == "T-001" && why.contains(state)),
                "{check}"
            );
            let refused = s.retire_task(run, "T-001", "stale").await.unwrap().unwrap_err();
            assert!(
                matches!(&refused, RetireProblem::GateActive(id, why) if id == "T-001" && why.contains(state)),
                "{refused}"
            );
            assert!(refused.to_string().contains("checking it now"), "{refused}");
            let after_task = s.task("T-001").await.unwrap().unwrap();
            assert_eq!((after_task.state, after_task.owner), (before_task.state, before_task.owner.clone()));
            let after_gate = s.gate_row(gate).await.unwrap().unwrap();
            assert_eq!(after_gate.state, before_gate.state);
            assert_eq!(after_gate.reason, before_gate.reason);
            assert_eq!(after_gate.done_at, before_gate.done_at);
        }
        assert_eq!(
            s.gate_attempt(attempt.id).await.unwrap().unwrap().state,
            crate::AttemptState::Landing,
            "the live attempt is not cancelled"
        );
        assert_eq!(s.gate_attempts(gate).await.unwrap().len(), 1, "attempt history stays");
        assert_eq!(s.gate_open_entries(run).await.unwrap().len(), 1);

        // Once the attempt ends, the entry can be withdrawn; history is still kept.
        assert!(s.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        let retired = s.retire_task(run, "T-001", "stale after all").await.unwrap().unwrap();
        assert_eq!(retired.state, TaskState::Replaced);
        let gate = s.gate_row(gate).await.unwrap().unwrap();
        assert_eq!(gate.state, GateState::SentBack);
        assert!(gate.reason.contains("stale after all"), "{}", gate.reason);
        let history = s.gate_attempts(gate.id).await.unwrap();
        assert_eq!(history.len(), 1, "attempt history is never deleted");
        assert_eq!(history[0].state, crate::AttemptState::Superseded);
    }

    #[tokio::test]
    async fn retiring_refuses_unknown_merged_replaced_and_open_helper_parents() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let other = s.current_run("q").await.unwrap().id;
        s.add_tasks(run, vec![task("done", &[]), task("old", &[])]).await.unwrap().unwrap();
        s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
        s.set_task_state("T-002", TaskState::Replaced, None).await.unwrap();
        let merged = s.retire_task(run, "T-001", "stale").await.unwrap().unwrap_err();
        assert_eq!(merged, RetireProblem::NotRetirable("T-001".into(), "it is merged".into()));
        let replaced = s.retire_task(run, "T-002", "stale").await.unwrap().unwrap_err();
        assert_eq!(replaced, RetireProblem::NotRetirable("T-002".into(), "it is replaced".into()));
        let unknown = s.retire_task(run, "T-404", "stale").await.unwrap().unwrap_err();
        assert_eq!(unknown, RetireProblem::NotRetirable("T-404".into(), "it is not a task of this run".into()));
        let elsewhere = s.add_tasks(other, vec![task("ql", &[])]).await.unwrap().unwrap().remove(0);
        let wrong_run = s.retire_task(run, &elsewhere, "stale").await.unwrap().unwrap_err();
        assert_eq!(wrong_run, RetireProblem::NotRetirable(elsewhere.clone(), "it is not a task of this run".into()));
        assert_eq!(
            s.task(&elsewhere).await.unwrap().unwrap().state,
            TaskState::Ready,
            "another run's task is untouched"
        );
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Merged, "refusals write nothing");

        // Open helper children block retirement until they close.
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.upsert_agent(agent("builder-02", run)).await.unwrap();
        let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
        let child = s
            .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "retire-h")
            .await
            .unwrap()
            .unwrap();
        let refused = s.retire_task(run, &parent, "stale").await.unwrap().unwrap_err();
        assert!(
            matches!(&refused, RetireProblem::NotRetirable(id, why) if id == &parent && why.contains(&child) && why.contains("open helper")),
            "{refused}"
        );
        let still = s.task(&parent).await.unwrap().unwrap();
        assert_eq!((still.state, still.owner.as_deref()), (TaskState::Running, Some("builder-01")));
        assert_eq!(s.retire_check(run, &parent).await.unwrap(), Some(refused), "the check matches the write");
        s.set_task_state(&child, TaskState::Merged, None).await.unwrap();
        let retired = s.retire_task(run, &parent, "stale").await.unwrap().unwrap();
        assert_eq!(retired.state, TaskState::Replaced);
    }

    #[tokio::test]
    async fn forcing_retirement_of_a_gate_task_supersedes_a_running_attempt_and_releases_dependents_and_claims() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        s.add_tasks(run, vec![leased_task("a", "build", &["src/**"], &[], &[]), task("b", &["a"])])
            .await
            .unwrap()
            .unwrap();
        let data = TaskData {
            branch: "task/T-001".into(),
            worker: Some("w-1".into()),
            files: vec!["src/**".into()],
            claims: 1,
            ..TaskData::default()
        };
        assert_eq!(
            s.dispatch_task_leased("T-001", "builder-01", "w-1", data.clone(), LeasePolicy::Legacy).await.unwrap(),
            crate::DispatchOutcome::Claimed
        );
        assert_eq!(
            s.finish_task(run, "T-001", "builder-01", &data, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
            FinishOutcome::Done(Vec::new())
        );
        assert_eq!(s.claim_rows(run).await.unwrap().len(), 1, "the gate holds the claim");
        let gate = s.gate_rows(run, 10).await.unwrap().remove(0);
        let no = s.gate_attempt_next_no(gate.id).await.unwrap();
        let attempt = s
            .claim_gate_attempt(
                gate.id,
                no,
                0,
                "w-1",
                "gate-attempts/p/1.0.dir",
                "gate/T-001.1.0.dir",
                "fp",
                "",
                crate::AttemptCarry::default(),
            )
            .await
            .unwrap()
            .expect("claimed");
        assert_eq!(attempt.state, crate::AttemptState::Running);
        s.set_meta(&format!("gate_progress.{}", gate.id), "{}").await.unwrap();
        let before_task = s.task("T-001").await.unwrap().unwrap();
        let before_gate = s.gate_row(gate.id).await.unwrap().unwrap();

        // Without force the live attempt still refuses the retirement and writes nothing.
        assert!(matches!(s.retire_check_with(run, "T-001", false).await.unwrap(), Some(RetireProblem::GateActive(..))));
        let refused = s.retire_task_with(run, "T-001", "stuck audit", false).await.unwrap().unwrap_err();
        assert!(
            matches!(&refused, RetireProblem::GateActive(id, why) if id == "T-001" && why.contains("running")),
            "{refused}"
        );
        assert_eq!(
            (
                s.task("T-001").await.unwrap().unwrap().state,
                s.gate_row(gate.id).await.unwrap().unwrap().state,
                s.gate_attempt(attempt.id).await.unwrap().unwrap().state,
                s.claim_rows(run).await.unwrap().len(),
                s.meta(&format!("gate_progress.{}", gate.id)).await.unwrap().as_deref().map(str::to_owned),
            ),
            (before_task.state, before_gate.state, crate::AttemptState::Running, 1, Some("{}".to_owned()),),
            "the refused forced-off retirement mutates nothing"
        );

        // With force the attempt is allowed; the check passes.
        assert_eq!(s.retire_check_with(run, "T-001", true).await.unwrap(), None);
        let retired = s.retire_task_with(run, "T-001", "stuck audit", true).await.unwrap().unwrap();
        assert_eq!(
            (retired.id.as_str(), retired.state, retired.owner.as_deref()),
            ("T-001", TaskState::Replaced, None)
        );
        assert_eq!(retired.data.branch, "task/T-001", "task data is kept");
        assert!(retired.updated_at >= before_task.updated_at);

        let gate = s.gate_row(gate.id).await.unwrap().unwrap();
        assert_eq!(gate.state, GateState::SentBack);
        assert!(gate.done_at.is_some());
        assert!(gate.reason.contains("retired by owner") && gate.reason.contains("stuck audit"), "{}", gate.reason);
        assert_eq!(s.meta(&format!("gate_progress.{}", gate.id)).await.unwrap(), None);

        let attempt_row = s.gate_attempt(attempt.id).await.unwrap().unwrap();
        assert_eq!(attempt_row.state, crate::AttemptState::Superseded);
        assert_eq!(attempt_row.cause, "retired");
        assert!(
            attempt_row.reason.contains("retired by owner") && attempt_row.reason.contains("stuck audit"),
            "{}",
            attempt_row.reason
        );
        assert!(attempt_row.ended_at.is_some());
        assert!(!attempt_row.dir_clean, "the cleanup still owns the attempt's checkout dir");
        let history = s.gate_attempts(gate.id).await.unwrap();
        assert_eq!(history.len(), 1, "attempt history is never deleted");
        assert_eq!(history[0].id, attempt.id);

        assert!(s.gate_open_entries(run).await.unwrap().is_empty(), "the entry left the open queue");
        assert!(s.gate_waiting_entries(run).await.unwrap().is_empty());
        assert!(s.gate_next(run).await.unwrap().is_none());
        assert!(s.claim_rows(run).await.unwrap().is_empty(), "the active claim is released");
        let b = s.task("T-002").await.unwrap().unwrap();
        assert_eq!((b.state, b.deps), (TaskState::Ready, Vec::new()));
        assert_eq!(s.tasks(run).await.unwrap().len(), 2, "no row is deleted");
        let again = s.retire_check_with(run, "T-001", true).await.unwrap().expect("refused");
        assert!(
            matches!(&again, RetireProblem::NotRetirable(id, why) if id == "T-001" && why == "it is replaced"),
            "{again}"
        );
    }

    #[tokio::test]
    async fn forcing_retirement_supersedes_ready_and_landing_gate_attempts() {
        for state in ["ready", "landing"] {
            let (_d, s) = store().await;
            let run = s.current_run("p").await.unwrap().id;
            s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
            let gate = s.gate_enter(run, "T-001").await.unwrap();
            let no = s.gate_attempt_next_no(gate).await.unwrap();
            let attempt = s
                .claim_gate_attempt(
                    gate,
                    no,
                    0,
                    "w-1",
                    "gate-attempts/p/1.0.dir",
                    "gate/T-001.1.0.dir",
                    "fp",
                    "",
                    crate::AttemptCarry::default(),
                )
                .await
                .unwrap()
                .expect("claimed");
            if state == "ready" {
                assert!(
                    s.attempt_ready(attempt.id, &[], None, None, None, &crate::AttemptTimings::default())
                        .await
                        .unwrap()
                );
            } else {
                assert!(
                    s.attempt_ready(attempt.id, &[], None, None, None, &crate::AttemptTimings::default())
                        .await
                        .unwrap()
                );
                assert!(s.attempt_landing(attempt.id).await.unwrap());
            }
            assert!(
                matches!(
                    s.retire_check_with(run, "T-001", false).await.unwrap(),
                    Some(RetireProblem::GateActive(id, why)) if id == "T-001" && why.contains(state)
                ),
                "{state}"
            );
            assert_eq!(s.retire_check_with(run, "T-001", true).await.unwrap(), None, "{state}");
            let retired = s.retire_task_with(run, "T-001", "stuck", true).await.unwrap().unwrap();
            assert_eq!(retired.state, TaskState::Replaced, "{state}");
            let row = s.gate_row(gate).await.unwrap().unwrap();
            assert_eq!((row.state, row.done_at.is_some()), (GateState::SentBack, true), "{state}");
            let attempt_row = s.gate_attempt(attempt.id).await.unwrap().unwrap();
            assert_eq!(attempt_row.state, crate::AttemptState::Superseded, "{state}");
            assert_eq!(attempt_row.cause, "retired", "{state}");
            assert!(attempt_row.reason.contains("stuck"), "{state}: {}", attempt_row.reason);
            assert!(attempt_row.ended_at.is_some(), "{state}");
            assert!(!attempt_row.dir_clean, "{state}");
            assert_eq!(s.gate_attempts(gate).await.unwrap().len(), 1, "{state}: history kept");
            assert!(s.gate_open_entries(run).await.unwrap().is_empty(), "{state}");
        }
    }

    #[tokio::test]
    async fn migrate_leases_to_optimistic_converts_once_and_leaves_research_terminal_and_explicit_alone() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.upsert_agent(agent("builder-01", run)).await.unwrap();
        let mut optimistic = leased_task("opt", "build", &["src/opt/**"], &[], &[]);
        optimistic.data.lease_mode = LeaseMode::Optimistic;
        optimistic.data.lease_rev = 5;
        let ids = s
            .add_tasks(
                run,
                vec![
                    leased_task("a", "build", &["src/**"], &[], &[]),
                    leased_task("b", "build", &["src/b/**"], &[], &[]),
                    leased_task("r", "research", &["docs/**"], &[], &[]),
                    leased_task("m", "build", &["src/m/**"], &[], &[]),
                    leased_task("p", "build", &["src/p/**"], &[], &[]),
                    optimistic,
                ],
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids, ["T-001", "T-002", "T-003", "T-004", "T-005", "T-006"]);
        let t2 = s.task("T-002").await.unwrap().unwrap().data;
        assert!(s.claim_task("T-002", "builder-01", t2).await.unwrap());
        s.set_task_state("T-004", TaskState::Merged, None).await.unwrap();
        s.set_task_state("T-005", TaskState::Paused, None).await.unwrap();

        let migrated = s.migrate_leases_to_optimistic(run).await.unwrap().expect("first migration runs");
        assert_eq!(migrated, ["T-001", "T-002", "T-005"], "only non-terminal serial build tasks");
        assert_eq!(s.meta(&format!("lease_migration.{run}")).await.unwrap().as_deref(), Some("optimistic"));

        let mode = |t: &TaskData| (t.lease_mode, t.lease_rev);
        let get = |id: &str| {
            let s = s.clone();
            let id = id.to_owned();
            async move { s.task(&id).await.unwrap().unwrap().data }
        };
        let t1 = get("T-001").await;
        assert_eq!(mode(&t1), (LeaseMode::Optimistic, 1), "files become write intent and lease_rev bumps");
        assert_eq!(t1.files, ["src/**"], "files stay untouched");
        let t2 = get("T-002").await;
        assert_eq!(mode(&t2), (LeaseMode::Optimistic, 1));
        let research = get("T-003").await;
        assert_eq!(mode(&research), (LeaseMode::Serial, 0), "research is not migrated");
        let merged = get("T-004").await;
        assert_eq!(mode(&merged), (LeaseMode::Serial, 0), "terminal tasks keep their data");
        let paused = get("T-005").await;
        assert_eq!(mode(&paused), (LeaseMode::Optimistic, 1));
        let explicit = get("T-006").await;
        assert_eq!(mode(&explicit), (LeaseMode::Optimistic, 5), "an already optimistic row keeps its revision");

        // The marker makes the migration one-shot: a task created explicitly serial later is not
        // converted and a retry changes nothing.
        s.add_tasks(run, vec![leased_task("late", "build", &["src/late/**"], &[], &[])]).await.unwrap().unwrap();
        assert_eq!(s.migrate_leases_to_optimistic(run).await.unwrap(), None, "the marker stops a rerun");
        let late = get("T-007").await;
        assert_eq!(mode(&late), (LeaseMode::Serial, 0), "tasks created after the migration keep serial");

        // Another run has its own marker and migrates its own tasks.
        let other = s.current_run("q").await.unwrap().id;
        s.add_tasks(other, vec![leased_task("a", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap();
        let migrated = s.migrate_leases_to_optimistic(other).await.unwrap().expect("second run migrates");
        assert_eq!(migrated.len(), 1);
        assert_ne!(run, other);
    }

    #[test]
    fn legacy_task_data_json_defaults_new_fields_and_round_trips() {
        let old: TaskData = serde_json::from_str(r#"{"files":["src/**"],"done_test":"t"}"#).unwrap();
        assert_eq!(old.files, ["src/**"]);
        assert_eq!(old.reads, Vec::<String>::new());
        assert_eq!(old.exclusive, Vec::<String>::new());
        assert_eq!(old.lease_mode, LeaseMode::Serial);
        assert_eq!(old.actual_files, Vec::<String>::new());
        assert_eq!(old.base_sha, "");
        assert_eq!(old.lease_rev, 0);
        assert_eq!(old.conflict_send_backs, 0);
        assert_eq!(old.send_backs, 0);
        let text = serde_json::to_string(&old).unwrap();
        let back: TaskData = serde_json::from_str(&text).unwrap();
        assert_eq!(back.files, old.files);
        assert_eq!(back.conflict_send_backs, 0);
        let counted = TaskData { send_backs: 3, conflict_send_backs: 2, ..TaskData::default() };
        let back: TaskData = serde_json::from_str(&serde_json::to_string(&counted).unwrap()).unwrap();
        assert_eq!((back.send_backs, back.conflict_send_backs), (3, 2));
    }
}
