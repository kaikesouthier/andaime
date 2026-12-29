//! Bad turns are thrown away and asked for again, and an agent that has only those is parked.

use crate::script::{Answer, Script, dropped_mid_call, finish, lazy, one};
use crate::world::{assistant_texts, route, run, run_with, spec};
use andaime_agent::{Ended, Resolution, Routes, Saved};
use andaime_core::{ChatMessage, ContentPart, FinishReason, StreamEvent, ToolChoice};
use andaime_provider::ProviderError;
use serde_json::json;
use std::sync::Arc;

#[tokio::test(start_paused = true)]
async fn a_lazy_turn_is_redone_with_a_tool_call_required_and_never_kept() {
    let p = Script::new("driftwood", vec![lazy(), lazy(), finish("c1")]);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    let seen = p.seen();
    assert_eq!(seen[0].tool_choice, ToolChoice::Auto);
    assert_eq!(seen[1].tool_choice, ToolChoice::Required);
    assert_eq!(seen[1].messages.len(), seen[0].messages.len(), "the first retry adds no reminder");
    assert_eq!(seen[2].tool_choice, ToolChoice::Required);
    let ChatMessage::User { content } = seen[2].messages.last().unwrap() else { panic!() };
    let ContentPart::Text { text } = &content[0] else { panic!() };
    assert!(text.starts_with("[andaime] Continue"), "the second retry adds the reminder");
    assert!(assistant_texts(&r.book).iter().all(|t| !t.contains("Shall I start")), "the lazy text is not kept");
    let bad = r.book.bad.lock().unwrap();
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].0, [andaime_agent::BadKind::Lazy, andaime_agent::BadKind::Lazy]);
    assert_eq!(bad[0].1, Resolution::Retry);
}

#[tokio::test(start_paused = true)]
async fn the_answer_streams_to_the_journal_and_a_thrown_away_one_is_dropped() {
    let refused = ProviderError::Status { status: 502, message: "Bad gateway".into(), retry_after: None };
    let p = Script::new("driftwood", vec![lazy(), Answer::Refuse(refused), finish("c1")]);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(
        *r.book.streamed.lock().unwrap(),
        ["start", "text", "dropped", "start", "dropped", "start", "call finish", "args", "stored"],
        "each attempt starts afresh; a bad one is dropped, a good one ends stored"
    );
}

#[tokio::test(start_paused = true)]
async fn a_half_received_tool_call_never_runs() {
    let p = Script::new(
        "driftwood",
        vec![dropped_mid_call(), one("c1", "write", json!({"path": "a.py", "content": "print(1)"})), finish("c2")],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["write", "finish"], "only the complete write ran");
    assert_eq!(r.host.calls.lock().unwrap()[0].2["content"], "print(1)");
}

#[tokio::test(start_paused = true)]
async fn errors_and_empty_replies_are_retried_until_one_works() {
    let p = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::Status { status: 502, message: "Bad gateway".into(), retry_after: None }),
            Answer::Stream(vec![Err(ProviderError::EmptyReply)]),
            Answer::Stream(vec![Ok(StreamEvent::Finish { reason: FinishReason::ContentFilter })]),
            finish("c1"),
        ],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.book.bad.lock().unwrap()[0].0.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn when_every_retry_fails_the_rescue_model_gets_one_turn() {
    let drops = (0..7).map(|_| dropped_mid_call()).collect();
    let main = Script::new("driftwood", drops);
    // The compaction finds nothing to drop on a fresh session, so it costs no request.
    let rescue = Script::new("driftwood", vec![finish("c1")]);
    let routes = Routes {
        main: route(&main, "qwen", 50_000),
        fallback: None,
        rescue: Some(route(&rescue, "glm", 50_000)),
        pool: Vec::new(),
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(main.seen().len(), 7, "the first try, five retries, then one after the compaction");
    assert_eq!(rescue.seen()[0].tool_choice, ToolChoice::Required);
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Rescue);
}

