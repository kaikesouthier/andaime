//! Good turns: calls run, their answers are stored in order, and a restart takes up what is open.

use crate::script::{Answer, Script, calls, finish, one};
use crate::world::{Book, Host, WS, route, run, run_with, spec, tool};
use andaime_agent::{Ctl, Ended, Journal, Routes, Saved, Session, ToolHost};
use andaime_core::{ChatMessage, ContentPart, FinishReason, StreamEvent};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ---- the tests ----------------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_task_runs_to_finish_and_every_message_is_stored_in_order() {
    let p = Script::new("driftwood", vec![one("c1", "read", json!({"path": "README.md"})), finish("c2")]);
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["read", "finish"]);
    assert_eq!(r.host.ids(), ["builder-01.3.1.0", "builder-01.3.3.0"], "exec ids are agent.session.seq.n");
    let seqs: Vec<u64> = r.book.messages.lock().unwrap().iter().map(|(s, _)| *s).skip(1).collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
    assert_eq!(r.book.usage.lock().unwrap().len(), 2, "usage of every request is recorded");
}

#[tokio::test(start_paused = true)]
async fn an_agent_is_told_when_its_turns_run_low() {
    let notes = |max_turns: u32, tools: &[&str]| {
        let mut s = spec(&[]);
        s.max_turns = max_turns;
        s.tools = tools.iter().map(|t| tool(t)).collect();
        async move {
            let turns = (0..max_turns).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")})));
            let p = Script::new("driftwood", turns.collect());
            let routes = Routes { main: route(&p, "qwen", 500_000), fallback: None, rescue: None, pool: Vec::new() };
            let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
            assert_eq!(r.ended, Ended::OutOfTurns);
            let note = |m: &ChatMessage| match m {
                ChatMessage::User { content } => match &content[0] {
                    ContentPart::Text { text } if text.contains("turns are left") => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            };
            let seen = p.seen();
            // Every request starts with the one before it, so the prompt cache stays good.
            for pair in seen.windows(2) {
                assert_eq!(pair[1].messages[..pair[0].messages.len()], pair[0].messages[..]);
            }
            // The requests that end with a note, and all the notes of the conversation.
            let told: Vec<(usize, String)> = seen
                .iter()
                .enumerate()
                .filter_map(|(turn, req)| req.messages.last().and_then(note).map(|text| (turn, text)))
                .collect();
            let kept = seen.last().unwrap().messages.iter().filter_map(note).count();
            assert_eq!(told.len(), kept, "each note is said once, as the newest message");
            told
        }
    };
    let told = notes(30, &["read", "finish"]).await;
    let turns: Vec<usize> = told.iter().map(|(turn, _)| *turn).collect();
    assert_eq!(turns, [20, 27], "with ten turns left, and with three");
    assert!(told[0].1.starts_with("[andaime] 10 turns are left") && told[0].1.contains("`finish`"), "{told:?}");
    assert!(told[1].1.starts_with("[andaime] 3 turns are left"), "{told:?}");
    let told = notes(12, &["read", "verdict"]).await;
    assert_eq!(told.len(), 1, "a short session is not told after its second turn: {told:?}");
    assert!(told[0].0 == 9 && told[0].1.contains("`verdict`"), "{told:?}");
    assert!(notes(4, &["read"]).await.is_empty());
}

/// A reply costs its waiting time however small it is, so replies with one small call each are pointed
/// out, seldom enough not to fill the conversation.
#[tokio::test(start_paused = true)]
async fn an_agent_that_sends_one_call_at_a_time_is_told() {
    let told = |turns: Vec<Answer>| async move {
        let p = Script::new("driftwood", turns);
        let routes = Routes { main: route(&p, "qwen", 500_000), fallback: None, rescue: None, pool: Vec::new() };
        let mut s = spec(&[]);
        s.tools.push(tool("todo"));
        let r = run_with(routes, s, Saved::new("task"), Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished);
        let note = |m: &ChatMessage| match m {
            ChatMessage::User { content } => match &content[0] {
                ContentPart::Text { text } if text.starts_with("[andaime]") => Some(text.clone()),
                _ => None,
            },
            _ => None,
        };
        // The requests that end with a note.
        let seen = p.seen();
        let ends = seen.iter().enumerate();
        ends.filter_map(|(n, r)| r.messages.last().and_then(note).map(|text| (n, text))).collect::<Vec<_>>()
    };
    let read = |n: usize| one(&format!("c{n}"), "read", json!({"path": format!("f{n}")}));
    let two = |n: usize| {
        let (a, b) = (format!("a{n}"), format!("b{n}"));
        calls(&[(&a, "read", json!({"path": "a"})), (&b, "read", json!({"path": "b"}))])
    };
    let last = || finish("end");

    let notes = told((0..13).map(read).chain([last()]).collect()).await;
    assert_eq!(notes.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [4, 12], "after four, and after eight more");
    assert!(notes[0].1.contains("Your last 4 replies held one call each"), "{notes:?}");
    // Several calls in between, or one that ends the task, are what is wanted.
    assert!(told(vec![read(0), read(1), read(2), two(3), read(4), read(5), read(6), last()]).await.is_empty());
    // A checklist by itself is told at once.
    let list = one("t", "todo", json!({"items": []}));
    let notes = told(vec![read(0), list, read(1), last()]).await;
    assert!(notes.len() == 1 && notes[0].0 == 2 && notes[0].1.contains("`todo` went alone"), "{notes:?}");
}

#[tokio::test(start_paused = true)]
async fn invented_paths_and_bad_calls_are_answered_without_running() {
    let p = Script::new(
        "driftwood",
        vec![
            calls(&[
                ("c1", "write", json!({"path": "/home/user/linkshort/a.py", "content": "x"})),
                ("c2", "teleport", json!({})),
                ("c3", "write", json!({"path": "src/other.py", "content": "x"})),
            ]),
            Answer::Stream(vec![
                Ok(StreamEvent::ToolCallStart { index: 0, id: "c4".into(), name: "read".into() }),
                Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: "{not json".into() }),
                Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
            ]),
            finish("c5"),
        ],
    );
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&["src/links/**"]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["finish"], "nothing else reached a worker");
    let results = r.book.tool_results();
    assert!(results[0].contains(WS), "the workspace is named: {}", results[0]);
    assert!(results[1].contains("no tool `teleport`"));
    assert!(results[2].contains("file lease"));
    assert!(results[3].contains("not valid JSON"));
    // The invalid arguments are echoed as `{}`, so the history stays valid JSON.
    let seen = p.seen();
    let ChatMessage::Assistant { tool_calls, .. } = &seen[2].messages[seen[2].messages.len() - 2] else { panic!() };
    assert_eq!(tool_calls[0].arguments, "{}");
}

