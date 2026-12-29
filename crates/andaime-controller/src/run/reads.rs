//! A project whose agents only read (`[project] fills_in`): what lies in it is not to be trusted, such as the code
//! of malware. They have no command line and no web, and write nothing but the answers, in folders named for
//! them. What runs are the owner's own checks, as they stand in the settings. Whoever asks for more, an agent or the
//! machine itself, is held back at the door to the workers ([`held_back`]).

use super::RunSettings;
use super::supervisor::aside;
use crate::git::lies_in;
use serde_json::Value;

/// All that an agent of such a project can do. No note is among it: words of one that read a bad text would reach
/// the others.
const TOOLS: &[&str] =
    &["read", "grep", "glob", "list", "write", "edit", "apply_patch", "read_skill", "todo", "release_lease", "finish"];
/// The calls that only look, or move a checkout along.
const HARMLESS: &[&str] = &["repo", "read", "grep", "glob", "list"];
const WRITERS: &[&str] = &["write", "edit", "apply_patch"];
/// How the quick check at `finish` begins.
const BASE: &str = "export CHECK_BASE=";

impl RunSettings {
    /// Whether its agents only read.
    #[must_use]
    pub fn only_reads(&self) -> bool {
        !self.gate.fills_in.is_empty()
    }

    /// What stands in place of a review where the owner's checks decide alone (`[project] reviewer = false`).
    #[must_use]
    pub fn on_checks_alone(&self) -> Option<&'static str> {
        (self.only_reads() && !self.gate.reviewer).then_some("nobody reviews here: the owner's checks decide alone")
    }

    /// Whether an agent has a use for `tool` here, which its role may call.
    #[must_use]
    pub fn lets(&self, tool: &str) -> bool {
        !self.only_reads() || TOOLS.contains(&tool)
    }
}

/// Whether `file` is one of the answers.
fn is_answer(settings: &RunSettings, file: &str) -> bool {
    let file = file.strip_prefix("./").unwrap_or(file);
    !file.contains('\\')
        && !file.split('/').any(|part| part == "..")
        && settings.gate.fills_in.iter().any(|folder| lies_in(file, folder))
}

/// The one line an agent reads, and the owner in a refusal.
pub(crate) fn told(folders: &[String]) -> String {
    format!("only files in `{}` are written", folders.join("`, `"))
}

/// Why a change of `files` cannot be merged: one of them is no answer.
pub(crate) fn more_than_answers(settings: &RunSettings, files: &[String]) -> Option<String> {
    let other = files.iter().find(|file| settings.only_reads() && !is_answer(settings, file))?;
    Some(format!("`{other}`: in this project {}. Take that change back", told(&settings.gate.fills_in)))
}

/// Why an agent may not write to `path`, relative to its checkout or below `workspace`.
pub(super) fn no_answer(settings: &RunSettings, workspace: Option<&str>, path: &str) -> Option<String> {
    let within =
        workspace.and_then(|ws| path.strip_prefix(ws.trim_end_matches('/'))?.strip_prefix('/')).unwrap_or(path);
    (settings.only_reads() && !is_answer(settings, within))
        .then(|| format!("Error: {path}: in this project {}.", told(&settings.gate.fills_in)))
}

/// Why a call must not go to a worker: it is none of the few things such a project is for. The last door, also for
/// what the machine asks for itself.
pub(super) fn held_back(settings: &RunSettings, tool: &str, input: &Value) -> Option<String> {
    if !settings.only_reads() || HARMLESS.contains(&tool) || WRITERS.contains(&tool) {
        return None;
    }
    let command = input.get("command").and_then(Value::as_str).filter(|_| tool == "shell");
    if command.is_some_and(|command| is_owners(settings, command)) {
        return None;
    }
    tracing::error!(project = %settings.project, tool, ?command, "a call was held back: this project's agents only read");
    Some("Error: nothing was run. In this project agents only read, and only the owner's checks run.".into())
}

/// The owner's quick `check` as it runs at `finish`, told which commit the change starts from. Where agents only read,
/// nothing was laid beside their work, and the check stays word for word what the owner wrote.
pub(super) fn quick_check(settings: &RunSettings, check: &str, base: &str) -> String {
    let check = if settings.only_reads() { check.to_owned() } else { aside::without(check) };
    format!("{BASE}{base}\n{check}")
}

