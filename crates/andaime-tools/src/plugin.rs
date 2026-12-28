//! Custom tools: a minimal, offline plugin seam.
//!
//! An operator can drop JSON manifests into a directory (or add a [`PluginManifest`] to a
//! [`crate::Registry`]) to register a tool without rebuilding Andaime. Each manifest declares the
//! model-facing schema and a command to exec. The command runs through the same shell runner as
//! `shell` (inside the agent's sandbox by default, with the same timeout, cancellation, cleanup
//! and output limits), receives the call's JSON input as its last argument (or where `{input}`
//! appears in the argv), and returns its output. There is no network or Node runtime dependency.

use crate::error::ToolError;
use crate::shell::run_script;
use crate::{Registry, Tool, ToolCtx, ToolManifest};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// The longest custom tool description kept.
const MAX_DESCRIPTION_CHARS: usize = 2000;
/// The most arguments a plugin command may have.
const MAX_ARGS: usize = 32;
/// The longest single argument, in bytes.
const MAX_ARG_BYTES: usize = 4096;
/// The largest JSON input passed to a plugin, in bytes.
const MAX_INPUT_BYTES: usize = 512 * 1024;
/// The longest timeout a manifest may ask for, in seconds.
const MAX_TIMEOUT_SECS: u64 = 3600;
/// Bytes of output kept free for the closing status line.
const STATUS_RESERVE: usize = 300;
/// The names of the built-in tools a plugin may not shadow.
const BUILTIN_NAMES: [&str; 13] = [
    "read",
    "write",
    "edit",
    "apply_patch",
    "shell",
    "test",
    "env",
    "grep",
    "glob",
    "list",
    "web_fetch",
    "browse",
    "look",
];

/// Why a plugin manifest was refused.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("{0}")]
    Invalid(String),
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

impl PluginError {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

/// An operator-supplied custom tool manifest.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    /// The tool name; lowercase letters, digits, `_` and `-`, not a built-in name.
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object. Defaults to an empty object schema.
    #[serde(default = "default_parameters")]
    pub parameters: Value,
    /// The program and fixed arguments to exec. The call's JSON input is appended as the last
    /// argument, or replaces a `"{input}"` entry.
    pub command: Vec<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub mutates_files: bool,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Run on the worker host (outside an agent sandbox). Off by default: a custom tool runs
    /// inside the agent's sandbox like `shell`.
    #[serde(default)]
    pub allow_host: bool,
    /// Extra capability labels reported in the tool manifest, such as `network`.
    #[serde(default)]
    pub requires: Vec<String>,
}

fn default_parameters() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

fn default_timeout() -> u64 {
    60
}

