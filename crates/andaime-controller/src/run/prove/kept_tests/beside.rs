//! What takes long is tried last, and other workers help with it.

use super::*;

/// The outcomes `ids`, each of which took so long on main.
async fn that_take(ids: &[(&str, i64)]) -> Loop {
    let l = works(&ids.iter().map(|(id, _)| *id).collect::<Vec<_>>()).await;
    let store = &l.kit.ctx.store;
    for (id, ms) in ids {
        let last = store.last_telling_run("demo", id).await.unwrap().unwrap().run;
        store.add_proof_run(NewProofRun { ms: *ms, ..last }).await.unwrap();
    }
    l
}

/// The outcomes of these tries in their order, at the other places or in the trial's own checkout.
fn tries(calls: &[String], beside: bool) -> Vec<&str> {
    let of = calls.iter().filter(|c| c.ends_with(".1") && c.contains(".by.") == beside);
    of.filter(|c| !c.contains(".main.")).map(|c| c.rsplit('.').nth(1).unwrap()).collect()
}

/// Waits until what is asked of the workers holds.
async fn until(l: &Loop, calls: &mut Vec<String>, holds: impl Fn(&[String]) -> bool) {
    while !holds(calls) {
        tokio::time::sleep(Duration::from_millis(2)).await;
        calls.extend(l.bench.calls());
    }
}

/// Seen live: one test of the speed took six of the ten minutes. The two outcomes that the change broke would have
/// taken nine seconds and thirty-five, and had no turn.
#[tokio::test]
async fn those_that_take_long_are_tried_last() {
    let _one = ONE.lock().await;
    let l = that_take(&[("A", 70_000), ("B", 5_000), ("C", 60_500), ("D", 9_000), ("E", 50_000)]).await;
    let (main, mut firsts) = (l.main().await, BTreeSet::new());
    for batch in 1..=8 {
        let (told, calls) = l.tried(batch, &main, &["T-1", "T-2"]).await;
        let order = tries(&calls, false);
        assert_eq!((told, order.len()), (None, 5), "{calls:?}");
        assert!(order[..3].iter().all(|id| ["B", "D", "E"].contains(id)), "{order:?}");
        firsts.insert(order[3].to_owned());
    }
    assert_eq!(firsts.len(), 2, "each of the long ones has its turn: {firsts:?}");
}

#[tokio::test]
async fn other_workers_help_with_a_trial_that_takes_long() {
    let _one = ONE.lock().await;
    let ids = ["A", "B", "C", "D", "E", "F"];
    let l = that_take(&ids.map(|id| (id, 100_000))).await;
    let main = l.main().await;
    *l.bench.more.lock().unwrap() = &["w-2", "w-3", "w-4"];

    // Whoever has C is long at it. The others try the rest meanwhile, and C is waited for.
    *l.bench.stuck.lock().unwrap() = ".C.1";
    let trial = l.begin(&l.kit.ctx, 1, &main, &["T-1", "T-2"]);
    let mut calls = Vec::new();
    until(&l, &mut calls, |calls| ids.iter().all(|id| count(calls, &format!(".{id}.1")) == 1)).await;
    assert_eq!(count(&calls, ".checkout"), 3, "two places are worth it: {calls:?}");
    let open = Book::of(&l.kit.ctx).await.unwrap().open;
    assert_eq!(open[&1].beside.iter().map(|at| at.worker.as_str()).collect::<Vec<_>>(), ["w-2", "w-3"]);
    l.bench.goes_on.notify_one();
    assert_eq!(trial.verdict().await, None);
    calls.extend(l.bench.calls());
    // One that hangs is written down when it begins and once more when it goes on.
    let times = |id: &str| count(&calls, &format!(".{id}.1")) - usize::from(id == "C");
    assert!(ids.iter().all(|id| times(id) == 1), "each is tried once: {calls:?}");
    assert!(Book::of(&l.kit.ctx).await.unwrap().open.is_empty());

    // Without a worker that has room, and for the few that are carried, there is only the trial's own checkout.
    *l.bench.stuck.lock().unwrap() = "";
    let seats = ["w-2", "w-3", "w-4"].map(|w| Room::on(0, w, Sort::Beside).unwrap());
    assert_eq!(tries(&l.tried(2, &main, &["T-1"]).await.1, true), [""; 0]);
    drop(seats);
    l.bench.calls();
    assert_eq!(l.begin_as(&l.kit.ctx, 3, &main, &["T-1"], true).verdict().await, None);
    assert_eq!(tries(&l.bench.calls(), true), [""; 0]);
}

