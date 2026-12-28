//! What a tool call runs with: the working directory, the path guard, cancellation, an optional
//! live output stream, the output limits, and where `shell` runs.

use crate::guard::PathGuard;
use crate::host::ShellHost;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// One running call's exec id and workspace-relative paths.
type LiveEntry = (String, Vec<String>);

/// Paths (relative to the workspace) used by calls running on this worker now. The guarded gate
/// cleanup refuses a directory any running call still uses; its own call never registers the
/// directory it is cleaning.
#[derive(Clone, Debug, Default)]
pub struct LiveCalls {
    inner: Arc<Mutex<Vec<LiveEntry>>>,
}

/// Normalizes a workspace-relative path for overlap checks: slash separators, no empty or `.`
/// segments, no trailing slash, and `..` resolved against the preceding segment (`a/../b` is
/// `b`; leading `..` segments stay, so a path that leaves the workspace cannot look inside it).
/// Empty paths name nothing.
fn normalize_live_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let normalized = path.trim().replace('\\', "/");
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(last) if *last != ".." => {
                    parts.pop();
                }
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    parts.join("/")
}

impl LiveCalls {
    /// Registers the paths `exec_id` uses now.
    pub fn begin(&self, exec_id: &str, paths: Vec<String>) {
        let mut normalized: Vec<String> =
            paths.into_iter().map(|p| normalize_live_path(&p)).filter(|p| !p.is_empty()).collect();
        normalized.sort();
        normalized.dedup();
        let mut calls = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        calls.retain(|(id, _)| id != exec_id);
        if !normalized.is_empty() {
            calls.push((exec_id.to_owned(), normalized));
        }
    }

    /// Unregisters `exec_id` (on every exit path).
    pub fn end(&self, exec_id: &str) {
        let mut calls = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        calls.retain(|(id, _)| id != exec_id);
    }

    /// Whether any running call uses `dir`, a path inside it, or a folder above it.
    #[must_use]
    pub fn overlaps(&self, dir: &str) -> bool {
        self.overlaps_except(None, dir)
    }

    /// As [`LiveCalls::overlaps`], ignoring `exec_id` itself so a call that registered its own
    /// target folder does not see itself as a conflicting reader.
    #[must_use]
    pub fn overlaps_except(&self, exec_id: Option<&str>, dir: &str) -> bool {
        let dir = normalize_live_path(dir);
        if dir.is_empty() {
            return false;
        }
        let calls = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        calls.iter().any(|(id, paths)| {
            exec_id.is_none_or(|me| me != id)
                && paths.iter().any(|path| {
                    path == &dir
                        || path.strip_prefix(&dir).is_some_and(|rest| rest.starts_with('/'))
                        || dir.strip_prefix(path.as_str()).is_some_and(|rest| rest.starts_with('/'))
                })
        })
    }
}

/// Everything a tool call needs from its caller.
#[derive(Clone, Debug)]
pub struct ToolCtx {
    /// The directory relative paths resolve against and `shell` runs in. Absolute and existing.
    pub cwd: PathBuf,
    /// Locations the tools must never touch.
    pub guard: Arc<PathGuard>,
    /// Cancelled when the caller gives up on the call: a running command is killed, a walk stops.
    pub cancel: CancellationToken,
    /// Where `shell` streams its output as it arrives. `None` when nobody watches.
    pub output: Option<OutputSink>,
    /// Caps on what a call returns and on how much work it does.
    pub limits: OutputLimits,
    /// Where `shell` runs its commands: `None` on this machine, else in a sandbox.
    pub shell_host: Option<Arc<dyn ShellHost>>,
    /// For the web tools: the proxy URL the controller configured (with credentials), when any.
    pub web_proxy: Option<String>,
    /// The paths other running calls of this worker use now (guarded gate cleanup).
    pub live: LiveCalls,
    /// This call's own exec id when it runs inside a worker; [`ToolCtx::live_overlaps`] does not
    /// count the call itself as a conflicting reader.
    pub exec_id: Option<String>,
    /// More variables for the call's command on this machine. A [`ShellHost`] has its own.
    pub env: Vec<(String, String)>,
}