impl PluginManifest {
    /// Parses and validates a manifest from JSON text.
    ///
    /// # Errors
    /// The JSON does not fit the manifest fields, or a field is invalid.
    pub fn parse(text: &str) -> Result<Self, PluginError> {
        let manifest: Self =
            serde_json::from_str(text).map_err(|e| PluginError::invalid(format!("invalid manifest: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Checks every field.
    ///
    /// # Errors
    /// The first invalid field, named in the message.
    pub fn validate(&self) -> Result<(), PluginError> {
        if !valid_tool_name(&self.name) {
            return Err(PluginError::invalid(format!(
                "name `{}` must be 1 to 40 lowercase letters, digits, `_` or `-`, starting with a letter",
                self.name
            )));
        }
        if BUILTIN_NAMES.contains(&self.name.as_str()) {
            return Err(PluginError::invalid(format!(
                "name `{}` is a built-in tool and cannot be replaced by a plugin",
                self.name
            )));
        }
        if self.description.trim().is_empty() {
            return Err(PluginError::invalid("description is empty"));
        }
        if self.description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(PluginError::invalid(format!("description is longer than {MAX_DESCRIPTION_CHARS} characters")));
        }
        let schema_ok = self.parameters.is_object()
            && self.parameters.get("type").and_then(Value::as_str) == Some("object")
            && self.parameters.get("properties").is_some_and(Value::is_object);
        if !schema_ok {
            return Err(PluginError::invalid(
                "parameters must be a JSON Schema object with \"type\": \"object\" and a \"properties\" object",
            ));
        }
        if self.command.is_empty() {
            return Err(PluginError::invalid("command is empty"));
        }
        if self.command.len() > MAX_ARGS {
            return Err(PluginError::invalid(format!("command has more than {MAX_ARGS} arguments")));
        }
        for (i, arg) in self.command.iter().enumerate() {
            if arg.is_empty() {
                return Err(PluginError::invalid(format!("command argument {} is empty", i + 1)));
            }
            if arg.contains('\0') {
                return Err(PluginError::invalid(format!("command argument {} contains a NUL byte", i + 1)));
            }
            if arg.len() > MAX_ARG_BYTES {
                return Err(PluginError::invalid(format!(
                    "command argument {} is longer than {MAX_ARG_BYTES} bytes",
                    i + 1
                )));
            }
        }
        if self.command.first().is_some_and(|first| first == "{input}") {
            return Err(PluginError::invalid("command cannot start with `{input}`: give a program first"));
        }
        if self.timeout_secs == 0 || self.timeout_secs > MAX_TIMEOUT_SECS {
            return Err(PluginError::invalid(format!("timeout_secs must be between 1 and {MAX_TIMEOUT_SECS}")));
        }
        if self.requires.len() > 8 {
            return Err(PluginError::invalid("requires has more than 8 entries"));
        }
        for entry in &self.requires {
            if entry.trim().is_empty()
                || entry.len() > 32
                || !entry.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(PluginError::invalid(format!(
                    "requires entry `{entry}` must be 1 to 32 letters, digits, `_` or `-`"
                )));
            }
        }
        Ok(())
    }

    /// The manifest a planner or the controller sees for this tool.
    #[must_use]
    pub fn tool_manifest(&self) -> ToolManifest {
        let mut requires = self.requires.clone();
        requires.push("custom".to_owned());
        requires.push("shell".to_owned());
        if !self.allow_host && !requires.iter().any(|r| r == "sandbox") {
            requires.push("sandbox".to_owned());
        }
        ToolManifest {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            read_only: self.read_only,
            mutates_files: self.mutates_files,
            requires,
            custom: true,
        }
    }
}

fn valid_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && name.len() <= 40
}

/// A registered custom tool: its manifest and the command it runs.
pub struct CustomTool {
    manifest: PluginManifest,
    tool_manifest: ToolManifest,
}

impl CustomTool {
    /// Validates `manifest` and makes the tool.
    ///
    /// # Errors
    /// The manifest is invalid.
    pub fn new(manifest: PluginManifest) -> Result<Self, PluginError> {
        manifest.validate()?;
        let tool_manifest = manifest.tool_manifest();
        Ok(Self { manifest, tool_manifest })
    }

    #[must_use]
    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    /// The shell script that runs the plugin with `input` as its JSON argument.
    fn script(&self, input_json: &str) -> String {
        let quoted_input = shell_quote(input_json);
        let mut used = false;
        let mut parts = Vec::with_capacity(self.manifest.command.len() + 1);
        for arg in &self.manifest.command {
            if arg == "{input}" {
                parts.push(quoted_input.clone());
                used = true;
            } else {
                parts.push(shell_quote(arg));
            }
        }
        if !used {
            parts.push(quoted_input);
        }
        let program = parts.first().cloned().unwrap_or_default();
        let rest = parts.get(1..).unwrap_or_default().join(" ");
        if rest.is_empty() { format!("exec {program}") } else { format!("exec {program} {rest}") }
    }
}

/// `s` as one POSIX shell word: single-quoted, with embedded single quotes escaped.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[async_trait]
impl Tool for CustomTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.manifest.name.clone(),
            description: self.manifest.description.clone(),
            parameters: self.manifest.parameters.clone(),
        }
    }

    fn manifest(&self) -> ToolManifest {
        self.tool_manifest.clone()
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        self.call(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }
}

