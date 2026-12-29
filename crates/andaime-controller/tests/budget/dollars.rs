//! Every attempt at a fake DeepSeek is booked once, and never low.

use crate::fake::{Answer, Fake, RECORDED, RECORDED_USAGE, loaded, partial, prices, rows, sse};
use crate::rig::{NOON, deepseek_dollars, run_master, run_master_with};
use andaime_agent::Ended;
use andaime_controller::config::Env;
use andaime_controller::run::budget::{Budget, Clock, ManualClock, dollars};
use andaime_controller::run::models::ProviderModels;
use andaime_controller::run::{ModelRole, Models};
use andaime_core::{ChatMessage, ChatRequest, UsageRole};
use andaime_provider::{Arrived, Provider, booked_to};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// One recorded DeepSeek answer books exactly the dollars its usage costs at the configured
/// prices, through the real path: the client's wire parsing, the session's booking, the budget's
/// `spent`, and the store's `usage_daily` and `usage_by_role`, which a restart reads back.
#[tokio::test]
async fn a_recorded_deepseek_answer_books_exactly_what_its_usage_costs() {
    let fake = Fake::start(vec![sse(RECORDED)]).await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    // The real construction: the OpenAI client from the config, behind its limiter and budget.
    let models = Arc::new(ProviderModels::new(&config, &Env::default(), &[], Arc::clone(&budget)).unwrap());

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    budget.flush().await;
    // $0.10, $1.00 and $2.00 per million: 1,000 hits, 3,000 misses and 500 out.
    let expected: f64 = (1000.0 * 0.1 + 3000.0 * 1.0 + 500.0 * 2.0) / 1_000_000.0;
    assert!((expected - 0.0041).abs() < 1e-15);
    assert_eq!(dollars(&prices(&config), &RECORDED_USAGE), expected);
    assert_eq!(deepseek_dollars(&models), expected, "booked once, at its reported usage");
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 1, 4000, 1000, 500)]);
    // A restart prices the stored day the same.
    let again = Budget::load(&config, &Env::default(), store, ManualClock::new(NOON) as Arc<dyn Clock>).await.unwrap();
    assert_eq!(again.spend()[0].dollars, expected);
}

/// Every attempt of one turn, booked once each: a 429 (refused, not billed), a stream that ended
/// before any output (the limiter books its ceiling and retries), one that broke after output
/// (the session books its ceiling: the server may have written up to `max_tokens`), and the
/// answer (booked as reported).
#[tokio::test]
async fn every_attempt_of_a_turn_is_booked_once_and_never_low() {
    let fake = Fake::start(vec![
        Answer::Status(429, "0"),
        sse(": keep-alive\n\n"),
        sse(&partial("Let me plan")),
        sse(RECORDED),
    ])
    .await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    let client = fake.client();
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&client) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    budget.flush().await;
    assert_eq!(client.attempts(), 4);
    let cut_early = client.ceiling(1).most();
    let cut_late = client.ceiling(2).unreported(Arrived { bytes: 11, calls: 0, finished: false });
    assert_eq!(cut_late, client.ceiling(2).most(), "cut short: the whole answer it may have written");
    assert_eq!((cut_early.output_tokens, cut_early.cache_read_tokens), (8000, 0), "max_tokens, all uncached");
    let p = prices(&config);
    let expected = dollars(&p, &cut_early) + dollars(&p, &cut_late) + dollars(&p, &RECORDED_USAGE);
    assert!((deepseek_dollars(&models) - expected).abs() < 1e-12, "{} != {expected}", deepseek_dollars(&models));
    let input = cut_early.input_tokens + cut_late.input_tokens + 4000;
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 3, input, 1000, 8000 + 8000 + 500)]);
}

/// A session aborted while its answer streams books it once, at the most it can cost.
#[tokio::test]
async fn an_answer_aborted_mid_stream_is_booked_once_at_its_ceiling() {
    let mut fake = Fake::start(vec![Answer::Stall(partial("Let me plan"))]).await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    let client = fake.client();
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&client) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());

    let ctl = andaime_agent::Ctl::default();
    let abort = ctl.abort.clone();
    let session = tokio::spawn({
        let models = Arc::clone(&models);
        async move { run_master_with(&models, 5, &ctl).await }
    });
    fake.wait_for(1).await;
    abort.cancel();
    assert_eq!(session.await.unwrap(), Ended::Stopped);
    budget.flush().await;
    let most = client.ceiling(0).most();
    assert_eq!(deepseek_dollars(&models), dollars(&prices(&config), &most));
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 1, most.input_tokens, 0, 8000)]);
}

/// The client always streams. A server that answers with one JSON completion instead (a proxy
/// that drops `stream`) gives the client no events: each attempt is booked at its ceiling, none
/// is dropped.
#[tokio::test]
async fn an_answer_that_does_not_stream_is_booked_at_its_ceiling_each_attempt() {
    let json = r#"{"id":"x","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1,"total_tokens":11}}"#;
    let answers = (0..4).map(|_| Answer::Body("application/json", json.to_owned())).collect();
    let fake = Fake::start(answers).await;
    let config = fake.config();
    let (_dir, store, budget) = loaded(&config).await;
    let client = fake.client();
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&client) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());
    let route = models.routes(ModelRole::Master).unwrap().main;
    let req = ChatRequest {
        model: "deepseek-flash".into(),
        system: "Plan.".into(),
        messages: vec![ChatMessage::user_text("Plan the project.")],
        tools: Vec::new(),
        max_tokens: Some(1000),
        temperature: None,
        tool_choice: andaime_core::ToolChoice::Auto,
    };
    let ended = booked_to(UsageRole::Plan, route.provider.stream(req, CancellationToken::new())).await;
    assert!(ended.is_err(), "no stream: every attempt failed");
    budget.flush().await;
    assert_eq!(client.attempts(), 4, "MAX_ATTEMPTS");
    let most = client.ceiling(0).most();
    assert!((deepseek_dollars(&models) - 4.0 * dollars(&prices(&config), &most)).abs() < 1e-12);
    assert_eq!(rows(&store).await, [("deepseek".into(), "plan".into(), 4, 4 * most.input_tokens, 0, 4 * 1000)]);
}