impl ToolCtx {
    /// A context for `cwd` with a fresh cancellation token, no live output, default limits, and
    /// commands run on this machine.
    #[must_use]
    pub fn new(cwd: PathBuf, guard: Arc<PathGuard>) -> Self {
        Self {
            cwd,
            guard,
            cancel: CancellationToken::new(),
            output: None,
            limits: OutputLimits::default(),
            shell_host: None,
            web_proxy: None,
            live: LiveCalls::default(),
            exec_id: None,
            env: Vec::new(),
        }
    }

    /// Whether another running call uses `dir`, a path inside it, or a folder above it; the
    /// call's own registration (`exec_id`) is ignored.
    #[must_use]
    pub fn live_overlaps(&self, dir: &str) -> bool {
        self.live.overlaps_except(self.exec_id.as_deref(), dir)
    }
}

/// Live output of a running tool, for whoever watches the call (the worker forwards it to the
/// controller). The channel is bounded: a slow reader slows the tool down instead of letting a
/// queue grow.
#[derive(Clone, Debug)]
pub struct OutputSink {
    tx: mpsc::Sender<String>,
}

impl OutputSink {
    /// Wraps the sending half of a bounded channel.
    #[must_use]
    pub fn new(tx: mpsc::Sender<String>) -> Self {
        Self { tx }
    }

    /// Sends one chunk, waiting while the channel is full. A closed receiver is ignored: nobody
    /// watching is not a failure of the tool.
    pub async fn send(&self, chunk: String) {
        // An error only means the receiver is gone; the chunk is dropped.
        let _ = self.tx.send(chunk).await;
    }

    /// Room for one chunk, or `None` once the receiver is gone. Unlike [`OutputSink::send`] this
    /// can be raced against other events without losing a chunk.
    #[cfg(any(unix, test))]
    pub(crate) async fn reserve(&self) -> Option<mpsc::Permit<'_, String>> {
        self.tx.reserve().await.ok()
    }
}

/// Caps on what a tool call returns and on how much work it does.
///
/// What a call returns stays in its agent's memory, and some providers give a model no more than
/// 85,000 characters in all. So the tools that agents read with return [`OutputLimits::usual`],
/// and say how to get the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputLimits {
    /// The most bytes of `ToolOutput::content` any call returns. The machine's own calls (`shell`
    /// in the merge gate, `repo`) need this much; what an agent sees of `shell` is cut where its
    /// calls are made.
    pub max_bytes: usize,
    /// The most a call returns that did not ask for more.
    pub usual_bytes: usize,
    /// The most a call returns that did ask for more, by its `limit`.
    pub asked_bytes: usize,
    /// Longer lines are cut (`read`, `grep`), in characters.
    pub max_line_chars: usize,
    /// Lines `read` returns when the call sets no `limit`.
    pub read_lines: usize,
    /// Files (or matching lines, in content mode) `grep` returns.
    pub max_matches: usize,
    /// Paths `glob` returns and entries `list` shows.
    pub max_entries: usize,
    /// Directory entries one `grep`, `glob` or `list` walk visits before it stops.
    pub max_walk: usize,
}

/// What a result weighs at most, in bytes, when the call did not ask for more: a seventh of the
/// longest prompt some providers give a model whole.
pub const USUAL_BYTES: usize = 12_000;
/// What a result weighs at most, in bytes, whatever the call asked for.
pub const ASKED_BYTES: usize = 30_000;

impl OutputLimits {
    /// The most bytes a call returns that did not ask for more.
    #[must_use]
    pub fn usual(&self) -> usize {
        self.usual_bytes.min(self.max_bytes)
    }

