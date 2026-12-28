//! Failure classification for gate attempts: typed causes that separate task-code failures from
//! environment/toolchain, baseline-red-main, packet and infrastructure faults, plus conservative
//! checks for a done-test that is a no-op/placeholder or not valid shell. Also what the owner of
//! a failed command gets to read of its output ([`failure_report`]).
//!
//! The classification only changes attribution and budgets: it never lets an attempt merge or
//! skips a check on a passing path.

use super::below;
use andaime_core::ToolOutput;
use andaime_core::failure::{Names, is_passing_line, is_the_runners_word, names_failure};
use serde_json::Value;
use std::fmt::Write as _;

/// A failed command's output up to this many bytes goes to the owner whole.
const REPORT_WHOLE: usize = 4096;
/// The most lines naming a failure a report lists, and their bytes together.
const REPORT_NAMED: usize = 20;
const REPORT_NAMED_BYTES: usize = 1536;
/// The bytes of output a report shows from the first of those lines on, and from the end.
const REPORT_CONTEXT_BYTES: usize = 2048;
/// The bytes of output right before the first of those lines: a script that sums up what it found
/// (`FAIL: unexpected findings above`) names the failure after it has told it.
const REPORT_BEFORE_BYTES: usize = 1536;
const REPORT_TAIL_BYTES: usize = 512;
/// How Python begins to tell where an error came from.
const TRACEBACK: &str = "Traceback (most recent call last):";
/// The most bytes of one line in a report.
const REPORT_LINE_BYTES: usize = 400;

/// The class of a gate failure. Recorded in task data (`gate_failure_class`), in metrics and in
/// gate events so lifecycle recovery can decide whether to send a task back, retry the entry, or
/// repair the task packet/environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailureClass {
    /// A real task-code/test/check/audit failure of the merged tree.
    TaskCode,
    /// A missing command, interpreter, module or other toolchain fault (packet/environment).
    Environment,
    /// The configured project check fails identically on the base main tree.
    BaselineRedMain,
    /// Worker, checkout, merge machinery or other infrastructure fault.
    WorkerInfra,
    /// A merge conflict on the task branch.
    Conflict,
    /// Main moved or the attempt's base is stale.
    StaleBase,
    /// The audit asked for a change (task defect/rework).
    AuditSendBack,
    /// The audit ended without a verdict.
    AuditNoVerdict,
    /// The task packet itself is invalid (for example a placeholder done-test).
    PacketInvalid,
}

impl FailureClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaskCode => "task_code",
            Self::Environment => "environment",
            Self::BaselineRedMain => "baseline_red_main",
            Self::WorkerInfra => "worker_infra",
            Self::Conflict => "conflict",
            Self::StaleBase => "stale_base",
            Self::AuditSendBack => "audit",
            Self::AuditNoVerdict => "audit_no_verdict",
            Self::PacketInvalid => "packet_invalid",
        }
    }

    /// The class of a stored attempt/task cause string.
    #[must_use]
    pub fn from_cause(cause: &str) -> Self {
        match cause {
            "env_command_not_found" | "env_missing_module" | "env_toolchain" => Self::Environment,
            c if c.starts_with("env_") => Self::Environment,
            // Tests that fail with everybody's work are the project's own as much as a red main is.
            "baseline_red_main" | "everybodys_tests" => Self::BaselineRedMain,
            c if c.starts_with("packet_") => Self::PacketInvalid,
            "infra" | "worker_gone" | "worker_fault" | "worker_lost_checkout" | "worker_conflict" => Self::WorkerInfra,
            "conflict" => Self::Conflict,
            "conflict_stale_base_sibling" | "conflict_stale_base_external" => Self::StaleBase,
            c if c.starts_with("main_moved") => Self::StaleBase,
            below::MOVED | below::FAILS => Self::StaleBase,
            "audit" => Self::AuditSendBack,
            "audit_no_verdict" | "audit_unavailable" => Self::AuditNoVerdict,
            _ => Self::TaskCode,
        }
    }

    /// Whether a failure of this class consumes the task's send-back/hold budget. Environment,
    /// baseline, worker-infra and packet faults never charge the task.
    #[must_use]
    pub fn charges_task(self) -> bool {
        matches!(self, Self::TaskCode | Self::Conflict | Self::AuditSendBack)
    }
}

/// The class of a bare cause string.
#[must_use]
pub fn class_of(cause: &str) -> FailureClass {
    FailureClass::from_cause(cause)
}

/// The stable task-data cause string for a send-back.
#[must_use]
pub fn cause_of(outcome: &str) -> &'static str {
    match outcome {
        "env_command_not_found" => "env_command_not_found",
        "env_missing_module" => "env_missing_module",
        "env_toolchain" => "env_toolchain",
        "packet_noop_done_test" => "packet_invalid_noop_done_test",
        "packet_done_test_syntax" => "packet_invalid_done_test_syntax",
        "baseline_red_main" => "baseline_red_main",
        _ => "task_code",
    }
}

/// How a [`failure_report`] begins, and what comes after the lines it lists first.
pub(super) const NAMES: &str = "The lines that name the failure:";
pub(super) const BEFORE: &str = "What came right before the first of them:";

