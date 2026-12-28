//! The turn each agent's model is answering now, as it streams in, for the panel's agent window:
//! the reasoning and the text so far, and the tool calls as they form. Nothing here is stored
//! or sent to a provider; it lives only while the turn is in flight.
//!
//! Each agent has a slot behind its own short lock. The session's journal holds the slot, so the
//! hot path (one delta) is an append under that lock and never touches the map. A turn keeps at
//! most [`LIVE_CAP`] bytes: past it, the oldest bytes go (the reasoning's start first), down to
//! three quarters of the cap, so trimming happens once per quarter of the cap, not per delta.

use andaime_core::StreamEvent;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Bytes one agent's turn in flight keeps at most.
pub const LIVE_CAP: usize = 64 * 1024;
/// Agents with a slot at most; past it a new agent is simply not watched live.
pub const MAX_SLOTS: usize = 4096;

/// A tool call as it forms.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LiveCall {
    #[serde(skip)]
    index: u32,
    pub id: String,
    pub name: String,
    /// As written so far.
    pub arguments: String,
}

/// A turn in flight: what the model has streamed so far.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LiveTurn {
    /// The agent's session it belongs to.
    #[serde(skip)]
    pub session: u32,
    /// When its request went out, in ms since the epoch.
    pub started_at: i64,
    pub reasoning: String,
    pub text: String,
    pub calls: Vec<LiveCall>,
    /// Bytes cut from the start to keep within [`LIVE_CAP`].
    pub trimmed: u64,
}

impl LiveTurn {
    #[must_use]
    pub fn new(session: u32, started_at: i64) -> Self {
        Self { session, started_at, ..Self::default() }
    }

    fn len(&self) -> usize {
        self.reasoning.len() + self.text.len() + self.calls.iter().map(|c| c.arguments.len()).sum::<usize>()
    }

    /// Adds one event of the answer.
    pub fn apply(&mut self, event: &StreamEvent) {
        match event {
            StreamEvent::ReasoningDelta { text } => self.reasoning.push_str(text),
            StreamEvent::TextDelta { text } => self.text.push_str(text),
            StreamEvent::ToolCallStart { index, id, name } => {
                self.calls.push(LiveCall {
                    index: *index,
                    id: id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                });
            }
            StreamEvent::ToolCallArgsDelta { index, delta } => {
                if let Some(c) = self.calls.iter_mut().rev().find(|c| c.index == *index) {
                    c.arguments.push_str(delta);
                }
            }
            StreamEvent::Usage { .. } | StreamEvent::Finish { .. } => return,
        }
        if self.len() > LIVE_CAP {
            self.trim(self.len() - LIVE_CAP * 3 / 4);
        }
    }

    /// Cuts `n` bytes (rounded up to a char boundary) from the oldest content.
    fn trim(&mut self, mut n: usize) {
        let fields = std::iter::once(&mut self.reasoning)
            .chain(std::iter::once(&mut self.text))
            .chain(self.calls.iter_mut().map(|c| &mut c.arguments));
        for f in fields {
            if n == 0 {
                break;
            }
            let cut = (n.min(f.len())..=f.len()).find(|&i| f.is_char_boundary(i)).unwrap_or(f.len());
            f.drain(..cut);
            n = n.saturating_sub(cut);
            self.trimmed = self.trimmed.saturating_add(u64::try_from(cut).unwrap_or(u64::MAX));
        }
    }
}

/// One agent's slot: its turn in flight, if any.
pub type LiveSlot = Arc<Mutex<Option<LiveTurn>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every agent's turn in flight.
#[derive(Debug, Default)]
pub struct LiveTurns {
    slots: Mutex<HashMap<String, LiveSlot>>,
}

impl LiveTurns {
    /// `agent`'s slot, made on first use; `None` past [`MAX_SLOTS`] agents.
    pub fn slot(&self, agent: &str) -> Option<LiveSlot> {
        let mut slots = lock(&self.slots);
        if let Some(s) = slots.get(agent) {
            return Some(Arc::clone(s));
        }
        if slots.len() >= MAX_SLOTS {
            return None;
        }
        let s = LiveSlot::default();
        slots.insert(agent.to_owned(), Arc::clone(&s));
        Some(s)
    }

    /// A copy of `agent`'s turn in flight in `session`, if there is one.
    pub fn get(&self, agent: &str, session: u32) -> Option<LiveTurn> {
        let slot = lock(&self.slots).get(agent).map(Arc::clone)?;
        lock(&slot).as_ref().filter(|t| t.session == session).cloned()
    }
}

/// Starts, adds to, or clears a slot's turn for `session`; the hot path of a streaming answer.
pub fn start(slot: &LiveSlot, session: u32, now_ms: i64) {
    *lock(slot) = Some(LiveTurn::new(session, now_ms));
}

/// Adds an event to the slot's turn, when it is `session`'s.
pub fn apply(slot: &LiveSlot, session: u32, event: &StreamEvent) {
    if let Some(t) = lock(slot).as_mut().filter(|t| t.session == session) {
        t.apply(event);
    }
}