#[tokio::test(start_paused = true)]
async fn when_nothing_works_the_agent_is_parked_with_its_work_kept() {
    let mut answers = vec![one("c1", "read", json!({"path": "a.py"}))];
    answers.extend((0..7).map(|_| lazy()));
    let p = Script::new("driftwood", answers);
    let r = run(&p).await;
    let Ended::Parked { reason } = &r.ended else { panic!("{:?}", r.ended) };
    assert!(reason.contains("asked instead of acting"), "{reason}");
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Parked);
    assert_eq!(r.book.tool_results(), ["ran read"], "the good turn before is kept");
}

#[tokio::test(start_paused = true)]
async fn a_session_whose_turns_all_end_in_a_tool_call_goes_on_however_often_one_was_redone() {
    let mut answers = Vec::new();
    for turn in 0..6 {
        answers.push(lazy());
        answers.push(one(&format!("c{turn}"), "read", json!({"path": format!("f{turn}")})));
    }
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished, "its work got done on every turn");
    assert_eq!(r.host.names().len(), 7);
    let bad = r.book.bad.lock().unwrap();
    assert_eq!(bad.len(), 6);
    assert!(bad.iter().all(|(_, resolution)| *resolution == Resolution::Retry));
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_never_gets_a_tool_call_parks_the_session() {
    let p = Script::new("driftwood", std::iter::repeat_with(lazy).take(20).collect());
    let r = run(&p).await;
    assert!(matches!(r.ended, Ended::Parked { .. }), "{:?}", r.ended);
    assert!(p.seen().len() <= 9, "the ladder ends it: {}", p.seen().len());
}

#[tokio::test(start_paused = true)]
async fn a_clean_turn_resets_the_lazy_streak() {
    let p = Script::new(
        "driftwood",
        vec![
            lazy(),
            one("c1", "read", json!({"path": "a"})),
            lazy(),
            one("c2", "read", json!({"path": "a"})),
            one("c3", "read", json!({"path": "a"})),
            lazy(),
            one("c4", "read", json!({"path": "a"})),
            lazy(),
            one("c5", "read", json!({"path": "a"})),
            finish("c6"),
        ],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished, "two lazy streaks of two turns do not park");
    assert_eq!(p.seen().len(), 10);
}

#[tokio::test(start_paused = true)]
async fn the_same_terminal_tool_error_repeated_parks_instead_of_looping() {
    // A spec without `finish`: each call is refused with the same terminal state error.
    let mut s = spec(&["src/**"]);
    s.tools.retain(|t| t.name != "finish");
    let attempt = || one("c1", "finish", json!({"summary": "done"}));
    let p = Script::new("driftwood", vec![attempt(), attempt(), attempt(), attempt(), attempt()]);
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
    let Ended::Parked { reason } = &r.ended else { panic!("{:?}", r.ended) };
    assert!(reason.contains("failed the same way 5 times in a row"), "{reason}");
    assert!(reason.contains("finish"), "{reason}");
    assert_eq!(p.seen().len(), 5, "the session stops at the fifth identical error instead of looping");
    assert!(r.host.names().is_empty(), "the unknown finish never reached the worker");
}

#[tokio::test(start_paused = true)]
async fn a_successful_call_resets_the_repeated_error_guard() {
    let mut s = spec(&["src/**"]);
    s.tools.retain(|t| t.name != "finish");
    s.max_turns = 10;
    let attempt = || one("c1", "finish", json!({"summary": "done"}));
    let read = || one("r1", "read", json!({"path": "src/a.py"}));
    let p = Script::new(
        "driftwood",
        vec![attempt(), attempt(), attempt(), attempt(), read(), attempt(), attempt(), attempt(), attempt(), read()],
    );
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::OutOfTurns, "a successful call between the errors breaks the streak");
    assert_eq!(p.seen().len(), 10);
    assert_eq!(r.host.names(), ["read", "read"], "the reads succeeded between the failing finish calls");
}