#[tokio::test(start_paused = true)]
async fn read_only_calls_of_one_answer_run_at_once() {
    let p = Script::new(
        "driftwood",
        vec![
            calls(&[
                ("c1", "read", json!({"path": "a"})),
                ("c2", "list", json!({})),
                ("c3", "write", json!({"path": "b", "content": ""})),
            ]),
            finish("c4"),
        ],
    );
    let host = Arc::new(Host::default());
    let gate = CancellationToken::new();
    *host.hold.lock().unwrap() = Some(gate.clone());
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let task = tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::clone(&host)));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(*host.max_running.lock().unwrap(), 2, "read and list together; write waits");
    gate.cancel();
    let r = task.await.unwrap();
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.names(), ["read", "list", "write", "finish"]);
}

#[tokio::test(start_paused = true)]
async fn after_a_restart_unanswered_calls_run_again_with_the_same_ids() {
    // A previous life stored an answer with two calls and the result of the first.
    let saved = Saved {
        messages: vec![
            (0, ChatMessage::user_text("task")),
            (
                1,
                ChatMessage::Assistant {
                    reasoning: None,
                    text: None,
                    tool_calls: vec![
                        andaime_core::ToolCall {
                            id: "c1".into(),
                            name: "read".into(),
                            arguments: r#"{"path":"a"}"#.into(),
                        },
                        andaime_core::ToolCall {
                            id: "c2".into(),
                            name: "shell".into(),
                            arguments: r#"{"command":"make"}"#.into(),
                        },
                    ],
                },
            ),
            (2, ChatMessage::tool_text("c1", "a's text")),
        ],
        checkpoint: None,
        compactions: 0,
    };
    let p = Script::new("driftwood", vec![finish("c3")]);
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&[]), saved, Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(r.host.ids(), ["builder-01.3.1.1", "builder-01.3.4.0"], "only the shell call, with its old id");
    let seen = p.seen();
    assert!(matches!(seen[0].messages.last(), Some(ChatMessage::Tool { call_id, .. }) if call_id == "c2"));
}

#[tokio::test(start_paused = true)]
async fn an_abort_during_a_tool_call_stores_no_result() {
    let p = Script::new("driftwood", vec![one("c1", "shell", json!({"command": "sleep 100"}))]);
    let host = Arc::new(Host::default());
    *host.hold.lock().unwrap() = Some(CancellationToken::new());
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::clone(&host) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let ctl = Ctl::default();
    let abort = ctl.abort.clone();
    let task = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(host.names(), ["shell"]);
    abort.cancel();
    assert_eq!(task.await.unwrap(), Ended::Stopped);
    assert!(book.tool_results().is_empty(), "the call is re-asked after a restart, never half-stored");
    assert!(matches!(book.saved().messages.last(), Some((_, ChatMessage::Assistant { .. }))));
}

#[tokio::test(start_paused = true)]
async fn messages_from_the_machine_arrive_at_the_next_turn() {
    let p = Script::new("driftwood", vec![one("c1", "read", json!({"path": "a"})), finish("c2")]);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (tx, mut rx) = mpsc::channel(4);
    tx.send("[andaime] The merge gate sent this back: test_expiry failed.".into()).await.unwrap();
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    let first = &p.seen()[0];
    let ChatMessage::User { content } = first.messages.last().unwrap() else { panic!() };
    let ContentPart::Text { text } = &content[0] else { panic!() };
    assert!(text.contains("merge gate sent this back"));
}
