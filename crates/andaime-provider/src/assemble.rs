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
mod tests {
    use super::*;
    use serde_json::json;

    fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
        let mut chunk = json!({"choices": [{"index": 0, "finish_reason": finish}], "usage": null});
        chunk["choices"][0]["delta"] = delta;
        chunk.to_string()
    }

    fn run(payloads: &[String], saw_done: bool) -> Result<Vec<StreamEvent>, ProviderError> {
        let mut a = Assembler::new();
        let mut out = VecDeque::new();
        for p in payloads {
            a.push(p, &mut out)?;
        }
        a.finish(saw_done, &mut out)?;
        Ok(out.into_iter().collect())
    }

    fn text(t: &str) -> StreamEvent {
        StreamEvent::TextDelta { text: t.into() }
    }

    fn start(index: u32, id: &str, name: &str) -> StreamEvent {
        StreamEvent::ToolCallStart { index, id: id.into(), name: name.into() }
    }

    fn args(index: u32, delta: &str) -> StreamEvent {
        StreamEvent::ToolCallArgsDelta { index, delta: delta.into() }
    }

    fn finish(reason: FinishReason) -> StreamEvent {
        StreamEvent::Finish { reason }
    }

    fn call(index: Option<u32>, id: Option<&str>, name: Option<&str>, arguments: Option<&str>) -> serde_json::Value {
        json!({"tool_calls": [{"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}]})
    }

    #[test]
    fn the_fixture_assembles_into_the_expected_events() {
        let fixture = include_str!("../tests/fixtures/reasoning_tool_calls.sse");
        let payloads: Vec<String> = fixture
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|p| *p != "[DONE]")
            .map(str::to_owned)
            .collect();
        assert_eq!(
            run(&payloads, true).unwrap(),
            [
                StreamEvent::ReasoningDelta { text: "The user wants ".into() },
                StreamEvent::ReasoningDelta { text: "both files: read them.".into() },
                text("Reading both files – "),
                text("one moment.\n"),
                start(0, "call_a", "read"),
                args(0, "{\"path\":"),
                start(1, "call_b", "read"),
                args(1, "{\"path\":\"b.txt\"}"),
                args(0, " \"a.txt\"}"),
                StreamEvent::Usage {
                    usage: Usage { input_tokens: 120, output_tokens: 40, reasoning_tokens: 12, cache_read_tokens: 64 }
                },
                finish(FinishReason::ToolCalls),
            ]
        );
    }

    #[test]
    fn nulls_and_empty_strings_produce_nothing() {
        let got = run(
            &[
                chunk(json!({"content": null, "reasoning_content": ""}), None),
                chunk(json!({"content": "hi"}), Some("stop")),
            ],
            false,
        )
        .unwrap();
        assert_eq!(got, [text("hi"), finish(FinishReason::Stop)]);
    }

    #[test]
    fn usage_comes_last_even_when_it_arrives_with_the_finish_reason() {
        let with_usage = json!({"choices": [{"delta": {"content": "x"}, "finish_reason": "length"}], "usage": {"prompt_tokens": 3, "completion_tokens": 1}}).to_string();
        let got = run(&[with_usage], false).unwrap();
        assert_eq!(
            got,
            [
                text("x"),
                StreamEvent::Usage { usage: Usage { input_tokens: 3, output_tokens: 1, ..Usage::default() } },
                finish(FinishReason::Length)
            ]
        );
    }

    #[test]
    fn an_unreadable_usage_object_is_ignored() {
        let bad = json!({"choices": [], "usage": {"prompt_tokens": "many"}}).to_string();
        let got = run(&[chunk(json!({"content": "x"}), Some("stop")), bad], true).unwrap();
        assert_eq!(got, [text("x"), finish(FinishReason::Stop)]);
    }

    #[test]
    fn the_first_finish_reason_wins() {
        let got = run(&[chunk(json!({"content": "x"}), Some("length")), chunk(json!({}), Some("stop"))], true).unwrap();
        assert_eq!(got.last(), Some(&finish(FinishReason::Length)));
    }

    #[test]
    fn finish_reasons_are_reconciled_with_the_calls_made() {
        let got = run(&[chunk(call(Some(0), Some("c1"), Some("ls"), Some("{}")), Some("stop"))], false).unwrap();
        assert_eq!(got.last(), Some(&finish(FinishReason::ToolCalls)));
        let got = run(&[chunk(json!({"content": "x"}), Some("tool_calls"))], false).unwrap();
        assert_eq!(got.last(), Some(&finish(FinishReason::Stop)));
        let got = run(&[chunk(json!({"content": "x"}), Some("insufficient_system_resource"))], false).unwrap();
        assert_eq!(got.last(), Some(&finish(FinishReason::Other)));
    }

    #[test]
    fn without_a_finish_reason_the_stream_is_incomplete_unless_done_followed_output() {
        assert_eq!(run(&[chunk(json!({"content": "x"}), None)], false), Err(ProviderError::Incomplete));
        assert_eq!(run(&[], true), Err(ProviderError::Incomplete), "[DONE] alone is not an answer");
        assert_eq!(
            run(&[chunk(json!({"content": "x"}), None)], true).unwrap(),
            [text("x"), finish(FinishReason::Stop)]
        );
        let got = run(&[chunk(call(Some(0), Some("c1"), Some("ls"), None), None)], true).unwrap();
        assert_eq!(got.last(), Some(&finish(FinishReason::ToolCalls)));
    }

    #[test]
    fn arguments_before_the_name_are_held_until_the_call_is_announced() {
        let got = run(
            &[
                chunk(call(Some(0), Some("c1"), None, Some("{\"a\":")), None),
                chunk(call(Some(0), None, None, Some("1}")), None),
                chunk(call(Some(0), None, Some("calc"), None), None),
                chunk(call(Some(0), None, None, Some(" ")), Some("tool_calls")),
            ],
            false,
        )
        .unwrap();
        assert_eq!(got, [start(0, "c1", "calc"), args(0, "{\"a\":1}"), args(0, " "), finish(FinishReason::ToolCalls)]);
    }

    #[test]
    fn a_call_without_an_id_gets_one_at_the_end_and_a_nameless_call_is_dropped() {
        let got = run(
            &[
                chunk(call(Some(0), None, Some("ls"), Some("{}")), None),
                chunk(call(Some(1), None, None, Some("{\"x\":1}")), Some("tool_calls")),
            ],
            false,
        )
        .unwrap();
        assert_eq!(got, [start(0, "call_0", "ls"), args(0, "{}"), finish(FinishReason::ToolCalls)]);
    }

    #[test]
    fn calls_without_an_index_follow_their_id() {
        let got = run(
            &[
                chunk(call(None, Some("a"), Some("ls"), Some("{")), None),
                chunk(call(None, None, None, Some("}")), None),
                chunk(call(None, Some("b"), Some("cat"), Some("{}")), None),
                chunk(call(None, Some("a"), None, Some(" ")), Some("tool_calls")),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            got,
            [
                start(0, "a", "ls"),
                args(0, "{"),
                args(0, "}"),
                start(1, "b", "cat"),
                args(1, "{}"),
                args(0, " "),
                finish(FinishReason::ToolCalls)
            ]
        );
    }

    #[test]
    fn parallel_calls_sharing_one_wire_index_are_kept_apart() {
        let got = run(
            &[
                chunk(call(Some(0), Some("a"), Some("ls"), Some("{\"p\":1}")), None),
                chunk(call(Some(0), Some("b"), Some("cat"), Some("{\"p\":")), None),
                chunk(call(Some(0), None, None, Some("2}")), Some("tool_calls")),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            got,
            [
                start(0, "a", "ls"),
                args(0, "{\"p\":1}"),
                start(1, "b", "cat"),
                args(1, "{\"p\":"),
                args(1, "2}"),
                finish(FinishReason::ToolCalls)
            ]
        );
    }

    #[test]
    fn several_calls_in_one_chunk() {
        let both = json!({"tool_calls": [
            {"index": 0, "id": "a", "function": {"name": "ls", "arguments": "{}"}},
            {"index": 1, "id": "b", "function": {"name": "pwd", "arguments": ""}}
        ]});
        let got = run(&[chunk(both, Some("tool_calls"))], false).unwrap();
        assert_eq!(got, [start(0, "a", "ls"), args(0, "{}"), start(1, "b", "pwd"), finish(FinishReason::ToolCalls)]);
    }

    #[test]
    fn errors_inside_the_stream_carry_their_status() {
        let e = run(&[json!({"error": {"message": "Rate limited", "code": 429}}).to_string()], false).unwrap_err();
        assert_eq!(e, ProviderError::Api { status: Some(429), message: "Rate limited".into() });
        let e = run(&[json!({"error": {"type": "server_error"}}).to_string()], false).unwrap_err();
        assert!(
            matches!(e, ProviderError::Api { status: None, ref message } if message.contains("server_error")),
            "{e:?}"
        );
        let limit =
            json!({"error": {"message": "shared usage limit reached", "code": "provider_usage_limit_exceeded"}});
        let e = run(&[limit.to_string()], false).unwrap_err();
        assert!(e.is_model_limited() && !e.is_rate_limited(), "{e:?}");
    }

    #[test]
    fn a_stop_without_text_or_tool_calls_is_an_empty_reply_after_the_usage() {
        let usage = json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 3}}).to_string();
        let mut a = Assembler::new();
        let mut out = VecDeque::new();
        a.push(&chunk(json!({"reasoning_content": "hmm"}), Some("stop")), &mut out).unwrap();
        a.push(&usage, &mut out).unwrap();
        assert_eq!(a.finish(true, &mut out), Err(ProviderError::EmptyReply), "reasoning alone is not an answer");
        let usage = Usage { input_tokens: 9, output_tokens: 3, ..Usage::default() };
        assert_eq!(Vec::from(out), [StreamEvent::ReasoningDelta { text: "hmm".into() }, StreamEvent::Usage { usage }]);
        assert_eq!(run(&[chunk(json!({"content": ""}), Some("stop"))], true), Err(ProviderError::EmptyReply));
        assert_eq!(run(&[chunk(json!({}), Some("tool_calls"))], false), Err(ProviderError::EmptyReply));
        // Other reasons say why there is no answer themselves.
        let got = run(&[chunk(json!({"reasoning_content": "long"}), Some("length"))], false).unwrap();
        assert_eq!(got.last(), Some(&finish(FinishReason::Length)));
    }

    #[test]
    fn malformed_json_is_a_decode_error_quoting_the_payload() {
        let e = run(&["{\"choices\": [".to_owned()], false).unwrap_err();
        assert!(matches!(&e, ProviderError::Decode(m) if m.contains("{\"choices\": [")), "{e:?}");
        let long = format!("{{{}", "x".repeat(1000));
        let ProviderError::Decode(m) = run(&[long], false).unwrap_err() else { panic!("expected a decode error") };
        assert!(m.ends_with('…') && m.len() < 400, "{m}");
    }

    #[test]
    fn unknown_fields_and_empty_chunks_are_ignored() {
        let got = run(
            &[
                json!({"id": "x", "object": "chat.completion.chunk", "choices": null, "system_fingerprint": "fp"}).to_string(),
                json!({"choices": [{"delta": {"role": "assistant", "content": "ok", "refusal": null}, "logprobs": null}]}).to_string(),
                json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string(),
            ],
            false,
        )
        .unwrap();
        assert_eq!(got, [text("ok"), finish(FinishReason::Stop)]);
    }

    #[test]
    fn runaway_tool_calls_hit_the_caps() {
        let mut a = Assembler::new();
        let mut out = VecDeque::new();
        let mut result = Ok(());
        for i in 0..=u32::try_from(MAX_TOOL_CALLS).unwrap() {
            result = a.push(&chunk(call(Some(i), Some(&format!("c{i}")), Some("ls"), None), None), &mut out);
            if result.is_err() {
                break;
            }
        }
        assert!(matches!(result, Err(ProviderError::Decode(ref m)) if m.contains("tool calls")), "{result:?}");

        let mut a = Assembler::new();
        let big = "x".repeat(MAX_PENDING_ARGS / 2 + 1);
        a.push(&chunk(call(Some(0), Some("c"), None, Some(&big)), None), &mut out).unwrap();
        let e = a.push(&chunk(call(Some(0), None, None, Some(&big)), None), &mut out).unwrap_err();
        assert!(matches!(e, ProviderError::Decode(ref m) if m.contains("before its name")), "{e:?}");
    }
}
