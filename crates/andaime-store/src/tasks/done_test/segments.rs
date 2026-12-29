//! Whether the segments of a shell command test anything: each runs one program.

use super::python::{always_pass_code, code_only_prints, python_misplaced_block};
use crate::tasks::shell::{ShellTok, basename, goes_before_a_program, shell_segments, shell_tokens};
use std::collections::HashSet;

/// Programs that check something even when they are given no arguments.
const STANDALONE: &[&str] = &["ctest", "tox", "nox", "jest", "vitest", "mocha", "rspec", "phpunit", "bats", "prove"];

/// What one segment is worth as a test.
enum Worth {
    /// It may fail until the task is done.
    Real,
    /// It passes always: what a refusal calls it.
    Placeholder(String),
    /// It tests nothing, or what is wrong with it is noted already.
    Nothing,
}

/// What the segments looked at so far came to.
struct Findings {
    has_real: bool,
    pytest: bool,
    /// Whether the command calls itself a placeholder.
    placeholder_word: bool,
    problems: Vec<String>,
}

/// Whether the command `raw` tests something, and what is wrong with it. `depth` counts the shells
/// that it is inside of.
pub(super) fn analyze_shell(raw: &str, depth: u8) -> (bool, Vec<String>) {
    let toks = match shell_tokens(raw) {
        Ok(t) => t,
        Err(e) => return (false, vec![format!("`done_test` has {e}")]),
    };
    let segs = shell_segments(&toks);
    if segs.is_empty() {
        return (false, vec!["`done_test` is empty or only comments; give a test command".into()]);
    }
    let mut findings = Findings {
        has_real: false,
        pytest: false,
        placeholder_word: raw.to_ascii_lowercase().contains("placeholder"),
        problems: Vec::new(),
    };
    for seg in &segs {
        findings.look_at(seg, depth);
    }
    findings.conclude()
}

impl Findings {
    fn look_at(&mut self, seg: &[&ShellTok], depth: u8) {
        let mut words = seg.iter().map(|tok| tok.text.as_str()).skip_while(|word| goes_before_a_program(word));
        let Some(program) = words.next() else { return };
        let args: Vec<&str> = words.collect();
        match self.worth(program, &args, depth) {
            Worth::Real => self.has_real = true,
            Worth::Placeholder(label) => self.problems.push(format!(
                "`done_test` uses an always-pass placeholder (`{label}`); give a command that fails until the task is \
                 done"
            )),
            Worth::Nothing => {}
        }
    }

    fn worth(&mut self, program: &str, args: &[&str], depth: u8) -> Worth {
        let name = basename(program).to_ascii_lowercase();
        match name.as_str() {
            "true" | ":" => Worth::Placeholder(name),
            "exit" if args.first().is_none_or(|code| code.trim() == "0") => Worth::Placeholder("exit 0".into()),
            "exit" => Worth::Real,
            "false" => self.wrong("`done_test` segment `false` always fails; give a test command that can pass"),
            "echo" | "printf" | "sleep" | "touch" | "mkdir" | "cd" | "pwd" | "ls" | "cat" | "head" | "tail" | "wc"
            | "date" | "uname" | "which" | "id" | "whoami" | "rm" | "cp" | "mv" | "chmod" | "tr" | "cut" | "sort"
            | "uniq" | "tee" => Worth::Nothing,
            "test" | "[" | "[[" => self.comparison(&name, args),
            "pytest" | "py.test" => {
                self.pytest = true;
                Worth::Real
            }
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => self.shell(&name, args, depth),
            _ if is_python(&name) => self.python(args),
            _ if STANDALONE.contains(&name.as_str()) || !args.is_empty() || program.contains(['/', '.']) => Worth::Real,
            _ => self.wrong(format!("`done_test` program `{program}` has no arguments; give a real test command")),
        }
    }

    /// Notes what is wrong with a segment, which is worth nothing then.
    fn wrong(&mut self, problem: impl Into<String>) -> Worth {
        self.problems.push(problem.into());
        Worth::Nothing
    }

    fn comparison(&mut self, name: &str, args: &[&str]) -> Worth {
        let compared = match args {
            [inner @ .., "]" | "]]"] if name != "test" => inner,
            _ => args,
        };
        if is_tautology(compared) {
            Worth::Placeholder(format!("{name} {}", compared.join(" ")))
        } else if args.is_empty() {
            self.wrong(format!("`done_test` runs `{name}` with no check"))
        } else {
            Worth::Real
        }
    }

    fn shell(&mut self, name: &str, args: &[&str], depth: u8) -> Worth {
        if let Some(code) = after(args, "-c") {
            if depth >= 2 {
                return Worth::Real;
            }
            let (is_real, problems) = analyze_shell(code, depth + 1);
            self.problems.extend(problems);
            if is_real { Worth::Real } else { Worth::Nothing }
        } else if names_a_file(args) {
            Worth::Real
        } else {
            self.wrong(format!("`done_test` runs `{name}` interactively with no script; give a test script or command"))
        }
    }

    fn python(&mut self, args: &[&str]) -> Worth {
        if args.is_empty() {
            self.wrong(
                "`done_test` runs the Python interpreter with no script or test; give a test command such as `python3 \
                 -m unittest ...` or a test file",
            )
        } else if let Some(code) = after(args, "-c") {
            self.python_code(code)
        } else if let Some(module) = after(args, "-m") {
            self.pytest |= module == "pytest";
            if module.is_empty() { self.wrong("`done_test` has `-m` with no module") } else { Worth::Real }
        } else if names_a_file(args) {
            Worth::Real
        } else {
            self.wrong("`done_test` runs the Python interpreter without a test script or module; give a test command")
        }
    }

    fn python_code(&mut self, code: &str) -> Worth {
        if let Some(word) = python_misplaced_block(code) {
            self.problems.push(format!(
                "`done_test` can never run: Python takes no `{word}` after a `;` or `:` on one line. Let the task add a \
                 test file, name it in `files`, and run that file here"
            ));
        }
        if code.to_ascii_lowercase().contains("placeholder") {
            self.placeholder_word = true;
            Worth::Placeholder("python -c placeholder".into())
        } else if always_pass_code(code) {
            Worth::Placeholder("python -c ...".into())
        } else if code_only_prints(code) {
            // Only prints/imports: no assertion, not a test.
            Worth::Nothing
        } else {
            Worth::Real
        }
    }

    /// Whether the whole command tests something, and its problems, each once.
    fn conclude(self) -> (bool, Vec<String>) {
        let Self { has_real, pytest, placeholder_word, mut problems } = self;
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
}

/// `python`, `python3`, `python3.12` and the like.
fn is_python(name: &str) -> bool {
    name.strip_prefix("python").is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// What follows `flag` in `args`, when it is there: nothing at all is an empty word.
fn after<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
    let at = args.iter().position(|arg| *arg == flag)?;
    Some(args.get(at + 1).copied().unwrap_or_default())
}

fn names_a_file(args: &[&str]) -> bool {
    args.iter().any(|arg| !arg.starts_with('-'))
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