impl CustomTool {
    async fn call(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        if !self.manifest.allow_host && ctx.shell_host.is_none() {
            return Err(ToolError::Input(format!(
                "custom tool `{}` is not allowed to run on the worker host; it runs only in an agent sandbox",
                self.manifest.name
            )));
        }
        let input = if input.is_null() { json!({}) } else { input };
        if !input.is_object() {
            return Err(ToolError::Input(format!(
                "invalid input: expected a JSON object with the tool's parameters, got {}",
                match &input {
                    Value::Array(_) => "an array",
                    Value::String(_) => "a string",
                    Value::Number(_) => "a number",
                    Value::Bool(_) => "a boolean",
                    _ => "a value",
                }
            )));
        }
        let input_json = serde_json::to_string(&input).map_err(|e| ToolError::Input(format!("invalid input: {e}")))?;
        if input_json.len() > MAX_INPUT_BYTES {
            return Err(ToolError::Input(format!("input is larger than {MAX_INPUT_BYTES} bytes")));
        }
        let cwd = ctx.guard.resolve(&ctx.cwd, ".")?;
        let script = self.script(&input_json);
        let run = run_script(&script, &cwd, self.manifest.timeout_secs, ctx, STATUS_RESERVE).await?;
        let ok = run.exit_code == Some(0) && !run.failed;
        let mut content = run.output.clone();
        if !ok {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&run.status_line(self.manifest.timeout_secs));
        }
        let metadata = json!({
            "custom": true,
            "tool": self.manifest.name,
            "exit_code": run.exit_code,
            "signal": run.signal,
            "timed_out": run.timed_out,
            "cancelled": run.cancelled,
            "duration_ms": run.duration_ms,
            "output_bytes": run.output_bytes,
            "cleanup_failed": run.cleanup_failed.is_some(),
        });
        let out = if ok { ToolOutput::ok(content) } else { ToolOutput::error(content) };
        Ok(out.with_metadata(metadata).truncated(run.truncated))
    }
}

/// Loads every `*.json` manifest in `dir`, sorted by file name. A missing directory is no
/// plugins; a malformed manifest is an error naming the file.
///
/// # Errors
/// The directory cannot be read, a manifest is invalid, or two manifests name the same tool.
pub fn load_plugins(dir: &Path) -> Result<Vec<Arc<dyn Tool>>, PluginError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(PluginError::Io { path: dir.display().to_string(), source }),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PluginError::Io { path: dir.display().to_string(), source })?;
        let path = entry.path();
        let is_json = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if is_json && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    let mut tools: Vec<Arc<dyn Tool>> = Vec::with_capacity(files.len());
    let mut names = std::collections::HashSet::new();
    for path in files {
        let text = std::fs::read_to_string(&path)
            .map_err(|source| PluginError::Io { path: path.display().to_string(), source })?;
        let manifest = PluginManifest::parse(&text).map_err(|e| {
            let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("plugin.json");
            PluginError::invalid(format!("{file}: {e}"))
        })?;
        if !names.insert(manifest.name.clone()) {
            return Err(PluginError::invalid(format!("two plugins define the tool `{}`", manifest.name)));
        }
        let tool = CustomTool::new(manifest)?;
        tools.push(Arc::new(tool));
    }
    Ok(tools)
}

