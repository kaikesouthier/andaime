//! The day's cap of the paid account, and what counts against it.

use crate::rig::{CONFIG, Events, NOON, Script, deepseek_dollars, models, note_call, run_master};
use andaime_agent::Ended;
use andaime_controller::config::{Config, Env};
use andaime_controller::run::budget::{Budget, Clock, ManualClock};
use andaime_controller::run::models::ProviderModels;
use andaime_controller::run::{ModelRole, Models, SpendState, Unavailable};
use andaime_core::{StreamEvent, Usage, UsageRole};
use andaime_provider::{Provider, ProviderError};
use andaime_store::Store;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

// ---- The cap holds for every request, not only when a session starts ------------------------------

/// A master session that starts under the cap must not keep its DeepSeek route for every later
/// turn (it spent $20 against the $5 cap here before the fix): at the cap its requests are
/// refused and it goes on on the worker model.
#[tokio::test]
async fn a_session_started_under_the_cap_stops_spending_at_the_cap() {
    let config = Config::parse(CONFIG).unwrap();
    // $2 a turn: 1M output tokens at $2 per million.
    let deepseek = Script::new("deepseek", vec![note_call(Usage { output_tokens: 1_000_000, ..Usage::default() })]);
    let driftwood = Script::new("driftwood", vec![note_call(Usage::default())]);
    let (models, _clock) = models(&config, &[&deepseek, &driftwood]);
    assert_eq!(models.spend_state("deepseek"), SpendState::Normal);

    let ended = run_master(&models, 10).await;
    assert_eq!(ended, Ended::OutOfTurns);
    assert_eq!(models.spend_state("deepseek"), SpendState::Capped);
    let spent = deepseek_dollars(&models);
    // $2, $4, $6: the third turn crosses the $5 cap; nothing after it may go to DeepSeek.
    assert!(
        deepseek.requests() <= 3,
        "{} DeepSeek requests and ${spent:.2} spent against a $5.00 cap; driftwood got {}",
        deepseek.requests(),
        driftwood.requests()
    );
}

// ---- Usage the limiter retries itself is priced --------------------------------------------------

/// `LimitedProvider` retries an empty reply itself (twice). Such a reply carries its usage (the
/// whole prompt was read and is billed), which used to stay inside the limiter: the budget never
/// saw it.
#[tokio::test]
async fn usage_of_empty_replies_retried_by_the_limiter_is_counted() {
    let config = Config::parse(CONFIG).unwrap();
    let empty = || -> Events {
        vec![
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 1_000_000, ..Usage::default() } }),
            Err(ProviderError::EmptyReply),
        ]
    };
    let deepseek =
        Script::new("deepseek", vec![empty(), empty(), note_call(Usage { input_tokens: 10, ..Usage::default() })]);
    let (models, _clock) = models(&config, &[&deepseek]);

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    assert_eq!(deepseek.requests(), 3, "two empty replies, retried inside the limiter, then the answer");
    let spent = deepseek_dollars(&models);
    // Two billed prompts of 1M uncached tokens at $1 per million.
    assert!(spent >= 2.0, "DeepSeek billed 2,000,010 prompt tokens (about $2.00); the budget counted ${spent:.6}");
}

// ---- Usage per role -----------------------------------------------------------------------------

