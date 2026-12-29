//! One Andaime agent's turns, and what the agents share: the scheduler and the circuit
//! breakers.
//!
//! - [`Session`] runs an agent on one task: it builds the request from the five context layers,
//!   gets a stream from the [`Scheduler`], sends the request through the provider limiter,
//!   classifies the answer, climbs the recovery [`Ladder`] on a bad turn, runs the tool calls
//!   through a [`ToolHost`], and stores every message in a [`Journal`] before it goes on.
//! - The crate talks to models only through [`andaime_provider::Provider`] and to the rest of
//!   the machine only through [`ToolHost`] and [`Journal`], so the controller can restart at
//!   any moment and a test can script every failure.

mod args;
mod breaker;
mod compact;
mod context;
mod ladder;
mod outline;
mod pictures;
mod reach;
mod reply;
mod routing;
mod rules;
mod scheduler;
mod session;
mod shorten;
mod slots;
mod talk;
mod urgency;

pub use breaker::{Admit, Breaker, BreakerConfig, BreakerOutcome, BreakerSnapshot};
pub use context::{CHARTER, LayerSizes, Playbook, Role, system_prompt, tokens};
pub use ladder::{BadKind, Ladder, LadderConfig, Nudge, Retry, Route, Step};
pub use reach::Reach;
pub use reply::{Bad, Collected, MAX_REPLY_TEXT, Reply, classify, classify_start, collect};
pub use rules::{LeaseError, PathRules, path_of};
pub use scheduler::{Priority, Scheduler, SchedulerSnapshot, ShareUse, Stream, Ticket, Waiting};
pub use session::{
    Activity, Ctl, Ended, Gate, HostCall, HostResult, Journal, JournalError, ModelRoute, Resolution, Routes, Saved,
    Session, Spec, Streaming, ToolHost, describe,
};
pub use urgency::Urgency;

/// Helpers the controller uses on tool arguments and compaction.
pub mod util {
    pub use crate::args::{echo as echo_arguments, parse as parse_arguments};
    pub use crate::compact::{block as checkpoint_block, message_tokens};
}
