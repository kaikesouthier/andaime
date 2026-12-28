//! `env`: probe which commands and runtimes exist where the agent's shell commands run (its
//! sandbox container, or the worker host for a master).
//!
//! Agents otherwise guess at `python` versus `python3`, `pytest` versus the standard library, or
//! a missing compiler, and sometimes write shims into the project checkout to work around it.
//! The probe is a small POSIX shell script run through the same [`crate::shell`] runner, so it
//! sees exactly the environment `shell` and `test` see.

use crate::error::ToolError;
use crate::input::parse;
use crate::shell::{ScriptRun, run_script};
use crate::{Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The commands the probe looks for, in the order it reports them.
pub(crate) const PROBED_COMMANDS: [&str; 15] = [
    "python3", "python", "pytest", "node", "npm", "cargo", "rustc", "go", "java", "make", "gcc", "cc", "git", "bash",
    "sh",
];
/// Timeout of the probe itself, in seconds.
const PROBE_TIMEOUT_SECS: u64 = 30;
/// Bytes of output kept free for the status line.
const STATUS_RESERVE: usize = 400;
/// How a repository gets what is missing.
const HOW_TO_DECLARE: &str = "To have another tool or version here and in the merge gate, declare it at the top of \
                              the checkout and commit that: languages and tools in `mise.toml` (`[tools]`, then a line \
                              such as `node = \"22\"`), Debian packages in `Aptfile`, one per line.";

/// The POSIX shell script the probe runs. Tab-separated records, one per finding, so the parser
/// does not depend on a locale or line wrapping.
pub(crate) const PROBE: &str = r#"set -u
printf 'OS\t%s\n' "$(uname -srm 2>/dev/null || echo unknown)"
printf 'PATH\t%s\n' "${PATH:-}"
for c in python3 python pytest node npm cargo rustc go java make gcc cc git bash sh curl bun deno; do
  p=$(command -v "$c" 2>/dev/null) || continue
  v=$("$c" --version 2>&1 | head -n 1 | tr '\r\n\t' '   ' | cut -c 1-120)
  printf 'CMD\t%s\t%s\t%s\n' "$c" "$p" "$v"
done
for py in python3 python; do
  if command -v "$py" >/dev/null 2>&1; then
    for m in unittest pytest; do
      if "$py" -c "import $m" >/dev/null 2>&1; then
        printf 'MOD\t%s\t%s\n' "$py" "$m"
      fi
    done
  fi
done
"#;

pub(crate) struct EnvTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    command: Option<String>,
}

/// Where a command was found and what it said its version is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CommandInfo {
    pub(crate) path: String,
    pub(crate) version: String,
}

/// What the probe found.
#[derive(Clone, Debug, Default)]
pub(crate) struct Environment {
    pub(crate) os: String,
    pub(crate) path: String,
    pub(crate) commands: BTreeMap<String, CommandInfo>,
    /// `(interpreter, module)` pairs that imported successfully, such as `python3` + `pytest`.
    pub(crate) modules: BTreeSet<(String, String)>,
}

impl Environment {
    pub(crate) fn has_command(&self, name: &str) -> bool {
        self.commands.contains_key(name)
    }

    pub(crate) fn has_module(&self, interpreter: &str, module: &str) -> bool {
        self.modules.contains(&(interpreter.to_owned(), module.to_owned()))
    }

    /// The Python interpreter to use: `python3` when present, else `python`.
    pub(crate) fn python(&self) -> Option<&'static str> {
        if self.has_command("python3") {
            Some("python3")
        } else if self.has_command("python") {
            Some("python")
        } else {
            None
        }
    }

    /// The interpreter that has `module` importable, preferring `python3`.
    pub(crate) fn python_for_module(&self, module: &str) -> Option<&'static str> {
        ["python3", "python"].into_iter().find(|py| self.has_command(py) && self.has_module(py, module))
    }

    /// A JSON object of the found commands for tool metadata.
    pub(crate) fn commands_json(&self) -> Value {
        let mut out = Map::new();
        for (name, info) in &self.commands {
            out.insert(name.clone(), json!({"path": info.path, "version": info.version}));
        }
        Value::Object(out)
    }
}