/// An environment/toolchain fault detected from a check's command and output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvFault {
    /// The typed cause stored on the attempt: `env_command_not_found`, `env_missing_module`
    /// or `env_toolchain`.
    pub cause: &'static str,
    /// The first informative line of the output.
    pub detail: String,
}

/// Whether a command was stopped because its time was up.
pub(super) fn ran_out_of_time(out: &ToolOutput) -> bool {
    out.metadata.get("timed_out").and_then(Value::as_bool) == Some(true)
}

/// What programs say that waited in vain, for another program or for the network, in lower case.
const IN_VAIN: [&str; 14] = [
    "timed out",
    "timeoutexpired",
    "timeouterror",
    "timeout exceeded",
    "etimedout",
    "econnreset",
    "eai_again",
    "temporary failure in name resolution",
    "could not resolve host",
    "network is unreachable",
    "connection reset by peer",
    "could not connect to server",
    "max retries exceeded",
    "unexpected eof while reading",
];

/// Whether a command that failed says that it waited in vain for something: then it may be the
/// machine that is slow, or its line.
pub(super) fn waited_in_vain(out: &ToolOutput) -> bool {
    let said = out.content.to_ascii_lowercase();
    IN_VAIN.iter().any(|words| said.contains(words))
}

/// Classifies a failed shell check as an environment/toolchain fault when its output or exit
/// code says the command itself could not run (command not found, missing `-m` module, missing
/// interpreter/executable). Real test failures are left `None`.
#[must_use]
pub fn classify_env_failure(command: &str, out: &ToolOutput) -> Option<EnvFault> {
    let meta = &out.metadata;
    if ran_out_of_time(out) {
        return None;
    }
    let code = meta.get("exit_code").and_then(Value::as_i64);
    let lines: Vec<&str> = out.content.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let first = lines.first().copied().unwrap_or_default();
    let bounded = |line: &str| -> String { line.chars().take(300).collect() };

    // Shell exit 127 is the POSIX "command not found" code: no interpreter or tool exists.
    let not_found = lines.iter().find(|line| is_command_not_found(line)).copied();
    if code == Some(127) || not_found.is_some() {
        return Some(EnvFault { cause: "env_command_not_found", detail: bounded(not_found.unwrap_or(first)) });
    }

    // `python3 -m <module>` with `No module named <module>` means the runner/module is missing.
    if let Some(module) = python_dash_m_module(command)
        && let Some(line) = lines.iter().find(|line| missing_module_line(line, &module))
    {
        return Some(EnvFault { cause: "env_missing_module", detail: bounded(line) });
    }

    // Other interpreter/toolchain-level failures: a missing executable the shell could not exec,
    // a non-executable file or an exec-format error.
    if let Some(line) = lines.iter().find(|line| is_shell_toolchain_line(line, code)) {
        return Some(EnvFault { cause: "env_toolchain", detail: bounded(line) });
    }
    None
}

/// Whether a line looks like the shell's "command not found" / "not found" message (bash, dash,
/// POSIX sh, Windows cmd), rather than a test asserting on that text.
/// Whether `command` could not run at all, such as for want of a program. A check that names the tests that failed ran,
/// whatever one of them missed.
///
/// Seen live: one test of a thousand did not find its compiler for a moment. So nobody ran the rest again, nobody knew
/// what had failed, and the group waited for another main, the repair of that main among them.
pub(super) fn could_not_run(command: &str, out: &ToolOutput) -> bool {
    classify_env_failure(command, out).is_some() && super::chance::seen(out).is_empty()
}

fn is_command_not_found(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("is not recognized as an internal or external command") {
        return true;
    }
    if lower.contains("command not found") {
        return lower.starts_with("bash:")
            || lower.starts_with("sh:")
            || lower.starts_with("/bin/")
            || lower.starts_with("/usr/bin/")
            || lower.contains(": line ")
            || lower.contains("command not found:");
    }
    // dash: `sh: 1: pytest: not found`
    if lower.ends_with(": not found") {
        return lower.starts_with("sh:")
            || lower.starts_with("/bin/sh:")
            || lower.starts_with("bash:")
            || lower.starts_with("/bin/bash:")
            || lower.contains(": line ");
    }
    false
}

/// The `-m <module>` argument of a python invocation, if any.
fn python_dash_m_module(command: &str) -> Option<String> {
    let tokens: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '"' | '\'' | '(' | ')'))
        .filter(|t| !t.is_empty())
        .collect();
    let python = tokens.iter().any(|t| {
        let base = t.rsplit(['/', '\\']).next().unwrap_or(t).to_ascii_lowercase();
        base == "python" || base == "python3" || base == "py" || base.starts_with("python3.")
    });
    if !python {
        return None;
    }
    let valid_module =
        |m: &str| !m.is_empty() && m.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'));
    for (i, token) in tokens.iter().enumerate() {
        if *token == "-m" {
            let next = tokens.get(i + 1).copied().unwrap_or_default();
            if valid_module(next) {
                return Some(next.to_owned());
            }
        } else if let Some(rest) = token.strip_prefix("-m")
            && valid_module(rest)
        {
            return Some(rest.to_owned());
        }
    }
    None
}