/// Another place never blames anybody: its worker may be ill.
#[tokio::test]
async fn what_fails_at_another_place_is_tried_again_in_the_trials_own() {
    let _one = ONE.lock().await;
    let ids = ["A", "B", "C", "D"];
    let l = that_take(&ids.map(|id| (id, 100_000))).await;
    let main = l.main().await;
    (*l.bench.more.lock().unwrap(), *l.bench.ill.lock().unwrap()) = (&["w-2"], "w-2");
    let (_, calls) = l.tried(1, &main, &["T-1", "T-2"]).await;
    let own = tries(&calls, false);
    assert_eq!(BTreeSet::from_iter(own.iter().copied()), BTreeSet::from(ids), "{calls:?}");
    assert_eq!(own.len(), 4, "once each: {calls:?}");

    // What really broke is found, whoever stumbles over it first.
    l.green(&[("C", 1), ("main.C", 3)]);
    for (batch, ill) in [(2, "w-2"), (3, "")] {
        *l.bench.ill.lock().unwrap() = ill;
        let told = l.tried(batch, &main, &["T-1"]).await.0.unwrap();
        assert!(told.contains("**C: "), "{told}");
    }
}

/// A place whose worker leaves gives back what it was at, and one whose product does not build takes nothing.
#[tokio::test]
async fn a_place_that_is_lost_costs_only_its_help() {
    let _one = ONE.lock().await;
    let ids = ["A", "B", "C", "D"];
    let l = that_take(&ids.map(|id| (id, 100_000))).await;
    let main = l.main().await;
    *l.bench.more.lock().unwrap() = &["w-2", "w-3"];
    for (batch, slow, gone) in [(1, "w-2", ""), (2, "", "w-3")] {
        (*l.bench.slow.lock().unwrap(), *l.bench.gone.lock().unwrap()) = (slow, gone);
        let (told, calls) = l.tried(batch, &main, &["T-1", "T-2"]).await;
        assert_eq!(told, None);
        let mut all = [tries(&calls, false), tries(&calls, true)].concat();
        all.sort_unstable();
        assert_eq!(all, ids, "{calls:?}");
    }
}

/// After a restart nobody knows what came of the calls at other places, so new ones are taken.
#[tokio::test]
async fn after_a_restart_the_other_places_are_new() {
    let _one = ONE.lock().await;
    let ids = ["A", "B", "C", "D"];
    let l = that_take(&ids.map(|id| (id, 100_000))).await;
    let main = l.main().await;
    *l.bench.more.lock().unwrap() = &["w-2"];
    let fresh = || RunCtx { shutdown: CancellationToken::new(), ..l.kit.ctx.clone() };
    let beside = async || Book::of(&l.kit.ctx).await.unwrap().open.get(&1).unwrap().beside.clone();
    *l.bench.stuck.lock().unwrap() = ".B.1";
    let mut places = Vec::new();
    for _ in 0..2 {
        let now = fresh();
        let trial = l.begin(&now, 1, &main, &["T-1"]);
        until(&l, &mut Vec::new(), |calls| count(calls, ".B.1") == 1).await;
        places.push(beside().await);
        now.shutdown.cancel();
        assert_eq!(trial.verdict().await, None);
        // After a real restart nobody has a seat.
        while Room::on(0, "w-2", Sort::Beside).is_none() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        l.bench.calls();
    }
    assert!(places.iter().all(|at| at.len() == 1) && places[0] != places[1], "{places:?}");
    *l.bench.stuck.lock().unwrap() = "";
    assert_eq!(l.tried(1, &main, &["T-1"]).await.0, None);
}
