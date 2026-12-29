//! From when on something counts as a fault of the run.

use super::{HOUR_MS, MINUTE_MS};

// ---- Run health thresholds (constants until the configuration exposes them) --------------------

/// Gate entries waiting with no active attempt for this long are stalled.
pub const GATE_STARVED_AFTER_MS: i64 = 5 * MINUTE_MS;
/// A stalled gate with an old head is bad, not merely a warning.
pub const GATE_STARVED_BAD_WAIT_MS: i64 = 20 * MINUTE_MS;
/// Waiting with no eligible worker for this long is a worker problem.
pub const GATE_NO_WORKER_AFTER_MS: i64 = 2 * MINUTE_MS;
/// A worker-less gate wait this long is bad.
pub const GATE_NO_WORKER_BAD_WAIT_MS: i64 = 10 * MINUTE_MS;
/// A gate backlog: a long wait or a queue well past the attempt cap.
pub const GATE_BACKLOG_WAIT_MS: i64 = 30 * MINUTE_MS;
/// An entry may be in the gate this long while nothing is in line: a check may take long, and an
/// attempt starts over when its worker restarts.
pub const GATE_SLOW_CHECK_MS: i64 = 90 * MINUTE_MS;
/// Backlog floor when the attempt cap is small.
pub const GATE_BACKLOG_FLOOR: u32 = 8;
/// Backlog limit as a multiple of the attempt cap.
pub const GATE_BACKLOG_PER_SLOT: u32 = 4;
/// A `checking` entry with no active attempt this long is stuck.
pub const GATE_STUCK_CHECK_MS: i64 = 5 * MINUTE_MS;
/// Window for merge, send-back and supersede rates.
pub const GATE_RATE_WINDOW_MS: i64 = 15 * MINUTE_MS;
/// Send-backs plus holds in the window that count as a storm.
pub const GATE_SEND_BACK_STORM: u32 = 6;
/// Superseded attempts in the window that count as a storm, when they are also more than landed:
/// each landing makes the attempts beside it start again, which is what parallel attempts cost.
pub const GATE_SUPERSEDE_STORM: u32 = 5;
/// One task sent back, held or superseded this often in the window is looping.
pub const GATE_TASK_LOOP: u32 = 3;
/// Nothing landed for this long, though groups were checked: what they fail on is hardly the fault of each.
pub const GATE_STANDSTILL_MS: i64 = 60 * MINUTE_MS;
/// A standstill of this length is bad.
pub const GATE_STANDSTILL_BAD_MS: i64 = 120 * MINUTE_MS;
/// So many groups failed since the last landing before that is a standstill.
pub const GATE_STANDSTILL_GROUPS: usize = 6;
/// How far back a landing is looked for.
pub(super) const GATE_STANDSTILL_LOOK_BACK_MS: i64 = 12 * 60 * MINUTE_MS;
/// The tests a standstill names.
pub(super) const GATE_STANDSTILL_TESTS: usize = 3;
/// Ready tasks and idle agents with no dispatch for this long.
pub const IDLE_RUNNABLE_AFTER_MS: i64 = 5 * MINUTE_MS;
/// A large idle share behind a gate backlog.
pub const IDLE_BEHIND_GATE_AFTER_MS: i64 = 10 * MINUTE_MS;
/// The issue that says that idle agents have nothing to do: it explains them, and is no fault.
pub(crate) const IDLE_NO_WORK: &str = "idle_no_work";
/// How many idle worker agents make an idle-behind-gate share worth flagging.
pub const IDLE_BEHIND_GATE_MIN: u32 = 10;
/// Stored working with no turn or activity, or idle still holding a task.
pub const AGENT_STALE_MS: i64 = 20 * MINUTE_MS;
/// An idle agent still holding a task this long.
pub const AGENT_IDLE_WITH_TASK_MS: i64 = 5 * MINUTE_MS;
/// A running task with a paused, stopped or missing owner this long.
pub const TASK_ORPHANED_MS: i64 = 5 * MINUTE_MS;
/// No merge, no active attempt and no task change for this long.
pub const NO_PROGRESS_MS: i64 = 30 * MINUTE_MS;
/// Failed tool calls in the window that count as a worker error storm, when they are also at
/// least [`WORKER_ERROR_SHARE_PCT`] of all calls: agents that look for a file that is not there
/// fail a call or two in a hundred on a healthy worker.
pub const WORKER_ERROR_STORM: u32 = 12;
/// The share of failed calls that says something is wrong with a worker and not with the calls.
pub const WORKER_ERROR_SHARE_PCT: u32 = 10;
/// Feeder requests for more work while the gate is backed up and nothing merges.
pub const PLANNER_FEED_ASKS: u32 = 2;
/// Provider queue wait at or above which the queue counts as stalled.
pub const PROVIDER_QUEUE_STALL_MS: u64 = 5 * 60_000;
/// Rate-limit events in the telemetry window that make the provider issue warning.
pub(super) const PROVIDER_RATE_LIMIT_STORM: u64 = 5;
/// Concurrency-limit 429s in the window that make the provider issue warning.
pub(super) const PROVIDER_CONCURRENCY_LIMITS: u64 = 3;
/// Bad Lazy/Truncated turns across the run in the window that are a storm.
pub(super) const PROVIDER_BAD_TURN_STORM: u32 = 20;
/// The window provider telemetry counts cover, in seconds.
pub(super) const PROVIDER_WINDOW_SECS: f64 = (GATE_RATE_WINDOW_MS / 1000) as f64;
/// A desk status card older than this may no longer match the run.
pub const STATUS_CARD_TTL_MS: i64 = 2 * HOUR_MS;
/// Event kind, clear-title prefix and pseudo-agent of health episode events.
pub const HEALTH_EVENT_KIND: &str = "health";
pub const HEALTH_CLEARED_PREFIX: &str = "Health issue cleared: ";
pub const HEALTH_AGENT: &str = "health";
