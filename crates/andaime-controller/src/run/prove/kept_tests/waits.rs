//! How long a batch waits for its trial, and which trial finds room first.

use super::*;

/// The controller stops in the middle of a trial. The one after it asks for the same calls, and the worker's
/// journal knows the answers. A batch that is over by then leaves nothing behind.
#[tokio::test]
async fn a_trial_goes_on_after_a_restart() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    let fresh = || RunCtx { shutdown: CancellationToken::new(), ..l.kit.ctx.clone() };
    let until = async |end: &str| {
        let mut calls = Vec::new();
        while count(&calls, end) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            calls.extend(l.bench.calls());
        }
        calls
    };
    *l.bench.stuck.lock().unwrap() = ".B.1";
    let before = fresh();
    let trial = l.begin(&before, 1, &main, &["T-1"]);
    let calls = until(".B.1").await;
    before.shutdown.cancel();
    assert_eq!(trial.verdict().await, None);

    *l.bench.stuck.lock().unwrap() = "";
    let after = fresh();
    assert_eq!(l.begin(&after, 1, &main, &["T-1"]).verdict().await, None);
    let again = l.bench.calls();
    assert!(calls.iter().all(|c| again.contains(c)), "{calls:?} {again:?}");
    // Its batch may still be in its checks when the controller restarts once more.
    assert_eq!(l.begin(&fresh(), 1, &main, &["T-1"]).verdict().await, None);
    assert_eq!(l.bench.calls(), [""; 0], "what was tried is not tried again");

    *l.bench.stuck.lock().unwrap() = ".B.1";
    let before = fresh();
    let trial = l.begin(&before, 2, &main, &["T-1"]);
    until(".B.1").await;
    before.shutdown.cancel();
    trial.verdict().await;
    *l.bench.stuck.lock().unwrap() = "";
    assert_eq!(Book::of(&after).await.unwrap().open.len(), 1);
    assert_eq!(l.tried(3, &main, &["T-1"]).await.0, None);
}

