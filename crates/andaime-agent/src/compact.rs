//! Compaction: when an agent's live turns grow too long, its older turns become a written
//! checkpoint and only the newest stay verbatim.
//!
//! Rows are never deleted. The journal records where the live turns now start and the
//! checkpoint's text; the task packet stays the first message, with the checkpoint after it.
//! A compaction that cannot reach a model still works: [`fallback`] writes a plainer
//! checkpoint from the turns themselves.
//!
//! The split and the transcript rules follow Codado's `compact.rs`, adapted.

use crate::context::COMPACT_PROMPT;
use crate::shorten;
use andaime_core::{ChatMessage, ChatRequest, ContentPart, ToolChoice};
use andaime_provider::IMAGE_TOKENS;
use std::fmt::Write as _;

/// The most characters of a checkpoint. It is part of every request until the next compaction, so
/// it must leave the room to the work. The prompt asks for a little less.
pub(crate) const CHECKPOINT_CHARS: usize = 4_500;
/// Characters of one tool result the summarizer sees, in the older turns and in the newest: what
/// the agent worked on last is what the summary must say most about.
const RESULT_CHARS: (usize, usize) = (1_000, 5_000);
/// Characters of one message to the agent the summarizer sees: the owner's longest.
const MESSAGE_CHARS: usize = 4_000;
/// Characters of one text of the agent the summarizer sees.
const TEXT_CHARS: usize = 1_600;
/// Characters of one call's arguments the summarizer sees.
const ARGS_CHARS: usize = 400;
/// Characters of transcript the summarizer sees in all, newest kept.
pub(crate) const TRANSCRIPT_CHARS: usize = 120_000;
/// Characters of the task the summarizer sees.
const PACKET_CHARS: usize = 8000;

/// Rough tokens of one message, its pictures included. Stored assistant reasoning is not counted,
/// as it is not on the wire to a provider that does not replay it; see [`message_tokens_for`].
#[must_use]
pub fn message_tokens(m: &ChatMessage) -> u64 {
    message_tokens_for(m, false)
}

/// Rough tokens of one message as the wire sends it to a route that replays assistant reasoning
/// (`replays_reasoning`) or does not.
#[must_use]
pub(crate) fn message_tokens_for(m: &ChatMessage, replays_reasoning: bool) -> u64 {
    let (bytes, pictures) = match m {
        ChatMessage::User { content } => content.iter().fold((0, 0), |(bytes, pictures), p| match p {
            ContentPart::Text { text } => (bytes + text.len(), pictures),
            ContentPart::Image { .. } | ContentPart::Picture(_) => (bytes, pictures + 1),
        }),
        ChatMessage::Assistant { reasoning, text, tool_calls } => {
            let calls = tool_calls.iter().map(|c| c.name.len() + c.arguments.len() + 16).sum::<usize>();
            let kept = text.as_deref().is_some_and(|t| !t.is_empty()) || !tool_calls.is_empty();
            let replayed = if replays_reasoning && kept { reasoning.as_deref().unwrap_or("").len() } else { 0 };
            (text.as_deref().map_or(0, str::len) + calls + replayed, 0)
        }
        ChatMessage::Tool { content, pictures, .. } => (content.len(), pictures.len()),
    };
    let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    count(bytes.div_ceil(4)).saturating_add(count(pictures).saturating_mul(IMAGE_TOKENS)).saturating_add(4)
}

/// Where to split `live` so that about `keep_tokens` of the newest turns stay: the index of the
/// first message kept. It always falls on an assistant message, so a kept turn never starts
/// with orphaned tool results, and the last assistant turn is always kept. `0` means there is
/// nothing worth dropping. Reasoning counts in the size when the route `replays_reasoning`.
#[must_use]
pub(crate) fn split(live: &[ChatMessage], keep_tokens: u64, replays_reasoning: bool) -> usize {
    let Some(last_assistant) = live.iter().rposition(|m| matches!(m, ChatMessage::Assistant { .. })) else {
        return 0;
    };
    let mut kept = 0u64;
    let mut at = live.len();
    for (i, m) in live.iter().enumerate().rev() {
        kept = kept.saturating_add(message_tokens_for(m, replays_reasoning));
        if kept > keep_tokens {
            break;
        }
        at = i;
    }
    // Snap forward to the next assistant message, but keep the last turn whatever its size.
    live.iter()
        .enumerate()
        .skip(at)
        .find(|(_, m)| matches!(m, ChatMessage::Assistant { .. }))
        .map_or(last_assistant, |(i, _)| i)
        .min(last_assistant)
}