/// Clears the slot's turn, when it is `session`'s (a later session's turn stays).
pub fn clear(slot: &LiveSlot, session: u32) {
    let mut t = lock(slot);
    if t.as_ref().is_some_and(|t| t.session == session) {
        *t = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &str) -> StreamEvent {
        StreamEvent::TextDelta { text: t.into() }
    }

    #[test]
    fn a_turn_gathers_its_reasoning_text_and_calls() {
        let mut t = LiveTurn::new(3, 10);
        t.apply(&StreamEvent::ReasoningDelta { text: "tests ".into() });
        t.apply(&StreamEvent::ReasoningDelta { text: "first".into() });
        t.apply(&text("Running them."));
        t.apply(&StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "shell".into() });
        t.apply(&StreamEvent::ToolCallStart { index: 1, id: "c2".into(), name: "read".into() });
        t.apply(&StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"command":"#.into() });
        t.apply(&StreamEvent::ToolCallArgsDelta { index: 1, delta: "{}".into() });
        t.apply(&StreamEvent::ToolCallArgsDelta { index: 0, delta: r#""cargo test"}"#.into() });
        t.apply(&StreamEvent::Finish { reason: andaime_core::FinishReason::ToolCalls });
        assert_eq!((t.reasoning.as_str(), t.text.as_str(), t.trimmed), ("tests first", "Running them.", 0));
        let calls: Vec<_> = t.calls.iter().map(|c| (c.id.as_str(), c.name.as_str(), c.arguments.as_str())).collect();
        assert_eq!(calls, [("c1", "shell", r#"{"command":"cargo test"}"#), ("c2", "read", "{}")]);
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(
            v["calls"][0],
            serde_json::json!({"id": "c1", "name": "shell", "arguments": r#"{"command":"cargo test"}"#})
        );
        assert_eq!(v["started_at"], 10);
        assert!(v.get("session").is_none());
    }

    #[test]
    fn past_the_cap_the_oldest_bytes_go_down_to_three_quarters() {
        let mut t = LiveTurn::new(1, 0);
        let chunk = "é".repeat(500); // 1000 bytes, two per char
        for _ in 0..40 {
            t.apply(&StreamEvent::ReasoningDelta { text: chunk.clone() });
        }
        t.apply(&text(&"x".repeat(30_000)));
        assert!(t.len() <= LIVE_CAP, "{}", t.len());
        assert!(t.len() >= LIVE_CAP * 3 / 4, "it trims down to three quarters, not further: {}", t.len());
        assert_eq!(t.text.len(), 30_000, "the newest text is whole");
        assert!(t.reasoning.len() < 40_000 && t.reasoning.chars().all(|c| c == 'é'), "cut on a char boundary");
        assert_eq!(t.trimmed, 70_000 - t.len() as u64);
        // Text alone over the cap cuts its own start, then the reasoning is gone.
        t.apply(&text(&"y".repeat(LIVE_CAP)));
        assert!(t.reasoning.is_empty() && t.len() <= LIVE_CAP && t.text.ends_with('y'));
    }

    #[test]
    fn a_slot_is_started_filled_and_cleared_per_session() {
        let turns = LiveTurns::default();
        let slot = turns.slot("builder-01").unwrap();
        assert!(Arc::ptr_eq(&slot, &turns.slot("builder-01").unwrap()), "one slot per agent");
        assert_eq!(turns.get("builder-01", 2), None);
        start(&slot, 2, 50);
        apply(&slot, 2, &text("hello"));
        apply(&slot, 1, &text(" from an old session"));
        assert_eq!(turns.get("builder-01", 2).map(|t| t.text), Some("hello".into()));
        assert_eq!(turns.get("builder-01", 3), None, "another session has no turn in flight");
        assert_eq!(turns.get("nobody", 2), None);
        clear(&slot, 1);
        assert!(turns.get("builder-01", 2).is_some(), "an older session does not clear a newer one");
        clear(&slot, 2);
        assert_eq!(turns.get("builder-01", 2), None);
    }

    #[test]
    fn readers_see_a_whole_turn_while_it_grows() {
        let turns = Arc::new(LiveTurns::default());
        let slot = turns.slot("a").unwrap();
        start(&slot, 1, 0);
        let writer = std::thread::spawn(move || {
            for _ in 0..40_000 {
                apply(&slot, 1, &text("ab"));
            }
        });
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let turns = Arc::clone(&turns);
                std::thread::spawn(move || {
                    let mut last = 0;
                    for _ in 0..2_000 {
                        let t = turns.get("a", 1).unwrap();
                        let seen = t.text.len() as u64 + t.trimmed;
                        assert!(seen >= last, "it only grows");
                        assert!(t.text.len() <= LIVE_CAP && t.text.len() % 2 == 0, "never a torn delta");
                        last = seen;
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for r in readers {
            r.join().unwrap();
        }
        let t = turns.get("a", 1).unwrap();
        assert_eq!(t.text.len() as u64 + t.trimmed, 80_000, "every byte was kept or counted as cut");
    }

    #[test]
    fn slots_stop_at_the_cap() {
        let turns = LiveTurns::default();
        for i in 0..MAX_SLOTS {
            assert!(turns.slot(&format!("a-{i}")).is_some());
        }
        assert!(turns.slot("one-more").is_none());
        assert!(turns.slot("a-0").is_some(), "known agents keep theirs");
    }
}
