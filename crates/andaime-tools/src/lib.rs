//! The tools Andaime's workers run for agents: `read`, `write`, `edit`, `shell`, `grep`, `glob`
//! and `list`, and the web tools `web_fetch` and `browse`.
//!
//! A tool takes JSON input and returns a [`ToolOutput`]. Anything the model should know about (a
//! missing file, a bad regular expression, a command that timed out) comes back as an output with
//! `is_error` set, never as a Rust error: the model reads the message and decides what to do next.
//!
//! Three things bound every call:
//! - a [`PathGuard`] that every path goes through, which keeps the tools out of the worker's own
//!   files (checked after resolving symbolic links), and for a sandboxed agent inside the
//!   agent's folder, where files are then opened from the folder down without following any
//!   link (Linux), so a link swapped in after the check cannot lead out;
//! - [`OutputLimits`], which cap what a call returns and how much a directory walk visits;
//! - a cancellation token in the [`ToolCtx`]: a cancelled call stops its walk or kills its command.
//!
//! `shell` runs its commands on this machine, or through a [`ShellHost`] (the worker's agent
//! sandboxes); so do the web tools their programs (curl, and a real Chromium driven over the
//! DevTools protocol). `test` and `env` run through the same shell host, so they see the same
//! environment. `apply_patch` edits several files atomically with rollback and strict checks.
//! [`Registry::standard`] holds the built-in tools; the worker runs calls through
//! [`Registry::run`]. [`Registry::manifest`] describes every tool (schema, side effects,
//! requirements) for discovery, and [`Registry::with_plugins`] adds operator-supplied custom
//! tools from JSON manifests.

mod beneath;
#[cfg_attr(not(any(unix, test)), expect(dead_code, reason = "commands run on Unix only"))]
mod capture;
mod ctx;
mod diff;
mod edit;
mod env;
mod error;
mod fsutil;
mod glob;
mod grep;
mod guard;
mod hints;
mod host;
mod input;
mod list;
mod patch;
mod plugin;
#[cfg(unix)]
mod process;
mod program;
mod read;
mod registry;
mod shell;
mod test_runner;
mod text;
mod walk;
mod web;
mod write;

#[cfg(test)]
mod testutil;

pub use beneath::read_start;
pub use capture::{SEE_ALL, has_every_failure, shortened};
pub use ctx::{ASKED_BYTES, LiveCalls, OutputLimits, OutputSink, ToolCtx, USUAL_BYTES};
pub use guard::{GuardError, PathGuard};
pub use host::{Prepared, RemoteStop, ShellHost};
pub use patch::patch_target_paths;
pub use plugin::{CustomTool, PluginError, PluginManifest, load_plugins};
pub use program::program;
pub use registry::Registry;
pub use web::{Fetched, WebSettings, read_page};

use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A tool's metadata for discovery: its model-facing declaration plus side effects and
/// requirements. The same fields travel on the wire as `andaime_proto::ToolManifest`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolManifest {
    /// The name the model calls it by.
    pub name: String,
    pub description: String,
    /// The JSON Schema object describing its arguments, as offered to a model.
    #[serde(default)]
    pub parameters: Value,
    /// The tool never changes files or runs commands that change them.
    #[serde(default)]
    pub read_only: bool,
    /// The tool can create, change, move or delete files.
    #[serde(default)]
    pub mutates_files: bool,
    /// What a caller or worker must provide to run it: `fs`, `shell`, `sandbox`, `network`,
    /// `custom`, and so on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// Registered from an operator-supplied manifest rather than built in.
    #[serde(default)]
    pub custom: bool,
}

/// One tool: its declaration for the model, and how to run a call.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The name, description and JSON Schema the model is offered.
    fn spec(&self) -> ToolSpec;

    /// Runs one call. Every failure, invalid input included, is an output with `is_error` set.
    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput;

    /// Whether the tool changes nothing in the workspace or on the machine.
    fn read_only(&self) -> bool {
        false
    }

    /// Whether the tool can create, change, move or delete files.
    fn mutates_files(&self) -> bool {
        false
    }

    /// Capability labels the tool needs, such as `fs`, `shell`, `sandbox`, `network` or `unix`.
    fn requires(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// What planners and the controller can discover about the tool: its model-facing schema
    /// plus side effects and requirements.
    fn manifest(&self) -> ToolManifest {
        let spec = self.spec();
        ToolManifest {
            name: spec.name,
            description: spec.description,
            parameters: spec.parameters,
            read_only: self.read_only(),
            mutates_files: self.mutates_files(),
            requires: self.requires().into_iter().map(str::to_owned).collect(),
            custom: false,
        }
    }
}
