//! Showing a model the pictures its tools returned.
//!
//! A provider's tool message is text, so pictures go into a user message. That message is made
//! for each request and never stored: the journal keeps the pictures on the result they belong
//! to ([`ChatMessage::Tool`]), so a restart can neither lose nor repeat them, and nobody who
//! reads the stored turns takes them for something a person wrote.
//!
//! After the results of one answer come its pictures, each with its line. A model that takes no
//! pictures gets the lines alone. A long session shows only its newest pictures, and lets old
//! ones go in steps: every step changes the start of the conversation, which the provider's
//! prompt cache must then read anew, so a step frees room for several more turns.

use andaime_core::{ChatMessage, ContentPart, Picture};
use andaime_provider::IMAGE_TOKENS;
use std::ops::Range;

/// The newest pictures a request always shows, and how many old ones go at once.
const STEP: usize = 12;
/// The most pictures one request carries, however many one answer's calls returned.
const MOST: usize = 2 * STEP;

const SHOWN: &str = "[andaime] The pictures of the results above, each after its line.";
const NOT_SHOWN: &str = "[andaime] The results above came with pictures, which you cannot see. What they show:";

/// `messages` as they are sent: every answer's pictures in one user message after its results.
/// With `shown` false (the model takes no pictures) only their lines are.
#[must_use]
pub(crate) fn lay_out(messages: &[ChatMessage], shown: bool) -> Vec<ChatMessage> {
    let visible = visible(messages);
    let mut out = Vec::with_capacity(messages.len() + 1);
    let mut group: Vec<(usize, Picture)> = Vec::new();
    let mut next = 0;
    for message in messages {
        match message {
            ChatMessage::Tool { call_id, content, pictures } => {
                out.push(ChatMessage::tool_text(call_id, content));
                for picture in pictures {
                    group.push((next, picture.clone()));
                    next += 1;
                }
            }
            other => {
                out.extend(user_message(std::mem::take(&mut group), &visible, shown));
                out.push(other.clone());
            }
        }
    }
    out.extend(user_message(group, &visible, shown));
    out
}

/// Whether the newest results came with pictures no model has seen yet.
#[must_use]
pub(crate) fn unseen(messages: &[ChatMessage]) -> bool {
    fresh(messages) > 0
}

/// Tokens the pictures of `messages` add to a request that shows them, roughly.
#[must_use]
pub(crate) fn tokens(messages: &[ChatMessage]) -> u64 {
    u64::try_from(visible(messages).len()).unwrap_or(u64::MAX).saturating_mul(IMAGE_TOKENS)
}

/// The user message for one answer's pictures; `None` when it has none.
fn user_message(group: Vec<(usize, Picture)>, visible: &Range<usize>, shown: bool) -> Option<ChatMessage> {
    if group.is_empty() {
        return None;
    }
    let text = |text: String| ContentPart::Text { text };
    if !shown {
        let lines: String = group.iter().map(|(_, p)| format!("\n- {}", p.label)).collect();
        return Some(ChatMessage::user_text(format!("{NOT_SHOWN}{lines}")));
    }
    let mut content = vec![text(SHOWN.to_owned())];
    for (n, (index, picture)) in group.into_iter().enumerate() {
        if visible.contains(&index) {
            content.push(text(format!("Picture {}: {}", n + 1, picture.label)));
            content.push(ContentPart::Picture(picture));
        } else {
            content.push(text(format!("[picture no longer shown: {}]", picture.label)));
        }
    }
    Some(ChatMessage::User { content })
}

/// Which pictures of `messages` a request shows, counted from the oldest: at least the [`STEP`]
/// newest and at most [`MOST`]. The start moves only in steps of [`STEP`], so that it stays the
/// same over several turns. The pictures of the newest results are not dropped before a model
/// has seen them, unless one answer brought more than [`MOST`].
fn visible(messages: &[ChatMessage]) -> Range<usize> {
    let total: usize = messages.iter().map(pictures_in).sum();
    let stepped = (total / STEP).saturating_sub(1) * STEP;
    let seen = total - fresh(messages);
    stepped.min(seen).max(total.saturating_sub(MOST))..total
}

/// Pictures in the results after the last answer.
fn fresh(messages: &[ChatMessage]) -> usize {
    messages.iter().rev().take_while(|m| !matches!(m, ChatMessage::Assistant { .. })).map(pictures_in).sum()
}