/// Every request is stored under the role that sent it as well, the attempts the limiter retried
/// inside a session included, and a day's rows per role add up to its rows per provider and model.
#[tokio::test]
async fn usage_per_role_adds_up_to_usage_per_provider() {
    let config = Config::parse(CONFIG).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let clock = ManualClock::new(NOON);
    let budget = Budget::load(&config, &Env::default(), store.clone(), clock as Arc<dyn Clock>).await.unwrap();
    let empty = vec![
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 1_000, ..Usage::default() } }),
        Err(ProviderError::EmptyReply),
    ];
    let answer = Usage { input_tokens: 1_200, output_tokens: 30, cache_read_tokens: 1_000, ..Usage::default() };
    let deepseek = Script::new("deepseek", vec![empty, note_call(answer)]);
    let clients = BTreeMap::from([("deepseek".to_owned(), Arc::clone(&deepseek) as Arc<dyn Provider>)]);
    let models = Arc::new(ProviderModels::with_clients(&config, clients, &[], Arc::clone(&budget)).unwrap());

    assert_eq!(run_master(&models, 1).await, Ended::OutOfTurns);
    assert_eq!(deepseek.requests(), 2, "an empty reply, retried inside the limiter, then the answer");
    let turn = Usage { input_tokens: 9_000, output_tokens: 700, cache_read_tokens: 8_000, ..Usage::default() };
    models.usage(UsageRole::Worker, "driftwood", "qwen", None, &turn);
    models.usage(UsageRole::Worker, "driftwood", "qwen", None, &turn);
    models.usage(UsageRole::Summary, "driftwood", "qwen", None, &Usage { input_tokens: 4_000, ..Usage::default() });
    budget.flush().await;

    let by_role = store.usage_by_role_on("2026-12-18").await.unwrap();
    let rows: Vec<(&str, &str, u64, u64)> =
        by_role.iter().map(|r| (r.provider.as_str(), r.role.as_str(), r.requests, r.input)).collect();
    assert_eq!(
        rows,
        [("deepseek", "plan", 2, 2_200), ("driftwood", "summary", 1, 4_000), ("driftwood", "worker", 2, 18_000)],
        "the retried attempt counts for the plan master, whose session started it"
    );
    let totals = store.usage_on("2026-12-18").await.unwrap();
    assert_eq!(totals.len(), 2);
    for total in totals {
        let mine = by_role.iter().filter(|r| r.provider == total.provider && r.model == total.model);
        let sum = mine.fold((0, 0, 0, 0), |(n, i, o, c), r| (n + r.requests, i + r.input, o + r.output, c + r.cached));
        assert_eq!(sum, (total.requests, total.input, total.output, total.cached), "{}", total.provider);
    }
}

// ---- The budget is per account, like the money ------------------------------------------------------

/// Two provider entries on one paid account (the config supports `account` precisely so they
/// share one limiter) used to get separate budgets, or none: spend through the unbudgeted one
/// never reached the cap, and the roles on the budgeted one kept running.
#[tokio::test]
async fn spend_on_a_second_provider_of_the_paid_account_counts_against_its_cap() {
    let text = CONFIG
        .replace(
            "[budget.deepseek]",
            r#"[providers.deepseek-fast]
    base_url = "http://127.0.0.1:9"
    model = "deepseek-flash"
    account = "deepseek"
    lane = "control"
    streams = 4
    context_window = 128000
    max_tokens = 8000
    [providers.deepseek-fast.limits]
    max_rps = 1000
    burst = 100
    [providers.deepseek-fast.prices]
    input_cache_hit = 0.1
    input_cache_miss = 1.0
    output = 2.0

    [budget.deepseek]"#,
        )
        .replace(
            r#"watchdog = { provider = "deepseek", model = "deepseek-flash" }"#,
            r#"watchdog = { provider = "deepseek-fast", model = "deepseek-flash" }"#,
        );
    let config = Config::parse(&text).expect("the config is accepted");
    let ds = Script::new("deepseek", vec![note_call(Usage::default())]);
    let fast = Script::new("deepseek-fast", vec![note_call(Usage::default())]);
    let (models, _clock) = models(&config, &[&ds, &fast]);
    // $6 of watchdog votes on the DeepSeek account.
    models.usage(
        UsageRole::Watchdog,
        "deepseek-fast",
        "deepseek-flash",
        None,
        &Usage { output_tokens: 3_000_000, ..Usage::default() },
    );
    let watchdog = models.routes(ModelRole::Watchdog);
    let overseer = models.routes(ModelRole::Overseer);
    assert!(
        watchdog.is_err() && overseer.is_err(),
        "$6.00 spent on account `deepseek` (cap $5.00), yet the watchdog route is {:?} and the overseer route is {:?}; \
         budget shows ${:.2}",
        watchdog.map(|r| r.main),
        overseer.map(|r| r.main),
        deepseek_dollars(&models)
    );
}

