//! Which route a turn takes, and which ones are left alone for a while.

use crate::half_prompts::given;
use crate::script::{Answer, Script, call, dropped_mid_call, finish, one};
use crate::world::{Book, Host, LoadProv, named, route, route_on, run_with, spec};
use andaime_agent::{
    BadKind, BreakerOutcome, Ctl, Ended, Journal, Priority, Routes, Saved, Scheduler, Session, Ticket, ToolHost,
};
use andaime_core::{StreamEvent, Usage};
use andaime_provider::{Provider, ProviderError};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The same model, three times slower on one provider: that one gets work only when the fast one
/// has no stream left.
#[tokio::test(start_paused = true)]
async fn a_slow_route_only_takes_what_the_fast_one_cannot() {
    for (fast_in_use, expected) in [(3, (0, 1)), (4, (1, 0))] {
        let (slow, fast) = (Script::new("slow", vec![finish("s")]), Script::new("fast", vec![finish("f")]));
        let (slow_load, fast_load) = (LoadProv::new(Arc::clone(&slow), 4), LoadProv::new(Arc::clone(&fast), 4));
        slow_load.pace_ms.store(17_900, Ordering::Relaxed);
        fast_load.pace_ms.store(5900, Ordering::Relaxed);
        fast_load.in_use.store(fast_in_use, Ordering::Relaxed);
        let routes = Routes {
            main: route_on(slow_load, "qwen", 50_000, 4),
            fallback: None,
            rescue: None,
            pool: vec![route_on(fast_load, "qwen", 50_000, 4)],
        };
        let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished);
        assert_eq!((slow.seen().len(), fast.seen().len()), expected, "{fast_in_use} of 4 streams in use");
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_too_large_for_a_small_window_route_uses_the_larger_route() {
    let small = Script::new("small-provider", vec![finish("would-not-run")]);
    let big = Script::new("big-provider", vec![finish("c1")]);
    let routes = Routes {
        main: named(&small, "small-model", 1005, true),
        fallback: None,
        rescue: None,
        pool: vec![named(&big, "big-model", 50_000, true)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("Make the tests pass."), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert!(small.seen().is_empty(), "the request does not fit the small window");
    assert_eq!(big.seen().len(), 1);
    assert_eq!(big.seen()[0].model, "big-model");

    // No route's window fits: the session compacts and parks without sending anything.
    let small2 = Script::new("small-provider", vec![finish("would-not-run")]);
    let big2 = Script::new("big-provider", vec![finish("would-not-run")]);
    let routes = Routes {
        main: named(&small2, "small-model", 1005, true),
        fallback: None,
        rescue: None,
        pool: vec![named(&big2, "big-model", 1005, true)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("Make the tests pass."), Arc::default(), Arc::default()).await;
    assert!(matches!(r.ended, Ended::Parked { .. }), "{:?}", r.ended);
    assert!(small2.seen().is_empty() && big2.seen().is_empty());
    let bad = r.book.bad.lock().unwrap();
    assert_eq!(bad[0].0.first(), Some(&BadKind::Overflow), "{:?}", bad[0]);
}

#[tokio::test(start_paused = true)]
async fn what_the_last_prompt_came_to_says_whether_the_next_one_fits() {
    let counted = |came_to: u64| {
        let mut events = call("c1", "read_file", json!({"path": "a.txt"}));
        events[2] =
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: came_to, output_tokens: 10, ..Usage::default() } });
        Answer::Stream(events)
    };
    // 30,000 characters are taken for about 7,500 tokens. A table may have twice as many.
    for (came_to, stays) in [(7_500, true), (15_000, false)] {
        let small = Script::new("small-provider", vec![counted(came_to), finish("c2")]);
        let big = Script::new("big-provider", vec![finish("c3")]);
        let routes = Routes {
            main: named(&small, "small-model", 14_000, true),
            fallback: None,
            rescue: None,
            pool: vec![named(&big, "big-model", 90_000, true)],
        };
        // The first turn has to start on the small one.
        let saved = Saved::new("1.2.3\t".repeat(5_000));
        for _ in 0..40 {
            routes.pool[0].breaker.record_outcome(BreakerOutcome::Fault);
        }
        let r = run_with(routes, spec(&["a.txt"]), saved, Arc::default(), Arc::default()).await;
        assert_eq!(r.ended, Ended::Finished);
        assert_eq!((small.seen().len(), big.seen().len()), if stays { (2, 0) } else { (1, 1) }, "{came_to}");
    }
}

/// An answer that leaves stored reasoning of `bytes` characters in the conversation.
fn thinking(bytes: usize, answer: Answer) -> Answer {
    let Answer::Stream(mut events) = answer else { panic!("a stream") };
    events.insert(0, Ok(StreamEvent::ReasoningDelta { text: "r".repeat(bytes) }));
    Answer::Stream(events)
}

/// A 12,000-character task is taken for 3,039 prompt tokens; usage twice that makes a ratio
/// which would double another route's prompt count if it were shared.
const LONG_TASK: usize = 12_000;
const TAKEN_FOR: u64 = 3_039;
const CAME_TO: u64 = 2 * TAKEN_FOR;

/// A replay route's ratio must not size a non-replay route: the latter does not send the stored
/// reasoning, so its prompt fits a window that the doubled count would reject.
#[tokio::test(start_paused = true)]
async fn a_ratio_learned_on_a_replay_route_does_not_size_a_non_replay_route() {
    let replay = Script::replays(
        "deepseek",
        vec![
            thinking(40_000, given(CAME_TO, one("c1", "read", json!({"path": "a"})))),
            Answer::Refuse(ProviderError::Unavailable("daily budget spent".into())),
        ],
    );
    let plain = Script::new("other-provider", vec![finish("c2")]);
    let routes = Routes {
        main: route(&replay, "deepseek-flash", 50_000),
        fallback: None,
        rescue: None,
        // Its prompt is about 3,054 tokens without the stored reasoning: 5,000 fits it, while
        // the replay route's doubled 6,108 plus the answer would not.
        pool: vec![route(&plain, "qwen", 5_000)],
    };
    let book = Arc::new(Book::default());
    let r =
        run_with(routes, spec(&[]), Saved::new("t".repeat(LONG_TASK)), Arc::clone(&book), Arc::new(Host::default()))
            .await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((replay.seen().len(), plain.seen().len()), (2, 1), "the non-replay route takes over");
    assert!(book.checkpoints.lock().unwrap().is_empty(), "no premature compaction");
    assert!(book.bad.lock().unwrap().is_empty(), "the unavailable route fails over within the turn");
}

/// A non-replay route's ratio must not size a replay route: stored reasoning on the wire makes
/// the replay route's prompt about 13,054 tokens, fitting 20,000 where the doubled count would not.
#[tokio::test(start_paused = true)]
async fn a_ratio_learned_on_a_non_replay_route_does_not_size_a_replay_route() {
    let plain = Script::new(
        "other-provider",
        vec![
            thinking(40_000, given(CAME_TO, one("c1", "read", json!({"path": "a"})))),
            Answer::Refuse(ProviderError::Unavailable("daily budget spent".into())),
        ],
    );
    let replay = Script::replays("deepseek", vec![finish("c2")]);
    let routes = Routes {
        main: route(&plain, "qwen", 50_000),
        fallback: None,
        rescue: None,
        pool: vec![route(&replay, "deepseek-flash", 20_000)],
    };
    let book = Arc::new(Book::default());
    let r =
        run_with(routes, spec(&[]), Saved::new("t".repeat(LONG_TASK)), Arc::clone(&book), Arc::new(Host::default()))
            .await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!((plain.seen().len(), replay.seen().len()), (2, 1), "the replay route takes over");
    assert!(book.checkpoints.lock().unwrap().is_empty(), "no premature compaction");
    assert!(book.bad.lock().unwrap().is_empty(), "the unavailable route fails over within the turn");
}

/// Two sessions ask at once, with a pool route that runs `pool_model`: how many of their requests
/// went to the primary, which runs `model-a`, and to that route.
async fn two_requests_at_once(pool_model: &str) -> (usize, usize) {
    let a = Script::new("provider-a", vec![Answer::Hang, Answer::Hang]);
    let b = Script::new("provider-b", vec![Answer::Hang]);
    let routes = Routes {
        main: named(&a, "model-a", 50_000, true),
        fallback: None,
        rescue: None,
        pool: vec![named(&b, pool_model, 50_000, true)],
    };
    let mut running = Vec::new();
    for asked in 1..=2 {
        let ctl = Ctl::default();
        let abort = ctl.abort.clone();
        let routes = routes.clone();
        let session = tokio::spawn(async move {
            let session = Session::new(
                spec(&[]),
                routes,
                Arc::new(Host::default()) as Arc<dyn ToolHost>,
                Arc::new(Book::default()) as Arc<dyn Journal>,
                Saved::new("task"),
            );
            let (_tx, mut rx) = mpsc::channel(1);
            session.run(&mut rx, &ctl).await
        });
        for _ in 0..100 {
            if a.seen().len() + b.seen().len() == asked {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(a.seen().len() + b.seen().len(), asked);
        running.push((abort, session));
    }
    let went = (a.seen().len(), b.seen().len());
    for (abort, session) in running {
        abort.cancel();
        session.await.unwrap();
    }
    went
}

#[tokio::test(start_paused = true)]
async fn routes_with_the_main_model_split_the_load_and_the_others_wait_for_it_to_be_full() {
    assert_eq!(two_requests_at_once("model-a").await, (1, 1), "the second takes the idle one");
    assert_eq!(two_requests_at_once("model-b").await, (2, 0), "the primary has a free stream");
}

#[tokio::test(start_paused = true)]
async fn a_transient_failure_does_not_pin_a_session_to_a_smaller_pool_route() {
    let bulk = Script::new(
        "driftwood",
        vec![
            Answer::Refuse(ProviderError::Status { status: 503, message: "busy".into(), retry_after: None }),
            finish("c2"),
        ],
    );
    let small = Script::new("openfield", vec![one("c1", "read", json!({"path": "a"}))]);
    let mut pool_route = route(&small, "deepseek", 50_000);
    pool_route.scheduler = Scheduler::new("openfield", 1, Duration::from_secs(60));
    let pool_sched = Arc::clone(&pool_route.scheduler);
    let routes =
        Routes { main: route(&bulk, "qwen-3.8-max", 50_000), fallback: None, rescue: None, pool: vec![pool_route] };
    let host = Arc::new(Host::default());
    let hold = CancellationToken::new();
    *host.hold.lock().unwrap() = Some(hold.clone());
    let task = {
        let host = Arc::clone(&host);
        tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), host))
    };
    for _ in 0..100 {
        if !host.names().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(host.names(), ["read"], "the first turn fails over to the small pool route");
    // While the first turn is held after its tool call, occupy the small route's only stream.
    // A session must not come back to it on the next turn thanks to a stale failure count.
    let worker = Ticket { agent: "builder-02".into(), what: "T-002".into(), priority: Priority::Normal, unblocks: 0 };
    let held = pool_sched.acquire(worker).await;
    hold.cancel();
    let r = task.await.unwrap();
    drop(held);
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(small.seen().len(), 1, "the pool was used only for the transient failure");
    let bulk_seen = bulk.seen();
    assert_eq!(bulk_seen.len(), 2, "the next turn returns to the larger healthy main route");
    assert_eq!(bulk_seen[1].model, "qwen-3.8-max");
}

// ---- routing health, cooldowns, rescue and control priorities -----------------------------------

#[tokio::test(start_paused = true)]
async fn a_failed_route_is_not_reselected_ahead_of_a_busy_healthy_route() {
    let main = Script::new("bulk", vec![dropped_mid_call(), finish("c0")]);
    let pool = Script::new("small", vec![finish("c1")]);
    let mut pool_route = route(&pool, "small-model", 50_000);
    pool_route.scheduler = Scheduler::new("small", 2, Duration::from_secs(60));
    let pool_sched = Arc::clone(&pool_route.scheduler);
    let worker = Ticket { agent: "builder-02".into(), what: "T-002".into(), priority: Priority::Normal, unblocks: 0 };
    let held = pool_sched.acquire(worker).await;
    let routes =
        Routes { main: route(&main, "qwen-3.8-max", 50_000), fallback: None, rescue: None, pool: vec![pool_route] };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    drop(held);
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 1, "the route that just failed is not retried while a healthy route exists");
    assert_eq!(pool.seen().len(), 1, "the healthy pool route is used even while busy");
}