/// The transcript the summarizer reads, in at most `most` characters: the newest messages that
/// fit, half of it with more of their results. A result that a later call replaced is a line, and so
/// is a picture, since a summary goes to any model, also one that takes no pictures.
#[must_use]
pub(crate) fn transcript(messages: &[ChatMessage], most: usize) -> String {
    let messages = shorten::without_repeats(messages);
    let mut parts: Vec<String> = Vec::with_capacity(messages.len());
    let mut total = 0usize;
    for message in messages.iter().rev() {
        let part = part(message, if total < most / 2 { RESULT_CHARS.1 } else { RESULT_CHARS.0 });
        total += part.len() + 2;
        if total > most {
            break;
        }
        parts.push(part);
    }
    let left_out = messages.len() - parts.len();
    if left_out > 0 {
        parts.push(format!("[{left_out} older messages left out]"));
    }
    parts.reverse();
    parts.join("\n\n")
}

/// One message of the transcript, with at most `most` characters of a tool's result.
fn part(message: &ChatMessage, most: usize) -> String {
    let mut s = String::new();
    match message {
        ChatMessage::User { content } => {
            s.push_str("[message to the agent]\n");
            for p in content {
                if let ContentPart::Text { text } = p {
                    s.push_str(&clip(text, MESSAGE_CHARS));
                }
            }
        }
        ChatMessage::Assistant { text, tool_calls, .. } => {
            s.push_str("[agent]\n");
            if let Some(t) = text.as_deref().filter(|t| !t.trim().is_empty()) {
                s.push_str(&clip(t, TEXT_CHARS));
                s.push('\n');
            }
            for c in tool_calls {
                let _ = writeln!(s, "-> {}({})", c.name, clip(&c.arguments, ARGS_CHARS));
            }
        }
        ChatMessage::Tool { content, pictures, .. } => {
            s.push_str("[tool result]\n");
            s.push_str(&clip(content, most));
            for picture in pictures {
                let _ = write!(s, "\n[picture: {}]", picture.label);
            }
        }
    }
    s
}

/// The most characters of transcript that leave a summarizer's request below `limit` bytes.
#[must_use]
pub(crate) fn transcript_room(limit: usize, packet: &str, previous: Option<&str>) -> usize {
    let rest = COMPACT_PROMPT.len() + clip(packet, PACKET_CHARS).len() + previous.map_or(0, str::len) + 1000;
    limit.saturating_sub(rest).min(TRANSCRIPT_CHARS)
}

/// The summarizer's request, with at most `most` characters of transcript.
#[must_use]
pub(crate) fn request(
    model: &str,
    packet: &str,
    previous: Option<&str>,
    dropped: &[ChatMessage],
    most: usize,
    max_tokens: u32,
) -> ChatRequest {
    let mut prompt = String::new();
    let _ = writeln!(prompt, "The agent's task:\n\n{}\n", clip(packet, PACKET_CHARS));
    if let Some(prev) = previous {
        let _ = writeln!(prompt, "The earlier summary, to merge in:\n\n{prev}\n");
    }
    let _ = write!(prompt, "The turns to summarize:\n\n{}", transcript(dropped, most));
    ChatRequest {
        model: model.to_owned(),
        system: COMPACT_PROMPT.to_owned(),
        messages: vec![ChatMessage::user_text(prompt)],
        tools: Vec::new(),
        max_tokens: Some(max_tokens),
        temperature: None,
        tool_choice: ToolChoice::Auto,
    }
}

/// A checkpoint written without a model: what was known before, the messages the agent got, the
/// newest tool calls that fit and the last words, so the agent knows at least what it touched.
#[must_use]
pub(crate) fn fallback(previous: Option<&str>, dropped: &[ChatMessage]) -> String {
    let mut s = String::new();
    if let Some(prev) = previous {
        s.push_str(&clip(prev.trim_end(), CHECKPOINT_CHARS / 2));
        s.push_str("\n\n");
    }
    let mut last = "";
    let mut calls = Vec::new();
    for m in dropped {
        match m {
            ChatMessage::User { content } => {
                for p in content {
                    if let ContentPart::Text { text } = p {
                        calls.push(format!("- a message to you: {}", clip(text, 400)));
                    }
                }
            }
            ChatMessage::Assistant { text, tool_calls, .. } => {
                last = text.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or(last);
                calls.extend(tool_calls.iter().map(|c| format!("- {}({})", c.name, clip(&c.arguments, 160))));
            }
            ChatMessage::Tool { .. } => {}
        }
    }
    let last = clip(last, 600);
    let mut room = CHECKPOINT_CHARS.saturating_sub(s.chars().count() + last.chars().count() + 200);
    let fit = calls.iter().rev().take_while(|line| {
        let fits = line.chars().count() < room;
        room = room.saturating_sub(line.chars().count() + 1);
        fits
    });
    let from = calls.len() - fit.count();
    s.push_str("Tool calls made earlier (no summary could be written), the newest last:\n");
    s.push_str(&calls.get(from..).unwrap_or_default().join("\n"));
    if !last.is_empty() {
        let _ = write!(s, "\n\nThe last thing written before the cut:\n{last}");
    }
    s
}

