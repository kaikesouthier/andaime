//! Every request that was sent is booked once.

use super::*;
use crate::ceiling::{Arrived, Ceiling};
use crate::limited::LimitedProvider;
use crate::limited::tests::{Scripted, collect, fast, limiter, ok_turn, req, status, usage};
use crate::limiter::{Lane, Limits};
use crate::{EventStream, Provider, ProviderError};
use andaime_core::ChatRequest;
use async_trait::async_trait;
use futures::StreamExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

type BookedRow = (UsageRole, String, String, Option<String>, Usage);

/// Books what the limiter hands it.
#[derive(Default)]
struct Booked(Mutex<Vec<BookedRow>>);

impl UsageSink for Booked {
    fn book(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.0.lock().unwrap().push((role, provider.to_owned(), model.to_owned(), key.map(str::to_owned), *usage));
    }
}

impl Booked {
    fn usages(&self) -> Vec<Usage> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p, m, _, u)| {
                assert_eq!((p.as_str(), m.as_str()), ("scripted", "m"));
                *u
            })
            .collect()
    }

    fn roles(&self) -> Vec<UsageRole> {
        self.0.lock().unwrap().iter().map(|(role, ..)| *role).collect()
    }

    fn keys(&self) -> Vec<Option<String>> {
        self.0.lock().unwrap().iter().map(|(_, _, _, key, _)| key.clone()).collect()
    }
}

fn booking(p: LimitedProvider) -> (LimitedProvider, Arc<Booked>) {
    let booked = Arc::new(Booked::default());
    (p.with_usage_sink(Arc::clone(&booked) as Arc<dyn UsageSink>), booked)
}

#[tokio::test(start_paused = true)]
async fn failed_attempts_book_what_they_were_billed() {
    let inner = Scripted::new(vec![
        // Billed, and reported: booked as reported.
        Ok(vec![Ok(usage(90, 10)), Err(ProviderError::EmptyReply)]),
        // Refused: an error status, before the stream or inside it; no connection. Not billed.
        Err(status(503, None)),
        Ok(vec![Err(ProviderError::Api { status: Some(429), message: "busy".into() })]),
        Err(ProviderError::Connect("refused".into())),
        // Started, then cut before any output, with no usage: the ceiling, whole answer.
        Ok(Vec::new()),
        // A server error inside the stream: it may have run.
        Ok(vec![Err(ProviderError::Api { status: Some(500), message: "overloaded".into() })]),
        // Sent, and no answer: it may be running on the server.
        Err(ProviderError::Transport("reset".into())),
        // Done, and said nothing, and reported nothing: the ceiling's prompt and an end.
        Ok(vec![Err(ProviderError::EmptyReply)]),
        // The caller's attempt: the caller books it.
        Ok(ok_turn()),
    ]);
    let (p, booked) = booking(LimitedProvider::new(inner.clone(), limiter(fast()), Lane::Bulk, 9));
    assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
    assert_eq!(inner.calls(), 9);
    let ceiling = Ceiling::of(&req());
    let reported = Usage { input_tokens: 90, output_tokens: 10, ..Usage::default() };
    let empty = ceiling.unreported(Arrived { finished: true, ..Arrived::default() });
    assert_eq!(booked.usages(), [reported, ceiling.most(), ceiling.most(), ceiling.most(), empty]);
    assert_eq!(ceiling.most().output_tokens, 100, "the request's max_tokens");

    // The last attempt, returned to the caller as the error, is booked too.
    let inner = Scripted::new(vec![Ok(Vec::new())]);
    let (p, booked) = booking(LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 1));
    assert_eq!(collect(&p).await.unwrap_err(), ProviderError::Incomplete);
    assert_eq!(booked.usages(), [ceiling.most()]);
}

/// Sends nothing until its gate opens: a request out on the wire, waiting for its answer.
struct Slow {
    gate: CancellationToken,
    calls: Mutex<u32>,
}