/// Parses the probe script's output. Unknown or malformed lines are ignored, so an incomplete
/// probe still reports what it found.
pub(crate) fn parse_probe(output: &str) -> Environment {
    let mut env = Environment::default();
    for line in output.lines() {
        let mut parts = line.split('\t');
        match parts.next() {
            Some("OS") => {
                let rest = parts.collect::<Vec<_>>().join(" ");
                if !rest.trim().is_empty() {
                    env.os = rest.trim().to_owned();
                }
            }
            Some("PATH") => {
                env.path = parts.collect::<Vec<_>>().join("\t");
            }
            Some("CMD") => {
                let name = parts.next().unwrap_or_default().trim();
                let path = parts.next().unwrap_or_default().trim();
                let version = parts.collect::<Vec<_>>().join(" ").trim().to_owned();
                if !name.is_empty() {
                    env.commands.insert(name.to_owned(), CommandInfo { path: path.to_owned(), version });
                }
            }
            Some("MOD") => {
                let interpreter = parts.next().unwrap_or_default().trim();
                let module = parts.next().unwrap_or_default().trim();
                if !interpreter.is_empty() && !module.is_empty() {
                    env.modules.insert((interpreter.to_owned(), module.to_owned()));
                }
            }
            _ => {}
        }
    }
    env
}

#[async_trait]
impl Tool for EnvTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "env".to_owned(),
            description: "Which languages and commands your shell has, with versions, and how the repository \
                          declares others. Use it before you guess a command or work around a missing one."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"command": {"type": "string", "description": "Only this one, such as python3"}}
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        self.env(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn read_only(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["shell"]
    }
}

impl EnvTool {
    async fn env(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        let input: Input = parse(input)?;
        let filter = input.command.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
        if filter.as_deref().is_some_and(|f| f.len() > 40) {
            return Err(ToolError::Input("`command` is longer than 40 characters".to_owned()));
        }
        let cwd = ctx.guard.resolve(&ctx.cwd, ".")?;
        let run = run_script(PROBE, &cwd, PROBE_TIMEOUT_SECS, ctx, STATUS_RESERVE).await?;
        let env = parse_probe(&run.output);
        let mut content = render(&env, filter.as_deref());
        if let Some(declared) = ctx.shell_host.as_ref().and_then(|host| host.declared()) {
            content.push_str(&render_declared(&declared));
        }
        let metadata = metadata(&env, &run);
        let mut out = if run.failed {
            ToolOutput::error(format!("{content}\n{}", run.status_line(PROBE_TIMEOUT_SECS)))
        } else {
            ToolOutput::ok(content)
        };
        out.metadata = metadata;
        Ok(out.truncated(run.truncated))
    }
}

fn metadata(env: &Environment, run: &ScriptRun) -> Value {
    let mut modules: Vec<String> = env.modules.iter().map(|(py, m)| format!("{py}:{m}")).collect();
    modules.sort();
    let missing: Vec<&str> = PROBED_COMMANDS.iter().copied().filter(|c| !env.has_command(c)).collect();
    json!({
        "os": env.os,
        "path": env.path,
        "commands": env.commands_json(),
        "modules": modules,
        "python": {
            "python3": env.has_command("python3"),
            "python": env.has_command("python"),
            "unittest": env.python_for_module("unittest").is_some(),
            "pytest": env.python_for_module("pytest").is_some(),
        },
        "missing": missing,
        "exit_code": run.exit_code,
        "duration_ms": run.duration_ms,
    })
}

/// What the repository declares, and how it declares more.
fn render_declared(declared: &[String]) -> String {
    let has = if declared.is_empty() {
        "The repository declares no tools.".to_owned()
    } else {
        format!("The repository declares: {}.", declared.join(", "))
    };
    format!("{has} {HOW_TO_DECLARE}\n")
}