/// `checkpoint` in at most [`CHECKPOINT_CHARS`] characters. What is in the middle, the files, can be
/// looked up again; the goal at its start and the next step at its end cannot.
#[must_use]
pub(crate) fn within_limit(checkpoint: &str) -> String {
    let checkpoint = checkpoint.trim();
    if checkpoint.chars().count() <= CHECKPOINT_CHARS {
        return checkpoint.to_owned();
    }
    // The line for what is left out needs a little room as well.
    clip(checkpoint, CHECKPOINT_CHARS - 60)
}

/// The checkpoint as the agent sees it, after the task packet.
#[must_use]
pub fn block(checkpoint: &str) -> String {
    format!(
        "\n\n<earlier-work>\nA summary of your earlier turns on this task, written to keep your context short. Go on \
         from its next step. What it says about the files is how you left them: read again only the part you are \
         about to change, or something you need that is neither here nor in the turns below.\n\n{}\n</earlier-work>",
        checkpoint.trim()
    )
}

/// `text` cut to `max` characters, the middle left out.
fn clip(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max / 2).collect();
    let tail: String = text.chars().skip(n - max / 2).collect();
    format!("{head}\n[... {} characters left out ...]\n{tail}", n - max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_core::{Picture, ToolCall};

    fn assistant(call: &str) -> ChatMessage {
        ChatMessage::Assistant {
            reasoning: None,
            text: Some(format!("calling {call}")),
            tool_calls: vec![ToolCall {
                id: call.into(),
                name: "read".into(),
                arguments: format!(r#"{{"path":"{call}"}}"#),
            }],
        }
    }

    fn result(call: &str, size: usize) -> ChatMessage {
        ChatMessage::tool_text(call, "x".repeat(size))
    }

    fn turns(n: usize, size: usize) -> Vec<ChatMessage> {
        (0..n).flat_map(|i| [assistant(&format!("c{i}")), result(&format!("c{i}"), size)]).collect()
    }

    #[test]
    fn the_split_keeps_the_newest_turns_and_lands_on_an_assistant() {
        let live = turns(10, 4000); // about 1000 tokens a turn
        let at = split(&live, 3500, false);
        assert!(matches!(live[at], ChatMessage::Assistant { .. }));
        assert_eq!(live.len() - at, 6, "three turns fit in 3500 tokens");
    }

    #[test]
    fn replayed_reasoning_counts_in_the_split_and_the_empty_fallback_does_not() {
        let mut live = turns(10, 4000);
        for message in &mut live {
            if let ChatMessage::Assistant { reasoning, .. } = message {
                *reasoning = Some("r".repeat(4000));
            }
        }
        let plain = split(&live, 3500, false);
        let replayed = split(&live, 3500, true);
        assert!(replayed > plain, "reasoning-heavy turns are larger on the wire: {plain} vs {replayed}");
        assert_eq!(split(&live, 3500, false), plain, "non-replay routes keep the stored turns unchanged");
        // The empty fallback the wire sends for a turn without reasoning adds no bytes.
        let mut mixed = live.clone();
        for message in &mut mixed {
            if let ChatMessage::Assistant { reasoning, .. } = message {
                *reasoning = None;
            }
        }
        assert_eq!(split(&mixed, 3500, true), plain, "no stored reasoning: the empty string adds nothing");
    }

    #[test]
    fn message_tokens_counts_reasoning_only_when_replayed() {
        let with = ChatMessage::Assistant {
            reasoning: Some("r".repeat(4000)),
            text: Some("answer".into()),
            tool_calls: Vec::new(),
        };
        assert!(message_tokens_for(&with, true) > message_tokens_for(&with, false));
        assert_eq!(message_tokens(&with), message_tokens_for(&with, false));
        let without = ChatMessage::Assistant { reasoning: None, text: Some("answer".into()), tool_calls: Vec::new() };
        assert_eq!(message_tokens_for(&without, true), message_tokens_for(&without, false));
    }

    #[test]
    fn the_last_turn_is_kept_whatever_its_size() {
        let live = turns(3, 400_000);
        assert_eq!(split(&live, 100, false), 4);
        assert_eq!(split(&[], 100, false), 0);
        assert_eq!(split(&[result("x", 10)], 100, false), 0, "no assistant turn: nothing to split");
    }

    #[test]
    fn a_short_conversation_has_nothing_to_drop() {
        let live = turns(2, 10);
        assert_eq!(split(&live, 10_000, false), 0);
    }

    #[test]
    fn the_transcript_clips_long_results_and_keeps_the_newest() {
        let t = transcript(&turns(1, 6000), TRANSCRIPT_CHARS);
        assert!(t.contains("-> read("));
        assert!(t.contains("characters left out"));
        let long = transcript(&turns(200, 4000), TRANSCRIPT_CHARS);
        assert!(long.len() <= TRANSCRIPT_CHARS + 200);
        assert!(long.starts_with('['), "says how many were left out");
        let (older, newest) = long.split_once("calling c190").unwrap();
        assert!(newest.contains("calling c199") && !newest.contains("left out"), "the newest are whole");
        assert!(older.contains("[... 3000 characters left out ...]"), "the older ones are short");
    }

    #[test]
    fn the_transcript_has_a_result_once() {
        let mut messages = turns(1, 3000);
        messages.extend(turns(1, 3000));
        let t = transcript(&messages, TRANSCRIPT_CHARS);
        assert_eq!(t.matches("-> read(").count(), 2);
        assert_eq!(t.matches("a later call of yours replaced this").count(), 1, "{t}");
        assert!(t.len() < 3500);
    }

    #[test]
    fn a_checkpoint_never_grows_past_its_limit() {
        let long = format!("Goal: pages. {} Left: the footer.", "file ".repeat(2000));
        let short = within_limit(&long);
        assert!(short.chars().count() <= CHECKPOINT_CHARS, "{}", short.chars().count());
        assert!(short.starts_with("Goal: pages.") && short.ends_with("Left: the footer."));
        assert_eq!(within_limit(" Goal: pages.\n"), "Goal: pages.");

        // One after the other without a model: each merges in the one before.
        let mut dropped = turns(100, 10);
        dropped.insert(20, ChatMessage::user_text("The owner writes: use the blue logo"));
        let mut checkpoint = short;
        for _ in 0..5 {
            checkpoint = fallback(Some(&checkpoint), &dropped);
            assert!(checkpoint.chars().count() <= CHECKPOINT_CHARS, "{}", checkpoint.chars().count());
            assert!(checkpoint.starts_with("Goal: pages.") && checkpoint.contains("c99"), "{checkpoint}");
            assert_eq!(within_limit(&checkpoint), checkpoint);
        }
    }

    #[test]
    fn a_summary_request_stays_within_a_limit_whatever_the_task_is_written_in() {
        let (packet, previous) = ("tarefa: página ✓ ".repeat(2000), "é".repeat(CHECKPOINT_CHARS));
        let most = transcript_room(85_000, &packet, Some(&previous));
        let req = request("m", &packet, Some(&previous), &turns(100, 7000), most, 2000);
        let bytes = crate::reach::text_bytes(&req, false);
        assert!((80_000..=85_000).contains(&bytes), "{bytes}");
    }

    #[test]
    fn pictures_become_lines_and_count_while_they_are_kept() {
        let seen = ChatMessage::Tool {
            call_id: "c0".into(),
            content: "two views".into(),
            pictures: vec![
                Picture::new("/ at 375 px", "image/jpeg", "QUJD"),
                Picture::new("/ at 1440 px", "image/jpeg", ""),
            ],
        };
        let t = transcript(&[assistant("c0"), seen.clone()], TRANSCRIPT_CHARS);
        assert!(t.ends_with("two views\n[picture: / at 375 px]\n[picture: / at 1440 px]"), "{t}");
        assert!(!t.contains("QUJD"));
        assert_eq!(message_tokens(&seen), 3 + 2 * IMAGE_TOKENS + 4);
    }

    #[test]
    fn the_fallback_lists_the_calls_and_merges_the_previous_checkpoint() {
        let f = fallback(Some("Earlier: set up the project."), &turns(2, 10));
        assert!(f.starts_with("Earlier: set up the project."));
        assert_eq!(f.matches("- read(").count(), 2);
        assert!(f.contains("calling c1"));
        let asked = [ChatMessage::user_text("The owner writes: use the blue logo")];
        assert!(fallback(None, &asked).contains("- a message to you: The owner writes: use the blue logo"));
    }

    #[test]
    fn the_request_carries_the_task_and_no_tools() {
        let r = request("m", "Build the thing.", None, &turns(1, 10), TRANSCRIPT_CHARS, 2000);
        assert!(r.tools.is_empty());
        assert!(r.system.contains("the very next step"));
        let ChatMessage::User { content } = &r.messages[0] else { panic!() };
        let ContentPart::Text { text } = &content[0] else { panic!() };
        assert!(text.contains("Build the thing.") && text.contains("calling c0"));
    }
}