// ---- No worker route on the paid provider ---------------------------------------------------------

/// Validation kept the rescue model and the worker's main model off a budgeted provider, but not
/// the worker's fallback: every worker over its model limit would then spend DeepSeek dollars, on
/// the control provider's 4 streams.
#[test]
fn a_worker_fallback_on_the_paid_provider_is_refused() {
    let text = CONFIG.replace(
        r#"worker = { provider = "driftwood", model = "qwen" }"#,
        r#"worker = { provider = "driftwood", model = "qwen", fallback = { provider = "deepseek", model = "deepseek-flash" } }"#,
    );
    let parsed = Config::parse(&text);
    if let Ok(config) = &parsed {
        let deepseek = Script::new("deepseek", vec![note_call(Usage::default())]);
        let driftwood = Script::new("driftwood", vec![note_call(Usage::default())]);
        let (models, _clock) = models(config, &[&deepseek, &driftwood]);
        let worker = models.routes(ModelRole::Worker).unwrap();
        panic!(
            "accepted: the worker's fallback route is {:?} (pool {})",
            worker.fallback.as_ref().map(|r| (r.provider.id().to_owned(), r.model.clone())),
            worker.fallback.as_ref().map(|r| r.scheduler.pool().to_owned()).unwrap_or_default()
        );
    }
}

// ---- The day only ever rolls forward ---------------------------------------------------------------

/// The day used to roll to any different day, earlier ones included, with the clock read before
/// the lock: a request booked by a thread that read the clock just before midnight, and locked
/// just after another thread rolled to the new day, rolled the account back and wiped the new
/// day's spend (a backwards clock step did the same).
#[test]
fn a_late_booking_from_yesterday_does_not_wipe_today() {
    let config = Config::parse(CONFIG).unwrap();
    let clock = ManualClock::new(NOON + 12 * 3_600_000 + 1_000); // the next day, 00:00:01Z
    let budget = Budget::new(&config, &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>);
    budget.record(
        UsageRole::Plan,
        "deepseek",
        "deepseek-flash",
        None,
        &Usage { output_tokens: 2_000_000, ..Usage::default() },
    ); // $4
    clock.set(NOON + 12 * 3_600_000 - 1); // 23:59:59.999Z the day before: the late booking
    budget.record(UsageRole::Plan, "deepseek", "deepseek-flash", None, &Usage { output_tokens: 5, ..Usage::default() });
    clock.set(NOON + 12 * 3_600_000 + 2_000);
    let spend = budget.spend();
    let today = spend.iter().find(|s| s.provider == "deepseek").unwrap();
    assert!(today.dollars >= 4.0, "{} counted ${:.6}, but $4.00 was spent that day", today.day, today.dollars);
}

// ---- What holds ------------------------------------------------------------------------------------

/// For contrast: a new session after the cap is refused or moved, as designed.
#[test]
fn after_the_cap_new_sessions_are_moved_or_refused() {
    let config = Config::parse(CONFIG).unwrap();
    let deepseek = Script::new("deepseek", vec![note_call(Usage::default())]);
    let driftwood = Script::new("driftwood", vec![note_call(Usage::default())]);
    let (models, clock) = models(&config, &[&deepseek, &driftwood]);
    models.usage(
        UsageRole::Overseer,
        "deepseek",
        "deepseek-flash",
        None,
        &Usage { output_tokens: 2_500_000, ..Usage::default() },
    );
    let over = Unavailable::OverBudget { provider: "deepseek".into() };
    assert_eq!(models.routes(ModelRole::Overseer).unwrap_err(), over);
    assert_eq!(models.routes(ModelRole::Watchdog).unwrap_err(), over);
    assert_eq!(models.routes(ModelRole::Master).unwrap().main.provider.id(), "driftwood");
    clock.advance(Duration::from_secs(12 * 3600));
    assert_eq!(models.routes(ModelRole::Overseer).unwrap().main.provider.id(), "deepseek");
}