/// Whether `command` asks where a checkout lies, or is a check of the owner, word for word.
fn is_owners(settings: &RunSettings, command: &str) -> bool {
    let asked = command
        .strip_prefix(BASE)
        .and_then(|rest| rest.split_once('\n'))
        .filter(|(base, _)| base.chars().all(|c| c.is_ascii_hexdigit()))
        .map_or(command, |(_, asked)| asked)
        .trim();
    let gate = &settings.gate;
    let checks = settings.checks.iter().chain(&gate.at_finish).map(|check| check.command.as_str());
    let more = settings.done_test.as_deref().into_iter().chain(gate.toolchain_probe.as_deref());
    asked == "pwd" || checks.chain(more).any(|own| !own.trim().is_empty() && own.trim() == asked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testkit::Kit;
    use crate::run::{Check, GateSettings};
    use serde_json::json;

    async fn settings(fills_in: &[&str]) -> RunSettings {
        let kit = Kit::new().await;
        let check = |name: &str, command: &str| Check {
            name: name.into(),
            command: command.into(),
            timeout_secs: 60,
            pre_gate: false,
            ignore: Vec::new(),
            cache: None,
        };
        RunSettings {
            checks: vec![check("form", "python3 check/form.py")],
            done_test: Some("sh check/all.sh".into()),
            gate: GateSettings {
                fills_in: fills_in.iter().map(|f| (*f).to_owned()).collect(),
                at_finish: vec![check("quick", "python3 check/quick.py ")],
                ..GateSettings::default()
            },
            ..(*kit.ctx.settings).clone()
        }
    }

    #[tokio::test]
    async fn nothing_runs_but_the_owners_checks() {
        let reads = settings(&["answers/"]).await;
        let shell = |command: &str| held_back(&reads, "shell", &json!({"command": command}));
        assert_eq!(shell(&quick_check(&reads, "python3 check/quick.py", "0a1b2c")), None);
        for own in [
            "python3 check/form.py",
            "sh check/all.sh",
            "python3 check/quick.py",
            "pwd",
            "export CHECK_BASE=0a1b2c\npython3 check/form.py",
        ] {
            assert_eq!(shell(own), None, "{own}");
        }
        for other in [
            "python3 samples/a/setup.py",
            "python3 check/form.py; node samples/a/index.js",
            "python3 check/form.py samples",
            "export CHECK_BASE=0a; node samples/a.js\npython3 check/form.py",
            "",
        ] {
            assert!(shell(other).is_some_and(|why| why.contains("nothing was run")), "{other}");
        }
        for tool in ["test", "env", "browse", "look", "web_fetch", "anything_new"] {
            assert!(held_back(&reads, tool, &json!({"command": "pwd"})).is_some(), "{tool}");
            assert!(!reads.lets(tool), "{tool}");
        }
        assert!(["repo", "read", "write"].iter().all(|tool| held_back(&reads, tool, &json!({})).is_none()));
        assert!(!reads.lets("shell") && !reads.lets("note") && !reads.lets("web_search") && reads.lets("finish"));
        // Every other project is as it was.
        let usual = settings(&[]).await;
        assert!(usual.lets("shell") && held_back(&usual, "shell", &json!({"command": "make"})).is_none());
        assert_eq!(more_than_answers(&usual, &["src/a.rs".into()]), None);
    }

    #[tokio::test]
    async fn only_the_answers_are_written() {
        let reads = settings(&["answers/", "seen.json"]).await;
        for path in ["answers/a/form.json", "./answers/b.json", "seen.json", "/work/answers/c.json"] {
            assert_eq!(no_answer(&reads, Some("/work"), path), None, "{path}");
        }
        for path in [
            "check/form.py",
            "answers/../check/form.py",
            "answers2/a",
            "/etc/passwd",
            "/work/mise.toml",
            "answers\\..\\x",
        ] {
            let why = no_answer(&reads, Some("/work"), path).unwrap_or_default();
            assert!(why.contains("only files in `answers/`, `seen.json`"), "{path}: {why}");
        }
        assert_eq!(more_than_answers(&reads, &["answers/a.json".into()]), None);
        let why = more_than_answers(&reads, &["answers/a.json".into(), "Aptfile".into()]).unwrap();
        assert!(why.starts_with("`Aptfile`"), "{why}");
    }
}