#[async_trait]
impl Provider for Slow {
    fn id(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, _req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        *self.calls.lock().unwrap() += 1;
        tokio::select! {
            () = cancel.cancelled() => Err(ProviderError::Cancelled),
            () = self.gate.cancelled() => Ok(futures::stream::iter(ok_turn()).boxed()),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_dropped_while_out_is_booked_once_at_its_ceiling() {
    let slow = Arc::new(Slow { gate: CancellationToken::new(), calls: Mutex::new(0) });
    let (p, booked) = booking(LimitedProvider::new(slow.clone(), limiter(fast()), Lane::Bulk, 3));
    let mut out = Box::pin(booked_to(UsageRole::Audit, p.stream(req(), CancellationToken::new())));
    assert!(tokio::time::timeout(Duration::from_secs(5), out.as_mut()).await.is_err());
    assert_eq!(*slow.calls.lock().unwrap(), 1, "the request is out");
    assert!(booked.usages().is_empty());
    drop(out);
    assert_eq!(booked.usages(), [Ceiling::of(&req()).most()]);
    assert_eq!(booked.roles(), [UsageRole::Audit], "to the scope that sent it");

    // Cancelled instead of dropped: the same, once.
    let (p, booked) = booking(LimitedProvider::new(slow.clone(), limiter(fast()), Lane::Bulk, 3));
    let cancel = CancellationToken::new();
    let mut out = Box::pin(p.stream(req(), cancel.clone()));
    assert!(tokio::time::timeout(Duration::from_secs(5), out.as_mut()).await.is_err());
    cancel.cancel();
    assert_eq!(out.await.err(), Some(ProviderError::Cancelled));
    assert_eq!(booked.usages(), [Ceiling::of(&req()).most()]);
    assert_eq!(*slow.calls.lock().unwrap(), 2, "a cancelled request is not retried");

    // Answered: the stream is the caller's to book; dropping it books nothing here.
    let (p, booked) = booking(LimitedProvider::new(slow.clone(), limiter(fast()), Lane::Bulk, 3));
    slow.gate.cancel();
    let stream = p.stream(req(), CancellationToken::new()).await.unwrap();
    drop(stream);
    assert!(booked.usages().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_request_dropped_with_nothing_out_books_nothing_more() {
    // Waiting for a permit: nothing was sent.
    let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
    let held = limiter.acquire(Lane::Control, 0).await;
    let inner = Scripted::new(Vec::new());
    let (p, booked) = booking(LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3));
    let mut waiting = Box::pin(p.stream(req(), CancellationToken::new()));
    assert!(tokio::time::timeout(Duration::from_secs(5), waiting.as_mut()).await.is_err());
    drop(waiting);
    drop(held);
    assert_eq!(inner.calls(), 0);
    assert!(booked.usages().is_empty());

    // Waiting between attempts: the failed one is booked once, when it failed.
    let cut = Ok(vec![Err(ProviderError::Transport("reset".into()))]);
    let inner = Scripted::new(vec![cut]);
    let (p, booked) = booking(LimitedProvider::new(inner.clone(), limiter, Lane::Bulk, 3));
    let mut retrying = Box::pin(p.stream(req(), CancellationToken::new()));
    assert!(tokio::time::timeout(Duration::from_millis(1), retrying.as_mut()).await.is_err());
    assert_eq!(inner.calls(), 1);
    drop(retrying);
    assert_eq!(booked.usages(), [Ceiling::of(&req()).most()]);
}

#[tokio::test(start_paused = true)]
async fn failed_attempts_are_booked_to_the_scope_that_started_them() {
    let inner = Scripted::new(vec![Ok(Vec::new()), Ok(ok_turn()), Ok(Vec::new()), Ok(ok_turn())]);
    let booked = Arc::new(Booked::default());
    let p = LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 2)
        .with_usage_sink(Arc::clone(&booked) as Arc<dyn UsageSink>);
    assert!(booked_to(UsageRole::Watchdog, collect(&p)).await.is_ok());
    assert!(collect(&p).await.is_ok(), "outside any scope");
    assert_eq!(booked.roles(), [UsageRole::Watchdog, UsageRole::Unattributed]);
    assert_eq!(booked_role(), UsageRole::Unattributed);
}

#[tokio::test(start_paused = true)]
async fn a_keyed_provider_books_the_selected_key_and_a_legacy_one_none() {
    let inner = Scripted::new(vec![Ok(Vec::new()), Ok(Vec::new()), Ok(Vec::new())]);
    let keyed = LimitedProvider::new(inner.clone(), limiter(fast()), Lane::Bulk, 1).with_key_name("k1");
    let (keyed, booked) = booking(keyed);
    assert!(collect(&keyed).await.is_err());
    assert_eq!(booked.keys(), [Some("k1".to_owned())], "the failed attempt carries its key id");
    let legacy = LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 1);
    let (legacy, booked) = booking(legacy);
    assert!(collect(&legacy).await.is_err());
    assert_eq!(booked.keys(), [None], "a legacy provider carries no key");
}
