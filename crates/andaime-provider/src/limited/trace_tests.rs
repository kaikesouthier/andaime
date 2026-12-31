//! What is measured of a request, and the line it leaves in the log.

use super::testkit::OneSlot;
use super::tests::{Scripted, collect, fast, limiter, limiter_of, ok_turn, req, status, usage};
use super::*;
use crate::limiter::Limits;
use andaime_core::FinishReason;
use std::sync::Mutex;

/// Sends its first output after `first`, then ends `writing` later with 500 output tokens.
struct Timed {
    first: Duration,
    writing: Duration,
}

#[async_trait]
impl Provider for Timed {
    fn id(&self) -> &str {
        "timed"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        tokio::time::sleep(self.first).await;
        let writing = self.writing;
        let rest = futures::stream::once(async move {
            tokio::time::sleep(writing).await;
            Ok(usage(9000, 500))
        });
        let text = Ok(StreamEvent::TextDelta { text: "hi".into() });
        let finish = Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls });
        Ok(futures::stream::iter([text]).chain(rest).chain(futures::stream::iter([finish])).boxed())
    }
}

#[tokio::test(start_paused = true)]
async fn the_pace_is_measured_from_the_start_and_its_waits_are_not_in_it() {
    let limiter = limiter(Limits { max_rps: 0.1, min_rps: 0.02, ..Limits::default() });
    let timed = Timed { first: Duration::from_secs(2), writing: Duration::from_secs(5) };
    let p = LimitedProvider::new(Arc::new(timed), limiter.clone(), Lane::Bulk, 1);
    assert_eq!(p.pace("m"), None);
    for _ in 0..2 {
        // The second one waits for its start token first.
        collect(&p).await.unwrap();
    }
    assert_eq!(p.pace("m"), Some(Duration::from_secs(12)), "2 s, then 10 s per 1,000 tokens");
    assert_eq!(p.pace("another"), None);
    // The next start is paced from the last one: the load says how long.
    assert_eq!(p.load().start_wait_ms, 3000);
    // A route that says nothing until its timeout is slow, not unmeasured.
    let silent = Scripted::new(vec![Err(ProviderError::IdleTimeout(Duration::from_secs(120)))]);
    let p = LimitedProvider::new(silent, limiter, Lane::Bulk, 1);
    collect(&p).await.unwrap_err();
    assert!(p.pace("m").is_some());
}

/// Keeps the fields of every `model request` line logged while it is the subscriber.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<std::collections::BTreeMap<String, String>>>>);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}").trim_matches('"').to_owned());
    }
}

struct Fields<'a>(&'a mut std::collections::BTreeMap<String, String>);

impl tracing::Subscriber for Lines {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = std::collections::BTreeMap::new();
        event.record(&mut Fields(&mut fields));
        if fields.get("message").is_some_and(|m| m == "model request") {
            self.0.lock().unwrap().push(fields);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

impl Lines {
    /// The lines so far, each as the values of `names`; a field that was not logged is `-`.
    fn take(&self, names: &[&str]) -> Vec<Vec<String>> {
        let lines = std::mem::take(&mut *self.0.lock().unwrap());
        let value = |line: &std::collections::BTreeMap<String, String>, name: &str| {
            line.get(name).cloned().unwrap_or_else(|| "-".to_owned())
        };
        lines.iter().map(|line| names.iter().map(|name| value(line, name)).collect()).collect()
    }
}

#[tokio::test(start_paused = true)]
async fn every_request_logs_one_line_with_its_waits_and_its_tokens() {
    let lines = Lines::default();
    let _logging = tracing::subscriber::set_default(lines.clone());
    // With one subscriber, the first thread to reach a log line decides for all whether it is
    // on. In `cargo test` that may be another test's, which has none; with two, both are asked.
    let _second = tracing::Dispatch::new(Lines::default());
    let limiter = limiter(Limits { max_rps: 0.1, min_rps: 0.02, ..Limits::default() });
    drop(limiter.acquire(Lane::Bulk, 0).await); // the next start waits ten seconds
    let timed = Timed { first: Duration::from_secs(2), writing: Duration::from_secs(5) };
    let p = LimitedProvider::new(Arc::new(timed), limiter, Lane::Bulk, 1).with_key_name("k1");
    let slots = Arc::new(OneSlot::default());
    let source = Arc::clone(&slots) as Arc<dyn SlotSource>;
    let request = crate::on_behalf_of(
        crate::Caller::about("builder-07", "T-012 plan picker"),
        booked_to(UsageRole::Worker, p.stream_with_slot(req(), CancellationToken::new(), Some(source))),
    );
    let free = async {
        tokio::time::sleep(Duration::from_secs(4)).await;
        slots.free.cancel();
    };
    let (stream, ()) = tokio::join!(request, free);
    assert!(lines.take(&["outcome"]).is_empty(), "not finished yet");
    let _: Vec<_> = stream.unwrap().collect().await;
    let who = ["role", "agent", "provider", "key", "model", "attempts", "about", "outcome"];
    let numbers = [
        "slot_wait_ms",
        "limiter_wait_ms",
        "first_token_ms",
        "total_ms",
        "output_tokens",
        "input_tokens",
        "cached_tokens",
    ];
    let all: Vec<&str> = who.into_iter().chain(numbers).collect();
    let logged = lines.take(&all);
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0][..8], ["worker", "builder-07", "timed", "k1", "m", "1", "T-012", "ok"]);
    let number = |at: usize| logged[0][at].parse::<u64>().unwrap();
    assert_eq!((number(8), number(10), number(12), number(13), number(14)), (4000, 2000, 500, 9000, 0));
    assert!((5990..=6010).contains(&number(9)), "the rest of the ten seconds: {logged:?}");
    assert!((16_990..=17_010).contains(&number(11)), "{logged:?}");

    // A request that fails for good, one that is retried, and one its caller dropped: a line each.
    let inner = Scripted::new(vec![Err(status(400, None)), Err(status(503, None)), Ok(ok_turn()), Ok(ok_turn())]);
    let p = LimitedProvider::new(inner, limiter_of("other", fast()), Lane::Bulk, 2);
    collect(&p).await.unwrap_err();
    collect(&p).await.unwrap();
    drop(p.stream(req(), CancellationToken::new()).await.unwrap());
    assert_eq!(
        lines.take(&["agent", "key", "attempts", "outcome"]),
        [
            ["", "default", "1", "HTTP 400: no"],
            ["", "default", "2", "ok"],
            ["", "default", "1", "dropped by the caller"]
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn the_line_tells_what_came_and_how_long_it_was_silent_at_the_end() {
    let lines = Lines::default();
    let _logging = tracing::subscriber::set_default(lines.clone());
    let _second = tracing::Dispatch::new(Lines::default());
    let came = [
        StreamEvent::ReasoningDelta { text: "hmm".into() },
        StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "write".into() },
        StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"a"#.into() },
    ];
    let dies = async {
        tokio::time::sleep(Duration::from_secs(100)).await;
        Err(ProviderError::Incomplete)
    };
    let events = futures::stream::iter(came.map(Ok)).chain(futures::stream::once(dies)).boxed();
    let _: Vec<_> = crate::RequestTrace::new("p", "m").follow(events).collect().await;
    assert_eq!(lines.take(&["thought_bytes", "written_bytes", "silent_ms"]), [["3", "3", "100000"]]);
}