fn missing_module_line(line: &str, module: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if !lower.contains("no module named") {
        return false;
    }
    let module = module.to_ascii_lowercase();
    lower.contains(&format!("no module named '{module}'"))
        || lower.contains(&format!("no module named \"{module}\""))
        || lower.contains(&format!("no module named {module}"))
}

fn is_shell_toolchain_line(line: &str, code: Option<i64>) -> bool {
    let lower = line.to_ascii_lowercase();
    (lower.starts_with("env:") && lower.contains("no such file or directory"))
        || lower.contains("cannot execute binary file")
        || lower.contains("exec format error")
        || (code == Some(126) && lower.contains("permission denied"))
}

/// What the owner of a failed command gets of its output: a short one whole; of a long one the
/// lines that name a failure, what came right before the first of them, the output from there on,
/// and the end, each cut to a bound. A script that goes on after a failure buries it under the lines of everything that
/// passed after it, so those lines are left out, and git's hints, and the end alone is never trusted to show it.
/// Tests that pass print tracebacks too, so what a runner says of a failed test comes before them.
#[must_use]
pub(super) fn failure_report(output: &str) -> String {
    let output = output.trim_end();
    if output.len() <= REPORT_WHOLE {
        return output.to_owned();
    }
    let says_something = |l: &&str| !l.trim().is_empty() && !is_passing_line(l) && !l.starts_with("hint:");
    let lines: Vec<&str> = output.lines().filter(says_something).collect();
    let named: Vec<(usize, Names)> =
        lines.iter().enumerate().filter_map(|(i, l)| names_failure(l).map(|n| (i, n))).collect();
    let plain = || named.iter().filter(|(_, n)| *n == Names::Failure).map(|(i, _)| *i);
    let errors = || named.iter().filter(|(_, n)| *n == Names::Error).map(|(i, _)| *i);
    // `FAILED (failures=1)` counts what was told above it.
    let told = named
        .iter()
        .map(|(i, _)| *i)
        .find(|i| lines.get(*i).is_some_and(|l| is_the_runners_word(l) && !l.trim_start().starts_with("FAILED (")));
    let Some(first) = told.or_else(|| plain().chain(errors()).next()) else {
        // Nothing names a failure: the end is the best there is.
        let rest = if lines.is_empty() { output.to_owned() } else { lines.join("\n") };
        return super::attempt::tail(&rest, REPORT_WHOLE);
    };
    let line = |i: usize| clip(lines.get(i).copied().unwrap_or_default().trim_end(), REPORT_LINE_BYTES);

    // The first line of a traceback says nothing by itself: it is listed only where there is nothing else.
    let bare = |i: &usize| lines.get(*i).is_some_and(|l| l.trim() == TRACEBACK);
    let all_bare = named.iter().all(|(i, _)| bare(i));
    let mut listed: Vec<usize> = Vec::new();
    let mut bytes = 0;
    let from_first_on = plain().filter(|i| *i >= first).chain(plain().filter(|i| *i < first));
    for i in from_first_on.chain(errors()).filter(|i| all_bare || !bare(i)).take(REPORT_NAMED) {
        bytes += line(i).len() + 1;
        if bytes > REPORT_NAMED_BYTES {
            break;
        }
        listed.push(i);
    }
    listed.sort_unstable_by_key(|i| (*i < first, *i));
    let mut report = format!("{NAMES}\n");
    for i in &listed {
        report.push_str(line(*i));
        report.push('\n');
    }
    if named.len() > listed.len() {
        let _ = writeln!(report, "[… and {} more like these]", named.len() - listed.len());
    }

    let mut from = first;
    let mut bytes = 0;
    while from > 0 {
        bytes += line(from - 1).len() + 1;
        if bytes > REPORT_BEFORE_BYTES {
            break;
        }
        from -= 1;
    }
    if from < first {
        report.push('\n');
        report.push_str(BEFORE);
        report.push('\n');
        for i in from..first {
            report.push_str(line(i));
            report.push('\n');
        }
    }

    report.push_str("\nThe output from the first of them on, without the lines that passed:\n");
    let mut next = first;
    let mut bytes = 0;
    while next < lines.len() {
        bytes += line(next).len() + 1;
        if bytes > REPORT_CONTEXT_BYTES {
            break;
        }
        report.push_str(line(next));
        report.push('\n');
        next += 1;
    }

    let mut end = lines.len();
    let mut bytes = 0;
    while end > next {
        bytes += line(end - 1).len() + 1;
        if bytes > REPORT_TAIL_BYTES {
            break;
        }
        end -= 1;
    }
    if end < lines.len() {
        report.push_str("\nThe end of the output:\n");
        for i in end..lines.len() {
            report.push_str(line(i));
            report.push('\n');
        }
    }
    report.truncate(report.trim_end().len());
    report
}

/// The first line of `output` that names a failure, if any does: a runner's word before what a test printed.
#[must_use]
pub(super) fn first_failing_line(output: &str) -> Option<&str> {
    let first = |tells: &dyn Fn(&str) -> bool| output.lines().map(str::trim).find(|l| !is_passing_line(l) && tells(l));
    first(&|l| names_failure(l).is_some() && is_the_runners_word(l) && !l.starts_with("FAILED ("))
        .or_else(|| first(&|l| names_failure(l) == Some(Names::Failure)))
        .or_else(|| first(&|l| names_failure(l) == Some(Names::Error)))
}

