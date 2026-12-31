//! How much of a conversation a route gives its model whole, and keeping requests within it.
//!
//! A provider may take a prompt far below the model's context window and answer as if all were
//! well, yet give the model only its end; the start becomes an "attached file" the model has not
//! read. Such a model knows neither its rules, its task nor its tools: it comments on the text
//! instead of working. Only the usage tells, with far fewer prompt tokens than the text can have.
//! A route found doing that is sent no more than it gives whole, by every session that uses it.
//! The limit is held for a while and then tried a step higher, since it may come and go.
//!
//! A request over the limit is shortened for that route alone (`shorten.rs`). The conversation
//! keeps everything, so another route, or this one once the limit is gone, gets it again. When
//! that is not enough, the session compacts.

use andaime_core::{ChatMessage, ChatRequest, ContentPart};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Prompts below this many bytes are not judged: they were never seen cut, and a few long runs
/// of blanks weigh much in them.
const JUDGED_FROM: usize = 40_000;
/// A model that was given the end of a long prompt has more tokens than this. A provider that
/// reports fewer does not count them.
const COUNTED_FROM: u64 = 1_000;
/// Text has 3 to 5 bytes per token; ten tokens of a whole prompt never have more than this.
const MOST_BYTES_PER_TEN_TOKENS: u64 = 55;
/// The limit of a route that cut a prompt, until a longer one was seen to arrive whole.
const START: usize = 90_000;
/// How long a limit stands after the last cut prompt.
const HOLD: Duration = Duration::from_secs(60 * 60);
/// After that, how often it is tried a quarter higher.
const STEP: Duration = Duration::from_secs(10 * 60);
/// A limit that grew past this is gone.
const GONE: usize = 2_000_000;

/// The longest prompt a route gives its model whole, as far as it is known.
#[derive(Debug, Default)]
pub struct Reach(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// The limit in bytes, and when a prompt was last cut.
    limit: Option<(usize, Instant)>,
    /// The longest prompt that arrived whole.
    whole: usize,
}

impl State {
    fn limit(&self) -> Option<usize> {
        let (mut limit, at) = self.limit?;
        let Some(over) = at.elapsed().checked_sub(HOLD) else { return Some(limit) };
        for _ in 0..=over.as_secs() / STEP.as_secs() {
            limit += limit / 4;
            if limit > GONE {
                return None;
            }
        }
        Some(limit)
    }
}

impl Reach {
    /// No limit is lower: with less an agent has no room to work beside its rules, task and tools.
    pub const LEAST: usize = 60_000;

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The most bytes of text a request on this route may have now; `None` when no limit is
    /// known.
    #[must_use]
    pub fn limit(&self) -> Option<usize> {
        self.state().limit()
    }

    /// Takes in one answered request: the bytes of text it sent and the prompt tokens the
    /// provider counted. Returns whether the model was given only a part of it.
    pub fn saw(&self, sent: usize, prompt_tokens: u64) -> bool {
        if sent < JUDGED_FROM || prompt_tokens < COUNTED_FROM {
            return false;
        }
        let mut st = self.state();
        if !is_cut(sent, prompt_tokens) {
            st.whole = st.whole.max(sent);
            return false;
        }
        let now = Instant::now();
        st.limit = Some(match st.limit() {
            // Sent before the limit was known: it says nothing new about where it is.
            Some(known) if sent > known => (known, now),
            _ => {
                // Longer prompts arrived whole before: the provider has changed since.
                if st.whole >= sent {
                    st.whole = 0;
                }
                // A limit that was tried higher goes back to where it was.
                let before = st.limit.map_or(START, |(limit, _)| limit);
                (st.whole.max(before).min(sent / 20 * 19).max(Self::LEAST), now)
            }
        });
        true
    }
}

/// Whether `prompt_tokens` are too few for `sent` bytes of text. Pictures count as tokens too, so
/// with some of them a cut shows only in a longer text.
#[must_use]
pub(crate) fn is_cut(sent: usize, prompt_tokens: u64) -> bool {
    let ten_times_sent = u64::try_from(sent).unwrap_or(u64::MAX).saturating_mul(10);
    prompt_tokens.saturating_mul(MOST_BYTES_PER_TEN_TOKENS) < ten_times_sent
}

