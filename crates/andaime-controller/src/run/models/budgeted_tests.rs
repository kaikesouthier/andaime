//! What a request holds of the budget.

use super::*;
use crate::config::Config;
use crate::run::budget::ManualClock;
use crate::run::models::testkit::{CONFIG, NOON, env};
use andaime_core::{ChatMessage, StreamEvent, ToolSpec, Usage, UsageRole};

type Feed = futures::channel::mpsc::UnboundedSender<Result<StreamEvent, ProviderError>>;

/// A `deepseek` client whose every answer is fed by the test, through the senders it hands
/// out in order.
struct Fed {
    feeds: std::sync::Mutex<Vec<futures::channel::mpsc::UnboundedReceiver<Result<StreamEvent, ProviderError>>>>,
    replays_reasoning: bool,
}

impl Fed {
    fn new(answers: usize) -> (Arc<Self>, Vec<Feed>) {
        Self::with_reasoning(answers, false)
    }

    fn with_reasoning(answers: usize, replays_reasoning: bool) -> (Arc<Self>, Vec<Feed>) {
        let (txs, rxs) = (0..answers).map(|_| futures::channel::mpsc::unbounded()).unzip::<_, _, Vec<_>, Vec<_>>();
        (Arc::new(Self { feeds: std::sync::Mutex::new(rxs.into_iter().rev().collect()), replays_reasoning }), txs)
    }
}

#[async_trait]
impl Provider for Fed {
    fn id(&self) -> &str {
        "deepseek"
    }

    fn sends_reasoning(&self) -> bool {
        self.replays_reasoning
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        let rx = self.feeds.lock().unwrap().pop().expect("an answer for every request");
        Ok(rx.boxed())
    }
}

/// A request that may write 200k tokens: $0.40 at most at `CONFIG`'s prices.
fn big_request() -> ChatRequest {
    ChatRequest {
        model: "deepseek-flash".into(),
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: Some(200_000),
        temperature: None,
        tool_choice: andaime_core::ToolChoice::Auto,
    }
}

#[tokio::test]
async fn a_budgeted_request_holds_the_most_it_can_cost_until_its_stream_ends() {
    let config = Config::parse(CONFIG).unwrap();
    let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
    let (inner, feeds) = Fed::new(3);
    let p = BudgetedProvider { inner, budget: Arc::clone(&budget), max_tokens: 16_000 };
    // $4.70 spent: one more $0.40 request fits under the $5 cap, a second does not.
    budget.record(
        UsageRole::Plan,
        "deepseek",
        "deepseek-flash",
        None,
        &Usage { input_tokens: 4_700_000, ..Usage::default() },
    );
    let mut first = p.stream(big_request(), CancellationToken::new()).await.unwrap();
    let refused = p.stream(big_request(), CancellationToken::new()).await.err().unwrap();
    assert!(matches!(refused, ProviderError::Unavailable(_)), "{refused:?}");
    assert!(!refused.is_retryable());
    // Output alone does not end the request.
    feeds[0].unbounded_send(Ok(StreamEvent::TextDelta { text: "hi".into() })).unwrap();
    assert!(first.next().await.unwrap().is_ok());
    assert!(p.stream(big_request(), CancellationToken::new()).await.is_err(), "still held");
    // Its finish alone does not release the reservation: the stream may still have trailing
    // events or be closing its connection.
    let finish = StreamEvent::Finish { reason: andaime_core::FinishReason::Stop };
    feeds[0].unbounded_send(Ok(finish)).unwrap();
    assert!(first.next().await.unwrap().is_ok());
    assert!(p.stream(big_request(), CancellationToken::new()).await.is_err(), "still held at Finish");
    // The reservation is held until the stream ends (or is dropped).
    drop(feeds);
    assert!(first.next().await.is_none());
    let second = p.stream(big_request(), CancellationToken::new()).await.unwrap();
    // A dropped stream releases it too.
    drop(second);
    let third = p.stream(big_request(), CancellationToken::new()).await.unwrap();
    // At the cap nothing starts, however small.
    budget.record(
        UsageRole::Plan,
        "deepseek",
        "deepseek-flash",
        None,
        &Usage { input_tokens: 300_000, ..Usage::default() },
    );
    drop(third);
    let mut small = big_request();
    small.max_tokens = Some(1);
    let e = p.stream(small, CancellationToken::new()).await.err().unwrap();
    assert_eq!(e.to_string(), "the model is unavailable: the deepseek budget for today is used up");
    drop(first);
}

/// A tool-using request with a 1 MB stored reasoning turn: about 250,000 prompt tokens if the
/// provider passes it back, under a hundred if it does not.
fn reasoning_request() -> ChatRequest {
    ChatRequest {
        model: "deepseek-flash".into(),
        system: String::new(),
        messages: vec![
            ChatMessage::user_text("task"),
            ChatMessage::Assistant {
                reasoning: Some("r".repeat(1_000_000)),
                text: Some("ok".into()),
                tool_calls: Vec::new(),
            },
        ],
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }],
        max_tokens: Some(1),
        temperature: None,
        tool_choice: andaime_core::ToolChoice::Auto,
    }
}

#[tokio::test]
async fn replayed_reasoning_is_reserved_only_when_the_provider_sends_it() {
    let config = Config::parse(CONFIG).unwrap();
    let request = reasoning_request();
    let plain = Ceiling::of(&request).prompt_tokens();
    let replayed = Ceiling::of_for(&request, true).prompt_tokens();
    assert!(replayed > plain + 200_000, "{plain} vs {replayed}");
    for sends in [false, true] {
        let budget = Arc::new(Budget::new(&config, &env(), ManualClock::new(NOON)));
        // $4.90 of the $5.00 cap is spent: $0.10 left. The first request is admitted in either
        // mode, for admission checks only what is spent before its own hold. A second is admitted
        // only when the plain prompt is reserved, not the replayed one (about $0.25).
        budget.record(
            UsageRole::Plan,
            "deepseek",
            "deepseek-flash",
            None,
            &Usage { input_tokens: 4_900_000, ..Usage::default() },
        );
        let (inner, feeds) = Fed::with_reasoning(2, sends);
        let p = BudgetedProvider { inner, budget: Arc::clone(&budget), max_tokens: 16_000 };
        let first = p.stream(request.clone(), CancellationToken::new()).await;
        assert!(first.is_ok(), "the first request fits under the cap before its own hold");
        let second = p.stream(request.clone(), CancellationToken::new()).await;
        assert_eq!(
            second.is_ok(),
            !sends,
            "reasoning is reserved only when the client sends it (sends_reasoning = {sends})"
        );
        drop(second);
        drop(first);
        drop(feeds);
    }
}
