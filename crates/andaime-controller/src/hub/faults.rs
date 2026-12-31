//! Typed worker/repository faults, per-worker ledgers and automatic, durable quarantine.
//!
//! Failed repo/gate calls carry a typed code (from the worker's `ToolOutput.metadata` when it is
//! new enough, or from a compatibility text classifier for older workers). Hard worker faults
//! are appended to a bounded per-worker ledger in the store. Repeated faults inside a window
//! quarantine the worker: it is drained, excluded from every role's worker selection through
//! [`Hub::live_workers`] (which reports it as draining), and the controller queues a repair
//! operation. The record survives controller restarts and clears only after a healthy verified
//! repair or an explicit owner undrain.

use super::ops::AUTO_REPAIR;
use super::{Hub, HubError, HubEvent};
use andaime_core::ToolOutput;
use andaime_store::{Level, NewEvent, now_ms};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::PoisonError;

/// Faults kept per worker.
const FAULT_KEEP: usize = 64;
/// The window repeated faults are counted over.
const FAULT_WINDOW_MS: i64 = 10 * 60_000;
/// Worker faults inside the window that quarantine a worker.
const FAULT_THRESHOLD: usize = 2;
/// The hub and the caller that asked for a call both report its failure: two reports of one
/// code from one source this close together are one fault.
const SAME_FAULT_MS: i64 = 5_000;
/// A full disk is one episode this long: queued calls failing on the same full worker for a
/// minute are one fault, however many agents made them.
const FULL_EPISODE_MS: i64 = 60_000;
/// First quarantine: 15 minutes; doubles per strike up to six hours.
const QUARANTINE_BASE_MS: i64 = 15 * 60_000;
const QUARANTINE_MAX_MS: i64 = 6 * 60 * 60_000;
/// How long a disk-full report keeps a worker out of new work before the heartbeat alone decides.
const DISK_LOW_MS: i64 = 5 * 60_000;
/// The code of a full disk: a worker's capacity, not its health, so repeated calls on one full
/// worker are one fault episode, and the next heartbeat confirms when the disk has room again.
pub const FS_FULL: &str = "fs_full";

/// A classified fault: its stable code and whether it points at the worker rather than the task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub code: &'static str,
    pub worker_fault: bool,
}

/// A worker-attributable fault code, normalized to the known set.
fn canonical_code(code: &str) -> &'static str {
    match code {
        "git_unreadable" => "git_unreadable",
        "git_config_refused" => "git_config_refused",
        "checkout_corrupt" => "checkout_corrupt",
        "checkout_missing" => "checkout_missing",
        "worktree_dirty" => "worktree_dirty",
        "branch_conflict" => "branch_conflict",
        "conflict_marker" => "conflict_marker",
        "push_rejected" => "push_rejected",
        "push_auth" => "push_auth",
        "unpushed" => "unpushed",
        "fs_full" => "fs_full",
        "permission_denied" => "permission_denied",
        "io_error" => "io_error",
        "network_error" => "network_error",
        "bad_input" => "bad_input",
        "worker_lost_checkout" => "worker_lost_checkout",
        "worker_lost" => "worker_lost",
        "toolchain_missing" => "toolchain_missing",
        "repo_failed" => "repo_failed",
        _ => "repo_failed",
    }
}

/// Whether `code` is a hard worker fault: corruption, unreadable git data, disk or permissions.
/// A lost link (`worker_lost`) or a network error is not one: a controller restart, a slow
/// controller or a cut line gives every worker the same error, and the worker's data is fine.
#[must_use]
pub fn is_hard_fault(code: &str) -> bool {
    matches!(
        canonical_code(code),
        "git_unreadable"
            | "git_config_refused"
            | "checkout_corrupt"
            | "fs_full"
            | "permission_denied"
            | "io_error"
            | "worker_lost_checkout"
    )
}

/// Whether `code` counts as a worker-attributable fault in the ledger (a hard fault). Softer
/// repo errors (a missing checkout before recovery, rejected pushes, conflicts) are recorded for
/// visibility but never accuse the worker or quarantine it on their own.
#[must_use]
pub fn is_worker_attributable(code: &str) -> bool {
    is_hard_fault(code)
}