/// How a failed command ended, for the sentence that names it.
#[must_use]
pub(super) fn how_it_ended(out: &ToolOutput) -> String {
    let meta = &out.metadata;
    if ran_out_of_time(out) {
        return "it timed out".to_owned();
    }
    match (meta.get("exit_code").and_then(Value::as_i64), meta.get("signal").and_then(Value::as_i64)) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(signal)) => format!("killed by signal {signal}"),
        (None, None) => "no exit code".to_owned(),
    }
}

/// The start of `text`, at most `max` bytes, on a character boundary.
pub(super) fn clip(text: &str, max: usize) -> &str {
    let mut at = max.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    text.get(..at).unwrap_or_default()
}

/// Why `command` is not valid shell, when that is certain from its text: a quote or a backtick
/// that never closes. Such a command can never run, whatever the task's code does. Follows the
/// shell's nesting of quotes and substitutions, and stays silent on a command with a here-document,
/// whose body has rules of its own: what this misses, the shell says ([`shell_syntax_fault`]).
#[must_use]
pub(super) fn unclosed_shell_quote(command: &str) -> Option<&'static str> {
    #[derive(PartialEq, Eq)]
    enum In {
        Double,
        Backtick,
        Paren,
    }
    if command.contains("<<") {
        return None;
    }
    let mut stack: Vec<In> = Vec::new();
    let mut chars = command.chars().peekable();
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        let quoted = stack.last() == Some(&In::Double);
        match c {
            '\\' => {
                chars.next();
            }
            '`' => match stack.iter().rposition(|open| *open == In::Backtick) {
                Some(open) => stack.truncate(open),
                None => stack.push(In::Backtick),
            },
            '"' if quoted => {
                stack.pop();
            }
            '"' => stack.push(In::Double),
            '\'' if !quoted => {
                // `$'…'` knows backslash escapes; a plain single quote does not.
                let escapes = previous == '$';
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some('\\') if escapes => {
                            chars.next();
                        }
                        Some(_) => {}
                        None => return Some("a single quote never closes"),
                    }
                }
            }
            '(' if !quoted || previous == '$' => stack.push(In::Paren),
            ')' if stack.last() == Some(&In::Paren) => {
                stack.pop();
            }
            '#' if !quoted && (previous.is_whitespace() || matches!(previous, ';' | '&' | '|' | '(')) => {
                while chars.next_if(|c| *c != '\n').is_some() {}
            }
            _ => {}
        }
        previous = c;
    }
    if stack.contains(&In::Backtick) {
        return Some("a backtick never closes");
    }
    stack.contains(&In::Double).then_some("a double quote never closes")
}

/// The shell's own words when it could not parse the command it was given (`bash -c`), as
/// opposed to a script the command ran, whose messages name that script.
#[must_use]
pub(super) fn shell_syntax_fault(out: &ToolOutput) -> Option<String> {
    let code = out.metadata.get("exit_code").and_then(Value::as_i64)?;
    if code == 0 {
        return None;
    }
    let line = out.content.lines().map(str::trim).find(|line| {
        let bash = line.starts_with("/bin/bash: -c:") || line.starts_with("/bin/sh: -c:");
        let dash = line.strip_prefix("/bin/sh: ").is_some_and(|rest| {
            rest.split_once(": ").is_some_and(|(n, why)| n.parse::<u32>().is_ok() && why.starts_with("Syntax error"))
        });
        dash || (bash && (line.contains("syntax error") || line.contains("unexpected EOF")))
    })?;
    Some(clip(line, REPORT_LINE_BYTES).to_owned())
}

/// Python's own words when it could not parse the code `command` gives it with `-c`, as opposed to
/// a file the code loads, whose messages name that file, or to code that ran and then failed.
#[must_use]
pub(super) fn python_syntax_fault(command: &str, out: &ToolOutput) -> Option<String> {
    let code = out.metadata.get("exit_code").and_then(Value::as_i64)?;
    if code == 0 || python_dash_c_code(command).is_none() {
        return None;
    }
    let mut lines = out.content.lines().map(str::trim).skip_while(|line| line.is_empty());
    if !lines.next()?.starts_with("File \"<string>\", line ") {
        return None;
    }
    let says = lines.find(|l| ["SyntaxError:", "IndentationError:", "TabError:"].iter().any(|e| l.starts_with(e)))?;
    Some(format!("Python says {}", clip(says, REPORT_LINE_BYTES)))
}

/// Why `command` can never run, when that is certain from its text: the shell cannot read it, or
/// Python the code it is given.
#[must_use]
pub(super) fn unreadable_done_test(command: &str) -> Option<String> {
    if let Some(why) = unclosed_shell_quote(command) {
        return Some(why.to_owned());
    }
    let word = andaime_store::python_misplaced_block(&python_dash_c_code(command)?)?;
    Some(format!("Python takes no `{word}` after a `;` or `:` on one line"))
}

