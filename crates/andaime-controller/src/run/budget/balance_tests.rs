//! A low balance is told once each time it falls.

use super::*;
use crate::run::SpendState;
use crate::run::budget::clock::{Clock, ManualClock};
use crate::run::budget::testkit::NOON;
use andaime_store::Store;
use axum::Router;
use axum::routing::get;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

async fn balance_server(status: axum::http::StatusCode) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let router = Router::new().route(
        "/user/balance",
        get(move |headers: axum::http::HeaderMap| {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let authorized =
                    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer sk-t1-test");
                let status = if authorized { status } else { axum::http::StatusCode::UNAUTHORIZED };
                (status, r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"7.25"}]}"#)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), hits)
}

fn balance_config(base: &str) -> (Config, Env) {
    let cfg = Config::parse(
        r#"
            [providers.deepseek]
            base_url_env = "T1_TEST_DEEPSEEK_URL"
            api_key_env = "T1_TEST_DEEPSEEK_KEY"
            model = "m"
            [providers.deepseek.prices]
            input_cache_hit = 0.1
            input_cache_miss = 1.0
            output = 2.0
            [budget.deepseek]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            balance_url = "/user/balance"
            "#,
    )
    .unwrap();
    let env = Env::new(HashMap::from([
        ("T1_TEST_DEEPSEEK_URL".to_owned(), base.to_owned()),
        ("T1_TEST_DEEPSEEK_KEY".to_owned(), "sk-t1-test".to_owned()),
    ]));
    (cfg, env)
}

#[tokio::test]
async fn the_balance_is_read_once_a_day() {
    let (base, hits) = balance_server(axum::http::StatusCode::OK).await;
    let (cfg, env) = balance_config(&base);
    let clock = ManualClock::new(NOON);
    let b = Budget::new(&cfg, &env, Arc::clone(&clock) as Arc<dyn Clock>);
    assert_eq!(b.balance_checked_at("deepseek"), None);
    b.check_balances().await;
    assert_eq!(b.spend()[0].balance, Some(7.25));
    assert_eq!(b.balance_checked_at("deepseek"), Some(NOON), "when the balance came back");
    assert_eq!(b.balance_checked_at("bulk"), None, "no such budget");
    b.check_balances().await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "at most once a day");
    clock.advance(Duration::from_secs(86_400));
    b.check_balances().await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

/// A balance endpoint answering whatever `usd` holds.
async fn moving_balance(usd: Arc<Mutex<f64>>) -> String {
    let router = Router::new().route(
        "/user/balance",
        get(move || {
            let usd = *usd.lock().unwrap();
            async move {
                format!(r#"{{"is_available":true,"balance_infos":[{{"currency":"USD","total_balance":"{usd:.2}"}}]}}"#)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn a_balance_below_its_floor_is_announced_once_per_fall_and_is_never_spend() {
    let usd = Arc::new(Mutex::new(9.8));
    let (cfg, env) = balance_config(&moving_balance(Arc::clone(&usd)).await);
    assert_eq!(cfg.budget["deepseek"].balance_floor, 15.0, "$15 unless set");
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let clock = ManualClock::new(NOON);
    let b = Budget::load(&cfg, &env, store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
    let alarms = || async {
        b.flush().await;
        store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == BALANCE_EVENT).collect::<Vec<_>>()
    };
    let day = |balance: f64| {
        *usd.lock().unwrap() = balance;
        clock.advance(Duration::from_secs(86_400));
    };

    b.check_balances().await;
    let s = &b.spend()[0];
    assert_eq!((s.balance, s.balance_floor, s.balance_shared), (Some(9.8), Some(15.0), true));
    assert!(s.balance_below_floor());
    let first = alarms().await;
    assert_eq!(first.len(), 1);
    assert_eq!((first[0].level, first[0].link.as_str()), (Level::Warn, "providers"));
    assert_eq!(first[0].title, "the deepseek account's balance is below $15");
    assert!(first[0].detail.contains("$9.80") && first[0].detail.contains("shared"), "{}", first[0].detail);
    // Still below the next day: announced already.
    day(4.0);
    b.check_balances().await;
    assert_eq!(alarms().await.len(), 1);
    // Back above, then below again: a new fall, a new warning.
    day(40.0);
    b.check_balances().await;
    assert!(!b.spend()[0].balance_below_floor());
    day(3.0);
    b.check_balances().await;
    assert_eq!(alarms().await.len(), 2);
    // The balance moved by $37 and fell by $37; Andaime spent nothing.
    assert_eq!(b.spend()[0].dollars, 0.0, "no spend is ever inferred from the balance");
    assert_eq!(b.spend()[0].state, SpendState::Normal);

    // A floor of 0 turns the alarm off.
    let mut off = cfg.clone();
    off.budget.get_mut("deepseek").unwrap().balance_floor = 0.0;
    let b = Budget::new(&off, &env, ManualClock::new(NOON));
    b.check_balances().await;
    let s = &b.spend()[0];
    assert_eq!((s.balance, s.balance_floor), (Some(3.0), None));
    assert!(!s.balance_below_floor());
    let json = serde_json::to_value(s).unwrap();
    assert!(json.get("balance_floor").is_none() && json["balance_shared"] == true, "{json}");
}

#[test]
fn floors_are_shown_in_whole_dollars_when_they_are() {
    assert_eq!(low_balance_title("deepseek", 15.0), "the deepseek account's balance is below $15");
    assert_eq!(whole_dollars(12.5), "12.50");
}

#[tokio::test]
async fn a_failed_balance_check_is_not_fatal() {
    let (base, hits) = balance_server(axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
    let (cfg, env) = balance_config(&base);
    let b = Budget::new(&cfg, &env, ManualClock::new(NOON));
    b.check_balances().await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!((b.spend()[0].balance, b.balance_checked_at("deepseek")), (None, None));
    b.check_balances().await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "a failed check waits for the next day");
    // A budget whose key is unset gets no balance check at all.
    let (cfg, _) = balance_config(&base);
    let no_key = Env::new(HashMap::from([("T1_TEST_DEEPSEEK_URL".to_owned(), base.clone())]));
    let b = Budget::new(&cfg, &no_key, ManualClock::new(NOON));
    b.check_balances().await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(!format!("{b:?}").contains("sk-t1-test"));
}