/// Classifies a failed repo/tool answer. Structured metadata (`code`, `worker_fault`) wins;
/// otherwise the compatibility text classifier reads the message.
#[must_use]
pub fn classify_fault(output: &ToolOutput, tool: &str) -> Option<Fault> {
    let code = output.metadata.get("code").and_then(Value::as_str);
    if code.is_none() && tool != "repo" {
        return None;
    }
    let worker_fault = output.metadata.get("worker_fault").and_then(Value::as_bool);
    Some(typed_fault(&output.content, code, worker_fault))
}

/// The fault of a failed `repo` answer: the `code` and `worker_fault` the worker sent, or what
/// its text says for what it left out.
#[must_use]
pub fn typed_fault(content: &str, code: Option<&str>, worker_fault: Option<bool>) -> Fault {
    let Some(code) = code.map(canonical_code) else {
        let (code, worker_fault) = classify_text(content);
        return Fault { code, worker_fault };
    };
    // Workers from before `network_error` send a lost connection as an `io_error` of their own.
    if code == "io_error" && is_network_error(&content.to_ascii_lowercase()) {
        return Fault { code: "network_error", worker_fault: false };
    }
    Fault { code, worker_fault: worker_fault.unwrap_or_else(|| is_worker_attributable(code)) }
}

/// Whether an error's text (in lower case) says the network failed: git on the worker could not
/// reach the controller, or lost it.
fn is_network_error(lower: &str) -> bool {
    [
        "connection reset",
        "connection refused",
        "timed out",
        "unable to access",
        "failed to connect",
        "couldn't connect",
        "could not resolve host",
        "cannot resolve",
    ]
    .iter()
    .any(|text| lower.contains(text))
}

/// The compatibility classifier for older workers that send no structured metadata.
#[must_use]
pub fn classify_text(content: &str) -> (&'static str, bool) {
    let lower = content.to_ascii_lowercase();
    let code = if lower.contains("no space left")
        || lower.contains("disk full")
        || lower.contains("enospc")
        || lower.contains("not enough space")
    {
        "fs_full"
    } else if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("operation not permitted")
    {
        "permission_denied"
    } else if lower.contains("which the worker never writes") || lower.contains("is a link") {
        "git_config_refused"
    } else if lower.contains("git directory")
        || lower.contains("broken reflog")
        || lower.contains("corrupt `head`")
        || lower.contains("unreadable")
        || lower.contains("is not a directory")
        || lower.contains("cannot read")
        || lower.contains("cannot list")
    {
        "git_unreadable"
    } else if lower.contains("not a checkout on this worker") || lower.contains("has no git directory") {
        "checkout_missing"
    } else if lower.contains("bad repo input")
        || lower.contains("is not a project name")
        || lower.contains("must be a relative folder")
        || lower.contains("is not a read-only checkout")
        || lower.contains("not a commit")
    {
        "bad_input"
    } else if lower.contains("conflict marker") {
        "conflict_marker"
    } else if lower.contains("non-fast-forward")
        || lower.contains("fetch first")
        || lower.contains("rejected")
        || lower.contains("push failed")
    {
        "push_rejected"
    } else if lower.contains("authentication failed")
        || lower.contains("could not read username")
        || lower.contains("publickey")
    {
        "push_auth"
    } else if lower.contains("not contained in its pushed branch") {
        "unpushed"
    } else if is_network_error(&lower) {
        "network_error"
    } else if lower.contains("cannot create")
        || lower.contains("cannot write")
        || lower.contains("cannot remove")
        || lower.contains("cannot move")
    {
        "io_error"
    } else {
        "repo_failed"
    };
    (code, is_worker_attributable(code))
}

/// Picks the line of an error worth keeping in an event: a fatal/error/rejected/conflict line
/// over an uninformative first line such as `To https://…` (git push output).
#[must_use]
pub fn informative_line(content: &str) -> String {
    let lines: Vec<&str> = content.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let preferred = |needle: &str| lines.iter().find(|l| l.to_ascii_lowercase().contains(needle)).copied();
    let line = preferred("fatal:")
        .or_else(|| preferred("! [rejected]"))
        .or_else(|| preferred("error:"))
        .or_else(|| preferred("permission denied"))
        .or_else(|| preferred("no space left"))
        .or_else(|| preferred("not a directory"))
        .or_else(|| preferred("unreadable"))
        .or_else(|| preferred("conflict"))
        .or_else(|| lines.last().copied())
        .unwrap_or_default();
    line.chars().take(300).collect()
}

