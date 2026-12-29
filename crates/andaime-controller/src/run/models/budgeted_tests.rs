//! What a request holds of the budget.

use super::*;
use crate::config::Config;
use crate::run::budget::ManualClock;
use crate::run::models::testkit::{CONFIG, NOON, env};
use andaime_core::{StreamEvent, Usage, UsageRole};

type Feed = futures::channel::mpsc::UnboundedSender<Result<StreamEvent, ProviderError>>;

/// A `deepseek` client whose every answer is fed by the test, through the senders it hands
/// out in order.
struct Fed(std::sync::Mutex<Vec<futures::channel::mpsc::UnboundedReceiver<Result<StreamEvent, ProviderError>>>>);

impl Fed {
    fn new(answers: usize) -> (Arc<Self>, Vec<Feed>) {
        let (txs, rxs) = (0..answers).map(|_| futures::channel::mpsc::unbounded()).unzip::<_, _, Vec<_>, Vec<_>>();
        (Arc::new(Self(std::sync::Mutex::new(rxs.into_iter().rev().collect()))), txs)
    }
}

#[async_trait]
impl Provider for Fed {
    fn id(&self) -> &str {
        "deepseek"
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        let rx = self.0.lock().unwrap().pop().expect("an answer for every request");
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
    budget.record(UsageRole::Plan, "deepseek", "deepseek-flash", &Usage { input_tokens: 300_000, ..Usage::default() });
    drop(third);
    let mut small = big_request();
    small.max_tokens = Some(1);
    let e = p.stream(small, CancellationToken::new()).await.err().unwrap();
    assert_eq!(e.to_string(), "the model is unavailable: the deepseek budget for today is used up");
    drop(first);
}
