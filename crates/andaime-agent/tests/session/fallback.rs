//! A model that is away or over its limit hands the turn on.

use crate::script::{Answer, Script, finish, one};
use crate::world::{assistant_texts, named, route, run, run_with, spec};
use andaime_agent::{BadKind, Ended, Priority, Resolution, Routes, Saved, Scheduler, Ticket};
use andaime_core::{ChatMessage, StreamEvent};
use andaime_provider::ProviderError;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test(start_paused = true)]
async fn a_model_over_its_limit_hands_the_turn_to_the_fallback_model() {
    let main = Script::new(
        "driftwood",
        vec![Answer::Refuse(ProviderError::ModelLimited {
            status: Some(429),
            message: "provider_usage_limit_exceeded".into(),
            retry_after: Duration::from_secs(20),
        })],
    );
    let fallback = Script::new("driftwood", vec![finish("c1")]);
    let routes = Routes {
        main: route(&main, "qwen-3.8", 50_000),
        fallback: Some(route(&fallback, "qwen-4", 50_000)),
        rescue: None,
        pool: Vec::new(),
    };
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(fallback.seen()[0].model, "qwen-4");
    assert!(started.elapsed() < Duration::from_secs(1), "no 20 s wait when a fallback exists");
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Fallback);
}

/// A model limit that names a 5 s wait is waited out on the main model first; the fallback, which
/// may be many times slower, gets the turn only when the main model is limited again, and then
/// every session keeps off the main model for the usual wait.
#[tokio::test(start_paused = true)]
async fn a_short_model_limit_is_waited_out_before_the_fallback_gets_the_turn() {
    let limited = || {
        Answer::Refuse(ProviderError::ModelLimited {
            status: Some(429),
            message: "provider_usage_limit_exceeded".into(),
            retry_after: Duration::from_secs(5),
        })
    };
    let routes = |main: &Arc<Script>, fallback: &Arc<Script>| Routes {
        main: route(main, "qwen-3.8", 50_000),
        fallback: Some(route(fallback, "qwen-4", 50_000)),
        rescue: None,
        pool: Vec::new(),
    };
    let within = |elapsed: Duration| elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(6);

    let (main, fallback) = (Script::new("main", vec![limited(), finish("c1")]), Script::new("spare", Vec::new()));
    let started = tokio::time::Instant::now();
    let r = run_with(routes(&main, &fallback), spec(&[]), Saved::new("t"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((main.seen().len(), fallback.seen().len()), (2, 0), "the main model answers after its short wait");
    assert!(within(started.elapsed()), "{:?}", started.elapsed());

    let (main, fallback) = (Script::new("main", vec![limited(), limited()]), Script::new("spare", vec![finish("c1")]));
    let routes = routes(&main, &fallback);
    let breaker = Arc::clone(&routes.main.breaker);
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("t"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((main.seen().len(), fallback.seen().len()), (2, 1), "limited again: the fallback");
    assert!(within(started.elapsed()), "{:?}", started.elapsed());
    let held = breaker.cooldown_remaining().unwrap();
    assert!(held > Duration::from_secs(19), "5 s was not enough: the others keep off for longer, {held:?}");
}

/// A server that falls silent, or asks to try again inside its stream, is not refusing the
/// request: the next route gets it, the conversation is not compacted, and nothing of the broken
/// answer is stored.
#[tokio::test(start_paused = true)]
async fn a_timeout_or_an_error_without_a_status_goes_to_the_next_route() {
    let retry = || ProviderError::Api { status: None, message: "Upstream error, please retry".into() };
    let silent = || ProviderError::IdleTimeout(Duration::from_secs(120));
    let half = |error| {
        let text = StreamEvent::TextDelta { text: "Half an answer".into() };
        Answer::Stream(vec![Ok(text), Err(error)])
    };
    for (n, broken) in
        [Answer::Refuse(silent()), Answer::Refuse(retry()), half(silent()), half(retry())].into_iter().enumerate()
    {
        let bad = Script::new(&format!("bad-{n}"), vec![broken]);
        let good = Script::new(&format!("good-{n}"), vec![finish("c1")]);
        let routes = Routes {
            main: route(&bad, "qwen", 50_000),
            fallback: None,
            rescue: None,
            pool: vec![route(&good, "qwen", 50_000)],
        };
        let breaker = Arc::clone(&routes.main.breaker);
        // Long enough that a compaction would have something to drop.
        let mut saved = Saved::new("task");
        for i in 0..6u64 {
            saved.messages.push((
                i + 1,
                ChatMessage::Assistant { reasoning: None, text: Some("x".repeat(9000)), tool_calls: Vec::new() },
            ));
        }
        let r = run_with(routes, spec(&[]), saved, Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished, "case {n}: {:?}", r.ended);
        assert_eq!((bad.seen().len(), good.seen().len()), (1, 1), "case {n}: one try each");
        assert_eq!(good.seen()[0].messages, bad.seen()[0].messages, "case {n}: the same conversation");
        assert!(r.book.checkpoints.lock().unwrap().is_empty(), "case {n}: no compaction");
        let bad_turns = r.book.bad.lock().unwrap().len();
        assert_eq!(bad_turns, usize::from(n >= 2), "case {n}: before any output it is not even a bad turn");
        assert!(assistant_texts(&r.book).is_empty(), "case {n}: the broken answer is not kept");
        assert_eq!(breaker.snapshot().bad, 1, "case {n}: the provider's fault, for its breaker");
    }
}

fn spent() -> Answer {
    Answer::Refuse(ProviderError::Unavailable("the deepseek budget for today is used up".into()))
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_model_hands_the_session_to_its_fallback_behind_its_pool() {
    let main = Script::new("deepseek", vec![spent()]);
    let fallback = Script::new("driftwood", vec![one("c1", "read", json!({"path": "a"})), finish("c2")]);
    let mut moved_to = route(&fallback, "qwen", 50_000);
    moved_to.scheduler = Scheduler::new("driftwood", 1, Duration::from_secs(60));
    let pool = Arc::clone(&moved_to.scheduler);
    let routes = Routes {
        main: route(&main, "deepseek-flash", 128_000),
        fallback: Some(moved_to),
        rescue: None,
        pool: Vec::new(),
    };
    // A worker holds the fallback pool's only stream.
    let worker = Ticket { agent: "builder-02".into(), what: "T-002".into(), priority: Priority::Normal, unblocks: 0 };
    let held = pool.acquire(worker).await;
    let task = tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let waiting: Vec<(String, Priority)> = pool.snapshot().waiting.into_iter().map(|w| (w.agent, w.priority)).collect();
    assert_eq!(waiting, [("builder-01".to_owned(), Priority::Improve)], "a moved session waits behind the pool's own");
    drop(held);
    let r = task.await.unwrap();
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(main.seen().len(), 1, "once unavailable, the main model is not asked again");
    assert_eq!(fallback.seen().iter().map(|r| r.model.as_str()).collect::<Vec<_>>(), ["qwen", "qwen"]);
    assert_eq!(*r.book.bad.lock().unwrap(), [(vec![BadKind::Unavailable], Resolution::Fallback)]);
    let booked: Vec<String> = r.book.usage.lock().unwrap().iter().map(|(p, _, _)| p.clone()).collect();
    assert_eq!(booked, ["driftwood", "driftwood"], "the refusal cost nothing");
}

#[tokio::test(start_paused = true)]
async fn without_a_fallback_an_unavailable_model_ends_the_session_at_once() {
    let main = Script::new("deepseek", vec![spent()]);
    let started = tokio::time::Instant::now();
    let r = run(&main).await;
    let Ended::Parked { reason } = &r.ended else { panic!("{:?}", r.ended) };
    assert!(reason.contains("model unavailable"), "{reason}");
    assert_eq!(started.elapsed(), Duration::ZERO, "nothing to wait for");
    assert_eq!(main.seen().len(), 1);
    assert!(r.book.usage.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_capped_fallback_hands_the_turn_back_to_a_healthy_main_route() {
    let main = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::ModelLimited {
                status: Some(429),
                message: "provider_usage_limit_exceeded".into(),
                retry_after: Duration::from_secs(20),
            }),
            finish("c1"),
        ],
    );
    let fallback = Script::new("yuca", vec![spent()]);
    let routes = Routes {
        main: route(&main, "qwen", 50_000),
        fallback: Some(route(&fallback, "deepseek", 50_000)),
        rescue: None,
        pool: Vec::new(),
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 2, "the healthy main route is asked again after the fallback cap");
    assert_eq!(fallback.seen().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_capped_pool_route_does_not_discard_the_healthy_main_route() {
    let main = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::Status { status: 503, message: "busy".into(), retry_after: None }),
            finish("c1"),
        ],
    );
    let paid = Script::new("openrouter", vec![spent()]);
    let routes = Routes {
        main: route(&main, "qwen", 50_000),
        fallback: None,
        rescue: None,
        pool: vec![route(&paid, "qwen-floor", 50_000)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 2);
    assert_eq!(paid.seen().len(), 1, "the capped pool route is left out of later attempts");
}

#[tokio::test(start_paused = true)]
async fn a_retryable_or_unavailable_start_fails_over_to_another_pool_route() {
    for (n, error) in [
        ProviderError::Status { status: 503, message: "busy".into(), retry_after: None },
        ProviderError::Unavailable("the paid budget for today is used up".into()),
    ]
    .into_iter()
    .enumerate()
    {
        let paid = Script::new(&format!("paid-provider-{n}"), vec![Answer::Refuse(error.clone())]);
        let free = Script::new(&format!("free-provider-{n}"), vec![finish("c1")]);
        let routes = Routes {
            main: named(&paid, "paid-model", 50_000, true),
            fallback: None,
            rescue: None,
            pool: vec![named(&free, "free-model", 50_000, true)],
        };
        let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished, "{error:?}");
        assert_eq!(paid.seen().len(), 1);
        assert_eq!(free.seen().len(), 1);
        assert_eq!(free.seen()[0].model, "free-model");
        // The failed start booked nothing in the session; the answer is attributed to the free route.
        let usage = r.book.usage.lock().unwrap();
        assert_eq!(usage.len(), 1, "{error:?}");
        assert_eq!(usage[0].0, format!("free-provider-{n}"));
        assert_eq!(usage[0].1, "free-model");
    }
}

#[tokio::test(start_paused = true)]
async fn rescue_is_tried_when_main_and_fallback_are_unavailable() {
    let main = Script::new("deepseek", vec![spent()]);
    let fallback = Script::new("yuca", vec![spent()]);
    let rescue = Script::new("openrouter", vec![finish("c1")]);
    let routes = Routes {
        main: route(&main, "deepseek-flash", 50_000),
        fallback: Some(route(&fallback, "deepseek-v4", 50_000)),
        rescue: Some(route(&rescue, "glm", 50_000)),
        pool: Vec::new(),
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((main.seen().len(), fallback.seen().len(), rescue.seen().len()), (1, 1, 1));
    assert_eq!(r.book.bad.lock().unwrap()[0].1, Resolution::Rescue);
}