    /// The most bytes a call returns that did ask for more.
    #[must_use]
    pub fn asked(&self) -> usize {
        self.asked_bytes.min(self.max_bytes)
    }
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024,
            usual_bytes: USUAL_BYTES,
            asked_bytes: ASKED_BYTES,
            max_line_chars: 2000,
            read_lines: 2000,
            max_matches: 200,
            max_entries: 500,
            max_walk: 200_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn sink_waits_for_room_and_ignores_a_closed_receiver() {
        let (tx, mut rx) = mpsc::channel(1);
        let sink = OutputSink::new(tx);
        sink.send("one".to_owned()).await;
        // The channel is full: a second send stays pending until the first chunk is read.
        // (`timeout` polls the send once before looking at the clock.)
        let blocked = tokio::time::timeout(Duration::ZERO, sink.send("two".to_owned())).await;
        assert!(blocked.is_err(), "send must wait for room");
        assert_eq!(rx.recv().await.as_deref(), Some("one"));
        sink.send("three".to_owned()).await;
        assert_eq!(rx.recv().await.as_deref(), Some("three"));
        drop(rx);
        sink.send("nobody listens".to_owned()).await;
        assert!(sink.reserve().await.is_none());
    }

    #[test]
    fn a_new_context_has_defaults() {
        let ctx = ToolCtx::new(PathBuf::from("/w"), Arc::new(PathGuard::default()));
        assert!(ctx.output.is_none() && !ctx.cancel.is_cancelled() && ctx.shell_host.is_none());
        assert_eq!(ctx.limits, OutputLimits::default());
        assert!(ctx.limits.max_bytes >= 4096 && ctx.limits.max_matches > 0 && ctx.limits.max_entries > 0);
        assert!(!ctx.live.overlaps("gate-attempts/demo/1.0.a"));
    }

    #[test]
    fn live_calls_detect_equal_nested_and_ancestor_paths_and_release_on_end() {
        let live = LiveCalls::default();
        live.begin("exec-1", vec!["gate-attempts/demo/1.0.a/".into(), "./agents/a/T-1".into()]);
        assert!(live.overlaps("gate-attempts/demo/1.0.a"));
        assert!(live.overlaps("gate-attempts\\demo\\1.0.a"));
        assert!(live.overlaps("gate-attempts/demo/1.0.a/sub"));
        assert!(live.overlaps("gate-attempts/demo"));
        assert!(live.overlaps("agents/a/T-1"));
        assert!(!live.overlaps("gate-attempts/demo/1.0.b"));
        assert!(!live.overlaps("gate-attempts/demo/1.0.ab"));
        assert!(!live.overlaps(""));
        assert!(
            !live.overlaps_except(Some("exec-1"), "gate-attempts/demo/1.0.a"),
            "a call never conflicts with itself"
        );
        assert!(live.overlaps_except(Some("exec-other"), "gate-attempts/demo/1.0.a"));
        live.end("exec-1");
        assert!(!live.overlaps("gate-attempts/demo/1.0.a"));
        live.begin("exec-2", vec![String::new(), ".".into()]);
        assert!(!live.overlaps("gate-attempts/demo/1.0.a"), "empty paths name nothing");

        // `.` and `..` segments resolve lexically, in both the registered and the queried path.
        let live = LiveCalls::default();
        live.begin("exec-3", vec!["gate-attempts/demo/x/../1.0.a/.".into()]);
        assert!(live.overlaps("gate-attempts/demo/1.0.a"));
        assert!(live.overlaps("gate-attempts/demo/x/../../demo/1.0.a"));
        assert!(live.overlaps("gate-attempts/demo/1.0.a/../1.0.a"));
        assert!(!live.overlaps("gate-attempts/demo/1.0.b"));
        live.begin("exec-4", vec!["gate-attempts/demo/1.0.a".into()]);
        assert!(live.overlaps("gate-attempts/demo/1.0.a/.."));
        assert!(live.overlaps("gate-attempts/demo/1.0.a/x/.."));
        assert!(!live.overlaps("gate-attempts/demo/1.0.b/../1.0.c"));
        live.begin("exec-5", vec!["../outside".into()]);
        assert!(live.overlaps(".."), "a leading .. is not collapsed away");
        assert!(!live.overlaps("outside"));
    }
}
