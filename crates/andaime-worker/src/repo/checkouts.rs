//! The checkouts under the gate's roots, and how long each has not changed.

use super::RepoTool;
use super::shape::{gate_clean_shape, plain};
use andaime_tools::ToolCtx;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// The gate's roots, and how deep a checkout lies below each. The legacy `gate/<project>` is none of them.
const ROOTS: [(&str, usize); 7] = [
    ("gate-attempts", 2),
    ("gate-batches", 2),
    ("gate-main", 2),
    ("gate-audit", 2),
    ("gate-test", 2),
    ("gate-baselines", 2),
    ("preflight", 3),
];

/// Every checkout under the gate's roots, as its folder in `workspace` and how long that has not changed. No link
/// is followed.
pub(super) fn gate_checkouts(workspace: &Path) -> Vec<(String, Duration)> {
    let mut found = Vec::new();
    for (root, depth) in ROOTS {
        let mut stack = vec![(workspace.join(root), 0)];
        while let Some((path, level)) = stack.pop() {
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if !meta.is_dir() {
                continue;
            }
            if level < depth {
                let Ok(children) = std::fs::read_dir(&path) else { continue };
                stack.extend(children.filter_map(Result::ok).map(|child| (child.path(), level + 1)));
                continue;
            }
            let Ok(rel) = path.strip_prefix(workspace) else { continue };
            if gate_clean_shape(rel).is_ok() {
                let age = meta.modified().ok().and_then(|at| at.elapsed().ok()).unwrap_or_default();
                found.push((rel.to_string_lossy().replace('\\', "/"), age));
            }
        }
    }
    found
}

impl RepoTool {
    /// Names the gate's checkouts that did not change for `min_age_secs` and that no running call uses (see
    /// [`Action::GateCheckouts`](super::Action)).
    pub(super) async fn old_gate_checkouts(&self, min_age_secs: u32, ctx: &ToolCtx) -> Result<Value, String> {
        let workspace = plain(&self.workspace);
        let all = tokio::task::spawn_blocking(move || gate_checkouts(&workspace)).await.map_err(|e| e.to_string())?;
        let least = Duration::from_secs(u64::from(min_age_secs));
        let old = all.into_iter().filter(|(dir, age)| *age >= least && !ctx.live_overlaps(dir));
        let mut dirs: Vec<String> = old.map(|(dir, _)| dir).collect();
        dirs.sort();
        Ok(json!({ "dirs": dirs }))
    }
}