/// Bytes of text in `req`: the system prompt, the messages and the tools. An answer's reasoning
/// counts only when the route replays it (`replays_reasoning`: `send_reasoning` with tools
/// offered), since the wire omits it otherwise.
#[must_use]
pub(crate) fn text_bytes(req: &ChatRequest, replays_reasoning: bool) -> usize {
    fixed_bytes(req) + bytes_of(&req.messages, replays_reasoning)
}

/// Bytes of text in `req` beside its messages.
#[must_use]
pub(crate) fn fixed_bytes(req: &ChatRequest) -> usize {
    let tools: usize =
        req.tools.iter().map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len()).sum();
    req.system.len() + tools
}

/// Bytes of text in `messages`, counted as in [`text_bytes`].
#[must_use]
pub(crate) fn bytes_of(messages: &[ChatMessage], replays_reasoning: bool) -> usize {
    messages.iter().map(|m| message_bytes(m, replays_reasoning)).sum()
}

pub(crate) fn message_bytes(message: &ChatMessage, replays_reasoning: bool) -> usize {
    match message {
        ChatMessage::User { content } => content
            .iter()
            .map(|p| match p {
                ContentPart::Text { text } => text.len(),
                ContentPart::Image { .. } | ContentPart::Picture(_) => 0,
            })
            .sum(),
        ChatMessage::Assistant { reasoning, text, tool_calls } => {
            let calls: usize = tool_calls.iter().map(|c| c.id.len() + c.name.len() + c.arguments.len()).sum();
            let kept = text.as_deref().is_some_and(|t| !t.is_empty()) || !tool_calls.is_empty();
            let replayed = if replays_reasoning && kept { reasoning.as_deref().unwrap_or("").len() } else { 0 };
            text.as_ref().map_or(0, String::len) + calls + replayed
        }
        ChatMessage::Tool { call_id, content, .. } => call_id.len() + content.len(),
    }
}

