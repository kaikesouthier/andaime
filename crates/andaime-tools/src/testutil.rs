//! Helpers for the unit tests.

use crate::{OutputLimits, PathGuard, ToolCtx};
use andaime_core::ToolOutput;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `dir` with its symbolic links resolved (a temporary directory may sit behind one, as on macOS).
pub(crate) fn real_dir(dir: &Path) -> PathBuf {
    PathGuard::default().resolve(dir, ".").unwrap()
}

/// A context in `dir` that refuses `forbidden`.
pub(crate) fn ctx_in(dir: &Path, forbidden: &[&str]) -> ToolCtx {
    let cwd = real_dir(dir);
    let roots = forbidden.iter().map(|f| cwd.join(f)).collect();
    ToolCtx::new(cwd, Arc::new(PathGuard::new(roots)))
}

/// A context in `dir` with `limits`.
pub(crate) fn ctx_with(dir: &Path, limits: OutputLimits) -> ToolCtx {
    ToolCtx { limits, ..ctx_in(dir, &[]) }
}

/// Runs the named standard tool.
pub(crate) async fn run(tool: &str, input: Value, ctx: &ToolCtx) -> ToolOutput {
    crate::Registry::standard().run(tool, input, ctx).await
}

/// Runs the named standard tool and insists that it succeeded.
pub(crate) async fn run_ok(tool: &str, input: Value, ctx: &ToolCtx) -> ToolOutput {
    let out = run(tool, input, ctx).await;
    assert!(!out.is_error, "{tool} failed: {}", out.content);
    out
}

/// Runs the named standard tool and insists that it failed; returns the message.
pub(crate) async fn run_err(tool: &str, input: Value, ctx: &ToolCtx) -> String {
    let out = run(tool, input, ctx).await;
    assert!(out.is_error, "{tool} should have failed: {}", out.content);
    out.content
}
