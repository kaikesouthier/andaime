//! Every request is booked once, by whoever saw it end.

use crate::compaction::BigHost;
use crate::script::{Answer, Script, dropped_mid_call, finish, lazy, one};
use crate::world::{Book, Host, route, run, run_with, spec};
use andaime_agent::{Ctl, Ended, Journal, Role, Routes, Saved, Session, Spec, ToolHost};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{
    Arrived, Ceiling, EventStream, Lane, LimitedProvider, Limiter, Limits, Provider, ProviderError, UsageSink,
};
use async_trait::async_trait;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[tokio::test(start_paused = true)]
async fn turns_book_under_the_sessions_role_and_summaries_apart() {
    // As in the compaction above: three big reads fill the window, the summary, then finish.
    let mut answers: Vec<Answer> =
        (0..3).map(|i| one(&format!("c{i}"), "read", json!({"path": format!("f{i}")}))).collect();
    answers.push(Answer::Stream(vec![
        Ok(StreamEvent::TextDelta { text: "Goal: tests. Done: read f0-f2.".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Stop }),
    ]));
    answers.push(finish("c9"));
    let p = Script::new("driftwood", answers);
    let book = Arc::new(Book::default());
    let session = Session::new(
        Spec { role: Role::Researcher, ..spec(&[]) },
        Routes { main: route(&p, "qwen", 8000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(BigHost) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("task"),
    );
    let (_tx, mut rx) = mpsc::channel(1);
    assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
    assert_eq!(book.checkpoints.lock().unwrap().len(), 1);
    let (research, summary) = (UsageRole::Research, UsageRole::Summary);
    assert_eq!(*book.roles.lock().unwrap(), [research, research, research, summary, research]);
}

/// Books the role of each attempt a limiter hands it.
#[derive(Default)]
struct RoleSink(Mutex<Vec<UsageRole>>);

impl UsageSink for RoleSink {
    fn book(&self, role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {
        self.0.lock().unwrap().push(role);
    }
}

#[tokio::test(start_paused = true)]
async fn attempts_the_limiter_retries_book_under_the_sessions_role() {
    // A stream cut before any output, which the limiter retries: the session never sees it.
    let p = Script::new("driftwood", vec![Answer::Stream(Vec::new()), finish("c1")]);
    let sink = Arc::new(RoleSink::default());
    let limiter = Limiter::new("bulk", Limits::default()).unwrap();
    let limited = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, limiter, Lane::Bulk, 3)
        .with_usage_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
    let mut main = route(&p, "qwen", 50_000);
    main.provider = Arc::new(limited);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let spec = Spec { role: Role::Planner, ..spec(&[]) };
    let r = run_with(routes, spec, Saved::new("plan"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(p.seen().len(), 2);
    assert_eq!(*sink.0.lock().unwrap(), [UsageRole::Plan], "the retried attempt");
    assert_eq!(*r.book.roles.lock().unwrap(), [UsageRole::Plan], "the attempt the session saw");
}

#[tokio::test(start_paused = true)]
async fn every_request_is_booked_even_when_its_usage_never_came() {
    let p = Script::new(
        "driftwood",
        vec![
            // Refused before the stream: the provider layer books it, not the session.
            Answer::Refuse(ProviderError::Status { status: 502, message: "Bad gateway".into(), retry_after: None }),
            dropped_mid_call(),
            lazy(),
            finish("c1"),
        ],
    );
    let r = run(&p).await;
    assert_eq!(r.ended, Ended::Finished);
    let booked: Vec<Usage> = r.book.usage.lock().unwrap().iter().map(|(_, _, u)| *u).collect();
    assert_eq!(booked.len(), 3, "{booked:?}");
    let seen = p.seen();
    // The dropped call: the whole prompt, uncached, and a whole answer, since the server may have
    // gone on writing it.
    let dropped = Ceiling::of(&seen[1]);
    assert_eq!(booked[0], dropped.most(), "{:?}", booked[0]);
    assert_eq!((booked[0].output_tokens, booked[0].cache_read_tokens), (1000, 0));
    assert!(booked[0].input_tokens > dropped.prompt_tokens() / 2 && dropped.prompt_tokens() > 1000);
    // The lazy text finished: the whole prompt, and each of its 25 bytes as a token.
    let lazy = Ceiling::of(&seen[2]).unreported(Arrived { bytes: 25, calls: 0, finished: true });
    assert_eq!(booked[1], lazy);
    assert!(lazy.output_tokens >= 25);
    assert_eq!(booked[2], Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() }, "reported usage wins");
}

#[tokio::test(start_paused = true)]
async fn an_abort_mid_request_books_the_most_the_request_can_cost() {
    let p = Script::new("driftwood", vec![Answer::Hang]);
    let book = Arc::new(Book::default());
    let session = Session::new(
        spec(&[]),
        Routes { main: route(&p, "qwen", 50_000), fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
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
    assert_eq!(p.seen().len(), 1, "the request is out");
    abort.cancel();
    assert_eq!(task.await.unwrap(), Ended::Stopped);
    let booked = book.usage.lock().unwrap().clone();
    assert_eq!(booked.len(), 1);
    let (provider, model, usage) = &booked[0];
    assert_eq!((provider.as_str(), model.as_str(), usage.output_tokens), ("driftwood", "qwen", 1000));
    assert!(usage.input_tokens > 0);
}

/// Books what a limiter hands it, with the role.
#[derive(Default)]
struct UsageBook(Mutex<Vec<(UsageRole, Usage)>>);

impl UsageSink for UsageBook {
    fn book(&self, role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, usage: &Usage) {
        self.0.lock().unwrap().push((role, *usage));
    }
}

/// Runs a session on `answers` behind a limiter whose failed and dropped attempts go to a sink,
/// aborts it once `sent` requests went out and everything settled, and returns what the sink and
/// the journal booked, and the requests.
async fn abort_after(
    answers: Vec<Answer>,
    sent: usize,
) -> (Vec<(UsageRole, Usage)>, Vec<(UsageRole, Usage)>, Vec<ChatRequest>) {
    let p = Script::new("driftwood", answers);
    let sink = Arc::new(UsageBook::default());
    let limiter = Limiter::new("bulk", Limits::default()).unwrap();
    let limited = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, limiter, Lane::Bulk, 3)
        .with_usage_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
    let mut main = route(&p, "qwen", 50_000);
    main.provider = Arc::new(limited);
    let book = Arc::new(Book::default());
    let session = Session::new(
        Spec { role: Role::Planner, ..spec(&[]) },
        Routes { main, fallback: None, rescue: None, pool: Vec::new() },
        Arc::new(Host::default()) as Arc<dyn ToolHost>,
        Arc::clone(&book) as Arc<dyn Journal>,
        Saved::new("plan"),
    );
    let ctl = Ctl::default();
    let abort = ctl.abort.clone();
    let task = tokio::spawn(async move {
        let (_tx, mut rx) = mpsc::channel(1);
        session.run(&mut rx, &ctl).await
    });
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(p.seen().len(), sent, "the requests that went out before the abort");
    abort.cancel();
    assert_eq!(task.await.unwrap(), Ended::Stopped);
    let journal =
        book.roles.lock().unwrap().iter().copied().zip(book.usage.lock().unwrap().iter().map(|u| u.2)).collect();
    let sink = sink.0.lock().unwrap().clone();
    (sink, journal, p.seen())
}

#[tokio::test(start_paused = true)]
async fn an_abort_while_the_request_is_out_books_it_once_in_the_provider_layer() {
    let (sink, journal, seen) = abort_after(vec![Answer::Stall], 1).await;
    assert_eq!(sink, [(UsageRole::Plan, Ceiling::of(&seen[0]).most())], "the most it can cost");
    assert!(journal.is_empty(), "the session never saw it: it books nothing");
}

#[tokio::test(start_paused = true)]
async fn an_abort_mid_answer_books_what_arrived_once_in_the_session() {
    let partial = Answer::Partial(vec![Ok(StreamEvent::TextDelta { text: "Let me look at".into() })]);
    let (sink, journal, seen) = abort_after(vec![partial], 1).await;
    assert!(sink.is_empty(), "the stream was handed over: the limiter books nothing");
    // Cut short: the server may have gone on to max_tokens.
    assert_eq!(journal, [(UsageRole::Plan, Ceiling::of(&seen[0]).most())]);
}

#[tokio::test(start_paused = true)]
async fn an_abort_between_attempts_books_nothing_more() {
    // A reset with nothing back: the limiter books it at its ceiling and backs off. The abort
    // lands in the backoff, with nothing out: nothing more is booked.
    let reset = Answer::Refuse(ProviderError::Transport("connection reset".into()));
    let (sink, journal, seen) = abort_after(vec![reset], 1).await;
    assert_eq!(sink, [(UsageRole::Plan, Ceiling::of(&seen[0]).most())]);
    assert!(journal.is_empty(), "no phantom booking for a request that never went out again");
}

#[tokio::test(start_paused = true)]
async fn a_429_is_never_billed_and_the_retry_that_answers_is_booked_once() {
    let limited = Answer::Refuse(ProviderError::Status { status: 429, message: "slow down".into(), retry_after: None });
    let p = Script::new("driftwood", vec![limited, finish("c1")]);
    let sink = Arc::new(UsageBook::default());
    let limiter = Limiter::new("bulk", Limits::default()).unwrap();
    let limited = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, limiter, Lane::Bulk, 3)
        .with_usage_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
    let mut main = route(&p, "qwen", 50_000);
    main.provider = Arc::new(limited);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished);
    assert_eq!(p.seen().len(), 2);
    assert!(sink.0.lock().unwrap().is_empty(), "the 429 was refused: not billed");
    let booked: Vec<Usage> = r.book.usage.lock().unwrap().iter().map(|(_, _, u)| *u).collect();
    assert_eq!(booked, [Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() }]);
}

/// Behaves like a key pool: a successful stream names the key that served it on the caller.
struct PoolLike {
    inner: Arc<Script>,
    key: &'static str,
}

#[async_trait]
impl Provider for PoolLike {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn stream(
        &self,
        req: ChatRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<EventStream, ProviderError> {
        let stream = self.inner.stream(req, cancel).await?;
        if let Some(caller) = andaime_provider::caller() {
            caller.set_key("driftwood", Some(self.key));
        }
        Ok(stream)
    }
}

#[tokio::test(start_paused = true)]
async fn a_pool_answers_book_the_key_that_served_them_and_a_legacy_provider_none() {
    for (keyed, expected) in [(Some("k2"), Some("k2")), (None, None)] {
        let script = Script::new("driftwood", vec![finish("c1")]);
        let provider: Arc<dyn Provider> = match keyed {
            Some(key) => Arc::new(PoolLike { inner: Arc::clone(&script), key }),
            None => Arc::clone(&script) as Arc<dyn Provider>,
        };
        let mut main = route(&script, "qwen", 8000);
        main.provider = provider;
        let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
        let book = Arc::new(Book::default());
        let session = Session::new(
            spec(&[]),
            routes,
            Arc::new(Host::default()) as Arc<dyn ToolHost>,
            Arc::clone(&book) as Arc<dyn Journal>,
            Saved::new("task"),
        );
        let (_tx, mut rx) = mpsc::channel(1);
        assert_eq!(session.run(&mut rx, &Ctl::default()).await, Ended::Finished);
        assert_eq!(
            *book.keys.lock().unwrap(),
            [expected.map(str::to_owned)],
            "the journal books under the pool key, and under no key for a legacy provider"
        );
    }
}
