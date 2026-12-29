//! Pictures go to a model that takes them.

use crate::script::{Script, calls, finish, one};
use crate::world::{named, route, run_with, spec, tool};
use andaime_agent::{Ended, Routes, Saved, Spec};
use andaime_core::{ChatMessage, ChatRequest, ContentPart};
use serde_json::json;
use std::sync::Arc;

// ---- pictures from tools ------------------------------------------------------------------------

fn looking() -> Spec {
    let mut spec = spec(&[]);
    spec.tools.push(tool("look"));
    spec
}

/// The files of the pictures a request shows, and the text of its last message.
fn shown(req: &ChatRequest) -> (Vec<String>, String) {
    let users = req.messages.iter().filter_map(|m| match m {
        ChatMessage::User { content } => Some(content),
        _ => None,
    });
    let files = users
        .flatten()
        .filter_map(|p| match p {
            ContentPart::Picture(p) => p.file.clone(),
            _ => None,
        })
        .collect();
    let last = match req.messages.last() {
        Some(ChatMessage::User { content }) => content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("{other:?}"),
    };
    (files, last)
}

#[tokio::test(start_paused = true)]
async fn a_tools_pictures_reach_the_model_after_all_results_and_are_stored_with_theirs() {
    let p = Script::new(
        "vision",
        vec![
            calls(&[("c1", "look", json!({"page": "/"})), ("c2", "read", json!({"path": "a.css"}))]),
            one("c3", "read", json!({"path": "b.css"})),
            finish("c4"),
        ],
    );
    let routes = Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    let seen = p.seen();
    let (files, last) = shown(&seen[1]);
    assert_eq!(files, ["375.jpg", "1440.jpg"]);
    assert!(last.contains("Picture 1: / at 375 px\nPicture 2: / at 1440 px"), "{last}");
    let before = &seen[1].messages[seen[1].messages.len() - 3..];
    assert!(before[..2].iter().all(|m| matches!(m, ChatMessage::Tool { pictures, .. } if pictures.is_empty())));
    assert_eq!(seen[2].messages[..seen[1].messages.len()], seen[1].messages[..], "later turns keep the prefix");

    // What is stored: the results with their pictures, and no message nobody wrote.
    let stored = r.book.messages.lock().unwrap().clone();
    assert_eq!(stored.iter().filter(|(_, m)| matches!(m, ChatMessage::User { .. })).count(), 1, "the packet");
    let ChatMessage::Tool { content, pictures, .. } = &stored[2].1 else { panic!("{:?}", stored[2]) };
    assert_eq!((content.as_str(), pictures.len()), ("looked at /", 2));

    // A session resumed from there shows them again, once.
    let messages = stored.into_iter().take(4).collect();
    let again = Script::new("vision", vec![finish("c9")]);
    let routes = Routes { main: route(&again, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() };
    let saved = Saved { messages, checkpoint: None, compactions: 0 };
    let r = run_with(routes, looking(), saved, Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(shown(&again.seen()[0]).0, ["375.jpg", "1440.jpg"]);
}

#[tokio::test(start_paused = true)]
async fn a_route_that_takes_no_pictures_gets_their_lines() {
    let p = Script::new("text", vec![one("c1", "look", json!({"page": "/"})), finish("c2")]);
    let routes = Routes { main: named(&p, "plain", 50_000, false), fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "it goes on instead of failing");
    let (files, last) = shown(&p.seen()[1]);
    assert!(files.is_empty());
    assert!(last.contains("which you cannot see") && last.ends_with("- / at 375 px\n- / at 1440 px"), "{last}");
}

#[tokio::test(start_paused = true)]
async fn new_pictures_go_to_a_route_that_takes_them() {
    let text = Script::new("text", vec![one("c1", "look", json!({"page": "/"})), finish("no")]);
    let vision = Script::new("vision", vec![finish("c2")]);
    // The text route comes first in the owner's order, and the session sticks to it.
    let routes = Routes {
        main: named(&text, "plain", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&vision, "seeing", 50_000, true)],
    };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!((text.seen().len(), vision.seen().len()), (1, 1));
    assert_eq!(shown(&vision.seen()[0]).0.len(), 2);

    // A window the pictures do not fit into, but their lines do.
    let text = Script::new("text", vec![one("c1", "look", json!({"page": "/"})), finish("c2")]);
    let small = Script::new("small", vec![finish("no")]);
    let routes = Routes {
        main: named(&text, "plain", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&small, "seeing", 3000, true)],
    };
    let r = run_with(routes, looking(), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!((text.seen().len(), small.seen().len()), (2, 0));
}

// ---- capability-aware route pools ---------------------------------------------------------------

fn image_saved() -> Saved {
    Saved {
        messages: vec![
            (0, ChatMessage::user_text("task")),
            (
                1,
                ChatMessage::User {
                    content: vec![
                        ContentPart::Text { text: "look at this".into() },
                        ContentPart::Image { mime: "image/png".into(), data_base64: "AAAA".into() },
                    ],
                },
            ),
        ],
        checkpoint: None,
        compactions: 0,
    }
}

#[tokio::test(start_paused = true)]
async fn an_image_request_never_uses_a_text_only_route_and_picks_the_vision_route() {
    let text = Script::new("text-provider", vec![finish("would-not-run")]);
    let vision = Script::new("vision-provider", vec![finish("c1")]);
    let routes = Routes {
        main: named(&text, "text-model", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&vision, "vision-model", 50_000, true)],
    };
    let r = run_with(routes, spec(&[]), image_saved(), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert!(text.seen().is_empty(), "a text-only route must never receive an image");
    let seen = vision.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].model, "vision-model");
    assert!(seen[0].messages.iter().any(
        |m| matches!(m, ChatMessage::User { content } if content.iter().any(|p| matches!(p, ContentPart::Image { .. })))
    ));
    let usage = r.book.usage.lock().unwrap();
    assert_eq!(usage[0].0, "vision-provider", "usage is attributed to the provider actually used");
    assert_eq!(usage[0].1, "vision-model");
}

#[tokio::test(start_paused = true)]
async fn an_image_request_with_no_vision_route_fails_before_any_provider_is_called() {
    let text = Script::new("text-provider", vec![finish("would-not-run")]);
    let other = Script::new("text-provider-2", vec![finish("would-not-run")]);
    let routes = Routes {
        main: named(&text, "text-model", 50_000, false),
        fallback: None,
        rescue: None,
        pool: vec![named(&other, "other-model", 50_000, false)],
    };
    let r = run_with(routes, spec(&[]), image_saved(), Arc::default(), Arc::default()).await;
    assert!(matches!(r.ended, Ended::Parked { .. }), "{:?}", r.ended);
    assert!(text.seen().is_empty() && other.seen().is_empty(), "no provider received the image");
    assert_eq!(r.book.usage.lock().unwrap().len(), 0);
}