fn pictures_in(message: &ChatMessage) -> usize {
    match message {
        ChatMessage::Tool { pictures, .. } => pictures.len(),
        ChatMessage::User { .. } | ChatMessage::Assistant { .. } => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_core::ToolCall;

    /// Turn `n`: an answer with one call, and its result with `pictures` pictures.
    fn turn(n: usize, pictures: usize) -> [ChatMessage; 2] {
        [
            ChatMessage::Assistant {
                reasoning: None,
                text: None,
                tool_calls: vec![ToolCall { id: format!("c{n}"), name: "look".into(), arguments: "{}".into() }],
            },
            ChatMessage::Tool {
                call_id: format!("c{n}"),
                content: format!("result {n}"),
                pictures: (0..pictures)
                    .map(|p| Picture {
                        file: Some(format!("{n}-{p}")),
                        ..Picture::new(format!("/{n}/{p}"), "image/jpeg", "")
                    })
                    .collect(),
            },
        ]
    }

    fn turns(pictures: &[usize]) -> Vec<ChatMessage> {
        std::iter::once(ChatMessage::user_text("the task"))
            .chain(pictures.iter().enumerate().flat_map(|(n, &p)| turn(n, p)))
            .collect()
    }

    fn sent(messages: &[ChatMessage]) -> Vec<String> {
        messages
            .iter()
            .flat_map(|m| match m {
                ChatMessage::User { content } => content.as_slice(),
                _ => &[],
            })
            .filter_map(|p| match p {
                ContentPart::Picture(p) => Some(p.label.clone()),
                _ => None,
            })
            .collect()
    }

    fn text(message: &ChatMessage) -> String {
        let ChatMessage::User { content } = message else { panic!("{message:?}") };
        let texts: Vec<&str> = content
            .iter()
            .filter_map(|p| if let ContentPart::Text { text } = p { Some(text.as_str()) } else { None })
            .collect();
        texts.join("\n")
    }

    #[test]
    fn the_pictures_of_one_answer_follow_all_its_results() {
        let mut messages = turns(&[2]);
        messages.push(ChatMessage::Tool {
            call_id: "second".into(),
            content: "another".into(),
            pictures: vec![Picture::new("chart", "image/png", "")],
        });
        messages.push(ChatMessage::user_text("a note that came meanwhile"));
        let out = lay_out(&messages, true);
        let roles: Vec<&str> = out
            .iter()
            .map(|m| match m {
                ChatMessage::User { .. } => "user",
                ChatMessage::Assistant { .. } => "assistant",
                ChatMessage::Tool { pictures, .. } => {
                    assert!(pictures.is_empty(), "a sent result is text");
                    "tool"
                }
            })
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "user", "user"]);
        assert_eq!(sent(&out), ["/0/0", "/0/1", "chart"]);
        assert_eq!(text(&out[4]), format!("{SHOWN}\nPicture 1: /0/0\nPicture 2: /0/1\nPicture 3: chart"));
        assert_eq!(text(&out[5]), "a note that came meanwhile");
    }

    #[test]
    fn a_model_that_takes_no_pictures_reads_their_lines() {
        let out = lay_out(&turns(&[2]), false);
        assert!(sent(&out).is_empty());
        assert_eq!(text(out.last().unwrap()), format!("{NOT_SHOWN}\n- /0/0\n- /0/1"));
    }

    #[test]
    fn messages_without_pictures_are_sent_as_they_are() {
        let messages = turns(&[0, 0]);
        assert_eq!(lay_out(&messages, true), messages);
        assert_eq!(lay_out(&messages, false), messages);
        assert!(!unseen(&messages) && tokens(&messages) == 0);
    }

    #[test]
    fn old_pictures_go_in_steps_so_the_start_of_the_conversation_rests() {
        // One picture a turn: the first that a request shows, and how many it shows.
        let starts: Vec<(usize, usize)> =
            (1..=48).map(|n| visible(&turns(&vec![1; n]))).map(|r| (r.start, r.len())).collect();
        assert_eq!(starts[22], (0, 23), "23 are still shown");
        assert_eq!(starts[23], (12, 12), "the 24th drops the 12 oldest");
        assert_eq!(starts[34], (12, 23));
        assert_eq!(starts[35], (24, 12));
        let moves = starts.windows(2).filter(|w| w[0].0 != w[1].0).count();
        assert_eq!(moves, 3, "48 turns with a picture each break the cache three times");
        assert!(starts.iter().enumerate().all(|(n, &(_, len))| len >= (n + 1).min(STEP) && len < MOST));

        let out = lay_out(&turns(&[1; 24]), true);
        assert_eq!(sent(&out).len(), 12);
        assert_eq!(text(&out[3]), format!("{SHOWN}\n[picture no longer shown: /0/0]"));
    }

    #[test]
    fn new_pictures_are_shown_at_least_once() {
        // Three calls of one answer with eight pictures each, after two earlier ones.
        let mut messages = turns(&[2, 8]);
        for n in 0..2 {
            let [_, result] = turn(10 + n, 8);
            messages.push(result);
        }
        assert_eq!(visible(&messages), 2..26, "all 24 new ones");
        assert!(unseen(&messages));
        messages.push(ChatMessage::assistant_text("Seen."));
        assert_eq!(visible(&messages), 12..26, "then the step takes the oldest");
        assert!(!unseen(&messages));
        // More than a request carries: the newest of them.
        assert_eq!(visible(&turns(&[40])), 16..40);
        assert_eq!(tokens(&turns(&[40])), 24 * IMAGE_TOKENS);
    }

    #[test]
    fn the_same_turns_are_laid_out_the_same_as_more_follow() {
        let short = turns(&[3, 1]);
        let mut long = short.clone();
        long.extend(turn(2, 4));
        let (a, b) = (lay_out(&short, true), lay_out(&long, true));
        assert_eq!(b[..a.len()], a[..], "the prompt cache holds");
    }
}
