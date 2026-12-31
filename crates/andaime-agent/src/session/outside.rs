//! What a session is given from outside, and what it tells: the journal, the tools, the gate, and how it ends.

use crate::reply::Bad;
use andaime_core::{ChatMessage, Picture, StreamEvent, ToolOutput, Usage, UsageRole};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// What the agent is doing, for the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity<'a> {
    /// Waiting for a stream (or for its circuit breaker).
    Queued,
    Thinking {
        model: &'a str,
    },
    Tool {
        name: &'a str,
        detail: &'a str,
    },
}

/// How a run of bad attempts ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    /// A plain retry fixed it.
    Retry,
    /// The fallback model answered.
    Fallback,
    /// A compaction, then a retry.
    Compaction,
    /// The rescue model answered.
    Rescue,
    /// Nothing worked: the agent was parked.
    Parked,
}

/// An answer as it streams in, for watching an agent live (`Journal::streaming`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Streaming<'a> {
    /// An attempt's request goes out: whatever an earlier attempt streamed is gone.
    Started,
    /// One event of the answer, as it arrives.
    Event(&'a StreamEvent),
    /// The attempt ended without a turn to store (a bad turn, a failed start, an abort). A good
    /// answer ends with its message stored instead.
    Dropped,
}

/// A journal write that failed. The session stops rather than go on with unsaved work.
#[derive(Debug, thiserror::Error)]
#[error("the journal could not store the session: {0}")]
pub struct JournalError(pub String);

/// Where a session keeps everything it must not lose.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Stores a message. The loop waits for this before it goes on.
    async fn message(&self, seq: u64, message: &ChatMessage, model: Option<&str>) -> Result<(), JournalError>;
    /// Stores a compaction: live turns now start at `first_kept`.
    async fn checkpoint(&self, first_kept: u64, text: &str) -> Result<(), JournalError>;
    /// Bad attempts of one turn and how they ended.
    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution);
    /// Tokens a request for `role` used (a turn, good or bad, or a compaction summary), for
    /// budgets and the panel: what the provider reported or, when it reported nothing, the most
    /// the request can have cost (its [`Ceiling`]); under the selected provider `key`, if one
    /// served it.
    async fn usage(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage);
    /// What the agent is doing now.
    async fn activity(&self, activity: Activity<'_>);
    /// The answer streaming in now, for watching the agent think. Called for every delta, so it
    /// must be cheap and must not wait; by default it is ignored. Nothing here reaches a provider.
    fn streaming(&self, _streaming: Streaming<'_>) {}
}

/// One tool call to run.
#[derive(Debug)]
pub struct HostCall<'a> {
    /// Stable across restarts: `<agent>.<session>.<seq>.<n>`. A repeat must not run twice.
    pub exec_id: String,
    pub name: &'a str,
    pub args: &'a Value,
    /// Fires when the session is aborted.
    pub cancel: &'a CancellationToken,
}

/// A tool call's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostResult {
    pub content: String,
    pub is_error: bool,
    /// The session ends after this answer's calls (`finish`, `verdict`).
    pub end: bool,
    /// Pictures for the model, stored with the result. The controller passes them by the name of
    /// their file.
    pub images: Vec<Picture>,
}

impl HostResult {
    #[must_use]
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false, end: false, images: Vec::new() }
    }

    /// A result that ends the session.
    #[must_use]
    pub fn ending(content: impl Into<String>) -> Self {
        Self { end: true, ..Self::ok(content) }
    }

    #[must_use]
    pub fn error(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true, end: false, images: Vec::new() }
    }
}

/// A worker tool's result as the session takes it: what the model sees, without the details for
/// people.
impl From<ToolOutput> for HostResult {
    fn from(output: ToolOutput) -> Self {
        Self { content: output.content, is_error: output.is_error, end: false, images: output.images }
    }
}

/// Runs tool calls: worker tools through the hub, controller tools in the controller.
#[async_trait]
pub trait ToolHost: Send + Sync {
    async fn call(&self, call: HostCall<'_>) -> HostResult;
}

/// How a session ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// A tool said the session is over (`finish`).
    Finished,
    /// Stopped at a turn boundary or aborted; the journal has everything to resume.
    Stopped,
    /// The recovery ladder ran out: the agent should be paused and its task requeued.
    Parked { reason: String },
    /// Too many turns without finishing.
    OutOfTurns,
    /// The journal failed.
    Failed { reason: String },
}

/// Lets a session wait at its turn boundaries while the run is paused.
#[async_trait]
pub trait Gate: Send + Sync {
    /// Waits until the session may go on. Returns false when it must stop instead (`stop` or
    /// `abort` fired, or the run shut down).
    async fn wait(&self, stop: &CancellationToken, abort: &CancellationToken) -> bool;

    /// Whether [`wait`](Self::wait) would wait now.
    async fn is_closed(&self) -> bool {
        false
    }
}