impl Registry {
    /// Adds every plugin in `dir` to this registry. A plugin may not shadow a tool already here.
    ///
    /// # Errors
    /// The plugins directory cannot be read, a manifest is invalid, or a plugin's name is taken.
    pub fn with_plugins(mut self, dir: &Path) -> Result<Self, PluginError> {
        for tool in load_plugins(dir)? {
            let name = tool.spec().name;
            if self.get(&name).is_some() {
                return Err(PluginError::invalid(format!("plugin `{name}` shadows a tool that is already registered")));
            }
            self.add(tool);
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::ctx_in;
    use serde_json::json;

    fn manifest_json(name: &str) -> String {
        json!({
            "name": name,
            "description": "A test tool.",
            "parameters": {"type": "object", "properties": {"x": {"type": "string"}}, "additionalProperties": false},
            "command": ["/bin/echo", "{input}"],
            "allow_host": true,
            "read_only": true
        })
        .to_string()
    }

    #[test]
    fn manifests_validate_names_schemas_and_commands() {
        let ok = PluginManifest::parse(&manifest_json("my_tool")).unwrap();
        assert_eq!(ok.timeout_secs, 60);
        let tm = ok.tool_manifest();
        assert!(tm.custom && tm.read_only && tm.requires.iter().any(|r| r == "custom"));
        assert!(!tm.requires.iter().any(|r| r == "sandbox"), "allow_host");
        let sandboxed =
            PluginManifest { allow_host: false, ..PluginManifest::parse(&manifest_json("my_tool")).unwrap() };
        assert!(sandboxed.tool_manifest().requires.iter().any(|r| r == "sandbox"));
        for (text, want) in [
            (manifest_json("BadName"), "lowercase letters"),
            (manifest_json("read"), "built-in"),
            (manifest_json(&"a".repeat(41)), "name `"),
            (r#"{"name":"t","description":"d","command":[]}"#.to_owned(), "command is empty"),
            (r#"{"name":"t","description":" ","command":["x"]}"#.to_owned(), "description is empty"),
            (
                r#"{"name":"t","description":"d","parameters":{"type":"string"},"command":["x"]}"#.to_owned(),
                "parameters must be",
            ),
            (r#"{"name":"t","description":"d","command":["x"],"timeout_secs":0}"#.to_owned(), "timeout_secs"),
            (r#"{"name":"t","description":"d","command":["x"],"timeout_secs":99999}"#.to_owned(), "timeout_secs"),
            (r#"{"name":"t","description":"d","command":["x"],"surprise":1}"#.to_owned(), "unknown field"),
            (r#"{"name":"t","description":"d","command":["x"],"requires":["bad label"]}"#.to_owned(), "requires"),
        ] {
            let err = PluginManifest::parse(&text).unwrap_err().to_string();
            assert!(err.contains(want), "missing {want:?} in {err}");
        }
        let nul = PluginManifest { command: vec!["x".into(), "a\0b".into()], ..ok };
        assert!(nul.validate().unwrap_err().to_string().contains("NUL"));
    }

    #[test]
    fn scripts_quote_arguments_and_place_the_input_safely() {
        let m = PluginManifest {
            name: "echo_tool".into(),
            description: "d".into(),
            parameters: default_parameters(),
            command: vec!["/bin/echo".into(), "it's".into()],
            read_only: true,
            mutates_files: false,
            timeout_secs: 30,
            allow_host: true,
            requires: Vec::new(),
        };
        let tool = CustomTool::new(m.clone()).unwrap();
        let script = tool.script(r#"{"q":"a b"}"#);
        assert_eq!(script, r#"exec '/bin/echo' 'it'\''s' '{"q":"a b"}'"#);
        let with_placeholder = CustomTool::new(PluginManifest {
            command: vec!["/bin/tool".into(), "--json".into(), "{input}".into(), "--end".into()],
            ..m
        })
        .unwrap();
        assert_eq!(with_placeholder.script(r#"{"a":1}"#), r#"exec '/bin/tool' '--json' '{"a":1}' '--end'"#);
    }

    #[test]
    fn loading_a_directory_sorts_and_reports_bad_or_duplicate_manifests() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_plugins(&dir.path().join("missing")).unwrap().is_empty());
        std::fs::write(dir.path().join("b.json"), manifest_json("tool_b")).unwrap();
        std::fs::write(dir.path().join("a.json"), manifest_json("tool_a")).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
        let tools = load_plugins(dir.path()).unwrap();
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["tool_a", "tool_b"]);
        assert_eq!(tools[0].manifest().name, "tool_a");
        assert!(tools[0].manifest().custom);

        std::fs::write(dir.path().join("c.json"), manifest_json("tool_a")).unwrap();
        let err = match load_plugins(dir.path()) {
            Ok(_) => panic!("duplicate plugins must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("two plugins define the tool `tool_a`"), "{err}");
        std::fs::remove_file(dir.path().join("c.json")).unwrap();

        std::fs::write(dir.path().join("bad.json"), "{}").unwrap();
        let err = match load_plugins(dir.path()) {
            Ok(_) => panic!("an invalid manifest must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("bad.json") && err.contains("manifest"), "{err}");
    }

    #[test]
    fn a_plugin_cannot_shadow_an_existing_registry_tool() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = PluginManifest {
            name: "already".into(),
            description: "d".into(),
            parameters: default_parameters(),
            command: vec!["/bin/true".into()],
            read_only: true,
            mutates_files: false,
            timeout_secs: 10,
            allow_host: true,
            requires: Vec::new(),
        };
        std::fs::write(dir.path().join("p.json"), serde_json::to_string(&manifest).unwrap()).unwrap();
        // An empty registry accepts the plugin...
        let ok = Registry::standard().with_plugins(dir.path()).unwrap();
        assert!(ok.get("already").is_some());
        // ...but one that already has a tool of that name refuses it.
        let mut r = Registry::standard();
        r.add(Arc::new(CustomTool::new(manifest).unwrap()));
        let err = match r.with_plugins(dir.path()) {
            Ok(_) => panic!("a plugin shadowing an existing tool must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("shadows a tool"), "{err}");
    }

    #[tokio::test]
    async fn a_sandbox_only_plugin_refuses_to_run_on_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = PluginManifest {
            name: "needs_box".into(),
            description: "d".into(),
            parameters: default_parameters(),
            command: vec!["/bin/true".into()],
            read_only: true,
            mutates_files: false,
            timeout_secs: 10,
            allow_host: false,
            requires: Vec::new(),
        };
        let mut registry = Registry::standard();
        registry.add(Arc::new(CustomTool::new(manifest).unwrap()));
        assert!(registry.manifest().iter().any(|m| m.name == "needs_box" && m.custom));
        let ctx = ctx_in(dir.path(), &[]);
        let msg = match registry.run("needs_box", json!({}), &ctx).await {
            out if out.is_error => out.content,
            out => panic!("expected an error, got {}", out.content),
        };
        assert!(msg.contains("only in an agent sandbox"), "{msg}");
        let msg = match registry.run("needs_box", json!(["x"]), &ctx).await {
            out if out.is_error => out.content,
            out => panic!("expected an error, got {}", out.content),
        };
        assert!(msg.contains("only in an agent sandbox"), "the sandbox check comes first: {msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_plugin_runs_its_command_and_gets_the_json_input() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = PluginManifest::parse(&manifest_json("echo_tool")).unwrap();
        let mut registry = Registry::standard();
        registry.add(Arc::new(CustomTool::new(manifest).unwrap()));
        let ctx = ctx_in(dir.path(), &[]);
        let out = registry.run("echo_tool", json!({"x": "hello"}), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content.trim(), r#"{"x":"hello"}"#);
        assert_eq!(out.metadata["custom"], true);
        assert_eq!(out.metadata["exit_code"], 0);
        // A failing command is an error output carrying its exit status.
        let fail = PluginManifest {
            command: vec!["/bin/sh".into(), "-c".into(), "echo bad >&2; exit 7".into(), "sh".into()],
            ..PluginManifest::parse(&manifest_json("fail_tool")).unwrap()
        };
        registry.add(Arc::new(CustomTool::new(fail).unwrap()));
        let out = registry.run("fail_tool", json!({}), &ctx).await;
        assert!(
            out.is_error && out.content.contains("bad") && out.content.contains("[exit code: 7]"),
            "{}",
            out.content
        );
        assert_eq!(out.metadata["exit_code"], 7);
    }
}
