//! Failures that are not the change's: a command that cannot run where it is, or that waited in vain.

use andaime_core::ToolOutput;
use serde_json::Value;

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
pub(in crate::run::gate) fn ran_out_of_time(out: &ToolOutput) -> bool {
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
pub(in crate::run::gate) fn waited_in_vain(out: &ToolOutput) -> bool {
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

/// Whether `command` could not run at all, such as for want of a program. A check that names the tests that failed ran,
/// whatever one of them missed.
///
/// Seen live: one test of a thousand did not find its compiler for a moment. So nobody ran the rest again, nobody knew
/// what had failed, and the group waited for another main, the repair of that main among them.
pub(in crate::run::gate) fn could_not_run(command: &str, out: &ToolOutput) -> bool {
    classify_env_failure(command, out).is_some() && crate::run::gate::chance::seen(out).is_empty()
}

/// Whether a line looks like the shell's "command not found" / "not found" message (bash, dash,
/// POSIX sh, Windows cmd), rather than a test asserting on that text.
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
