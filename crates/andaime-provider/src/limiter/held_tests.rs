//! The places of an account are shared by the time they are held.

use super::super::Limiter;
use super::super::tests::limits;
use super::*;
use crate::share::{Share, on_share};
use std::sync::Mutex;
use tokio::time::Instant;

#[test]
fn a_new_project_is_taken_for_like_the_others_and_follows_what_it_does() {
    let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
    let mut held = Held::default();
    assert_eq!(held.worth(Lane::Bulk, "a"), LEAST_SECS, "nothing is known yet");
    held.note(Lane::Bulk, &a, Duration::from_secs(60));
    held.note(Lane::Bulk, &b, Duration::from_secs(20));
    assert_eq!(held.worth(Lane::Bulk, "new"), 40.0);
    assert_eq!(held.worth(Lane::Control, "a"), LEAST_SECS, "the lanes have turns of their own");
    for _ in 0..60 {
        held.note(Lane::Bulk, &a, Duration::from_millis(20));
    }
    assert!((1.0..1.2).contains(&held.worth(Lane::Bulk, "a")), "{held:?}");
}

/// The time in seconds that each of `projects` had a place, of an account that allows four requests at once, within an
/// hour in which all of them always wanted more: name, weight, and how long a request takes.
async fn an_hour(projects: &[(&'static str, f64, u64)]) -> Vec<f64> {
    let limiter = Limiter::new("bulk", limits(4, 100.0)).unwrap();
    let had = Arc::new(Mutex::new(BTreeMap::<&str, f64>::new()));
    let end = Instant::now() + Duration::from_secs(3_600);
    let mut all = tokio::task::JoinSet::new();
    for (name, weight, secs) in projects.iter().copied() {
        for _ in 0..8 {
            let (limiter, had) = (Arc::clone(&limiter), Arc::clone(&had));
            all.spawn(on_share(Share::new(name, weight), async move {
                while Instant::now() < end {
                    let place = limiter.acquire(Lane::Bulk, 10).await;
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    drop(place);
                    *had.lock().unwrap().entry(name).or_default() += secs as f64;
                }
            }));
        }
    }
    all.join_all().await;
    let had = had.lock().unwrap();
    projects.iter().map(|(name, ..)| had.get(name).copied().unwrap_or_default()).collect()
}

#[tokio::test(start_paused = true)]
async fn long_answers_get_a_project_no_more_of_the_places() {
    let had = an_hour(&[("long", 1.0, 60), ("short", 1.0, 12)]).await;
    let part = had[0] / (had[0] + had[1]);
    assert!((0.45..0.55).contains(&part), "half each, not five sixths for the long ones: {had:?}");

    let had = an_hour(&[("long", 4.0, 60), ("short", 4.0, 12), ("small", 2.0, 15)]).await;
    let part = had[2] / had.iter().sum::<f64>();
    assert!((0.17..0.24).contains(&part), "a fifth by its weight: {had:?}");
}

#[tokio::test(start_paused = true)]
async fn a_refused_request_says_nothing_about_how_long_they_take() {
    let limiter = Limiter::new("bulk", limits(4, 100.0)).unwrap();
    let ask = || on_share(Share::new("shop", 1.0), limiter.acquire(Lane::Bulk, 10));
    let place = ask().await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    drop(place);
    let mut refused = ask().await;
    refused.record_tokens(0);
    drop(refused);
    assert_eq!(limiter.lock().held.worth(Lane::Bulk, "shop"), 30.0);
}