/// One call hangs. The batch lands when its time is over, and the trial does not run on without it.
#[tokio::test]
async fn a_batch_waits_a_few_minutes_after_its_checks_and_longer_only_where_something_failed() {
    let _one = ONE.lock().await;
    let l = works(&["A"]).await;
    let main = l.main().await;
    for (batch, green, stuck, waits) in [(1, 3, ".A.1", LEAST), (2, 1, ".A.2", TOTAL)] {
        l.green(&[("A", green)]);
        *l.bench.stuck.lock().unwrap() = stuck;
        let trial = l.begin(&l.kit.ctx, batch, &main, &["T-1"]);
        while count(&l.bench.calls(), stuck) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::time::pause();
        let from = Instant::now();
        assert_eq!(trial.verdict().await, None);
        let waited = from.elapsed();
        tokio::time::resume();
        assert!(waited.abs_diff(waits) < Duration::from_secs(60), "{waited:?} of {waits:?}");
        while !Book::of(&l.kit.ctx).await.unwrap().open.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// What it broke is known, and what else stops is still looked for: it does not land meanwhile because its time is
/// over.
#[tokio::test]
async fn a_change_that_surely_broke_something_is_waited_for_longer() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B"]).await;
    let main = l.main().await;
    l.green(&[("A", 1), ("main.A", 3)]);
    assert!(l.tried(1, &main, &["T-1"]).await.0.is_some(), "so it is tried first from now on");
    *l.bench.stuck.lock().unwrap() = ".B.1";
    let trial = l.begin(&l.kit.ctx, 2, &main, &["T-1"]);
    while count(&l.bench.calls(), ".B.1") == 0 {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(trial.progress.broke.load(Ordering::Relaxed));
    tokio::time::pause();
    let from = Instant::now();
    trial.verdict().await;
    let waited = from.elapsed();
    tokio::time::resume();
    assert!(waited.abs_diff(TOTAL + MORE + GRACE) < Duration::from_secs(60), "{waited:?}");
}

/// All of it was tried on another main. Now the two quickest are, for a minute together, and what fails there counts.
#[tokio::test]
async fn what_is_carried_is_tried_in_short() {
    let _one = ONE.lock().await;
    let l = works(&["A", "B", "C"]).await;
    let (main, store) = (l.main().await, &l.kit.ctx.store);
    for (id, ms) in [("A", 50_000), ("B", 40_000), ("C", 45_000)] {
        let last = store.last_telling_run("demo", id).await.unwrap().unwrap().run;
        store.add_proof_run(NewProofRun { ms, ..last }).await.unwrap();
    }
    let carried = async |batch| {
        l.bench.calls();
        let told = l.begin_as(&l.kit.ctx, batch, &main, &["T-1", "T-2"], true).verdict().await;
        let calls = l.bench.calls();
        (told.is_some(), ["A", "B", "C"].map(|id| count(&calls, &format!(".{id}.1")).min(1)))
    };
    let _long = [Room::on(0, "w-1", Sort::Batch).unwrap(), Room::on(0, "w-1", Sort::Batch).unwrap()];
    assert_eq!(carried(1).await, (false, [0, 1, 1]), "beside a long trial on the same worker");
    l.green(&[("C", 1), ("main.C", 3)]);
    assert_eq!(carried(2).await, (true, [0, 1, 1]));
}

/// Other trials have the only worker: a batch waits for them, but not for ever. One that has too much to do it
/// takes after a minute.
#[tokio::test]
async fn a_batch_waits_a_few_minutes_for_room() {
    let _one = ONE.lock().await;
    let l = works(&["A"]).await;
    let main = l.main().await;
    let begins = async |batch| {
        let trial = l.begin(&l.kit.ctx, batch, &main, &["T-1"]);
        while !trial.progress.no_room.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        trial
    };
    let taken = [Room::on(0, "w-1", Sort::Batch).unwrap(), Room::on(0, "w-1", Sort::Batch).unwrap()];
    let trial = begins(1).await;
    tokio::time::pause();
    let from = Instant::now();
    assert_eq!(trial.verdict().await, None);
    assert!(from.elapsed().abs_diff(LEAST * 2) < Duration::from_secs(60), "{:?}", from.elapsed());
    tokio::time::resume();
    drop(taken);
    assert!(l.bench.calls().is_empty());

    l.green(&[("A", 1), ("main.A", 3)]);
    for (batch, strained) in [(2, false), (3, true)] {
        *l.bench.strained.lock().unwrap() = true;
        let trial = begins(batch).await;
        assert!(l.bench.calls().is_empty());
        *l.bench.strained.lock().unwrap() = strained;
        if strained {
            tokio::time::pause();
            tokio::time::advance(PICKY).await;
            tokio::time::resume();
        }
        assert!(trial.verdict().await.is_some(), "it is tried as soon as there is room");
        l.bench.calls();
    }
}

#[tokio::test]
async fn few_trials_run_at_once_and_two_on_a_worker() {
    let _one = ONE.lock().await;
    let first = Room::on(1, "room-1", Sort::Batch).unwrap();
    let second = Room::on(1, "room-1", Sort::Batch).unwrap();
    assert!(Room::on(1, "room-1", Sort::Batch).is_none());
    let others: Vec<Room> = (3..=AT_ONCE).filter_map(|n| Room::on(1, &format!("room-{n}"), Sort::Batch)).collect();
    assert!(others.len() == AT_ONCE - 2 && Room::on(1, "one-more", Sort::Batch).is_none() && !has_room());
    // What is carried has places of its own.
    let short: Vec<Room> = (1..=9).filter_map(|n| Room::on(1, &format!("room-{n}"), Sort::Carried)).collect();
    assert!(short.len() == SHORT_AT_ONCE && Room::on(1, "room-1", Sort::Carried).is_none());
    drop(first);
    assert!(
        has_room()
            && Room::on(1, "one-more", Sort::Batch).is_some()
            && Room::on(1, "one-more", Sort::Carried).is_none()
    );
    assert!(Room::on(1, "room-1", Sort::Batch).is_some() && Room::on(1, "room-3", Sort::Batch).is_some());
    drop(second);
}

#[tokio::test]
async fn whose_checks_are_over_goes_first_and_then_who_has_the_fewest_trials() {
    let _one = ONE.lock().await;
    let mut taken: Vec<Room> = (0..AT_ONCE).filter_map(|n| Room::on(1, &format!("line-{n}"), Sort::Batch)).collect();
    let waits = |run| {
        let progress = Arc::<Progress>::default();
        (InLine::new(run, Sort::Batch, &progress), progress)
    };
    let free = || vec![(false, "line-a".to_owned()), (false, "line-b".to_owned())];
    let (many, few, awaited, nowhere) = (waits(1), waits(2), waits(1), waits(3));
    for one in [&awaited, &nowhere] {
        one.1.awaited.store(true, Ordering::Relaxed);
    }
    let all = || [&many, &few, &awaited].map(|one| one.0.take(free()));
    assert!(all().iter().all(Option::is_none), "there is no room");
    assert!(nowhere.0.take(Vec::new()).is_none(), "and who can go nowhere keeps nobody from it");

    let mut on = Vec::new();
    for turn in [2, 1, 0] {
        drop(taken.remove(0));
        let mut got = all();
        let (worker, room) = got[turn].take().expect("its turn");
        assert!(got.iter().all(Option::is_none), "only one at a time");
        on.push(worker);
        taken.push(room);
        match turn {
            2 => places().line.retain(|w| w.id != awaited.0.0),
            1 => places().line.retain(|w| w.id != few.0.0),
            _ => {}
        }
    }
    assert_eq!(on, ["line-a", "line-b", "line-a"], "where the fewest trials are");
}
