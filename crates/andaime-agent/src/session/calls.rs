//! The tool calls of an answer: run, answered, and answered again after a stop in the middle.

use super::outside::{Activity, Ended, HostCall, HostResult, JournalError};
use super::{Ctl, Session, describe};
use crate::{args, shorten};
use andaime_core::{ChatMessage, ToolCall};
use serde_json::Value;
use std::collections::HashSet;

/// Identical failing tool results in a row (across turns) before the session parks instead of
/// looping on a state error (for example `finish` on a task that is no longer this session's).
const REPEATED_TOOL_ERRORS: u32 = 5;

impl Session {
    /// Runs the calls a previous life of this session left unanswered, with the same exec ids.
    pub(super) async fn resume_pending(&mut self, ctl: &Ctl) -> Result<Option<Ended>, JournalError> {
        let Some(at) = self.live.iter().rposition(|(_, m)| matches!(m, ChatMessage::Assistant { .. })) else {
            return Ok(None);
        };
        let Some((seq, ChatMessage::Assistant { tool_calls, .. })) = self.live.get(at) else { return Ok(None) };
        let (seq, calls) = (*seq, tool_calls.clone());
        let answered: HashSet<String> = self
            .live
            .iter()
            .skip(at + 1)
            .filter_map(|(_, m)| match m {
                ChatMessage::Tool { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        if calls.iter().all(|c| answered.contains(&c.id)) {
            return Ok(None);
        }
        tracing::info!(agent = %self.spec.agent, pending = calls.len() - answered.len(), "resuming unanswered tool calls");
        let parsed = calls.iter().map(|c| args::parse(&c.name, &c.arguments)).collect();
        Ok(match self.run_calls(seq, &calls, parsed, &answered, ctl).await? {
            CallsEnd::Continue => None,
            CallsEnd::End => Some(Ended::Finished),
            CallsEnd::Park(reason) => Some(Ended::Parked { reason }),
            CallsEnd::Aborted => Some(Ended::Stopped),
        })
    }

    /// Runs one answer's calls and stores their results in order. Calls in `answered` already
    /// have results stored.
    pub(super) async fn run_calls(
        &mut self,
        seq: u64,
        calls: &[ToolCall],
        parsed: Vec<Result<Value, String>>,
        answered: &HashSet<String>,
        ctl: &Ctl,
    ) -> Result<CallsEnd, JournalError> {
        let mut end = false;
        let mut park: Option<String> = None;
        // Consecutive read-only calls form a group that runs at once.
        let mut i = 0;
        let work: Vec<(usize, &ToolCall, Result<Value, String>)> = calls
            .iter()
            .zip(parsed)
            .enumerate()
            .map(|(n, (c, p))| (n, c, p))
            .filter(|(_, c, _)| !answered.contains(&c.id))
            .collect();
        while i < work.len() {
            let parallel = work.get(i).is_some_and(|(_, c, _)| self.spec.parallel.contains(&c.name));
            let mut j = i + 1;
            while parallel && work.get(j).is_some_and(|(_, c, _)| self.spec.parallel.contains(&c.name)) {
                j += 1;
            }
            let group = work.get(i..j).unwrap_or_default();
            let results = {
                let futures = group.iter().map(|(n, call, parsed)| self.one_call(seq, *n, call, parsed, ctl));
                tokio::select! {
                    biased;
                    () = ctl.abort.cancelled() => return Ok(CallsEnd::Aborted),
                    r = futures::future::join_all(futures) => r,
                }
            };
            // A call that saw the abort answers "cancelled": that is not its result. It is asked
            // again, with the same exec id, when the session resumes.
            if ctl.abort.is_cancelled() {
                return Ok(CallsEnd::Aborted);
            }
            for ((_, call, _), result) in group.iter().zip(results) {
                end |= result.end;
                // A session-ending tool failing with the identical error in a row is a stuck loop
                // (a state error such as `finish` on a task this session no longer owns, or a
                // terminal tool that is missing or refuses). Park with the error instead of
                // spending turns on it forever. Other tools' repeated errors belong to the
                // watchdog and the model's own retry loop.
                if result.is_error && is_terminal_tool(&call.name) {
                    let signature = tool_error_signature(call, &result.content);
                    let count = match self.repeated_tool_error.take() {
                        Some((prev, n)) if prev == signature => n.saturating_add(1),
                        _ => 1,
                    };
                    if count >= REPEATED_TOOL_ERRORS {
                        let first: String =
                            result.content.lines().next().unwrap_or_default().chars().take(160).collect();
                        park = Some(format!(
                            "the tool `{}` failed the same way {count} times in a row: {first}",
                            call.name
                        ));
                    }
                    self.repeated_tool_error = Some((signature, count));
                } else if !result.is_error {
                    self.repeated_tool_error = None;
                }
                let HostResult { content, images, .. } = result;
                self.push(ChatMessage::Tool { call_id: call.id.clone(), content, pictures: images }, None).await?;
            }
            i = j;
        }
        if let Some(reason) = park {
            return Ok(CallsEnd::Park(reason));
        }
        Ok(if end { CallsEnd::End } else { CallsEnd::Continue })
    }

    async fn one_call(
        &self,
        seq: u64,
        n: usize,
        call: &ToolCall,
        parsed: &Result<Value, String>,
        ctl: &Ctl,
    ) -> HostResult {
        if !self.spec.tools.iter().any(|t| t.name == call.name) {
            let mut names: Vec<&str> = self.spec.tools.iter().map(|t| t.name.as_str()).collect();
            names.sort_unstable();
            return HostResult::error(format!(
                "Error: there is no tool `{}`. Available tools: {}.",
                call.name,
                names.join(", ")
            ));
        }
        let args = match parsed {
            Ok(v) => v,
            Err(e) => return HostResult::error(e.clone()),
        };
        if let Err(refused) = self.spec.rules.check(&call.name, args) {
            return HostResult::error(refused);
        }
        if shorten::has_note(args) {
            return HostResult::error(
                "Error: these arguments hold the machine's note for a text that was left out of an earlier call, not \
                 the text itself. Nothing was run. Call the tool again with the whole text.",
            );
        }
        let detail = describe(&call.name, args);
        self.journal.activity(Activity::Tool { name: &call.name, detail: &detail }).await;
        let exec_id = format!("{}.{}.{seq}.{n}", self.spec.agent, self.spec.session);
        self.tools.call(HostCall { exec_id, name: &call.name, args, cancel: &ctl.abort }).await
    }
}

pub(super) enum CallsEnd {
    Continue,
    End,
    /// Repeated identical tool errors: the session parks with the reason.
    Park(String),
    Aborted,
}

/// The identity of a failing tool result for the stuck-loop guard: the tool, its arguments and
/// the first part of the error text.
fn tool_error_signature(call: &ToolCall, content: &str) -> String {
    let head: String = content.chars().take(300).collect();
    format!("{}|{}|{}", call.name, call.arguments, head)
}

/// Tools that end a session when they succeed: their repeated identical errors are a stuck
/// loop no retry can fix.
pub(super) fn is_terminal_tool(name: &str) -> bool {
    matches!(name, "finish" | "finish_review" | "verdict")
}