/// Whether an agent's turns, `own` bytes with every result as short as it gets, leave too little
/// of a request of `limit` bytes for the results it works with: three quarters of what `fixed`, its
/// rules, tools, task and checkpoint, leaves. With less, two files an agent works on push each other
/// out, and it reads them again and again.
#[must_use]
pub(crate) fn crowded(own: usize, fixed: usize, limit: usize) -> bool {
    let room = limit.saturating_sub(fixed);
    own > 0 && room.saturating_sub(own) < (room / 4 * 3).min(limit / 4).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayed_reasoning_counts_on_the_wire_and_never_without_it() {
        let assistant = ChatMessage::Assistant {
            reasoning: Some("r".repeat(1000)),
            text: Some("answer".into()),
            tool_calls: Vec::new(),
        };
        assert_eq!(message_bytes(&assistant, false), 6);
        assert_eq!(message_bytes(&assistant, true), 1006);
        // A turn the wire drops (neither text nor calls) has no bytes, reasoning included.
        let only_thought =
            ChatMessage::Assistant { reasoning: Some("r".repeat(1000)), text: None, tool_calls: Vec::new() };
        assert_eq!(message_bytes(&only_thought, true), 0);
        // With no stored reasoning the wire sends "", which adds no bytes.
        let none = ChatMessage::Assistant { reasoning: None, text: Some("answer".into()), tool_calls: Vec::new() };
        assert_eq!(message_bytes(&none, true), message_bytes(&none, false));

        let messages = vec![ChatMessage::user_text("task"), assistant];
        let plain = bytes_of(&messages, false);
        assert_eq!(bytes_of(&messages, true), plain + 1000);
        let req = ChatRequest {
            model: "m".into(),
            system: "s".repeat(10),
            messages,
            tools: Vec::new(),
            max_tokens: None,
            temperature: None,
            tool_choice: andaime_core::ToolChoice::Auto,
        };
        assert_eq!(text_bytes(&req, true) - text_bytes(&req, false), 1000);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_long_prompt_with_far_too_few_tokens_counts_as_cut() {
        let reach = Reach::default();
        // Measured: 126,000 characters came to the model as 8,436 tokens; 98,000 as 29,331.
        assert!(!reach.saw(98_000, 29_331));
        assert!(!reach.saw(39_000, 2_000), "too short to judge");
        assert!(!reach.saw(126_000, 0) && !reach.saw(126_000, 10), "no usage worth the name was reported");
        assert!(!reach.saw(126_000, 23_000), "loose text, but whole");
        assert_eq!(reach.limit(), None);
        assert!(reach.saw(130_000, 8_436));
        assert_eq!(reach.limit(), Some(123_500), "just below what was cut, as 126,000 arrived whole");
    }

    #[tokio::test(start_paused = true)]
    async fn a_limit_is_where_prompts_were_last_whole() {
        let reach = Reach::default();
        assert!(reach.saw(400_000, 9_817));
        assert_eq!(reach.limit(), Some(START), "nothing longer is known to arrive");
        assert!(reach.saw(300_000, 9_000), "it was under way already");
        assert_eq!(reach.limit(), Some(START));

        let reach = Reach::default();
        assert!(!reach.saw(500_000, 150_000), "the provider took this earlier in the day");
        assert!(reach.saw(120_000, 9_000));
        assert_eq!(reach.limit(), Some(START), "what it took before says nothing now");
        assert!(reach.saw(84_000, 9_000));
        assert_eq!(reach.limit(), Some(79_800), "even less than that");
        // Measured: 79,900 characters with a builder's rules and tools came as 11,848 tokens.
        assert!(reach.saw(79_800, 11_848));
        assert_eq!(reach.limit(), Some(75_810));
        assert!(!reach.saw(75_000, 24_429));
        assert!(reach.saw(50_000, 6_000));
        assert_eq!(reach.limit(), Some(Reach::LEAST), "an agent needs that much to work at all");
    }

    #[test]
    fn turns_crowd_a_request_by_the_room_its_fixed_part_leaves() {
        // A short task: the turns may fill all but a quarter of the limit.
        assert!(!crowded(49_000, 10_000, 80_000));
        assert!(crowded(51_000, 10_000, 80_000));
        // Rules, tools and task take most of it: three quarters of what is left go to results.
        assert!(!crowded(3_400, 62_000, 76_000));
        assert!(crowded(3_600, 62_000, 76_000));
        assert!(!crowded(0, 90_000, 76_000), "no turn can go to make room");
        assert!(crowded(100, 90_000, 76_000));
    }

    #[tokio::test(start_paused = true)]
    async fn a_limit_is_held_then_tried_higher_and_goes_when_nothing_is_cut() {
        let reach = Reach::default();
        assert!(!reach.saw(108_000, 32_000));
        assert!(reach.saw(118_000, 8_000));
        assert_eq!(reach.limit(), Some(108_000));
        tokio::time::advance(HOLD - Duration::from_secs(1)).await;
        assert_eq!(reach.limit(), Some(108_000));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(reach.limit(), Some(135_000), "one step");
        assert!(reach.saw(131_000, 9_000), "still there");
        assert_eq!(reach.limit(), Some(108_000), "back at once to what is known to arrive");
        tokio::time::advance(HOLD + STEP * 2).await;
        assert_eq!(reach.limit(), Some(210_937), "three steps");
        tokio::time::advance(STEP * 20).await;
        assert_eq!(reach.limit(), None);
        assert!(reach.saw(400_000, 9_000), "the provider cuts prompts again");
        assert_eq!(reach.limit(), Some(108_000));

        // One below the usual start is not tried at that start again.
        let reach = Reach::default();
        assert!(reach.saw(118_000, 8_000) && reach.saw(89_340, 12_000));
        assert_eq!(reach.limit(), Some(84_873));
        tokio::time::advance(HOLD).await;
        assert!(reach.saw(100_000, 12_000));
        assert_eq!(reach.limit(), Some(84_873));
    }
}
