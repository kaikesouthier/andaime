//! Disk hygiene and the headroom check before a call writes anything.
//!
//! The worker's disk fills from finished checkouts, orphaned git directories, Docker build cache,
//! old tools and caches. A call that would write or start a checkout or sandbox runs the cleanup
//! first when the disk is below its headroom; if room is still short the call is refused, typed
//! `fs_full`, without creating a folder for it. The refusal is not a worker fault (the heartbeat's
//! `short_of_disk` already moves new work away and the controller tidies with a short grace), so a
//! full disk does not by itself quarantine and evacuate the worker.

use super::{Call, Executor};
use crate::caps::Disk;
use crate::disk::{self, CacheSwept, Need, Pressure};
use andaime_core::ToolOutput;
use serde_json::json;
use std::time::{Duration, Instant};

/// How long a call waits for cleanup before it is refused.
const CLEAN_BEFORE_CALL: Duration = Duration::from_secs(45);
/// A pass with all there is helps no call again this soon after the last one. Seen live: a full disk was cleaned
/// ten times a minute, and each time there was nothing left to clean.
const CLEAN_AGAIN: Duration = Duration::from_secs(60);

/// What one disk hygiene pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Hygiene {
    pub(crate) swept: crate::repo::Swept,
    pub(crate) docker_commands: u32,
    pub(crate) cache_files: u64,
    pub(crate) cache_bytes: u64,
    pub(crate) journal_compacted: bool,
}

impl Hygiene {
    pub(crate) fn did_something(self) -> bool {
        self.swept.git_dirs > 0
            || self.swept.partials > 0
            || self.swept.empty_dirs > 0
            || self.docker_commands > 0
            || self.cache_files > 0
            || self.journal_compacted
    }
}

impl Executor {
    /// The disk of the workspace and of the data directory, whichever is tighter.
    pub(crate) fn disk_now(&self) -> Disk {
        let workspace = (self.disk_probe)(&self.workspace);
        let data = (self.disk_probe)(&self.data_dir);
        disk::worst(workspace, data)
    }

    /// How much room the worker has now.
    pub(crate) fn pressure(&self) -> Pressure {
        disk::pressure(self.disk_now())
    }

    /// One hygiene pass: orphaned git directories and stores, Docker containers/images/cache,
    /// tool and package stores, the worker's own caches, and (while short) the exec journal.
    pub(crate) async fn hygiene(&self, aggressive: bool) -> Hygiene {
        let mut last = self.hygiene.lock().await;
        let mut report = Hygiene::default();
        if let Some(repo) = &self.repo {
            report.swept = repo.hygiene(&self.live, aggressive).await;
        }
        let pruned = self.sandboxes.prune_docker(aggressive).await;
        report.docker_commands = pruned.commands;
        self.sandboxes.trim_storage(aggressive).await;
        if let Some(relay) = &self.relay {
            relay.trim_packages().await;
        }
        let caches: CacheSwept = disk::sweep_caches(&self.data_dir, aggressive);
        report.cache_files = caches.files;
        report.cache_bytes = caches.bytes;
        if aggressive {
            match self.compact_pressure() {
                Ok(true) => report.journal_compacted = true,
                Ok(false) => {}
                Err(e) => tracing::warn!(error = %e, "could not compact the exec journal while the disk is short"),
            }
            *last = Some(Instant::now());
        }
        if report.did_something() {
            tracing::info!(
                git_dirs = report.swept.git_dirs,
                partials = report.swept.partials,
                empty_dirs = report.swept.empty_dirs,
                docker_commands = report.docker_commands,
                cache_files = report.cache_files,
                cache_mb = report.cache_bytes >> 20,
                journal_compacted = report.journal_compacted,
                aggressive,
                "worker disk hygiene"
            );
        }
        report
    }

    /// A pass with all there is, unless one has just ended.
    async fn clean_for_room(&self) {
        let last = *self.hygiene.lock().await;
        if last.is_none_or(|ended| ended.elapsed() >= CLEAN_AGAIN) {
            self.hygiene(true).await;
        }
    }

    /// What a call may write: reads and cleanup always run, small writes need the floor, and a
    /// checkout, sandbox or command needs the headroom.
    pub(super) fn need_of(&self, call: &Call) -> Need {
        if call.tool == "repo" {
            let action = call.input.get("action").and_then(serde_json::Value::as_str).unwrap_or_default();
            return match action {
                "checkout" | "checkout_commit" | "merge" | "sync" | "sync_readonly" => Need::Heavy,
                "commit" => Need::Write,
                "doctor" | "task_checkouts" | "checkout_status" | "verify_checkout" | "diff" | "recover_checkout"
                | "clean_checkout" | "tidy_checkouts" | "clean_gate" | "gate_checkouts" | "sweep_gates" | "forget"
                | "repair_workspace" => Need::Read,
                _ => Need::Write,
            };
        }
        match call.tool.as_str() {
            "shell" | "test" | "look" | "browse" | "web_fetch" | "env" => return Need::Heavy,
            "write" | "edit" | "apply_patch" => return Need::Write,
            _ => {}
        }
        let Some(tool) = self.registry.get(&call.tool) else { return Need::Read };
        if tool.read_only() { Need::Read } else { Need::Write }
    }

    /// Makes sure there is room for `call`; cleans once first when the disk is short. A call that
    /// still has no room is refused before anything is created for it.
    ///
    /// # Errors
    /// The typed `fs_full` answer to send instead of running the call.
    pub(super) async fn admit_room(&self, call: &Call) -> Result<(), ToolOutput> {
        let need = self.need_of(call);
        if need == Need::Read {
            return Ok(());
        }
        let disk = self.disk_now();
        if disk::allows(need, disk) {
            return Ok(());
        }
        tracing::info!(
            need = ?need,
            free_mb = disk.free_mb,
            free_files = disk.free_files,
            "the worker's disk is short; cleaning before a call"
        );
        if tokio::time::timeout(CLEAN_BEFORE_CALL, self.clean_for_room()).await.is_err() {
            tracing::warn!("cleaning the disk before a call took too long");
        }
        let disk = self.disk_now();
        if disk::allows(need, disk) {
            return Ok(());
        }
        Err(no_room(need, disk))
    }
}

#[cfg(test)]
#[path = "hygiene_tests.rs"]
mod tests;

/// The answer of a call the worker's disk is too full to start.
fn no_room(need: Need, disk: Disk) -> ToolOutput {
    let what = match need {
        Need::Heavy => "a checkout, sandbox or command",
        Need::Write | Need::Read => "a write",
    };
    let text = format!(
        "Error: the worker's disk is too full to start {what}: {} MiB free of {} MiB and {} files free, and \
         cleaning did not give back enough room. Nothing was created for this call; try again after finished \
         checkouts are removed, or on another worker.",
        disk.free_mb, disk.total_mb, disk.free_files
    );
    ToolOutput::error(text).with_metadata(json!({
        "code": "fs_full",
        "worker_fault": false,
        "disk_free_mb": disk.free_mb,
        "disk_total_mb": disk.total_mb,
        "disk_free_files": disk.free_files,
        "disk_total_files": disk.total_files,
    }))
}
