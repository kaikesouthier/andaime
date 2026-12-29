//! The tools that run on a worker, and which of them an agent is offered there.

use crate::run::prove::tool::PROVE;
use crate::run::prove::write::TRY_TEST;
use andaime_agent::Role;

/// The tools a worker runs for agents.
pub const WORKER_TOOLS: &[&str] = &[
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
/// The tool that reads a page of the web. A project that reads under a limit gets its pages from the
/// controller ([`reading`](crate::reading)), every other one from its worker.
pub const WEB_FETCH: &str = "web_fetch";
/// The worker tools that only read: several calls of one answer may run at once. `env` only
/// probes the environment (through the same shell host as `shell`).
pub const READ_ONLY_TOOLS: &[&str] = &["read", "grep", "glob", "list", "env"];

/// Whether an agent of `role` is offered `tool`. `browse` (a whole browser) is for researchers;
/// builders read the web with `web_fetch` and `web_search`. `look` shows the pages of the project:
/// it is for those who build them and those who judge them. `release_lease` is for builders (a
/// researcher has no write lease to release). `spawn_helper` is offered to builders and
/// researchers only when helper tasks are enabled. Every other tool (`apply_patch`, `test`,
/// `env`, `note_search`, `todo`, …) goes to every role that gets the worker tools.
#[must_use]
pub fn offered(role: Role, tool: &str, helpers_enabled: bool) -> bool {
    match tool {
        "browse" => matches!(role, Role::Researcher),
        "look" => matches!(role, Role::Builder | Role::Auditor),
        "release_lease" | PROVE => matches!(role, Role::Builder),
        TRY_TEST => matches!(role, Role::Builder | Role::Researcher),
        "spawn_helper" => helpers_enabled && matches!(role, Role::Builder | Role::Researcher),
        _ => true,
    }
}

/// The worker tools of this build, with their schemas and requirements, in registry order.
#[must_use]
pub fn worker_tool_manifest() -> Vec<andaime_proto::ToolManifest> {
    andaime_tools::Registry::standard()
        .manifest()
        .into_iter()
        .filter(|m| WORKER_TOOLS.contains(&m.name.as_str()))
        .map(proto_manifest)
        .collect()
}

fn proto_manifest(m: andaime_tools::ToolManifest) -> andaime_proto::ToolManifest {
    andaime_proto::ToolManifest {
        name: m.name,
        description: m.description,
        parameters: m.parameters,
        read_only: m.read_only,
        mutates_files: m.mutates_files,
        requires: m.requires,
        custom: m.custom,
    }
}

/// The worker tools a connected worker reports, from its capabilities. A worker that sent no
/// tool list (an older build, or a fake link) is offered the compiled worker tools.
#[must_use]
pub fn worker_tools_for(caps: Option<&andaime_proto::Capabilities>) -> Vec<andaime_proto::ToolManifest> {
    let all = worker_tool_manifest();
    match caps.filter(|c| !c.tools.is_empty()) {
        Some(caps) => all.into_iter().filter(|m| caps.tools.iter().any(|t| t == &m.name)).collect(),
        None => all,
    }
}

/// Whether `caps` says the worker runs `tool`. A worker that reported no tool list is assumed
/// to run the compiled tools; one that reported a list must name the tool.
#[must_use]
pub fn worker_supports(caps: Option<&andaime_proto::Capabilities>, tool: &str) -> bool {
    match caps.filter(|c| !c.tools.is_empty()) {
        Some(caps) => caps.tools.iter().any(|t| t == tool),
        None => true,
    }
}
