//! Refusing a command that cannot work here, with one that does.

use crate::env::Environment;
use crate::error::ToolError;

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else { return false };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Refuses commands that cannot work in this environment, with the working convention named:
/// bare `python` when only `python3` exists, and `pytest` when it is not installed.
pub(super) fn check_command(command: &str, env: &Environment) -> Result<(), ToolError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(ToolError::Input("command is empty".to_owned()));
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut it = tokens.iter().skip_while(|t| is_env_assignment(t));
    let first = it.next().copied().unwrap_or_default();
    let second = it.next().copied().unwrap_or_default();
    let third = it.next().copied().unwrap_or_default();
    let python = match first {
        "python" | "python3" => Some(first),
        _ => None,
    };
    if first == "python" && !env.has_command("python") {
        return Err(ToolError::Input(if env.has_command("python3") {
            "`python` is not installed here (only `python3` is). Run `python3 ...` instead; do not add a \
             `python` shim to the repository."
                .to_owned()
        } else {
            "`python` is not installed here. No Python interpreter was found; check `env` before writing a \
             Python done-test."
                .to_owned()
        }));
    }
    if first == "python3" && !env.has_command("python3") {
        return Err(ToolError::Input(if env.has_command("python") {
            "`python3` is not installed here (only `python` is). Run `python ...` instead.".to_owned()
        } else {
            "`python3` is not installed here. No Python interpreter was found; check `env` before writing a \
             Python done-test."
                .to_owned()
        }));
    }
    if first == "pytest" && !env.has_command("pytest") && env.python_for_module("pytest").is_none() {
        return Err(ToolError::Input(no_pytest_message(env)));
    }
    if let Some(interpreter) = python
        && second == "-m"
        && third.split(['/', '\\']).next() == Some("pytest")
        && !env.has_module(interpreter, "pytest")
    {
        return Err(ToolError::Input(no_pytest_message(env)));
    }
    Ok(())
}

fn no_pytest_message(env: &Environment) -> String {
    match env.python() {
        Some(interpreter) => format!(
            "pytest is not installed for {interpreter} here. This environment has the Python standard library: run \
             `{interpreter} -m unittest discover -v` instead (do not add pytest to the project or a shim to the \
             checkout)."
        ),
        None => "pytest is not installed here and no Python interpreter was found; check `env` before choosing a \
                 test command."
            .to_owned(),
    }
}
