//! An older snapshot never overwrites a newer one in the store.

use super::*;

/// Waits until `ready` says so, giving the other tasks their turns.
async fn until(ready: impl Fn() -> bool) {
    let began = Instant::now();
    while !ready() {
        assert!(began.elapsed() < PATIENCE, "it did not come in time");
        tokio::time::sleep(ms(1)).await;
    }
}

/// Starts a save and waits until it has taken its snapshot and stops at `gate`.
async fn held_save(reader: &Arc<Reader>, gate: &SaveGate) -> tokio::task::JoinHandle<()> {
    let reader = Arc::clone(reader);
    let held = tokio::spawn(async move { reader.save().await });
    until(|| gate.waiting() > 0).await;
    held
}

#[tokio::test]
async fn a_refusal_stays_written_when_an_older_save_writes_after_it() {
    let mut world = strict_world(20).await;
    world.read("one", "a.test", "/kept").await.unwrap();
    let gate = world.hold_saves();
    let older = held_save(&world.reader, &gate).await;

    let reader = Arc::clone(&world.reader);
    let url = world.url("a.test", "/busy");
    let refused = tokio::spawn(async move { reader.read(&url, &who("one"), PATIENCE).await });
    until(|| world.of("a.test").stopped.is_some()).await;

    if gate.waiting() == 2 {
        // Without one save at a time, the refusal's save waits beside the older one, with a newer snapshot.
        gate.let_go(1);
        stopped(refused.await.unwrap());
        gate.open();
        older.await.unwrap();
    } else {
        // The refusal's save waits for the older one to finish before it takes its snapshot.
        gate.open();
        older.await.unwrap();
        stopped(refused.await.unwrap());
    }
    world.restart().await;
    let site = world.of("a.test");
    assert!(site.stopped.as_ref().is_some_and(|stop| stop.refused), "the refusal stays written: {site:?}");
    let no = world.read("two", "a.test", "/more").await.unwrap_err();
    assert!(matches!(no, No::Stopped { for_good: true, .. }), "{no:?}");
}

#[tokio::test]
async fn a_release_stays_written_when_an_older_save_writes_after_it() {
    let mut world = world().await;
    stopped(world.read("one", "a.test", "/busy").await);
    stopped(world.read("two", "a.test", "/busy").await);
    let gate = world.hold_saves();
    let older = held_save(&world.reader, &gate).await;

    let reader = Arc::clone(&world.reader);
    let releasing = tokio::spawn(async move { reader.release(Some("a.test"), Some(3)).await });
    until(|| world.of("a.test").stopped.is_none()).await;

    if gate.waiting() == 2 {
        // Without one save at a time, the release's save waits beside the older one, with a newer snapshot.
        gate.let_go(1);
        assert_eq!(releasing.await.unwrap().again, ["a.test"]);
        gate.open();
        older.await.unwrap();
    } else {
        // The release's save waits for the older one to finish before it takes its snapshot.
        gate.open();
        older.await.unwrap();
        assert_eq!(releasing.await.unwrap().again, ["a.test"]);
    }
    world.restart().await;
    let site = world.of("a.test");
    assert_eq!(site.stopped, None, "the release stays written: {site:?}");
    assert!((site.every_secs - 0.6).abs() < 1e-9, "the owner's three seconds");
    world.read("one", "a.test", "/more").await.unwrap();
}