#[tokio::test(start_paused = true)]
async fn a_paused_route_prefers_an_open_breaker_with_a_shorter_probe_wait() {
    let paused_source = Script::new("paused-provider", vec![finish("p1")]);
    let paused = LoadProv::new(Arc::clone(&paused_source), 4);
    paused.paused_ms.store(120_000, Ordering::Relaxed);
    let paused_route = route_on(Arc::clone(&paused) as Arc<dyn Provider>, "paused-model", 50_000, 4);
    let open_source = Script::new("open-provider", vec![finish("c1")]);
    let open_route = route_on(Arc::clone(&open_source) as Arc<dyn Provider>, "open-model", 50_000, 4);
    for _ in 0..10 {
        open_route.breaker.record(true);
    }
    assert!(open_route.breaker.snapshot().open);
    let routes = Routes { main: paused_route, fallback: None, rescue: None, pool: vec![open_route.clone()] };
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(open_source.seen().len(), 1, "the open route is probed after its shorter wait");
    assert_eq!(paused_source.seen().len(), 0, "the longer-paused route is not chosen first");
    assert!(started.elapsed() >= Duration::from_secs(30), "{:?}", started.elapsed());
    assert!(!open_route.breaker.snapshot().open, "a good probe closes the breaker");
}

#[tokio::test(start_paused = true)]
async fn open_breaker_routes_are_skipped_when_a_healthy_route_exists() {
    let open_source = Script::new("open-provider", vec![finish("x")]);
    let open_route = route_on(Arc::clone(&open_source) as Arc<dyn Provider>, "open-model", 50_000, 4);
    for _ in 0..10 {
        open_route.breaker.record(true);
    }
    let healthy = Script::new("healthy-provider", vec![finish("c1")]);
    let routes =
        Routes { main: open_route, fallback: None, rescue: None, pool: vec![route(&healthy, "healthy-model", 50_000)] };
    let started = tokio::time::Instant::now();
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(healthy.seen().len(), 1);
    assert_eq!(open_source.seen().len(), 0);
    assert_eq!(started.elapsed(), Duration::ZERO, "no wait for the open route's probe");
}

