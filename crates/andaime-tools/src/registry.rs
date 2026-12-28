//! [`Registry`]: the tools a worker offers, looked up by name.

use crate::edit::EditTool;
use crate::env::EnvTool;
use crate::fsutil::FileLocks;
use crate::glob::GlobTool;
use crate::grep::GrepTool;
use crate::list::ListTool;
use crate::patch::ApplyPatchTool;
use crate::read::ReadTool;
use crate::shell::ShellTool;
use crate::test_runner::TestTool;
use crate::text::floor_boundary;
use crate::web::{BrowseTool, LookTool, Web, WebFetchTool, WebSettings};
use crate::write::WriteTool;
use crate::{Tool, ToolCtx, ToolManifest};
use andaime_core::{ToolOutput, ToolSpec};
use serde_json::Value;
use std::fmt;
use std::sync::Arc;
use tokio::time::Instant;

/// The tools a worker runs, in a fixed order.
pub struct Registry {
    tools: Vec<(String, Arc<dyn Tool>)>,
}

impl Registry {
    /// All built-in tools: `read`, `write`, `edit`, `apply_patch`, `shell`, `test`, `env`,
    /// `grep`, `glob`, `list`, `web_fetch`, `browse`, `look`. The file-changing tools (`write`, `edit`,
    /// `apply_patch`) share one set of per-file locks, so calls changing the same file run one
    /// at a time; the web tools share one pace per host.
    #[must_use]
    pub fn standard() -> Self {
        Self::with_web(WebSettings::default())
    }

    /// [`Registry::standard`], with the web tools set up as `web` says.
    #[must_use]
    pub fn with_web(web: WebSettings) -> Self {
        let locks = Arc::new(FileLocks::default());
        let web = Arc::new(Web::new(web));
        let tools: [Arc<dyn Tool>; 13] = [
            Arc::new(ReadTool),
            Arc::new(WriteTool::new(Arc::clone(&locks))),
            Arc::new(EditTool::new(Arc::clone(&locks))),
            Arc::new(ApplyPatchTool::new(locks)),
            Arc::new(ShellTool),
            Arc::new(TestTool),
            Arc::new(EnvTool),
            Arc::new(GrepTool),
            Arc::new(GlobTool),
            Arc::new(ListTool),
            Arc::new(WebFetchTool::new(Arc::clone(&web))),
            Arc::new(BrowseTool::new(Arc::clone(&web))),
            Arc::new(LookTool::new(web)),
        ];
        Self { tools: tools.into_iter().map(|tool| (tool.spec().name, tool)).collect() }
    }

    /// Adds a tool after the standard ones (a worker's own tools, such as `repo`). A tool
    /// with the name of one already there replaces it.
    pub fn add(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.tools.retain(|(n, _)| *n != name);
        self.tools.push((name, tool));
    }

    /// The declarations to offer a model.
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(_, tool)| tool.spec()).collect()
    }

    /// The metadata and schema of every tool, for capability discovery.
    #[must_use]
    pub fn manifest(&self) -> Vec<ToolManifest> {
        self.tools.iter().map(|(_, tool)| tool.manifest()).collect()
    }

    /// The metadata and schema of the tool called `name`.
    #[must_use]
    pub fn manifest_of(&self, name: &str) -> Option<ToolManifest> {
        self.tools.iter().find(|(n, _)| n == name).map(|(_, tool)| tool.manifest())
    }

    /// The tool names, in order.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// The tool called `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|(n, _)| n == name).map(|(_, tool)| Arc::clone(tool))
    }

    /// Runs one call. An unknown tool or invalid input is an error output; the content never
    /// exceeds `ctx.limits.max_bytes`.
    pub async fn run(&self, name: &str, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(tool) = self.get(name) else {
            return ToolOutput::error(format!("unknown tool `{name}`; the tools are {}", self.names().join(", ")));
        };
        let started = Instant::now();
        tracing::debug!(tool = name, "tool call started");
        let out = cap_content(tool.run(input, ctx).await, ctx.limits.max_bytes);
        tracing::debug!(
            tool = name,
            is_error = out.is_error,
            truncated = out.truncated,
            elapsed_ms = started.elapsed().as_millis(),
            "tool call finished"
        );
        out
    }
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry").field("tools", &self.names()).finish()
    }
}

/// The note that ends content cut by [`cap_content`].
const CUT_NOTE: &str = "\n[output cut to fit the size limit]";

