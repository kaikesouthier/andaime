//! Where an audit reads: the checkout on the worker, and nothing beside it.

use super::TOOL_TIMEOUT;
use crate::run::RunCtx;
use crate::run::gate::{ExecCall, GateExec};
use crate::run::repo::{self, PWD_TIMEOUT_SECS};
use crate::sandbox::WORKDIR;
use andaime_agent::PathRules;
use std::sync::Arc;

/// The checkout's absolute path on the worker, as `pwd` there says it, bound to the worker's
/// workspace root (a `pwd` with no `cwd`): the checkout path must be exactly `<root>/<rel>`, not
/// merely end with `/<rel>`. Fails closed: an error, a relative path, an inconsistent root, or a
/// path that is not the checkout the audit was given leaves the audit without a confined workspace.
/// In a sandbox of its own the checkout is all there is, at the one place sandboxes have it.
pub(crate) async fn workspace(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    (worker, cwd, exec_prefix): (&str, &str, &str),
) -> Result<String, String> {
    let ask = ExecCall {
        worker: worker.to_owned(),
        id: format!("{exec_prefix}.pwd"),
        tool: "shell".into(),
        input: repo::pwd_input(Some(PWD_TIMEOUT_SECS)),
        cwd: Some(cwd.to_owned()),
        timeout: TOOL_TIMEOUT,
    };
    let out = exec.exec(ask, &ctx.shutdown).await.map_err(|e| format!("pwd did not run in the checkout: {e}"))?;
    if out.is_error {
        return Err(format!("pwd failed in the checkout: {}", repo::first_line(&out.content)));
    }
    let path = repo::pwd_path(&out.content)
        .ok_or_else(|| format!("pwd did not answer with an absolute path: {}", repo::first_line(&out.content)))?;
    if exec.sandboxed(worker, cwd) {
        return if path == WORKDIR {
            Ok(path)
        } else {
            Err(format!("the sandbox's checkout is at {path}, not {WORKDIR}"))
        };
    }
    let root_ask = ExecCall {
        worker: worker.to_owned(),
        id: format!("{exec_prefix}.workspace"),
        tool: "shell".into(),
        input: repo::pwd_input(Some(PWD_TIMEOUT_SECS)),
        cwd: None,
        timeout: TOOL_TIMEOUT,
    };
    let out = exec.exec(root_ask, &ctx.shutdown).await.map_err(|e| format!("pwd did not run in the workspace: {e}"))?;
    if out.is_error {
        return Err(format!("pwd failed in the workspace: {}", repo::first_line(&out.content)));
    }
    let root = repo::pwd_path(&out.content).ok_or_else(|| {
        format!("the workspace pwd did not answer with an absolute path: {}", repo::first_line(&out.content))
    })?;
    if !path_names_dir(&root, &path, cwd) {
        return Err(format!("the workspace {path} is not the checkout `{cwd}` under {root}"));
    }
    Ok(path)
}

/// Whether `path` is exactly the absolute location of the workspace-relative directory `rel`
/// under the worker's absolute workspace `root` (POSIX or Windows separators, trailing slash
/// ignored). A worker answering another directory (for example `/tmp/gate/demo` for `/work` and
/// `gate/demo`, or `/`) cannot widen the audit's path rules.
pub(super) fn path_names_dir(root: &str, path: &str, rel: &str) -> bool {
    let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_owned();
    let root = norm(root);
    let path = norm(path);
    let rel = norm(rel);
    if rel.is_empty() || rel.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
        return false;
    }
    path == format!("{root}/{rel}")
}

/// Confines the audit to `workspace`; a rule that cannot be built is an error, never
/// unrestricted paths.
pub(super) fn workspace_rules(workspace: &str, lease: &[String]) -> Result<PathRules, String> {
    PathRules::new(Some(workspace.to_owned()), lease).map_err(|e| format!("the audit workspace rules are invalid: {e}"))
}