/// Whether a task done-test command is a placeholder/no-op that proves nothing: a trivial shell
/// command (`true`, `:`, `echo`, `printf`), or a `python -c` one-liner that always exits 0
/// without running a test. Conservative: real smoke tests (`import ...`), assertions, unittest
/// and pytest invocations are never flagged.
#[must_use]
pub fn noop_done_test(command: &str) -> Option<&'static str> {
    let cmd = command.trim();
    if cmd.is_empty() {
        return Some("the done-test is empty");
    }
    if let Some(code) = python_dash_c_code(cmd)
        && is_noop_python_code(&code)
    {
        return Some("the done-test is a placeholder that always exits 0 without running a test");
    }
    let parts = split_shell_commands(cmd);
    if !parts.is_empty() && parts.iter().all(|part| is_trivial_command(part)) {
        return Some("the done-test runs no test (only a trivial command)");
    }
    None
}

/// Splits a shell command into top-level simple commands on `;`, `&&`, `||` and newlines,
/// respecting simple single/double quoting.
fn split_shell_commands(command: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = command.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            current.push(ch);
            if ch == q && !current.ends_with('\\') {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                current.push(ch);
            }
            ';' | '\n' => {
                parts.push(std::mem::take(&mut current));
            }
            '&' | '|' => {
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    parts.push(current);
    parts.into_iter().map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect()
}

fn is_trivial_command(part: &str) -> bool {
    let trimmed = part.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.contains('|') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == ":" || lower == "true" || lower.starts_with("true ") || lower == "exit 0" || lower == "exit" {
        return true;
    }
    if lower.starts_with("echo ") || lower.starts_with("echo\t") || lower == "echo" {
        return true;
    }
    if lower.starts_with("printf ") || lower.starts_with("printf\t") || lower == "printf" {
        return true;
    }
    false
}

/// The code argument of a `python -c '<code>'` invocation, if the command has one.
fn python_dash_c_code(command: &str) -> Option<String> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        let base = token.rsplit(['/', '\\']).next().unwrap_or(token).to_ascii_lowercase();
        if base != "python" && base != "python3" && base != "py" && !base.starts_with("python3.") {
            continue;
        }
        let mut j = i + 1;
        while let Some(t) = tokens.get(j).copied() {
            if t == "-c" {
                let rest = command.split_once(t).map(|(_, r)| r)?;
                return quoted_arg(rest.trim_start());
            }
            if !t.starts_with('-') {
                break;
            }
            j += 1;
        }
        return None;
    }
    None
}

fn quoted_arg(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let first = chars.next()?;
    if first != '\'' && first != '"' {
        return Some(text.split_whitespace().next()?.to_owned());
    }
    let mut out = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            out.push(ch);
            continue;
        }
        if ch == first {
            return Some(out);
        }
        out.push(ch);
    }
    Some(out)
}

/// Whether a python `-c` snippet is just a placeholder: `pass`, only `print`/writes, an
/// unconditional `sys.exit(0)`/`exit(0)`, or `exit(0 if '<literal>' else 1)`.
fn is_noop_python_code(code: &str) -> bool {
    let cleaned = strip_python_strings(&strip_python_comments(code));
    let lower = cleaned.to_ascii_lowercase();
    let compact: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() || compact == "pass" {
        return true;
    }
    if compact.contains("assert")
        || compact.contains("unittest")
        || compact.contains("pytest")
        || compact.contains("def test")
        || compact.contains("raise ")
    {
        return false;
    }
    // `sys.exit(0)` / `exit(0)` anywhere.
    if compact.contains("sys.exit(0)") || compact.contains("exit(0)") {
        return true;
    }
    // `sys.exit(0 if <constant> else 1)`: flag only when the condition is a non-empty string
    // literal or `True`/a nonzero number, never a variable/expression check.
    for call in ["sys.exit(", "exit("] {
        if let Some((_, after)) = compact.split_once(call) {
            let Some((arg, _)) = after.split_once(')') else { continue };
            let arg = arg.trim();
            if let Some(cond) = arg.strip_prefix("0 if ").and_then(|r| r.strip_suffix(" else 1")) {
                let cond = cond.trim();
                // String literals were replaced by `'s'`/`"s"` (non-empty) or `''`/`""` (empty).
                if cond == "true"
                    || cond.parse::<i64>().is_ok_and(|n| n != 0)
                    || matches!(cond, "''" | "\"\"" | "'s'" | "\"s\"")
                {
                    return true;
                }
            }
            if arg == "0" {
                return true;
            }
        }
    }
    // Only `pass`, `print(...)` and `sys.stdout.write(...)` statements.
    let mut only_trivial = true;
    for stmt in compact.split(';') {
        let s = stmt.trim();
        if s.is_empty() || s == "pass" || s == "import sys" || s == "import os" {
            continue;
        }
        if s.starts_with("print(") || s.starts_with("sys.stdout.write(") || s.starts_with("sys.stderr.write(") {
            continue;
        }
        if s.starts_with("sys.exit(0)") || s.starts_with("exit(0)") {
            continue;
        }
        only_trivial = false;
        break;
    }
    only_trivial
}