/// The worker faults of the last [`FAULT_WINDOW_MS`] after `fresh_after` in `ledger`, each
/// counted once however many callers reported it.
///
/// One failure reported twice by one source inside [`SAME_FAULT_MS`] is one fault; a stream of
/// repeats stays one until it pauses for longer than that. A full disk is one episode per
/// [`FULL_EPISODE_MS`] whoever its calls belonged to: many queued calls failing on the same full
/// worker are the worker's state, not many faults.
fn distinct_faults(ledger: &[Value], now: i64, fresh_after: i64) -> Vec<&Value> {
    let at = |f: &Value| f.get("at").and_then(Value::as_i64).unwrap_or(0);
    let mut candidates: Vec<&Value> = ledger
        .iter()
        .filter(|fault| {
            let at = at(fault);
            at > fresh_after
                && now.saturating_sub(at) <= FAULT_WINDOW_MS
                && fault.get("worker_fault").and_then(Value::as_bool) == Some(true)
                // A ledger from before `worker_lost` was taken off the list still holds some.
                && fault.get("code").and_then(Value::as_str).is_some_and(is_hard_fault)
        })
        .collect();
    // Concurrent reports can be appended out of their `at` order; count them in time order.
    candidates.sort_by_key(|f| at(f));
    let mut faults: Vec<&Value> = Vec::new();
    // The latest report of each (code, source) cluster, so a steady stream of repeats is one fault.
    let mut last: Vec<(&str, &str, i64)> = Vec::new();
    let mut last_full: Option<i64> = None;
    for fault in candidates {
        let code = fault.get("code").and_then(Value::as_str).unwrap_or_default();
        let source = fault.get("source").and_then(Value::as_str).unwrap_or_default();
        let when = at(fault);
        if code == FS_FULL {
            if let Some(prev) = last_full
                && when.abs_diff(prev) <= FULL_EPISODE_MS.unsigned_abs()
            {
                last_full = Some(prev.max(when));
                continue;
            }
            last_full = Some(when);
            faults.push(fault);
            continue;
        }
        let known = last.iter_mut().position(|(c, s, last_at)| {
            *c == code && *s == source && when.abs_diff(*last_at) <= SAME_FAULT_MS.unsigned_abs()
        });
        if let Some(i) = known
            && let Some((_, _, last_at)) = last.get_mut(i)
        {
            *last_at = (*last_at).max(when);
        } else {
            last.push((code, source, when));
            faults.push(fault);
        }
    }
    faults
}