#[tokio::test(start_paused = true)]
async fn sticky_is_honored_by_relative_load_not_absolute_count() {
    let a = Script::new("provider-a", vec![one("c1", "read", json!({"path": "a"})), finish("c2")]);
    let b = Script::new("provider-b", vec![finish("b1"), finish("b2")]);
    let load_a = LoadProv::new(Arc::clone(&a), 128);
    let load_b = LoadProv::new(Arc::clone(&b), 128);
    let routes = Routes {
        main: route_on(Arc::clone(&load_a) as Arc<dyn Provider>, "model-a", 50_000, 128),
        fallback: None,
        rescue: None,
        pool: vec![route_on(Arc::clone(&load_b) as Arc<dyn Provider>, "model-b", 50_000, 128)],
    };
    let host = Arc::new(Host::default());
    let hold = CancellationToken::new();
    *host.hold.lock().unwrap() = Some(hold.clone());
    let task = {
        let host = Arc::clone(&host);
        tokio::spawn(run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), host))
    };
    for _ in 0..100 {
        if !host.names().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(host.names(), ["read"]);
    // 10 active of 128 is 7.8 % load, within the stickiness margin of the idle route.
    load_a.in_use.store(10, Ordering::Relaxed);
    hold.cancel();
    let r = task.await.unwrap();
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(a.seen().len(), 2, "the sticky route is kept while its relative load is near the best");
    assert_eq!(b.seen().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn model_limited_cooldown_is_shared_across_sessions_and_sticky_is_not_pinned() {
    let limited = |_| {
        Answer::Refuse(ProviderError::ModelLimited {
            status: Some(429),
            message: "provider_usage_limit_exceeded".into(),
            retry_after: Duration::from_secs(60),
        })
    };
    let p = Script::new("driftwood", vec![limited(()), finish("c1"), finish("c2")]);
    let main = route(&p, "qwen", 50_000);
    let breaker = Arc::clone(&main.breaker);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let first = {
        let routes = routes.clone();
        tokio::spawn(async move {
            run_with(routes, spec(&[]), Saved::new("task one"), Arc::default(), Arc::default()).await
        })
    };
    for _ in 0..200 {
        if p.seen().len() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(p.seen().len(), 1, "the first session hit the model limit");
    let second_started = tokio::time::Instant::now();
    let second = {
        let routes = routes.clone();
        tokio::spawn(async move {
            run_with(routes, spec(&[]), Saved::new("task two"), Arc::default(), Arc::default()).await
        })
    };
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(p.seen().len(), 1, "a second session does not hit the cooling route before the cooldown");
    let a = first.await.unwrap();
    let b = second.await.unwrap();
    assert_eq!((&a.ended, &b.ended), (&Ended::Finished, &Ended::Finished), "{:?} {:?}", a.ended, b.ended);
    assert_eq!(p.seen().len(), 3);
    assert!(second_started.elapsed() >= Duration::from_secs(59), "{:?}", second_started.elapsed());
    let snap = breaker.snapshot();
    assert!(!snap.open && snap.bad == 0, "a model limit is not a provider fault: {snap:?}");
}

#[tokio::test(start_paused = true)]
async fn a_model_limited_outcome_clears_sticky_and_cools_the_route() {
    let main = Script::new(
        "driftwood",
        vec![
            one("c1", "read", json!({"path": "a"})),
            Answer::Stream(vec![Err(ProviderError::ModelLimited {
                status: Some(429),
                message: "provider_usage_limit_exceeded".into(),
                retry_after: Duration::from_secs(20),
            })]),
        ],
    );
    let pool = Script::new("openrouter", vec![finish("c2")]);
    let routes = Routes {
        main: route(&main, "qwen-3.8-max", 50_000),
        fallback: None,
        rescue: None,
        pool: vec![route(&pool, "qwen-floor", 50_000)],
    };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    assert_eq!(main.seen().len(), 2);
    assert_eq!(pool.seen().len(), 1, "after the model limit and cooldown the healthy pool route answers");
}
