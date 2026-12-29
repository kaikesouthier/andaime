//! Turns the chunk payloads of one response into [`StreamEvent`]s.
//!
//! Text and reasoning deltas pass straight through. Tool calls are assembled: a call is
//! announced (`ToolCallStart`) once its id and name are known, and its argument fragments follow
//! in order. The usage and the finish reason are held back and emitted last, so every successful
//! stream ends `Usage` (when the server reported it), then `Finish`. A `stop` without any text or
//! tool call ends `Usage`, then [`ProviderError::EmptyReply`].

use crate::ProviderError;
use crate::wire::{self, Chunk, ToolCallDelta, WireUsage};
use andaime_core::{FinishReason, StreamEvent, Usage};
use std::collections::VecDeque;

/// Most tool calls one response may open. A server that numbers calls without end is broken.
const MAX_TOOL_CALLS: usize = 256;
/// Most argument bytes held for a call whose id or name has not arrived yet.
const MAX_PENDING_ARGS: usize = 4 << 20;
/// Longest piece of a bad payload quoted in a decode error.
const SNIPPET_CHARS: usize = 200;

/// The per-response state.
#[derive(Debug, Default)]
pub(crate) struct Assembler {
    calls: Vec<CallSlot>,
    /// Wire index to the index we emit, for servers that give every parallel call index 0.
    remap: Vec<(u32, u32)>,
    last_index: Option<u32>,
    usage: Option<Usage>,
    finish: Option<FinishReason>,
    /// A text, reasoning or tool-call event was emitted.
    produced: bool,
    /// A text event was emitted.
    wrote_text: bool,
}

#[derive(Debug)]
struct CallSlot {
    index: u32,
    id: Option<String>,
    name: Option<String>,
    announced: bool,
    /// Argument fragments that arrived before the call could be announced.
    pending: String,
}

impl Assembler {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A finish reason arrived: the answer is complete but for the trailing usage chunk.
    pub(crate) fn saw_finish(&self) -> bool {
        self.finish.is_some()
    }

    /// Feeds one `data:` payload and appends the events it produced to `out`.
    pub(crate) fn push(&mut self, data: &str, out: &mut VecDeque<StreamEvent>) -> Result<(), ProviderError> {
        let chunk: Chunk = serde_json::from_str(data)
            .map_err(|e| ProviderError::Decode(format!("invalid chunk ({e}): {}", snippet(data))))?;
        if let Some(error) = chunk.error {
            return Err(ProviderError::from_stream_error(&error, || snippet(data)));
        }
        // Andaime asks for one choice; a server that sends more gets its first one used.
        if let Some(choice) = chunk.choices.and_then(|c| c.into_iter().next()) {
            if let Some(delta) = choice.delta {
                if let Some(text) = delta.reasoning_content.filter(|t| !t.is_empty()) {
                    self.produced = true;
                    out.push_back(StreamEvent::ReasoningDelta { text });
                }
                if let Some(text) = delta.content.filter(|t| !t.is_empty()) {
                    self.produced = true;
                    self.wrote_text = true;
                    out.push_back(StreamEvent::TextDelta { text });
                }
                for call in delta.tool_calls.into_iter().flatten() {
                    self.tool_call(call, out)?;
                }
            }
            // Some servers repeat the reason on the usage chunk: the first one counts.
            if let Some(reason) = choice.finish_reason.filter(|r| !r.is_empty())
                && self.finish.is_none()
            {
                self.finish = Some(wire::finish_reason(&reason));
            }
        }
        if let Some(usage) = chunk.usage {
            match serde_json::from_value::<WireUsage>(usage) {
                Ok(usage) => self.usage = Some(usage.into()),
                Err(e) => tracing::warn!(error = %e, "ignoring a usage object that does not parse"),
            }
        }
        Ok(())
    }

