//! A run that ends in the middle of a turn leaves nothing behind.

use super::*;

#[tokio::test(start_paused = true)]
async fn a_run_that_ends_while_it_waits_and_streams_leaves_nothing_behind() {
    let mut config = config(1, 1000.0, 1000);
    // A request may cost $0.40: a reservation left behind would refuse the next.
    config.budget.get_mut("acct").unwrap().cap_dollars_per_day = 0.3;
    let client = Account::new(Some(Duration::from_secs(3600)));
    let hub = hub_of(&config, &client);
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    let of_a: Vec<_> = (0..3).map(|_| spawn_turn(&a, ModelRole::Worker, Priority::Normal)).collect();
    settle().await;
    let of_b = spawn_turn(&b, ModelRole::Worker, Priority::Normal);
    settle().await;
    let pool = hub.schedulers().remove(0);
    assert_eq!((pool.in_use, pool.waiting.len()), (1, 3), "one streams, two of its own and one of b wait");

    a.close();
    for turn in of_a {
        assert!(matches!(turn.await.unwrap(), Err(ProviderError::Cancelled)));
    }
    settle().await;
    let used: Vec<_> = hub.shares().into_iter().map(|(_, s)| (s.project, s.in_use, s.waiting)).collect();
    assert_eq!(used, [("b".to_owned(), 1, 0)], "its stream went to the one that waited");
    assert_eq!(client.starts("b"), 1, "and its reservation went back, so the request was admitted");
    let late = turn(&a, ModelRole::Worker, Priority::Normal).await;
    assert!(matches!(late, Err(ProviderError::Cancelled)), "a run that ended asks for nothing more");

    // Dropped, as a run that failed to start is: the same.
    drop(b);
    of_b.abort();
    let _ = of_b.await;
    settle().await;
    assert_unused(&hub);
}

#[tokio::test(start_paused = true)]
async fn a_run_that_ends_while_it_waits_for_a_start_leaves_the_line() {
    let config = config(4, 0.25, 1);
    let hub = hub_of(&config, &Account::new(Some(Duration::from_millis(10))));
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    turn(&a, ModelRole::Worker, Priority::Normal).await.unwrap();
    let of_a: Vec<_> = (0..3).map(|_| spawn_turn(&a, ModelRole::Worker, Priority::Normal)).collect();
    settle().await;
    let of_b = spawn_turn(&b, ModelRole::Worker, Priority::Normal);
    settle().await;
    assert_eq!(hub.limiters()[0].snapshot().queued_bulk, 4);
    a.close();
    for turn in of_a {
        assert!(matches!(turn.await.unwrap(), Err(ProviderError::Cancelled)));
    }
    settle().await;
    assert_eq!(hub.limiters()[0].snapshot().queued_bulk, 1);
    of_b.await.unwrap().unwrap();
    settle().await;
    assert_unused(&hub);
}

/// Its session never sees such an attempt, so the provider layer books it: on the project's share.
#[tokio::test(start_paused = true)]
async fn an_attempt_dropped_while_it_is_out_counts_for_its_project() {
    let config = config(4, 1000.0, 1000);
    let (hub, mut booked) = booked_hub_of(&config, &Account::new(None));
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    let of_a = spawn_turn(&a, ModelRole::Worker, Priority::Normal);
    let of_b = spawn_turn(&b, ModelRole::Worker, Priority::Normal);
    settle().await;
    of_a.abort();
    let _ = of_a.await;
    b.close();
    assert!(matches!(of_b.await.unwrap(), Err(ProviderError::Cancelled)));
    let used: Vec<_> = booked.by_project().into_iter().map(|(project, requests, _)| (project, requests)).collect();
    assert_eq!(used, [("a".to_owned(), 1), ("b".to_owned(), 1)]);
    settle().await;
    assert_unused(&hub);
}
