//! "All work": every project the signed-in person may see, on one page, with the full mesh. The panel
//! watches it as `{"type":"watch","page":"all"}`; the socket answers with `all`, the whole page, and
//! then sends `all_changes`, only what differs from what this socket was sent before.
//!
//! What is read of a project is kept for every socket ([`Known`]) in two parts. [`Team`], its state and
//! its agents, is read again after an event of the project; [`Tale`], its goals, its questions for the
//! owner and what landed, after an event that can change it, at most every [`LIVE_SLOW_GAP`]. Both are
//! read again after [`LIFE`] for what no event announces. So a push reads only what moved, and nothing
//! while nobody has the page open. The execs, of which there are very many, are never read.
//!
//! Every message is made for the person as they are then: a project that is not theirs is in no
//! count, list or error, and one that is taken from them is `removed`. The worker machines go only to
//! who may see the fleet; the others see the names their own agents carry. The tokens of all projects
//! together ([`Numbers`]) go only to who may see the providers.
//!
//! [`Team`]: known::Team
//! [`Tale`]: known::Tale
//! [`LIFE`]: known::LIFE
//! [`LIVE_SLOW_GAP`]: crate::panel::LIVE_SLOW_GAP

mod feed;
mod known;
mod numbers;
mod sent;

pub use feed::Feed;
pub use known::Known;
pub use numbers::Numbers;

use crate::overview::Card;
use crate::project::ProjectStatus;
use andaime_store::AgentState;
use serde::Serialize;

/// The page's name in `watch`, and the type of its first message.
pub const PAGE: &str = "all";

/// The `all` message's data.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AllPage<'a> {
    /// By id.
    pub projects: Vec<Whole<'a>>,
    pub workers: &'a [Machine],
    pub numbers: Option<Numbers>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Whole<'a> {
    pub id: &'a str,
    pub head: Head<'a>,
    pub desk: &'a Desk,
    pub agents: &'a [Seat],
}

/// The `all_changes` message's data.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AllChanges<'a> {
    pub projects: Vec<Change<'a>>,
    /// Projects that are gone, or not this person's any more.
    pub removed: Vec<&'a str>,
    /// All of them, when one changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workers: Option<&'a [Machine]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numbers: Option<Numbers>,
}

/// What changed in one project; a new one has it all.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Change<'a> {
    pub id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<Head<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desk: Option<&'a Desk>,
    /// The agents that are new or changed, and those that left.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<&'a Seat>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<&'a str>,
}

/// How a project stands and what it is at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Head<'a> {
    pub name: &'a str,
    pub status: ProjectStatus,
    /// Why it could not start.
    pub error: Option<&'a str>,
    /// Its agents, and how many are at work: the numbers of its own page.
    pub total: u32,
    pub working: u32,
    pub goals: Option<Goals>,
    /// Tasks that landed since midnight.
    pub done_today: u32,
    /// What landed last.
    pub news: Option<&'a News>,
    /// Why agents are free, in a few words; may be empty.
    pub why: &'a str,
    pub overseer: Option<&'a Overseer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Goals {
    pub works: usize,
    /// Those that are there and only wait for the owner's look.
    pub looks: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct News {
    pub title: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Overseer {
    pub id: String,
    pub state: AgentState,
}

/// An agent of a project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Seat {
    pub id: String,
    pub state: AgentState,
    pub worker: Option<String>,
    pub task: Option<String>,
    /// What the task is called; empty without one.
    pub title: String,
}

/// What only the owner can answer in a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Desk {
    pub cards: Vec<Card>,
    pub asks: Vec<Ask>,
}

/// An outcome that waits for the owner's words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ask {
    pub id: String,
    pub says: String,
    pub why: String,
}

/// A worker machine and what runs on it, for whichever project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Machine {
    pub id: String,
    /// `online`, `draining` (takes no new work) or `offline`.
    pub state: &'static str,
    /// Commands running there, and how many it takes at once.
    pub running: u32,
    pub slots: u32,
}

#[cfg(test)]
#[path = "all_tests.rs"]
mod tests;