/// Renders the probe for the model, optionally filtered to one command or module.
fn render(env: &Environment, filter: Option<&str>) -> String {
    if let Some(name) = filter {
        let mut lines = Vec::new();
        let command = env.commands.get(name);
        let module_match = name == "pytest" || name == "unittest";
        if let Some(info) = command {
            let version = if info.version.is_empty() { String::new() } else { format!(" ({})", info.version) };
            lines.push(format!("{name}: {}{version}", info.path));
        } else if !module_match {
            lines.push(format!("{name}: not installed (no such command on PATH)"));
        }
        if module_match {
            for py in ["python3", "python"] {
                if env.has_command(py) {
                    let state = if env.has_module(py, name) { "importable" } else { "missing" };
                    lines.push(format!("{py} module {name}: {state}"));
                }
            }
        }
        if lines.is_empty() {
            return format!("{name}: not installed. Use `env` without a filter to see everything that is available.\n");
        }
        return lines.join("\n") + "\n";
    }
    let mut out = String::new();
    out.push_str("Environment");
    if !env.os.is_empty() {
        out.push_str(&format!(": {}", env.os));
    }
    out.push('\n');
    if !env.path.is_empty() {
        out.push_str(&format!("PATH: {}\n", env.path));
    }
    if env.commands.is_empty() {
        out.push_str("Available commands: none of the probed runtimes were found.\n");
    } else {
        out.push_str(&format!("Available commands ({}):\n", env.commands.len()));
        for (name, info) in &env.commands {
            let version = if info.version.is_empty() { String::new() } else { format!("  {}", info.version) };
            out.push_str(&format!("  {name}  {}{version}\n", info.path));
        }
    }
    let missing: Vec<&str> = PROBED_COMMANDS.iter().copied().filter(|c| !env.has_command(c)).collect();
    if !missing.is_empty() {
        out.push_str(&format!("Not installed: {}\n", missing.join(", ")));
    }
    out.push_str(
        "Of the variables a command gets, only PATH, HOME, LANG and the like are set: give others with it, as in \
         `NAME=value command`.\n",
    );
    if env.has_command("python3") || env.has_command("python") {
        let py3 = env.has_command("python3");
        let py = env.has_command("python");
        let unittest = env.python_for_module("unittest");
        let pytest = env.python_for_module("pytest");
        out.push_str(&format!(
            "Python: python3 {}, python {}; unittest {}, pytest {}\n",
            if py3 { "present" } else { "absent" },
            if py { "present" } else { "absent" },
            unittest.map_or("absent", |_| "available"),
            pytest.map_or("absent", |_| "available"),
        ));
        if !py && let Some(interpreter) = env.python() {
            out.push_str(&format!(
                "Note: `python` is not installed; use `{interpreter}`. Do not add a shim to the repository.\n"
            ));
        }
        if pytest.is_none()
            && let Some(interpreter) = env.python()
        {
            let how = if unittest.is_some() {
                format!("`{interpreter} -m unittest discover -v`")
            } else {
                format!("the standard library (`{interpreter} -m unittest`)")
            };
            out.push_str(&format!(
                "Note: pytest is not installed; use {how} instead of adding a dependency or shim.\n"
            ));
        }
    } else {
        out.push_str("Python: not installed; Python tasks cannot run here.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, run_err};

    fn sample() -> Environment {
        parse_probe(
            "OS\tLinux 6.8.0 x86_64\n\
             PATH\t/usr/local/bin:/usr/bin:/bin\n\
             CMD\tbash\t/usr/bin/bash\tGNU bash 5.2.15\n\
             CMD\tpython3\t/usr/bin/python3\tPython 3.11.2\n\
             CMD\tgit\t/usr/bin/git\tgit version 2.43.0\n\
             MOD\tpython3\tunittest\n",
        )
    }

    #[test]
    fn the_declared_tools_are_listed_with_how_to_declare_more() {
        let none = render_declared(&[]);
        assert!(none.starts_with("The repository declares no tools. To have another"), "{none}");
        let some = render_declared(&["node 22.12.0".into(), "jq (Debian package)".into()]);
        assert!(some.starts_with("The repository declares: node 22.12.0, jq (Debian package). To have"), "{some}");
        assert!(some.contains("`node = \"22\"`") && some.contains("`Aptfile`, one per line"), "{some}");
    }

    #[test]
    fn the_probe_output_parses_commands_modules_and_python_state() {
        let env = sample();
        assert_eq!(env.os, "Linux 6.8.0 x86_64");
        assert_eq!(env.path, "/usr/local/bin:/usr/bin:/bin");
        assert!(env.has_command("python3") && !env.has_command("python") && !env.has_command("node"));
        assert_eq!(env.commands["python3"].version, "Python 3.11.2");
        assert!(env.has_module("python3", "unittest") && !env.has_module("python3", "pytest"));
        assert_eq!(env.python(), Some("python3"));
        assert_eq!(env.python_for_module("pytest"), None);
        let text = render(&env, None);
        assert!(text.contains("Available commands (3):"), "{text}");
        assert!(text.contains("python3  /usr/bin/python3  Python 3.11.2"), "{text}");
        assert!(text.contains("`python` is not installed; use `python3`"), "{text}");
        assert!(text.contains("pytest is not installed") && text.contains("python3 -m unittest discover -v"), "{text}");
        assert!(text.contains("Not installed: python, pytest, node"), "{text}");
    }

    #[test]
    fn when_python_is_named_python_it_is_used_and_unittest_is_reported() {
        let env = parse_probe("CMD\tpython\t/usr/bin/python\tPython 3.10.0\nMOD\tpython\tunittest\n");
        assert_eq!(env.python(), Some("python"));
        assert_eq!(env.python_for_module("unittest"), Some("python"));
        let text = render(&env, None);
        assert!(text.contains("unittest available"), "{text}");
        assert!(!text.contains("use `python`."), "no wrong-interpreter note: {text}");
    }

    #[test]
    fn a_filter_names_one_command_or_module() {
        let env = sample();
        assert_eq!(render(&env, Some("python3")), "python3: /usr/bin/python3 (Python 3.11.2)\n");
        assert!(render(&env, Some("node")).contains("node: not installed"));
        let pytest = render(&env, Some("pytest"));
        assert!(pytest.contains("python3 module pytest: missing"), "{pytest}");
        assert!(!pytest.contains("python module pytest"), "{pytest}");
        assert!(render(&env, Some("rustc")).contains("not installed"));
    }

    #[test]
    fn metadata_carries_commands_modules_and_missing_tools() {
        let env = sample();
        let run = ScriptRun {
            output: String::new(),
            truncated: false,
            exit_code: None,
            signal: None,
            timed_out: false,
            cancelled: false,
            duration_ms: 5,
            output_bytes: 0,
            leftovers_killed: false,
            still_ran: None,
            cleanup_failed: None,
            failed: false,
        };
        let meta = metadata(&env, &run);
        assert_eq!(meta["python"]["python3"], true);
        assert_eq!(meta["python"]["python"], false);
        assert_eq!(meta["python"]["pytest"], false);
        assert_eq!(meta["modules"], json!(["python3:unittest"]));
        assert!(meta["missing"].as_array().unwrap().iter().any(|m| m == "pytest"));
        assert_eq!(meta["commands"]["python3"]["version"], "Python 3.11.2");
    }

    #[tokio::test]
    async fn bad_input_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("env", json!({"surprise": true}), &ctx).await;
        assert!(msg.contains("unknown field `surprise`"), "{msg}");
        let long = "x".repeat(41);
        let msg = run_err("env", json!({"command": long}), &ctx).await;
        assert!(msg.contains("longer than 40"), "{msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_tool_probes_the_environment_it_runs_in() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = crate::testutil::run("env", json!({}), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.starts_with("Environment"), "{}", out.content);
        assert!(out.metadata["commands"].as_object().is_some(), "{:?}", out.metadata);
        assert!(out.metadata["os"].is_string());
        let out = crate::testutil::run("env", json!({"command": "sh"}), &ctx).await;
        assert!(out.content.contains("sh:"), "{}", out.content);
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn env_needs_a_unix_worker() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("env", json!({}), &ctx).await;
        assert!(msg.contains("needs a Unix worker"), "{msg}");
    }
}
