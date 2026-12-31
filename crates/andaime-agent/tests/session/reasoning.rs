//! Stored reasoning counts in sizing and billing only where the wire replays it.

use crate::half_prompts::given;
use crate::script::{Answer, Script, finish};
use crate::world::{Book, Host, route, run_with, spec};
use andaime_agent::{BadKind, Ended, Routes, Saved};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, ToolCall};
use andaime_provider::estimate_prompt_tokens;
use serde_json::json;
use std::sync::Arc;

/// Bytes of text in `req` as `reach.rs` counts them, reasoning included only when replayed.
fn reachable_bytes(req: &ChatRequest, replays_reasoning: bool) -> usize {
    let tools: usize =
        req.tools.iter().map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len()).sum();
    let messages: usize = req
        .messages
        .iter()
        .map(|m| match m {
            ChatMessage::User { content } => content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text.len()),
                    ContentPart::Image { .. } | ContentPart::Picture(_) => None,
                })
                .sum(),
            ChatMessage::Assistant { reasoning, text, tool_calls } => {
                let calls: usize = tool_calls.iter().map(|c| c.id.len() + c.name.len() + c.arguments.len()).sum();
                let kept = text.as_deref().is_some_and(|t| !t.is_empty()) || !tool_calls.is_empty();
                let replayed = if replays_reasoning && kept { reasoning.as_deref().unwrap_or("").len() } else { 0 };
                text.as_ref().map_or(0, String::len) + calls + replayed
            }
            ChatMessage::Tool { call_id, content, .. } => call_id.len() + content.len(),
        })
        .sum();
    req.system.len() + tools + messages
}

/// Two assistant turns: an older one with huge reasoning, a newer one without. On a route that
/// replays reasoning, 40,000 bytes of stored reasoning push it over 60 % of a 2,000-token window.
fn reasoning_saved() -> Saved {
    let mut saved = Saved::new("task");
    saved.messages.push((
        1,
        ChatMessage::Assistant {
            reasoning: Some("r".repeat(40_000)),
            text: Some("old".into()),
            tool_calls: Vec::new(),
        },
    ));
    saved
}

#[tokio::test(start_paused = true)]
async fn a_non_replay_route_does_not_count_stored_reasoning() {
    let p = Script::new("driftwood", vec![finish("c1")]);
    let mut main = route(&p, "qwen", 2_000);
    main.max_tokens = 100;
    let book = Arc::new(Book::default());
    let run = run_with(
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        spec(&[]),
        reasoning_saved(),
        Arc::clone(&book),
        Arc::new(Host::default()),
    )
    .await;
    assert_eq!(run.ended, Ended::Finished);
    assert!(
        book.checkpoints.lock().unwrap().is_empty(),
        "stored reasoning is not on this route's wire, so it must not trigger compaction"
    );
    let seen = p.seen();
    assert_eq!(seen.len(), 1, "the turn fits its window and is sent once");
    let req = &seen[0];
    let tokens = estimate_prompt_tokens(req) + u64::from(req.max_tokens.unwrap());
    assert!(tokens <= 1_200, "60 % of 2,000 would have compacted if reasoning counted: {tokens}");
    assert_eq!(
        reachable_bytes(req, true) - reachable_bytes(req, false),
        40_000,
        "the stored reasoning is still in the conversation, merely not on this route's wire"
    );
}

/// A reasoning turn on a replay route does count: it compacts, and the split counts the reasoning
/// so the older reasoning-heavy turn is the one dropped.
#[tokio::test(start_paused = true)]
async fn a_replay_route_counts_stored_reasoning_for_compaction_and_split() {
    let summary = Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: old work. Done: answered.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]);
    let p = Script::replays("deepseek", vec![summary, finish("c1")]);
    let mut main = route(&p, "deepseek-flash", 20_000);
    main.max_tokens = 100;
    let mut saved = Saved::new("task");
    saved.messages.push((
        1,
        ChatMessage::Assistant {
            reasoning: Some("r".repeat(100_000)),
            text: Some("old".into()),
            tool_calls: Vec::new(),
        },
    ));
    saved
        .messages
        .push((2, ChatMessage::Assistant { reasoning: None, text: Some("new".into()), tool_calls: Vec::new() }));
    let book = Arc::new(Book::default());
    let run = run_with(
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        spec(&[]),
        saved,
        Arc::clone(&book),
        Arc::new(Host::default()),
    )
    .await;
    assert_eq!(run.ended, andaime_agent::Ended::Finished);
    assert_eq!(
        book.checkpoints.lock().unwrap().len(),
        1,
        "the replayed reasoning pushed the prompt over 60 % of 20,000 tokens"
    );
    let seen = p.seen();
    assert!(seen.iter().any(|r| r.tools.is_empty()), "a summary was asked with no tools");
    let last = seen.last().expect("a final turn");
    let assistants: Vec<&ChatMessage> =
        last.messages.iter().filter(|m| matches!(m, ChatMessage::Assistant { .. })).collect();
    assert_eq!(assistants.len(), 1, "the older reasoning-heavy turn was split off");
    assert!(matches!(&assistants[0], ChatMessage::Assistant { text: Some(t), .. } if t == "new"));
}

