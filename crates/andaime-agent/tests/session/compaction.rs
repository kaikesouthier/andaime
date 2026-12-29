//! A long session is made shorter and keeps going.

use crate::half_prompts::{given, read, results, run_reading};
use crate::script::{Answer, Script, finish, one};
use crate::world::{Book, Host, named, route, spec};
use andaime_agent::{Ctl, Ended, HostCall, HostResult, Journal, Routes, Saved, Session, ToolHost};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, ToolCall, ToolChoice, Usage};
use andaime_provider::{Ceiling, ProviderError, estimate_prompt_tokens};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// A tool host whose every result is big.
pub(super) struct BigHost;
#[async_trait]
impl ToolHost for BigHost {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        HostResult { end: call.name == "finish", ..HostResult::ok("x".repeat(6000)) }
    }
}

#[tokio::test(start_paused = true)]
async fn a_long_session_is_compacted_and_keeps_going() {
    // A tiny window: every big tool result pushes the session over 60 %.
    let mut answers = Vec::new();
    for i in 0..3 {
        answers.push(one(&format!("c{i}"), "read", json!({"path": format!("f{i}")})));
    }
    answers.push(Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: tests. Done: read f0-f2.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]));
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);

    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 8000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    let cps = book.checkpoints.lock().unwrap().clone();
    assert_eq!(cps.len(), 1);
    assert!(cps[0].1.contains("Goal: tests"));
    let last = p.seen().last().unwrap().clone();
    let ChatMessage::User { content } = &last.messages[0] else { panic!() };
    let ContentPart::Text { text } = &content[0] else { panic!() };
    assert!(text.contains("<earlier-work>") && text.contains("Goal: tests"));
    assert!(last.messages.len() < 8, "older turns are gone from the request");
}

#[tokio::test(start_paused = true)]
async fn failed_compaction_summaries_are_booked_too() {
    let mut answers: Vec<Answer> =
        (0..3).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")}))).collect();
    for _ in 0..3 {
        answers.push(Answer::Stream(vec![
            Ok(StreamEvent::TextDelta { text: "Goal: te".into() }),
            Err(ProviderError::Transport("reset".into())),
        ]));
    }
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 8000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1, "a plainer checkpoint stands in for the summary");
    let booked: Vec<Usage> = book.usage.lock().unwrap().iter().map(|(_, _, u)| *u).collect();
    assert_eq!(booked.len(), 3 + 3 + 1, "{booked:?}");
    let seen = p.seen();
    for (summary, req) in booked[3..6].iter().zip(&seen[3..6]) {
        // Cut short: its whole prompt, and the whole answer it may have gone on to write.
        assert_eq!(*summary, Ceiling::of(req).most(), "{summary:?}");
        assert_eq!(summary.output_tokens, u64::from(req.max_tokens.unwrap()));
    }
}

#[tokio::test(start_paused = true)]
async fn summary_respects_model_limit_and_records_no_provider_fault() {
    let mut answers: Vec<Answer> =
        (0..3).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")}))).collect();
    answers.push(Answer::Refuse(ProviderError::ModelLimited {
        status: Some(429),
        message: "provider_usage_limit_exceeded".into(),
        retry_after: Duration::from_secs(20),
    }));
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let main = route(&p, "qwen", 8000);
    let breaker = Arc::clone(&main.breaker);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert_eq!(p.seen().len(), 5, "3 turns + one summary attempt + the final turn");
    assert!(p.seen()[3].max_tokens.is_some_and(|room| (3000..8000).contains(&room)), "what the small window leaves");
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1, "a fallback digest stands in");
    let snap = breaker.snapshot();
    assert!(!snap.open && snap.bad == 0, "a model limit is neutral for the breaker: {snap:?}");
    assert_eq!(snap.turns, 4, "three good turns and the final good turn; the model limit did not count");
}

#[tokio::test(start_paused = true)]
async fn needs_compaction_does_not_double_count_max_tokens() {
    let tools = spec(&[]).tools;
    let probe = |big: &str| ChatRequest {
        model: "qwen".into(),
        system: "system".into(),
        messages: vec![
            ChatMessage::user_text("task"),
            ChatMessage::Assistant { reasoning: None, text: Some(big.into()), tool_calls: Vec::new() },
            ChatMessage::Assistant { reasoning: None, text: Some("ok".into()), tool_calls: Vec::new() },
        ],
        tools: tools.clone(),
        max_tokens: Some(100),
        temperature: None,
        tool_choice: ToolChoice::Auto,
    };
    let base = estimate_prompt_tokens(&probe(""));
    let need = 450u64.saturating_sub(base);
    let big = "x".repeat(usize::try_from(need * 4).unwrap());
    let prompt = estimate_prompt_tokens(&probe(&big));
    assert!((401..=500).contains(&prompt), "tuned prompt tokens: {prompt}");
    // prompt + output(100) <= 600 (60 % of 1000) does not compact; counting max_tokens twice would.
    let saved = Saved {
        messages: vec![
            (0, ChatMessage::user_text("task")),
            (1, ChatMessage::Assistant { reasoning: None, text: Some(big), tool_calls: Vec::new() }),
            (2, ChatMessage::Assistant { reasoning: None, text: Some("ok".into()), tool_calls: Vec::new() }),
        ],
        checkpoint: None,
        compactions: 0,
    };
    let p = Script::new("driftwood", vec![finish("c1")]);
    let mut main = route(&p, "qwen", 1000);
    main.max_tokens = 100;
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        saved,
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert!(book.checkpoints.lock().unwrap().is_empty(), "no compaction below the configured threshold");
    assert_eq!(p.seen().len(), 1);
}

