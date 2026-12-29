//! A provider that gives the model only a part of the prompt is noticed.

use crate::script::{Answer, Script, finish, one};
use crate::world::{Book, named, route, spec};
use andaime_agent::{BadKind, Ctl, Ended, HostCall, HostResult, Journal, Resolution, Routes, Saved, Session, ToolHost};
use andaime_core::{ChatMessage, ChatRequest, StreamEvent, Usage};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;

/// `answer`, for which the provider counted `tokens` prompt tokens.
pub(super) fn given(tokens: u64, answer: Answer) -> Answer {
    let Answer::Stream(mut events) = answer else { panic!("an answer that ran to its end") };
    events.retain(|e| !matches!(e, Ok(StreamEvent::Usage { .. })));
    events.push(Ok(StreamEvent::Usage { usage: Usage { input_tokens: tokens, output_tokens: 9, ..Usage::default() } }));
    Answer::Stream(events)
}

/// Every read brings `0` bytes of text.
struct Results(usize);

#[async_trait]
impl ToolHost for Results {
    async fn call(&self, call: HostCall<'_>) -> HostResult {
        if call.name == "finish" {
            return HostResult { end: true, ..HostResult::ok("handed in") };
        }
        HostResult::ok(format!("{}:{}", call.args, "x".repeat(self.0)))
    }
}

pub(super) async fn run_reading(routes: Routes, size: usize, saved: Saved) -> (Ended, Arc<Book>) {
    let book = Arc::new(Book::default());
    let host = Arc::new(Results(size)) as Arc<dyn ToolHost>;
    let session = Session::new(spec(&[]), routes, host, Arc::clone(&book) as Arc<dyn Journal>, saved);
    let (_tx, mut rx) = mpsc::channel(1);
    (session.run(&mut rx, &Ctl::default()).await, book)
}

pub(super) fn results(req: &ChatRequest) -> Vec<&str> {
    req.messages
        .iter()
        .filter_map(|m| match m {
            ChatMessage::Tool { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

pub(super) fn read(n: usize) -> Answer {
    one(&format!("c{n}"), "read", json!({"path": format!("f{n}")}))
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_half_a_prompt_is_redone_with_a_shorter_one() {
    // Three reads of 40,000 characters: with the third the provider gives the model only the end.
    // It answers with a call, but one from a model that never saw its task.
    let p = Script::new(
        "driftwood",
        vec![
            given(500, read(1)),
            given(12_000, read(2)),
            given(25_000, read(3)),
            given(6_000, one("wrong", "write", json!({"path": "summary.md", "content": "The attached file…"}))),
            given(26_000, finish("c4")),
        ],
    );
    let main = route(&p, "qwen", 500_000);
    let breaker = Arc::clone(&main.breaker);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 40_000, Saved::new("Make the tests pass.")).await;
    assert_eq!(ended, Ended::Finished);

    let seen = p.seen();
    assert_eq!(seen.len(), 5);
    assert!(results(&seen[3]).iter().all(|r| r.len() > 40_000), "nothing is known yet");
    let shown = results(&seen[4]);
    assert_eq!(shown.len(), 3, "every call keeps its result");
    assert!(shown[0].contains("characters left out"), "{}", shown[0]);
    assert!(shown[1].len() > 40_000 && shown[2].len() > 40_000, "the newer ones stay whole");
    assert_eq!(seen[4].messages[0], seen[3].messages[0], "and so does the task");
    assert_eq!(breaker.reach().limit(), Some(90_000));

    let bad = book.bad.lock().unwrap();
    assert_eq!((bad.len(), bad[0].0.as_slice(), bad[0].1), (1, [BadKind::Cut].as_slice(), Resolution::Retry));
    let stored = book.messages.lock().unwrap();
    let kept = stored.iter().filter(|(_, m)| matches!(m, ChatMessage::Tool { content, .. } if content.len() > 40_000));
    assert_eq!(kept.count(), 3, "the conversation itself loses nothing");
    assert!(!format!("{stored:?}").contains("summary.md"), "the answer to half a prompt is thrown away");
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_was_given_less_than_the_one_before_is_asked_for_again() {
    // Four reads of 40,000 characters, at 2.7 characters a token. With the last one a quarter of the prompt is
    // gone, which is still far more than loose text of that length would have.
    let wrong = || one("wrong", "write", json!({"path": "summary.md", "content": "…"}));
    let p = Script::new(
        "driftwood",
        vec![
            given(500, read(1)),
            given(15_000, read(2)),
            given(30_000, read(3)),
            given(45_000, read(4)),
            given(38_000, wrong()),
            given(60_000, finish("c5")),
        ],
    );
    let main = route(&p, "qwen", 500_000);
    let breaker = Arc::clone(&main.breaker);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 40_000, Saved::new("Make the tests pass.")).await;
    assert_eq!(ended, Ended::Finished);
    let seen = p.seen();
    assert_eq!(seen.len(), 6);
    assert_eq!(seen[5].messages, seen[4].messages, "the same request once more, with nothing left out");
    assert_eq!(breaker.reach().limit(), None, "one doubt makes nobody's requests shorter");
    let bad = book.bad.lock().unwrap();
    assert_eq!((bad.len(), bad[0].0.as_slice(), bad[0].1), (1, [BadKind::Cut].as_slice(), Resolution::Retry));
    assert!(!format!("{:?}", book.messages.lock().unwrap()).contains("summary.md"));
}

#[tokio::test(start_paused = true)]
async fn what_one_session_learned_of_a_route_holds_for_the_next() {
    let answers = vec![read(1), read(2), given(25_000, read(3)), given(26_000, finish("c4"))];
    let p = Script::new("driftwood", answers);
    let main = route(&p, "qwen", 500_000);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 40_000, Saved::new("task")).await;
    assert_eq!(ended, Ended::Finished);
    assert!(book.bad.lock().unwrap().is_empty(), "no turn is lost to a limit that is known");
    let last = p.seen().pop().unwrap();
    assert!(results(&last)[0].contains("characters left out"));
    assert!(book.checkpoints.lock().unwrap().is_empty(), "shortening is enough");
}

#[tokio::test(start_paused = true)]
async fn a_task_longer_than_a_route_gives_whole_goes_to_one_that_does() {
    let short = Script::new("driftwood", vec![]);
    let long = Script::new("control", vec![given(33_000, finish("c1"))]);
    let main = named(&short, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: vec![named(&long, "deepseek", 200_000, true)] };
    let (ended, _) = run_reading(routes, 0, Saved::new("t".repeat(130_000))).await;
    assert_eq!(ended, Ended::Finished);
    assert_eq!((short.seen().len(), long.seen().len()), (0, 1));

    // With no such route it says why instead of asking a model that would not see the task.
    let short = Script::new("driftwood", vec![]);
    let main = named(&short, "qwen", 500_000, true);
    assert!(main.breaker.reach().saw(118_000, 8_000));
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let (ended, book) = run_reading(routes, 0, Saved::new("t".repeat(130_000))).await;
    assert!(matches!(ended, Ended::Parked { .. }), "{ended:?}");
    assert!(short.seen().is_empty());
    assert_eq!(book.bad.lock().unwrap()[0].0[0], BadKind::Overflow);
}
