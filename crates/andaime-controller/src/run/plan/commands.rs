//! What the command of a done-test needs: the files it runs and the task that writes them.

use crate::run::RunCtx;
use andaime_store::leases_overlap;
use std::collections::HashSet;

/// Splits a command into shell-ish words, honoring single/double quotes and backslash escapes.
fn command_tokens(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '"' && c == '\\' {
                if let Some(e) = chars.next() {
                    cur.push(e);
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => {
                if let Some(e) = chars.next() {
                    cur.push(e);
                }
            }
            c if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')') => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A whitespace/token-normalized done-test key: quoted words unquoted, `./` stripped, lowercase.
pub(super) fn command_key(cmd: &str) -> String {
    command_tokens(cmd)
        .into_iter()
        .map(|t| {
            let t = t.strip_prefix("./").unwrap_or(&t);
            t.to_ascii_lowercase()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The test targets a done-test command names: path-like file tokens and dotted test modules,
/// normalized to lowercase paths (so `tests.test_a` and `tests/test_a.py`-style targets dedupe
/// even when the command text differs).
pub(super) fn test_targets(cmd: &str) -> Vec<String> {
    let toks = command_tokens(cmd);
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut first_word = true;
    for tok in toks {
        if skip_next {
            skip_next = false;
            continue;
        }
        if first_word && !tok.contains('=') {
            first_word = false;
            continue;
        }
        if tok.starts_with('-') {
            if matches!(
                tok.as_str(),
                "-m" | "-c" | "-e" | "-f" | "-k" | "-p" | "-s" | "-o" | "--pattern" | "--start-directory"
            ) {
                skip_next = true;
            }
            continue;
        }
        if tok.contains('=') || tok.contains("://") || tok.starts_with('$') {
            continue;
        }
        let mut cleaned =
            tok.strip_prefix("./").unwrap_or(&tok).trim_end_matches([',', ';', ')', ']']).to_ascii_lowercase();
        if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.starts_with('~') {
            continue;
        }
        for ext in [".py", ".rs", ".go", ".js", ".ts", ".tsx", ".jsx", ".rb", ".c", ".cc", ".cpp"] {
            if let Some(stripped) = cleaned.strip_suffix(ext) {
                cleaned = stripped.to_owned();
                break;
            }
        }
        if cleaned.contains('/') {
            out.push(cleaned);
        } else if cleaned.contains('.') && cleaned.chars().any(|c| c.is_ascii_alphabetic()) {
            out.push(cleaned.replace('.', "/"));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Explicit path-like files named by a done-test command (to check they are in the task's
/// write/read scope), as they are written: on the workers `FooTest.java` and `footest.java` are
/// two files. Directories without a source extension, flags and inline `-c` code are skipped.
fn referenced_paths(cmd: &str) -> Vec<String> {
    const EXTS: &[&str] = &[
        ".py", ".rs", ".go", ".js", ".ts", ".tsx", ".jsx", ".rb", ".java", ".c", ".cc", ".cpp", ".h", ".hpp", ".sh",
        ".bash", ".pl", ".php", ".cs", ".kt", ".swift", ".lua",
    ];
    let toks = command_tokens(cmd);
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut first_word = true;
    for tok in toks {
        if skip_next {
            skip_next = false;
            continue;
        }
        if first_word && !tok.contains('=') {
            first_word = false;
            continue;
        }
        if tok.starts_with('-') {
            if matches!(tok.as_str(), "-c" | "-m" | "-e" | "-f" | "-k" | "-p" | "-s" | "-o" | "-d") {
                skip_next = true;
            }
            continue;
        }
        if tok.contains('=') || tok.contains("://") || tok.starts_with('$') {
            continue;
        }
        let cleaned = tok.strip_prefix("./").unwrap_or(&tok).trim_end_matches([',', ';', ')', ']']);
        if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.starts_with('~') {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if EXTS.iter().any(|ext| lower.ends_with(ext)) {
            out.push(cleaned.to_owned());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The files that a done-test names and the task does not, neither to write nor to read: `named` are its `files`,
/// its `reads` and what it has `exclusive`.
pub(super) fn out_of_reach(done_test: &str, named: [&[String]; 3]) -> Vec<String> {
    let entries: Vec<String> = named.concat().into_iter().filter(|e| !e.starts_with("resource:")).collect();
    let outside = |path: &String| entries.is_empty() || !leases_overlap(std::slice::from_ref(path), &entries);
    let told = |path: String| {
        format!(
            "`done_test` references `{path}`, which is outside `files` and `reads`; add it to the task's lease or reads"
        )
    };
    referenced_paths(done_test).into_iter().filter(outside).map(told).collect()
}

/// The Python test modules a done-test names to `python3 -m unittest`, such as
/// `tests.test_a.SomeCase`: what runs is a file of the repository, though the command names none.
fn referenced_modules(cmd: &str) -> Vec<String> {
    let toks = command_tokens(cmd);
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(found) = toks.get(at..).and_then(|rest| rest.windows(2).position(|w| w == ["-m", "unittest"])) {
        at += found + 2;
        // `discover` names folders, not modules.
        if toks.get(at).is_some_and(|t| t == "discover") {
            continue;
        }
        while let Some(tok) = toks.get(at) {
            let module = |t: &str| {
                t.contains('.')
                    && t.split('.').all(|part| {
                        part.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
                            && part.chars().all(|c| c.is_alphanumeric() || c == '_')
                    })
            };
            if tok == "-k" {
                at += 1;
            } else if module(tok) && !tok.ends_with(".py") {
                out.push(tok.clone());
            } else if !tok.starts_with('-') {
                break;
            }
            at += 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// What a done-test runs that must be in the repository: how the command names it, and the files
/// any one of which would be it.
fn needed_tests(cmd: &str) -> Vec<(String, Vec<String>)> {
    // Names are relative to where the command stands, and Python looks where it is told to.
    if command_tokens(cmd).iter().any(|t| matches!(t.as_str(), "cd" | "pushd") || t.starts_with("PYTHONPATH=")) {
        return Vec::new();
    }
    let paths = referenced_paths(cmd).into_iter().map(|p| (p.clone(), vec![p]));
    let modules = referenced_modules(cmd).into_iter().map(|m| {
        let parts: Vec<&str> = m.split('.').collect();
        // `a.b.Case` is `a/b.py`, or `a/b/Case.py`: only Python can tell a class from a module.
        let mut files: Vec<String> =
            (1..=parts.len()).filter_map(|n| parts.get(..n)).map(|p| format!("{}.py", p.join("/"))).collect();
        files.push(format!("{}/__init__.py", parts.join("/")));
        (m, files)
    });
    paths.chain(modules).filter(|(_, files)| !files.iter().any(|f| f.split('/').any(|part| part == ".."))).collect()
}

/// The files a task may write, without the shared resources it names.
pub(super) fn written(files: &[String], exclusive: &[String]) -> Vec<String> {
    files.iter().chain(exclusive).filter(|e| !e.starts_with("resource:")).cloned().collect()
}

/// A build task as the check for its test's files sees it.
pub(super) struct TestNeed<'a> {
    /// How a refusal names the task, with a `: `, or nothing.
    pub(super) label: String,
    pub(super) done_test: &'a str,
    /// What the task may write.
    pub(super) files: Vec<String>,
    /// What the tasks it depends on may write.
    pub(super) deps_files: Vec<String>,
}

/// The tasks whose done-test can never pass: it runs a file that main does not have, that the
/// task may not write and that no task it depends on makes. An agent on such a task finds no way
/// to finish, and every task that waits on it waits with it.
///
/// Without a main to look at (a new project), or when git does not answer, nothing is refused.
pub(super) async fn missing_tests(ctx: &RunCtx, needs: &[TestNeed<'_>]) -> Vec<String> {
    let mut open: Vec<(&TestNeed<'_>, String, Vec<String>)> = Vec::new();
    for need in needs {
        let writable = |file: &String| {
            // An empty list names every file.
            let file = std::slice::from_ref(file);
            leases_overlap(file, &need.files) || (!need.deps_files.is_empty() && leases_overlap(file, &need.deps_files))
        };
        for (name, files) in needed_tests(need.done_test) {
            if !files.iter().any(writable) {
                open.push((need, name, files));
            }
        }
    }
    if open.is_empty() {
        return Vec::new();
    }
    let project = &ctx.settings.project;
    let mut asked: Vec<String> = open.iter().flat_map(|(_, _, files)| files.iter().cloned()).collect();
    asked.sort();
    asked.dedup();
    let main = match ctx.repos.rev(project, crate::git::MAIN).await {
        Ok(Some(main)) => main,
        Ok(None) => return Vec::new(),
        Err(e) => {
            tracing::warn!(error = %e, "could not look up the files of planned done-tests");
            return Vec::new();
        }
    };
    let present: HashSet<String> = match ctx.repos.present(project, &main, &asked).await {
        Ok(found) => found.into_iter().collect(),
        Err(e) => {
            tracing::warn!(error = %e, "could not look up the files of planned done-tests");
            return Vec::new();
        }
    };
    open.iter()
        .filter(|(_, _, files)| !files.iter().any(|f| present.contains(f)))
        .map(|(need, name, _)| {
            format!(
                "{}`done_test` runs `{name}`, which main does not have, this task may not write and no task it \
                 depends on makes, so it can never pass: add the test's file to `files`, or depend on the task that \
                 makes it",
                need.label
            )
        })
        .collect()
}

/// The configured project command a task done-test duplicates (the project done-test or a
/// configured check), if any. Such a whole-project command is already run by the gate.
pub(super) fn configured_command_match(ctx: &RunCtx, cmd: &str) -> Option<String> {
    let key = command_key(cmd);
    if key.is_empty() {
        return None;
    }
    if let Some(project) = ctx.settings.done_test.as_deref()
        && command_key(project) == key
    {
        return Some("the project's done-test".to_owned());
    }
    ctx.settings
        .checks
        .iter()
        .find(|c| command_key(&c.command) == key)
        .map(|c| format!("configured check `{}`", c.name))
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