/// Cuts `out.content` to `max` bytes. The tools keep to the limit themselves; this is the
/// backstop that makes it a guarantee.
fn cap_content(mut out: ToolOutput, max: usize) -> ToolOutput {
    if out.content.len() <= max {
        return out;
    }
    let keep = floor_boundary(&out.content, max.saturating_sub(CUT_NOTE.len()));
    out.content.truncate(keep);
    if out.content.len() + CUT_NOTE.len() <= max {
        out.content.push_str(CUT_NOTE);
    }
    out.truncated(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, run};
    use serde_json::json;

    const NAMES: [&str; 13] = [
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

    #[test]
    fn the_standard_registry_has_the_thirteen_tools_in_order() {
        let registry = Registry::standard();
        assert_eq!(registry.names(), NAMES);
        assert!(registry.get("grep").is_some());
        assert!(registry.get("bash").is_none());
        assert_eq!(format!("{registry:?}"), format!("Registry {{ tools: {NAMES:?} }}"));
    }

    #[test]
    fn the_manifest_declares_schemas_side_effects_and_requirements() {
        let registry = Registry::standard();
        let manifest = registry.manifest();
        assert_eq!(manifest.len(), NAMES.len());
        let by = |name: &str| manifest.iter().find(|m| m.name == name).unwrap_or_else(|| panic!("{name}"));
        for read in ["read", "grep", "glob", "list"] {
            assert!(by(read).read_only && !by(read).mutates_files, "{read}");
        }
        for write in ["write", "edit", "apply_patch"] {
            assert!(!by(write).read_only && by(write).mutates_files, "{write}");
        }
        assert!(by("apply_patch").requires.iter().any(|r| r == "fs"));
        assert!(by("shell").requires.iter().any(|r| r == "shell"));
        for browser in ["browse", "look"] {
            assert!(by(browser).requires.iter().any(|r| r == "sandbox"), "{browser}");
        }
        assert!(!by("look").read_only, "its build writes in the checkout");
        assert!(by("env").read_only && by("test").requires.iter().any(|r| r == "shell"));
        assert!(!manifest.iter().any(|m| m.custom), "built-ins are not custom");
        assert_eq!(registry.manifest_of("env").unwrap().name, "env");
        assert!(registry.manifest_of("nope").is_none());
    }

    #[test]
    fn every_spec_has_an_object_schema_that_matches_its_parameters() {
        for spec in Registry::standard().specs() {
            let schema = &spec.parameters;
            let name = &spec.name;
            assert!(!spec.description.is_empty(), "{name}");
            assert_eq!(schema["type"], "object", "{name}");
            let properties = schema["properties"].as_object().unwrap_or_else(|| panic!("{name}: properties"));
            assert!(!properties.is_empty(), "{name}");
            for (property, definition) in properties {
                assert!(definition["type"].is_string(), "{name}.{property} has no type");
            }
            for field in schema["required"].as_array().into_iter().flatten() {
                let field = field.as_str().unwrap();
                assert!(properties.contains_key(field), "{name} requires `{field}`, which is not a property");
            }
        }
    }

    /// Every result stays in the agent's memory: none may fill it.
    #[tokio::test]
    async fn no_tool_that_reads_returns_more_than_its_share_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let text: String = (0..3000).map(|i| format!("line {i} with a few words in it\n")).collect();
        std::fs::write(dir.path().join("long.txt"), text).unwrap();
        for i in 0..450 {
            std::fs::write(dir.path().join(format!("a-file-with-a-rather-long-name-{i:04}.txt")), "x").unwrap();
        }
        let ctx = ctx_in(dir.path(), &[]);
        for (name, input, rest) in [
            ("read", json!({"path": "long.txt"}), "continue with offset="),
            ("grep", json!({"pattern": "with|x", "mode": "content", "context": 3}), "narrow the pattern"),
            ("glob", json!({"pattern": "*"}), "narrow the pattern"),
            ("list", json!({}), "list a subdirectory"),
        ] {
            let out = run(name, input, &ctx).await;
            let len = out.content.len();
            assert!(len <= crate::USUAL_BYTES && len > 9_000, "{name}: {len}");
            assert!(out.content.lines().last().unwrap().contains(rest), "{name} says how to get the rest");
        }
        let more = run("read", json!({"path": "long.txt", "limit": 3000}), &ctx).await.content.len();
        assert!(more > 28_000 && more <= 30_000, "{more}");
    }

    #[tokio::test]
    async fn every_tool_refuses_unknown_parameters_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        for name in NAMES {
            let out = run(name, json!({"surprise": 1}), &ctx).await;
            assert!(out.is_error, "{name}");
            assert!(
                out.content.starts_with("invalid input:") && out.content.contains("`surprise`"),
                "{name}: {}",
                out.content
            );
        }
    }

    #[tokio::test]
    async fn non_object_input_and_unknown_tools_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = run("read", json!(["a.txt"]), &ctx).await;
        assert!(out.is_error);
        assert_eq!(out.content, "invalid input: expected a JSON object with the tool's parameters, got an array");
        let out = run("bash", json!({}), &ctx).await;
        assert!(out.is_error);
        assert_eq!(
            out.content,
            "unknown tool `bash`; the tools are read, write, edit, apply_patch, shell, test, env, grep, glob, list, web_fetch, browse, look"
        );
    }

    #[test]
    fn content_over_the_limit_is_cut_with_a_note() {
        let out = cap_content(ToolOutput::ok("x".repeat(500)), 100);
        assert!(out.truncated);
        assert_eq!(out.content.len(), 100);
        assert!(out.content.ends_with(CUT_NOTE));
        let out = cap_content(ToolOutput::ok("日".repeat(100)), 50);
        assert!(out.content.len() <= 50 && out.content.starts_with('日'));
        let out = cap_content(ToolOutput::ok("x".repeat(500)), 10);
        assert_eq!(out.content, "", "no room for the note: just cut");
        let out = cap_content(ToolOutput::error("short"), 100);
        assert!(out.is_error && !out.truncated);
        assert_eq!(out.content, "short");
    }
}