/// Replaces string literal contents with a placeholder so a constant string condition is
/// distinguishable from an expression.
fn strip_python_strings(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\'' && ch != '"' {
            out.push(ch);
            continue;
        }
        let quote = ch;
        out.push(quote);
        let mut escaped = false;
        let mut content = String::new();
        for c in chars.by_ref() {
            if escaped {
                content.push(c);
                escaped = false;
                continue;
            }
            if c == '\\' {
                escaped = true;
                continue;
            }
            if c == quote {
                break;
            }
            content.push(c);
        }
        if !content.is_empty() {
            out.push('S');
        }
        out.push(quote);
    }
    out
}

fn strip_python_comments(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for line in code.lines() {
        let mut quote: Option<char> = None;
        for ch in line.chars() {
            if let Some(q) = quote {
                out.push(ch);
                if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    out.push(ch);
                }
                '#' => break,
                _ => out.push(ch),
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn out(content: &str, exit: i64) -> ToolOutput {
        ToolOutput::ok(content).with_metadata(json!({"exit_code": exit}))
    }

    #[test]
    fn command_not_found_and_missing_modules_are_environment_faults() {
        let bare_python = out("/bin/bash: line 1: python: command not found\n[exit code: 127]", 127);
        let fault = classify_env_failure("python -m unittest tests.test_a", &bare_python).unwrap();
        assert_eq!(fault.cause, "env_command_not_found");
        assert!(fault.detail.contains("python"));

        let missing_pytest = out("/usr/bin/python3: No module named pytest\n[exit code: 1]", 1);
        let fault = classify_env_failure("python3 -m pytest tests/test_a.py", &missing_pytest).unwrap();
        assert_eq!(fault.cause, "env_missing_module");

        let missing_bare_pytest = out("sh: 1: pytest: not found\n[exit code: 127]", 127);
        let fault = classify_env_failure("pytest -q", &missing_bare_pytest).unwrap();
        assert_eq!(fault.cause, "env_command_not_found");

        let missing_binary = out("env: python3: No such file or directory", 1);
        assert_eq!(classify_env_failure("python3 -m unittest", &missing_binary).unwrap().cause, "env_toolchain");
    }

    #[test]
    fn a_check_that_names_what_failed_could_run() {
        let missing = "sh: 1: tsc: not found";
        assert!(could_not_run("./ci.sh", &out(&format!("{missing}\n[exit code: 127]"), 127)));
        let named = format!("PASS: tests/test_a.py\nFAIL: tests/test_panel.py (exit 1)\n  {missing}\n[exit code: 1]");
        assert!(!could_not_run("./ci.sh", &out(&named, 1)));
    }

    #[test]
    fn real_test_failures_are_not_environment_faults() {
        let failed =
            out("AssertionError: 'command not found' != 'ok'\nFAILED tests/test_a.py::test_x\n[exit code: 1]", 1);
        assert_eq!(classify_env_failure("python3 -m unittest tests.test_a", &failed), None);
        let module_err = out("ModuleNotFoundError: No module named 'myapp'\n[exit code: 1]", 1);
        assert_eq!(
            classify_env_failure("python3 -m unittest tests.test_app", &module_err),
            None,
            "a test importing a missing app module is not the runner module missing"
        );
        let pytest_module = out("No module named 'myapp'\n[exit code: 1]", 1);
        assert_eq!(classify_env_failure("python3 -m pytest tests/test_app.py", &pytest_module), None);
    }

    /// A test script that goes on after a failure: the failing test is far from the end, under
    /// hundreds of tests that passed after it.
    #[test]
    fn a_report_names_the_failing_test_that_passing_ones_bury() {
        let mut log: Vec<String> = (0..200).map(|i| format!("ok {i} - lint rule {i}")).collect();
        log.push("FAIL: tests/test_tokens.sh: expected 3 tokens, got 2".into());
        log.push("  at line 41 of tests/test_tokens.sh".into());
        log.extend((200..900).map(|i| format!("PASS: tests/test_case_{i}.sh")));
        log.push("1 of 901 tests failed".into());
        log.push("[exit code: 1]".into());
        let log = log.join("\n");
        let report = failure_report(&log);
        assert!(report.contains("tests/test_tokens.sh: expected 3 tokens, got 2"), "{report}");
        assert!(report.contains("at line 41"), "what follows the failure is kept: {report}");
        assert!(report.contains("[exit code: 1]"), "and the end: {report}");
        assert!(!report.contains("test_case_500"), "what passed is left out: {report}");
        assert!(report.len() < 6000, "{} bytes", report.len());
        assert_eq!(first_failing_line(&log), Some("FAIL: tests/test_tokens.sh: expected 3 tokens, got 2"));
    }

    /// A check that lists what it found and then sums it up: only the sum names a failure, and
    /// it was all the builder got.
    #[test]
    fn a_report_shows_what_the_failing_line_sums_up() {
        let mut log: Vec<String> = (0..400).map(|i| format!("PASS: page {i} looks as it should")).collect();
        log.extend((0..60).map(|i| format!("  looking at /en/guides/{i}/")));
        log.push("  /en/pricing/ at 375 px: the page scrolls sideways, 41 px past its 375 px".into());
        log.push("FAIL: visual checks (unexpected findings above)".into());
        log.push("[exit code: 1]".into());
        let report = failure_report(&log.join("\n"));
        assert!(report.contains("/en/pricing/ at 375 px: the page scrolls sideways"), "{report}");
        assert!(!report.contains("page 399 looks"), "what passed is left out: {report}");
        assert!(report.len() < 6000, "{} bytes", report.len());
    }

    /// Tests that passed left tracebacks of their threads, and a worker had cut out that they passed: the report
    /// began with those, twice, and the builder read on where nothing was wrong.
    #[test]
    fn a_report_begins_with_the_failed_test_and_not_with_what_others_printed() {
        let mut log: Vec<String> = Vec::new();
        for i in 0..40 {
            log.push("Traceback (most recent call last):".into());
            log.push(format!("  File \"/work/core/jobs.py\", line {i}, in claim"));
            log.push("sqlite3.OperationalError: cannot commit - no transaction is active".into());
        }
        log.push("FAIL: tests/test_reuse.py (exit 1)".into());
        log.push("  FAIL: test_cold_lane (tests.test_reuse.Reuse.test_cold_lane)".into());
        log.push("  Traceback (most recent call last):".into());
        log.push("  AssertionError: 0 not greater than or equal to 1 : it must build once".into());
        log.push("  FAILED (failures=1)".into());
        let report = failure_report(&log.join("\n"));
        let (names, rest) = report.split_once(BEFORE).unwrap();
        assert!(names.starts_with("The lines that name the failure:\nFAIL: tests/test_reuse.py (exit 1)\n"), "{names}");
        assert!(names.contains("it must build once"), "{names}");
        let (before, on) = rest.split_once("The output from the first of them on").unwrap();
        assert!(before.contains("cannot commit"), "for runners that name a test after its output: {before}");
        assert!(on.contains("FAIL: test_cold_lane") && !on.contains("cannot commit"), "{on}");
        assert_eq!(first_failing_line(&log.join("\n")), Some("FAIL: tests/test_reuse.py (exit 1)"));
        assert!(!names.lines().any(|l| l.trim() == TRACEBACK), "{names}");
    }

    /// Where a runner has only a sum at the end, the first story is told, as unittest's errors are.
    #[test]
    fn a_report_begins_with_the_first_story_when_only_a_sum_names_it() {
        let mut log = vec!["ERROR: test_a (tests.test_a.A.test_a)".to_owned(), TRACEBACK.into()];
        log.extend((0..300).map(|i| format!("  File \"/work/a.py\", line {i}, in a")));
        log.push("ModuleNotFoundError: No module named 'b'".into());
        log.push("FAILED (errors=1)".into());
        let report = failure_report(&log.join("\n"));
        assert!(report.starts_with("The lines that name the failure:\nERROR: test_a"), "{report}");
        let (_, on) = report.split_once("The output from the first of them on").unwrap();
        assert!(on.contains("line 3, in a") && on.contains("No module named 'b'"), "{on}");
    }

    #[test]
    fn a_report_is_whole_when_short_and_bounded_whatever_the_output() {
        assert_eq!(failure_report("boom\n[exit code: 2]\n"), "boom\n[exit code: 2]");
        let silent = failure_report(&"nothing to see here\n".repeat(2000));
        assert!(silent.len() <= REPORT_WHOLE + 16, "{} bytes", silent.len());
        let one_line = failure_report(&format!("error: {}", "é".repeat(100_000)));
        assert!(one_line.starts_with("The lines that name the failure:\nerror: é"), "{one_line}");
        assert!(one_line.len() < 6000, "{} bytes", one_line.len());
        let many = failure_report(&"FAILED tests/test_a.py::test_x - assert 1 == 2\n".repeat(5000));
        assert!(many.contains("more like these") && many.len() < 6000, "{} bytes", many.len());
        // A count of nothing failed names no failure.
        assert_eq!(first_failing_line("FAILED: 0\n0 failed\nall good"), None);
        assert_eq!(first_failing_line("error: could not compile\ntest a ... FAILED"), Some("test a ... FAILED"));
    }

    #[test]
    fn a_failure_says_how_the_command_ended() {
        assert_eq!(how_it_ended(&out("x", 101)), "exit code 101");
        let ended = |meta| how_it_ended(&ToolOutput::ok("x").with_metadata(meta));
        assert_eq!(ended(json!({"exit_code": null, "timed_out": true})), "it timed out");
        assert_eq!(ended(json!({"exit_code": null, "signal": 9})), "killed by signal 9");
        assert_eq!(ended(json!({})), "no exit code");
    }

    #[test]
    fn a_done_test_with_an_open_quote_is_not_shell_and_everything_else_is_left_to_the_shell() {
        for bad in
            ["python3 -c 'print(1)", "python3 -c \"print(1)", "echo `date", "sh -c \"echo $(cat 'a)\"", "echo 'it''s"]
        {
            assert!(unclosed_shell_quote(bad).is_some(), "{bad}");
        }
        for good in [
            "sh ./ci.sh",
            "python3 -c 'import sys; sys.exit(\"a\" != \"b\")'",
            "python3 -c \"print('it')\"",
            "echo it\\'s",
            "echo \"$(cat \"a b\")\"",
            "echo \"it's\"",
            "echo $'it\\'s'",
            "test -f a # it's a comment",
            "echo a#'b'",
            "python3 - <<'EOF'\nprint(\"it's\")\nEOF",
            "echo `echo \"a\"`",
        ] {
            assert_eq!(unclosed_shell_quote(good), None, "{good}");
        }
    }

    #[test]
    fn only_the_shell_that_runs_the_command_can_call_it_invalid() {
        let bash = out("/bin/bash: -c: line 1: unexpected EOF while looking for matching `''\n[exit code: 2]", 2);
        assert!(shell_syntax_fault(&bash).is_some_and(|line| line.contains("unexpected EOF")));
        let dash = out("/bin/sh: 1: Syntax error: end of file unexpected (expecting \"fi\")\n[exit code: 2]", 2);
        assert!(shell_syntax_fault(&dash).is_some());
        // A script of the task that does not parse is the task's own fault.
        assert_eq!(shell_syntax_fault(&out("./ci.sh: line 3: syntax error near unexpected token", 2)), None);
        assert_eq!(shell_syntax_fault(&out("/bin/sh: 1: Syntax error: x", 0)), None, "it passed");
    }

    #[test]
    fn only_the_python_that_reads_the_command_can_call_it_invalid() {
        let bad = "python3 -c \"import a; time.sleep(2); try: a.f() finally: a.stop()\"";
        assert!(unreadable_done_test(bad).is_some_and(|why| why.contains("`try`")));
        assert_eq!(unreadable_done_test("python3 -c \"import a; assert a.f()\""), None);
        assert!(unreadable_done_test("python3 -c 'print(1)").is_some_and(|why| why.contains("single quote")));

        let said = "  File \"<string>\", line 1\n    import a; try: a.f()\n              ^^^\nSyntaxError: invalid syntax\n[exit code: 1]";
        assert_eq!(python_syntax_fault(bad, &out(said, 1)).as_deref(), Some("Python says SyntaxError: invalid syntax"));
        assert_eq!(python_syntax_fault(bad, &out(said, 0)), None, "it passed");
        assert_eq!(python_syntax_fault("python3 -m unittest", &out(said, 1)), None, "the code is not the packet's");
        // A module of the task that does not parse is the task's own fault.
        let theirs = "Traceback (most recent call last):\n  File \"<string>\", line 1, in <module>\n  File \"/w/a.py\", line 3\n    def\n       ^\nSyntaxError: invalid syntax";
        assert_eq!(python_syntax_fault("python3 -c 'import a'", &out(theirs, 1)), None);
    }

    #[test]
    fn noop_done_tests_are_flagged_and_real_commands_are_not() {
        assert!(noop_done_test("true").is_some());
        assert!(noop_done_test(": ").is_some());
        assert!(noop_done_test("echo ok").is_some());
        assert!(noop_done_test("python3 -c \"import sys; sys.exit(0)\"").is_some());
        assert!(
            noop_done_test("python3 -c \"import sys; sys.exit(0 if 'T-2698 reissue placeholder' else 1)\"").is_some()
        );
        assert!(noop_done_test("python -c 'print(\"ok\")'").is_some());
        assert!(noop_done_test("python3 -c \"import sys; sys.exit(0 if check() else 1)\"").is_none());
        assert!(noop_done_test("python3 -c \"import app\"").is_none());
        assert!(noop_done_test("python3 -m unittest tests.test_a").is_none());
        assert!(noop_done_test("sh ./ci.sh").is_none());
        assert!(noop_done_test("true && python3 -m unittest tests.test_a").is_none());
        assert!(noop_done_test("echo ok | grep -q ok").is_none());
    }

    #[test]
    fn causes_map_to_classes_and_only_task_faults_charge_the_task() {
        assert_eq!(class_of("env_command_not_found"), FailureClass::Environment);
        assert_eq!(class_of("env_missing_module"), FailureClass::Environment);
        assert_eq!(class_of("baseline_red_main"), FailureClass::BaselineRedMain);
        assert_eq!(class_of("infra"), FailureClass::WorkerInfra);
        assert_eq!(class_of("worker_gone"), FailureClass::WorkerInfra);
        assert_eq!(class_of("conflict"), FailureClass::Conflict);
        assert_eq!(class_of("main_moved_external"), FailureClass::StaleBase);
        assert_eq!(class_of("audit"), FailureClass::AuditSendBack);
        assert_eq!(class_of("audit_no_verdict"), FailureClass::AuditNoVerdict);
        assert_eq!(class_of("packet_invalid_noop_done_test"), FailureClass::PacketInvalid);
        assert_eq!(class_of("check"), FailureClass::TaskCode);
        assert_eq!(class_of("done_test"), FailureClass::TaskCode);
        assert!(FailureClass::TaskCode.charges_task());
        assert!(FailureClass::Conflict.charges_task());
        assert!(FailureClass::AuditSendBack.charges_task());
        for class in [
            FailureClass::Environment,
            FailureClass::BaselineRedMain,
            FailureClass::WorkerInfra,
            FailureClass::StaleBase,
            FailureClass::AuditNoVerdict,
            FailureClass::PacketInvalid,
        ] {
            assert!(!class.charges_task(), "{class:?}");
        }
    }
}
