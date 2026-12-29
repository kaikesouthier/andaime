//! The secrets the settings name: from the environment file first, then from the environment.

use super::{ConfigError, invalid};
use std::collections::HashMap;

/// Values for the variables `andaime.toml` names: those of the env file first, then the
/// process environment. Built once at start-up and passed along; never written into the
/// process environment.
#[derive(Clone, Default)]
pub struct Env {
    file: HashMap<String, String>,
}

impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<_> = self.file.keys().collect();
        names.sort();
        f.debug_struct("Env").field("file_names", &names).finish()
    }
}

impl Env {
    /// Variables from an env file (see [`parse_env_file`]) over the process environment.
    #[must_use]
    pub fn new(file: HashMap<String, String>) -> Self {
        Self { file }
    }

    /// A variable's value; an empty or blank one counts as unset.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<String> {
        let blank = |v: &String| v.trim().is_empty();
        match self.file.get(name) {
            Some(v) => Some(v.clone()).filter(|v| !blank(v)),
            None => std::env::var(name).ok().filter(|v| !blank(v)),
        }
    }
}

/// Parses an env file: `NAME=value` lines. Blank lines and `#` comments are skipped, `export `
/// may come before the name, and matching quotes around the value are removed.
///
/// # Errors
/// A line that is not `NAME=value`, by number. The message never contains the line.
pub fn parse_env_file(text: &str) -> Result<HashMap<String, String>, ConfigError> {
    let mut vars = HashMap::new();
    for (n, line) in (1..).zip(text.lines()) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            return Err(invalid(format!("env file line {n}"), "expected NAME=value"));
        };
        let name = name.trim();
        if !is_env_name(name) {
            return Err(invalid(format!("env file line {n}"), "the name may hold only A-Z, 0-9 and _"));
        }
        let value = value.trim();
        let value =
            ['"', '\''].iter().find_map(|q| value.strip_prefix(*q).and_then(|v| v.strip_suffix(*q))).unwrap_or(value);
        vars.insert(name.to_owned(), value.to_owned());
    }
    Ok(vars)
}

pub(crate) fn is_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

#[cfg(test)]
#[path = "env_tests.rs"]
mod tests;