    /// The response ended, with `[DONE]` (`saw_done`) or at the end of the body. Announces calls
    /// still waiting for an id, then emits `Usage` and `Finish`. Without a finish reason the
    /// model did not finish, unless `[DONE]` came after some output (servers that leave the
    /// reason out): then the reason is inferred. A `stop` with neither text nor a tool call is an
    /// [`EmptyReply`](ProviderError::EmptyReply), after the usage.
    pub(crate) fn finish(
        &mut self,
        saw_done: bool,
        out: &mut VecDeque<StreamEvent>,
    ) -> Result<FinishReason, ProviderError> {
        for slot in &mut self.calls {
            if slot.announced {
                continue;
            }
            let Some(name) = slot.name.take() else {
                tracing::warn!(index = slot.index, "dropping a streamed tool call that never got a name");
                continue;
            };
            let id = slot.id.take().unwrap_or_else(|| format!("call_{}", slot.index));
            out.push_back(StreamEvent::ToolCallStart { index: slot.index, id, name });
            if !slot.pending.is_empty() {
                out.push_back(StreamEvent::ToolCallArgsDelta {
                    index: slot.index,
                    delta: std::mem::take(&mut slot.pending),
                });
            }
            slot.announced = true;
            self.produced = true;
        }
        let any_calls = self.calls.iter().any(|c| c.announced);
        let reason = match self.finish {
            // A server that says "stop" after tool calls still wants them run.
            Some(FinishReason::Stop) if any_calls => FinishReason::ToolCalls,
            Some(FinishReason::ToolCalls) if !any_calls => {
                tracing::warn!("finish reason tool_calls without any tool call");
                FinishReason::Stop
            }
            Some(reason) => reason,
            None if saw_done && self.produced => {
                if any_calls {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }
            }
            None => return Err(ProviderError::Incomplete),
        };
        if let Some(usage) = self.usage.take() {
            out.push_back(StreamEvent::Usage { usage });
        }
        if reason == FinishReason::Stop && !self.wrote_text && !any_calls {
            return Err(ProviderError::EmptyReply);
        }
        out.push_back(StreamEvent::Finish { reason });
        Ok(reason)
    }

    fn tool_call(&mut self, delta: ToolCallDelta, out: &mut VecDeque<StreamEvent>) -> Result<(), ProviderError> {
        let id = delta.id.filter(|id| !id.is_empty());
        let index = self.slot_index(delta.index, id.as_deref());
        self.last_index = Some(index);
        if !self.calls.iter().any(|c| c.index == index) {
            if self.calls.len() >= MAX_TOOL_CALLS {
                return Err(ProviderError::Decode(format!("more than {MAX_TOOL_CALLS} tool calls in one response")));
            }
            self.calls.push(CallSlot { index, id: None, name: None, announced: false, pending: String::new() });
        }
        let Some(slot) = self.calls.iter_mut().find(|c| c.index == index) else { return Ok(()) };
        if slot.id.is_none() {
            slot.id = id;
        }
        let (name, args) = delta.function.map_or((None, None), |f| (f.name, f.arguments));
        let args = args.filter(|a| !a.is_empty());
        if slot.announced {
            if let Some(delta) = args {
                out.push_back(StreamEvent::ToolCallArgsDelta { index, delta });
            }
            return Ok(());
        }
        if slot.name.is_none() {
            slot.name = name.filter(|n| !n.is_empty());
        }
        if let Some(args) = args {
            if slot.pending.len().saturating_add(args.len()) > MAX_PENDING_ARGS {
                return Err(ProviderError::Decode(format!(
                    "tool call {index} streamed more than {MAX_PENDING_ARGS} bytes of arguments before its name"
                )));
            }
            slot.pending.push_str(&args);
        }
        if let (Some(id), Some(name)) = (&slot.id, &slot.name) {
            out.push_back(StreamEvent::ToolCallStart { index, id: id.clone(), name: name.clone() });
            if !slot.pending.is_empty() {
                out.push_back(StreamEvent::ToolCallArgsDelta { index, delta: std::mem::take(&mut slot.pending) });
            }
            slot.announced = true;
            self.produced = true;
        }
        Ok(())
    }

    /// The index a fragment belongs to. Normally the wire index. A new id at an index that
    /// already holds another call is a new call (servers that number every parallel call 0), and
    /// later fragments with that wire index follow it. Without an index, a new id opens a call
    /// and a fragment without an id continues the last one.
    fn slot_index(&mut self, wire: Option<u32>, id: Option<&str>) -> u32 {
        let next_free = self.calls.iter().map(|c| c.index.saturating_add(1)).max().unwrap_or(0);
        match wire {
            Some(wire) => {
                let mapped = self.remap.iter().find(|(w, _)| *w == wire).map_or(wire, |&(_, i)| i);
                let clash = id.is_some_and(|id| {
                    self.calls.iter().any(|c| c.index == mapped && c.id.as_deref().is_some_and(|known| known != id))
                });
                if !clash {
                    return mapped;
                }
                self.remap.retain(|(w, _)| *w != wire);
                self.remap.push((wire, next_free));
                next_free
            }
            None => match id {
                Some(id) => self.calls.iter().find(|c| c.id.as_deref() == Some(id)).map_or(next_free, |c| c.index),
                None => self.last_index.unwrap_or(0),
            },
        }
    }
}

/// The start of a payload, for an error message.
fn snippet(data: &str) -> String {
    let mut chars = data.chars();
    let mut out: String = chars.by_ref().take(SNIPPET_CHARS).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
#[path = "assemble_tests.rs"]
mod tests;