/// Four reasoning-heavy read turns fit whole without replay, but not with it: the request is
/// shortened for the route's reach, cutting results and keeping every reasoning byte.
#[tokio::test(start_paused = true)]
async fn a_replay_route_shortens_against_the_replayed_wire_bytes() {
    const LIMIT: usize = 90_000;
    let p = Script::replays("deepseek", vec![finish("c1")]);
    let main = route(&p, "deepseek-flash", 500_000);
    let breaker = Arc::clone(&main.breaker);
    assert!(breaker.reach().saw(118_000, 8_000));
    assert_eq!(breaker.reach().limit(), Some(LIMIT));
    let mut saved = Saved::new("Build the pages.");
    let expected: Vec<String> = (0..4).map(|i| format!("{i}").repeat(10_000)).collect();
    for (i, reasoning) in expected.iter().enumerate() {
        let id = format!("c{i}");
        let seq = u64::try_from(i).unwrap();
        saved.messages.push((
            2 * seq + 1,
            ChatMessage::Assistant {
                reasoning: Some(reasoning.clone()),
                text: Some("read".into()),
                tool_calls: vec![ToolCall {
                    id: id.clone(),
                    name: "read".into(),
                    arguments: json!({"path": format!("f{i}.rs")}).to_string(),
                }],
            },
        ));
        saved.messages.push((2 * seq + 2, ChatMessage::tool_text(id, "x".repeat(15_000))));
    }
    let book = Arc::new(Book::default());
    let run = run_with(
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        spec(&[]),
        saved,
        Arc::clone(&book),
        Arc::new(Host::default()),
    )
    .await;
    assert_eq!(run.ended, andaime_agent::Ended::Finished);
    assert!(book.checkpoints.lock().unwrap().is_empty(), "shortening is enough");
    let seen = p.seen();
    assert_eq!(seen.len(), 1, "no turn was cut or redone");
    let req = &seen[0];
    let plain = reachable_bytes(req, false);
    let replayed = reachable_bytes(req, true);
    assert!(replayed <= LIMIT, "{replayed} bytes on the wire");
    assert!(plain < LIMIT, "without replay it would have fit whole: {plain}");
    assert_eq!(replayed - plain, 40_000, "all four reasoning turns are counted");
    let reasonings: Vec<&str> = req
        .messages
        .iter()
        .filter_map(|m| match m {
            ChatMessage::Assistant { reasoning, .. } => reasoning.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(reasonings, expected.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(
        req.messages
            .iter()
            .any(|m| matches!(m, ChatMessage::Tool { content, .. } if content.contains("characters left out"))),
        "results are shortened instead of the reasoning"
    );
}

/// With reasoning bytes counted, a response the provider cut is noticed; with only non-reasoning
/// bytes it would look whole and its wrong limit would never be learned.
#[tokio::test(start_paused = true)]
async fn a_replay_route_calibrates_reach_on_the_replayed_wire_bytes() {
    let p = Script::replays("deepseek", vec![given(16_000, finish("c1")), given(20_000, finish("c2"))]);
    let main = route(&p, "deepseek-flash", 500_000);
    let breaker = Arc::clone(&main.breaker);
    let mut saved = Saved::new("task");
    for i in 0..4u64 {
        let id = format!("c{i}");
        saved.messages.push((
            2 * i + 1,
            ChatMessage::Assistant {
                reasoning: Some("r".repeat(10_000)),
                text: Some("done".into()),
                tool_calls: Vec::new(),
            },
        ));
        saved.messages.push((2 * i + 2, ChatMessage::tool_text(id, "x".repeat(17_000))));
    }
    let book = Arc::new(Book::default());
    let run = run_with(
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        spec(&[]),
        saved,
        Arc::clone(&book),
        Arc::new(Host::default()),
    )
    .await;
    assert_eq!(run.ended, andaime_agent::Ended::Finished);
    let seen = p.seen();
    assert_eq!(seen.len(), 2, "the cut answer was thrown away and retried shorter");
    let first = &seen[0];
    let plain = reachable_bytes(first, false);
    let replayed = reachable_bytes(first, true);
    assert!(replayed > 100_000 && plain < 70_000, "{plain} vs {replayed}");
    assert_eq!(breaker.reach().limit(), Some(90_000), "the cut shows only in the replayed bytes");
    let bad = book.bad.lock().unwrap();
    assert_eq!(bad.len(), 1);
    assert!(bad[0].0.contains(&BadKind::Cut), "{:?}", bad[0]);
    assert!(reachable_bytes(&seen[1], true) <= 90_000, "the retry is shortened for the route");
}
