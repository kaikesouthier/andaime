//! Is this worker well: its workspace, its checkouts, its disk and its tools.

use super::found::{agents_checkouts, masters_checkouts, usable};
use super::git_dir::git_dir_for_sync;
use super::shape::plain;
use super::stream::cut;
use super::{RepoTool, hold};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// What is wrong, as far as the report names it.
#[derive(Default)]
struct Problems {
    count: u32,
    named: Vec<String>,
}

impl Problems {
    fn add(&mut self, text: String) {
        self.count = self.count.saturating_add(1);
        if self.named.len() < 20 {
            self.named.push(text);
        }
    }
}

/// How many checkouts of one kind there are, and how many of them git can use.
#[derive(Default)]
struct Counted {
    all: u32,
    healthy: u32,
}

impl Counted {
    /// Counts `checkouts`, whose git directories `git_dir` finds, and tells `problems` of those git cannot use.
    fn of(
        checkouts: impl Iterator<Item = (PathBuf, String)>,
        git_dir: impl Fn(&Path) -> PathBuf,
        problems: &mut Problems,
    ) -> Self {
        let mut counted = Self::default();
        for (work, rel) in checkouts {
            counted.all = counted.all.saturating_add(1);
            match usable(&work, &git_dir(&work)) {
                Ok(()) => counted.healthy = counted.healthy.saturating_add(1),
                Err(why) => problems.add(format!("{rel}: {why}")),
            }
        }
        counted
    }
}

/// How many checkouts are still held out of their agents' reach.
fn still_held(workspace: &Path) -> u32 {
    let mut held = 0u32;
    let held_dir = workspace.join(hold::HELD);
    if let Ok(entries) = std::fs::read_dir(&held_dir) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if !text.ends_with(".path")
                && std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                && text.bytes().all(|b| b.is_ascii_hexdigit())
            {
                held = held.saturating_add(1);
            }
        }
    }
    held
}

impl RepoTool {
    /// Workspace, agent and read-only master checkout health, without deleting anything:
    /// restores stranded held checkouts, counts what is still held, checks every agent
    /// checkout's work tree and git-directory layout (including reflogs, HEAD and object/ref
    /// folders), checks the controller-owned `masters/<project>/<name>` read checkouts, and
    /// reports free disk and the commands the worker's environment offers. The workspace path
    /// itself is not disclosed.
    ///
    /// It reads many folders and starts a dozen programs, half a second or more in all, so it
    /// runs on a blocking thread: the runtime goes on with the other calls and the heartbeat.
    pub(super) async fn doctor(&self) -> Value {
        let (workspace, git_dirs) = (plain(&self.workspace), self.git_dirs.clone());
        tokio::task::spawn_blocking(move || Self::doctor_report(&workspace, &git_dirs)).await.unwrap_or_else(|e| {
            json!({
                "workspace": false, "ok": false, "problem_count": 1,
                "problems": [format!("the doctor did not finish: {e}")],
            })
        })
    }

    fn doctor_report(workspace: &Path, git_dirs: &Path) -> Value {
        let restored = hold::restore_stranded(workspace).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not restore held checkouts");
            0
        });
        let held = still_held(workspace);
        let mut problems = Problems::default();
        let git_dir = |work: &Path| git_dir_for_sync(workspace, git_dirs, work);
        let agents = Counted::of(agents_checkouts(workspace), git_dir, &mut problems);
        let masters = Counted::of(masters_checkouts(workspace), git_dir, &mut problems);
        let workspace_ok = workspace.is_dir() && std::fs::read_dir(workspace).is_ok();
        if !workspace_ok {
            problems.add("the workspace is missing or unreadable".to_owned());
        }
        json!({
            "workspace": workspace_ok,
            "restored": restored,
            "held": held,
            "checkouts": agents.all,
            "healthy": agents.healthy,
            "masters": masters.all,
            "masters_healthy": masters.healthy,
            "problem_count": problems.count,
            "ok": workspace_ok && problems.count == 0,
            "problems": problems.named,
            "free_disk_mb": free_disk_mb(workspace),
            "toolchain": toolchain_report(),
        })
    }
}

/// Free space in MiB where `path` lives (0 where it cannot be measured).
#[cfg(unix)]
fn free_disk_mb(path: &Path) -> u64 {
    match nix::sys::statvfs::statvfs(path) {
        #[allow(clippy::useless_conversion, reason = "both are u64 on Linux, and narrower elsewhere")]
        Ok(st) => u64::from(st.blocks_available()).saturating_mul(u64::from(st.fragment_size())) / (1024 * 1024),
        Err(_) => 0,
    }
}

#[cfg(not(unix))]
fn free_disk_mb(_path: &Path) -> u64 {
    0
}

/// The commands a generic worker base environment is expected to provide, and the argument that
/// reports each one's version without touching a project.
const TOOLCHAIN_PROBES: &[(&str, &[&str])] = &[
    ("git", &["--version"]),
    ("bash", &["--version"]),
    ("sh", &["-c", "exit 0"]),
    ("python", &["--version"]),
    ("python3", &["--version"]),
    ("pytest", &["--version"]),
    ("node", &["--version"]),
    ("npm", &["--version"]),
    ("cargo", &["--version"]),
    ("go", &["version"]),
    ("make", &["--version"]),
    ("cc", &["--version"]),
];

/// What commands this worker's environment currently offers, for the doctor report and
/// controller-side environment preflight.
fn toolchain_report() -> Value {
    let mut tools = serde_json::Map::new();
    for (name, args) in TOOLCHAIN_PROBES {
        let output = std::process::Command::new(name)
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        let mut entry = serde_json::Map::new();
        match output {
            Ok(out) => {
                entry.insert("present".into(), Value::Bool(true));
                let text = if out.stdout.is_empty() { out.stderr } else { out.stdout };
                let version = String::from_utf8_lossy(&text);
                let line = version.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
                if !line.is_empty() {
                    entry.insert("version".into(), Value::String(cut(line, 80).to_owned()));
                }
            }
            Err(_) => {
                entry.insert("present".into(), Value::Bool(false));
            }
        }
        tools.insert((*name).to_owned(), Value::Object(entry));
    }
    Value::Object(tools)
}

#[cfg(test)]
#[path = "doctor_tests.rs"]
mod tests;