/// A turn in which the agent says a little, too short to be cut, and reads a file.
fn said(n: usize) -> Answer {
    let Answer::Stream(mut events) = read(n) else { panic!("a stream") };
    events.insert(0, Ok(StreamEvent::TextDelta { text: "w".repeat(560) }));
    Answer::Stream(events)
}

fn answers_in(req: &ChatRequest) -> usize {
    req.messages.iter().filter(|m| matches!(m, ChatMessage::Assistant { .. })).count()
}

#[tokio::test(start_paused = true)]
async fn a_session_whose_own_turns_fill_a_short_route_compacts_to_what_it_takes() {
    // The task leaves 30,000 of 90,000. After 11 turns what the agent says fills a quarter of
    // that, and leaving out results does not help.
    let mut answers: Vec<Answer> = (0..11).map(said).collect();
    answers.push(Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: files. Done: read some.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]));
    answers.push(finish("c99"));
    let p = Script::new("driftwood", answers);
    let other = Script::new("other", vec![]);
    let main = named(&p, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    // The fallback takes far more, but no turn starts there: its size says nothing here.
    let fallback = Some(named(&other, "qwen-4", 500_000, true));
    let routes = Routes { main, fallback, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 8_000, Saved::new("t".repeat(60_000))).await;
    assert_eq!(ended, Ended::Finished);
    assert!(book.bad.lock().unwrap().is_empty());
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1);
    let last = p.seen().pop().unwrap();
    assert!((2..=4).contains(&answers_in(&last)), "about a tenth of the room: {}", answers_in(&last));
    assert!(results(&last).iter().all(|r| r.len() > 8_000), "with their results, as there is room for them");
}

#[tokio::test(start_paused = true)]
async fn a_session_with_a_long_task_makes_room_instead_of_ending() {
    // The task takes nearly all of what the route gives whole. Three turns are little beside that
    // limit, but more than half of what the task leaves of it.
    let summary = Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: files. Done: f0.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]);
    let mut answers: Vec<Answer> = (0..3).map(said).collect();
    answers.extend([summary, finish("c9")]);
    let p = Script::new("driftwood", answers);
    let main = named(&p, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 1_000, Saved::new("t".repeat(85_500))).await;
    assert_eq!(ended, Ended::Finished);
    assert!(book.bad.lock().unwrap().is_empty(), "no request was too long to send");
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1);
    assert_eq!(answers_in(&p.seen().pop().unwrap()), 1, "the last turn stays");
}

#[tokio::test(start_paused = true)]
async fn a_summary_of_turns_the_model_was_not_given_is_written_again_from_fewer() {
    let summary = |text: &str| {
        Answer::Stream(vec![
            Ok(StreamEvent::TextDelta { text: text.into() }),
            Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
        ])
    };
    let answers = vec![
        given(5_000, summary("I have read the attached file.")),
        given(25_000, summary("Goal: tests. Done: read them.")),
        given(20_000, finish("c99")),
    ];
    let p = Script::new("driftwood", answers);
    let mut saved = Saved::new("task");
    for turn in 0..90u64 {
        let id = format!("c{turn}");
        let arguments = json!({"path": format!("f{turn}")}).to_string();
        let tool_calls = vec![ToolCall { id: id.clone(), name: "read".into(), arguments }];
        saved.messages.push((2 * turn + 1, ChatMessage::Assistant { reasoning: None, text: None, tool_calls }));
        saved.messages.push((2 * turn + 2, ChatMessage::tool_text(id, "x".repeat(7_000))));
    }
    let routes = Routes { main: route(&p, "qwen", 170_000), fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 7_000, saved).await;
    assert_eq!(ended, Ended::Finished);
    let checkpoints = book.checkpoints.lock().unwrap();
    assert_eq!(checkpoints.len(), 1);
    assert!(checkpoints[0].1.contains("Goal: tests"), "{}", checkpoints[0].1);
    let seen = p.seen();
    let asked: Vec<usize> =
        seen.iter().filter(|r| r.tools.is_empty()).map(|r| serde_json::to_string(&r.messages).unwrap().len()).collect();
    assert!(asked.len() == 2 && asked[0] > 95_000 && asked[1] < 90_000, "{asked:?}");
}