impl Hub {
    pub(super) fn quarantine_map(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, i64>> {
        self.quarantine.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn disk_low_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, i64>> {
        self.disk_full.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers that `worker_id` just found its disk full, so no new session, checkout or gate
    /// call goes there before the next heartbeat says it has room again.
    pub(super) fn mark_disk_full(&self, worker_id: &str) {
        let now = now_ms();
        let mut map = self.disk_low_map();
        let active = map.get(worker_id).is_some_and(|at| now.saturating_sub(*at) < DISK_LOW_MS);
        map.insert(worker_id.to_owned(), now);
        drop(map);
        if !active {
            self.emit(HubEvent::Workers);
        }
    }

    /// A heartbeat reporting room on the disk clears the early hold a full-disk report set.
    pub(super) fn clear_disk_low(&self, worker_id: &str) {
        self.disk_low_map().remove(worker_id);
    }

    /// Whether a recent write found `worker_id`'s disk full (before a heartbeat confirms room).
    #[must_use]
    pub fn worker_disk_low(&self, worker_id: &str) -> bool {
        let now = now_ms();
        let mut map = self.disk_low_map();
        match map.get(worker_id).copied() {
            Some(at) if now.saturating_sub(at) < DISK_LOW_MS => true,
            Some(_) => {
                map.remove(worker_id);
                false
            }
            None => false,
        }
    }

    /// Whether the cached quarantine for `worker_id` is still active (synchronous: used by
    /// `live_workers` and dispatch).
    #[must_use]
    pub fn cached_quarantined(&self, worker_id: &str) -> bool {
        let now = now_ms();
        let mut map = self.quarantine_map();
        match map.get(worker_id).copied() {
            Some(until) if until > now => true,
            Some(_) => {
                map.remove(worker_id);
                false
            }
            None => false,
        }
    }

    /// Whether `worker_id` is quarantined now, loading the durable record if the in-memory cache
    /// does not know it yet.
    pub async fn worker_quarantined(&self, worker_id: &str) -> bool {
        if self.cached_quarantined(worker_id) {
            return true;
        }
        let Ok(Some(record)) = self.store.worker_quarantine(worker_id).await else { return false };
        let until = record.get("until_ms").and_then(Value::as_i64).unwrap_or(0);
        if until > now_ms() {
            self.quarantine_map().insert(worker_id.to_owned(), until);
            true
        } else {
            false
        }
    }

    /// Loads a worker's durable quarantine into the cache; called when it connects after a
    /// controller restart.
    pub(crate) async fn refresh_quarantine(&self, worker_id: &str) {
        let _ = self.worker_quarantined(worker_id).await;
    }

    /// Appends one typed fault to `worker_id`'s ledger and quarantines it once repeated faults
    /// cross the threshold. `worker_fault` is false when the caller knows the worker is not to
    /// blame: the fault is then kept for diagnosis only. Never fails the caller's operation:
    /// store errors are logged.
    pub async fn record_worker_fault(
        &self,
        worker_id: &str,
        code: &str,
        worker_fault: bool,
        source: &str,
        detail: &str,
    ) {
        let now = now_ms();
        let code = canonical_code(code);
        if code == FS_FULL {
            // The disk is full now: no new work goes there until a heartbeat reports room again.
            self.mark_disk_full(worker_id);
        }
        // Only hard faults (corruption, unreadable git data, disk, permissions) accuse the
        // worker; softer repo errors stay in the ledger for diagnosis only.
        let worker_fault = worker_fault && is_hard_fault(code);
        let fault = json!({
            "at": now,
            "code": code,
            "worker_fault": worker_fault,
            "source": source.chars().take(80).collect::<String>(),
            "detail": detail.chars().take(300).collect::<String>(),
        });
        let ledger = match self.store.record_worker_fault(worker_id, &fault, FAULT_KEEP).await {
            Ok(ledger) => ledger,
            Err(e) => {
                tracing::warn!(worker = %worker_id, error = %e, "could not record a worker fault");
                return;
            }
        };
        if !worker_fault {
            return;
        }
        match self.store.worker(worker_id).await {
            Ok(Some(w)) if !w.revoked => {}
            _ => return,
        }
        if self.worker_quarantined(worker_id).await {
            return;
        }
        // A quarantine that ended by itself left its record with the end of the window: faults
        // reported while it was quarantined are stale and do not count toward the next one.
        let previous = self.store.worker_quarantine(worker_id).await.ok().flatten();
        let fresh_after = previous.as_ref().and_then(|p| p.get("until_ms").and_then(Value::as_i64)).unwrap_or(0);
        let faults = distinct_faults(&ledger, now, fresh_after);
        if faults.len() < FAULT_THRESHOLD {
            return;
        }
        // Re-check under the lock-free state: another fault could have quarantined meanwhile.
        if self.worker_quarantined(worker_id).await {
            return;
        }
        let strikes = previous
            .as_ref()
            .and_then(|p| p.get("strikes").and_then(Value::as_u64))
            .map_or(1, |s| s.saturating_add(1).min(8));
        let shift = strikes.saturating_sub(1).min(4);
        let until = now.saturating_add(QUARANTINE_BASE_MS.saturating_mul(1_i64 << shift).min(QUARANTINE_MAX_MS));
        let mut codes: Vec<&str> = faults.iter().filter_map(|f| f.get("code").and_then(Value::as_str)).collect();
        codes.sort_unstable();
        codes.dedup();
        let window_min = FAULT_WINDOW_MS / 60_000;
        let reason = format!("{} worker faults in {window_min} min ({})", faults.len(), codes.join(", "));
        let record = json!({
            "until_ms": until,
            "since_ms": now,
            "strikes": strikes,
            "reason": reason,
            "verified": false,
        });
        if let Err(e) = self.store.set_worker_quarantine(worker_id, Some(&record)).await {
            tracing::warn!(worker = %worker_id, error = %e, "could not store a worker quarantine");
            return;
        }
        self.quarantine_map().insert(worker_id.to_owned(), until);
        if let Err(e) = self.drain(worker_id, true).await {
            tracing::warn!(worker = %worker_id, error = %e, "could not drain a quarantined worker");
        }
        tracing::warn!(worker = %worker_id, %reason, until, "worker quarantined");
        self.event(NewEvent {
            level: Level::Warn,
            kind: "worker",
            subject: worker_id.to_owned(),
            title: format!("Worker {worker_id} quarantined: {reason}"),
            detail: format!("It takes no new work until a verified repair or undrain (until {until})."),
            link: "fleet",
        })
        .await;
        self.emit(HubEvent::Workers);
        // Queue a repair operation once; the operations loop drains, evacuates, repairs, verifies
        // and undrains it when it is connected.
        match self.ensure_repair_operation(worker_id, AUTO_REPAIR).await {
            Ok(true) => tracing::info!(worker = %worker_id, "queued an automatic worker repair operation"),
            Ok(false) => {}
            Err(e) => tracing::warn!(worker = %worker_id, error = %e, "could not queue a repair operation"),
        }
    }

    /// Clears a worker's quarantine and its old fault ledger (after verified repair or an owner
    /// undrain), so faults from before do not quarantine it again without fresh ones. Records an
    /// event when it was quarantined.
    pub async fn clear_worker_quarantine(&self, worker_id: &str, why: &str) {
        let had = self.worker_quarantined(worker_id).await;
        self.quarantine_map().remove(worker_id);
        if let Err(e) = self.store.set_worker_quarantine(worker_id, None).await {
            tracing::warn!(worker = %worker_id, error = %e, "could not clear a worker quarantine");
        }
        if let Err(e) = self.store.clear_worker_faults(worker_id).await {
            tracing::warn!(worker = %worker_id, error = %e, "could not clear a worker's fault ledger");
        }
        if had {
            self.event(NewEvent {
                level: Level::Info,
                kind: "worker",
                subject: worker_id.to_owned(),
                title: format!("Worker {worker_id} quarantine cleared"),
                detail: why.chars().take(300).collect(),
                link: "fleet",
            })
            .await;
            self.emit(HubEvent::Workers);
        }
    }

    /// The stored quarantine record, if any.
    ///
    /// # Errors
    /// The store failed.
    pub async fn worker_quarantine(&self, worker_id: &str) -> Result<Option<Value>, HubError> {
        Ok(self.store.worker_quarantine(worker_id).await?)
    }

    /// The worker's fault ledger, newest last.
    ///
    /// # Errors
    /// The store failed.
    pub async fn worker_faults(&self, worker_id: &str) -> Result<Vec<Value>, HubError> {
        Ok(self.store.worker_faults(worker_id).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fault_classification_prefers_structured_metadata_and_handles_old_workers() {
        let typed = ToolOutput::error("Error: the git directory has a broken reflog")
            .with_metadata(json!({"code": "git_unreadable", "worker_fault": true}));
        assert_eq!(classify_fault(&typed, "repo"), Some(Fault { code: "git_unreadable", worker_fault: true }));
        // Old worker: only text, classified for repo calls.
        let old = ToolOutput::error("Error: the git directory /x is not a folder, which the worker never writes");
        let fault = classify_fault(&old, "repo").unwrap();
        assert_eq!((fault.code, fault.worker_fault), ("git_config_refused", true));
        let rejected =
            ToolOutput::error("Error: git push failed: To https://x\n ! [rejected] main -> main (non-fast-forward)");
        let fault = classify_fault(&rejected, "repo").unwrap();
        assert_eq!((fault.code, fault.worker_fault), ("push_rejected", false));
        assert!(classify_fault(&rejected, "shell").is_none(), "non-repo calls without metadata are not worker faults");
        assert_eq!(classify_text("Error: no space left on device"), ("fs_full", true));
        assert_eq!(
            classify_text("Error: `agents/a/T-1` is not a checkout on this worker"),
            ("checkout_missing", false)
        );
        assert!(is_hard_fault("git_unreadable") && !is_hard_fault("bad_input"));
        assert!(!is_worker_attributable("checkout_missing") && !is_worker_attributable("push_rejected"));
        assert!(is_worker_attributable("git_unreadable"));
    }

    #[test]
    fn a_network_error_is_never_the_workers_fault_whatever_an_older_worker_says() {
        for text in [
            "Error: git fetch failed: fatal: unable to access 'https://10.0.0.1:7301/andaime/git/demo.git/'",
            "Error: git push timed out after 120 s",
            "Error: git fetch failed: error: RPC failed; curl 56 Recv failure: Connection reset by peer",
            "Error: Failed to connect to 10.0.0.1 port 7301: Connection refused",
            "Error: cannot resolve controller.example: failed to lookup address information",
        ] {
            assert_eq!(classify_text(text), ("network_error", false), "{text}");
            // What a worker from before `network_error` sends.
            let old = ToolOutput::error(text).with_metadata(json!({"code": "io_error", "worker_fault": true}));
            assert_eq!(
                classify_fault(&old, "repo"),
                Some(Fault { code: "network_error", worker_fault: false }),
                "{text}"
            );
        }
        let disk = ToolOutput::error("Error: cannot write agents/a: input/output error")
            .with_metadata(json!({"code": "io_error", "worker_fault": true}));
        assert_eq!(classify_fault(&disk, "repo"), Some(Fault { code: "io_error", worker_fault: true }));
        assert!(!is_hard_fault("worker_lost") && !is_hard_fault("network_error"));
    }

    #[test]
    fn one_failure_reported_twice_is_one_fault() {
        let fault =
            |at: i64, code: &str, source: &str| json!({"at": at, "code": code, "source": source, "worker_fault": true});
        let ledger = [
            fault(1_000, "io_error", "builder-01"),
            fault(1_020, "io_error", "builder-01"),
            fault(2_000, "worker_lost", "builder-01"),
        ];
        assert_eq!(distinct_faults(&ledger, 3_000, 0).len(), 1, "the hub and the caller both report it");
        let ledger = [
            fault(1_000, "io_error", "builder-01"),
            fault(1_020, "io_error", "builder-02"),
            fault(1_000 + SAME_FAULT_MS + 1, "io_error", "builder-01"),
        ];
        assert_eq!(distinct_faults(&ledger, 7_000, 0).len(), 3);
        assert!(distinct_faults(&ledger, 7_000 + FAULT_WINDOW_MS, 0).is_empty(), "old faults no longer count");
        // A steady stream of reports of one failure stays one fault, not one per SAME_FAULT_MS.
        let stream: Vec<Value> =
            [0, 4_000, 8_000, 12_000].iter().map(|at| fault(1_000 + at, "io_error", "builder-01")).collect();
        assert_eq!(distinct_faults(&stream, 20_000, 0).len(), 1, "reports less than {SAME_FAULT_MS} apart");
        // A full disk is one episode per minute, whoever the queued calls belonged to; another
        // episode later counts again.
        let full = [
            fault(1_000, "fs_full", "builder-01"),
            fault(1_100, "fs_full", "builder-02"),
            fault(6_000, "fs_full", "gate"),
            fault(7_000, "io_error", "builder-03"),
        ];
        assert_eq!(distinct_faults(&full, 8_000, 0).len(), 2, "one disk-full episode and the other fault");
        let again = [fault(1_000, "fs_full", "builder-01"), fault(1_000 + FULL_EPISODE_MS + 1, "fs_full", "gate")];
        assert_eq!(distinct_faults(&again, 70_000, 0).len(), 2, "a second episode later counts as fresh");
        // Faults at or before a fresh window (a quarantine that just ended) are stale.
        assert_eq!(distinct_faults(&full, 8_000, 2_000).len(), 2, "after the old disk-full report");
        assert!(distinct_faults(&full, 8_000, 7_500).is_empty(), "nothing fresh yet");
    }

    #[test]
    fn informative_line_skips_unhelpful_push_output_and_prefers_the_reason() {
        let push = "To https://controller/andaime/git/demo.git\n ! [rejected] task/T-1 -> task/T-1 (fetch first)\nerror: failed to push some refs";
        assert!(informative_line(push).contains("! [rejected]"));
        assert_eq!(informative_line("Error: first line\nfatal: disk full"), "fatal: disk full");
        assert_eq!(informative_line("single line"), "single line");
        assert_eq!(informative_line("  \n\n"), "");
    }
}
