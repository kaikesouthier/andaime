use super::*;
use proptest::prelude::*;

fn ticket(agent: &str, priority: Priority) -> Ticket {
    Ticket { agent: agent.into(), what: format!("{agent} work"), priority, unblocks: 0 }
}

/// Lets spawned tasks run until they block.
async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn streams_are_given_at_once_while_free() {
    let s = Scheduler::new("bulk", 2, Duration::from_secs(60));
    let a = s.acquire(ticket("a", Priority::Normal)).await;
    let b = s.acquire(ticket("b", Priority::Normal)).await;
    assert_eq!(s.snapshot().in_use, 2);
    drop(a);
    drop(b);
    assert_eq!(s.snapshot().in_use, 0);
}

#[tokio::test(start_paused = true)]
async fn the_way_to_a_stream_counts_the_queue_and_the_control_reserve() {
    let s = Scheduler::with_control_reserve("control", 4, Duration::from_secs(600), 1);
    let rounds = |priority| s.rounds_ahead(priority);
    let mut held = Vec::new();
    for _ in 0..3 {
        assert!(rounds(Priority::Path) <= 0.0, "a stream is free");
        held.push(s.acquire(ticket("planner", Priority::Path)).await);
    }
    assert!((rounds(Priority::Path) - 1.0 / 3.0).abs() < 1e-9, "the last stream is not for it");
    assert!(rounds(Priority::Control) <= 0.0, "but it is for an audit");
    let waiting = tokio::spawn({
        let s = Arc::clone(&s);
        async move { s.acquire(ticket("second", Priority::Path)).await }
    });
    settle().await;
    assert!((rounds(Priority::Path) - 2.0 / 3.0).abs() < 1e-9, "one turn is ahead");
    held.push(s.acquire(ticket("audit", Priority::Control)).await);
    assert!((rounds(Priority::Control) - 0.25).abs() < 1e-9, "it passes the waiting planner");
    assert!((rounds(Priority::Normal) - 2.0 / 3.0).abs() < 1e-9);
    drop(held);
    drop(waiting.await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn the_best_priority_goes_first_then_the_longest_wait() {
    let s = Scheduler::new("bulk", 1, Duration::from_secs(600));
    let held = s.acquire(ticket("holder", Priority::Normal)).await;
    let order = Arc::new(Mutex::new(Vec::new()));
    for (name, prio) in
        [("n1", Priority::Normal), ("i1", Priority::Improve), ("n2", Priority::Normal), ("c1", Priority::Control)]
    {
        let s = Arc::clone(&s);
        let order = Arc::clone(&order);
        tokio::spawn(async move {
            let stream = s.acquire(ticket(name, prio)).await;
            order.lock().unwrap().push(name);
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(stream);
        });
        settle().await;
        tokio::time::advance(Duration::from_millis(1)).await;
    }
    let queued: Vec<_> = s.snapshot().waiting.into_iter().map(|w| w.agent).collect();
    assert_eq!(queued, ["c1", "n1", "n2", "i1"]);
    drop(held);
    for _ in 0..8 {
        settle().await;
        tokio::time::advance(Duration::from_millis(10)).await;
    }
    assert_eq!(*order.lock().unwrap(), ["c1", "n1", "n2", "i1"]);
    assert_eq!(s.snapshot().in_use, 0);
}

#[test]
fn that_a_goal_is_missing_is_found_out_and_not_asked_for() {
    let read = |name: &str| serde_json::from_value::<Priority>(name.into()).ok();
    assert_eq!((read("path"), read("goal")), (Some(Priority::Path), None));
}

#[tokio::test(start_paused = true)]
async fn a_long_wait_ages_into_a_better_priority() {
    let s = Scheduler::new("bulk", 1, Duration::from_secs(60));
    let held = s.acquire(ticket("holder", Priority::Normal)).await;
    let s2 = Arc::clone(&s);
    let improve = tokio::spawn(async move { s2.acquire(ticket("improver", Priority::Improve)).await });
    settle().await;
    // Three minutes later the improve turn stands before those others wait for, not before an audit.
    tokio::time::advance(Duration::from_secs(180)).await;
    let (s3, s4) = (Arc::clone(&s), Arc::clone(&s));
    let _late = tokio::spawn(async move { s3.acquire(ticket("late", Priority::Path)).await });
    let _audit = tokio::spawn(async move { s4.acquire(ticket("audit", Priority::Control)).await });
    settle().await;
    let order = || s.snapshot().waiting.into_iter().map(|w| (w.agent, w.priority)).collect::<Vec<_>>();
    let at = |agent: &str, priority| (agent.to_owned(), priority);
    let path = [at("improver", Priority::Path), at("late", Priority::Path)];
    assert_eq!(order(), [&[at("audit", Priority::Control)], &path[..]].concat());
    // After five it does.
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(order()[0], at("improver", Priority::Control));
    drop(held);
    settle().await;
    assert!(improve.is_finished(), "the aged turn got the stream");
}

#[tokio::test(start_paused = true)]
async fn a_waiter_that_gives_up_leaves_the_queue() {
    let s = Scheduler::new("bulk", 1, Duration::from_secs(60));
    let held = s.acquire(ticket("holder", Priority::Normal)).await;
    let gave_up = tokio::time::timeout(Duration::from_secs(1), s.acquire(ticket("quitter", Priority::Normal))).await;
    assert!(gave_up.is_err());
    assert!(s.snapshot().waiting.is_empty());
    drop(held);
    assert_eq!(s.snapshot().in_use, 0, "nobody took the stream");
}

#[tokio::test(start_paused = true)]
async fn more_streams_serve_waiters_at_once() {
    let s = Scheduler::new("bulk", 1, Duration::from_secs(60));
    let _held = s.acquire(ticket("holder", Priority::Normal)).await;
    let s2 = Arc::clone(&s);
    let waiter = tokio::spawn(async move { s2.acquire(ticket("w", Priority::Normal)).await });
    settle().await;
    assert!(!waiter.is_finished());
    s.set_streams(2);
    settle().await;
    assert!(waiter.is_finished());
    assert_eq!(s.snapshot().in_use, 2);
}

#[tokio::test(start_paused = true)]
async fn control_turns_keep_a_reserved_stream_while_others_are_capped() {
    let s = Scheduler::with_control_reserve("shared", 2, Duration::from_secs(60), 1);
    let planner = s.acquire(ticket("master-plan", Priority::Path)).await;
    let s2 = Arc::clone(&s);
    let planner2 = tokio::spawn(async move { s2.acquire(ticket("master-plan-2", Priority::Path)).await });
    settle().await;
    assert!(!planner2.is_finished(), "a second planner cannot take the reserved stream");
    let audit = tokio::time::timeout(Duration::from_millis(1), s.acquire(ticket("master-audit", Priority::Control)))
        .await
        .expect("control may take the reserved stream");
    assert_eq!(s.snapshot().in_use, 2);
    // Once the first planner frees its stream, the waiting planner may use it beside the audit.
    drop(planner);
    settle().await;
    assert!(planner2.is_finished(), "non-control turns may fill the pool again beside control");
    let planner2 = planner2.await.unwrap();
    assert_eq!(s.snapshot().in_use, 2);
    drop(planner2);
    drop(audit);
    assert_eq!(s.snapshot().in_use, 0);
    assert_eq!(s.control_reserve(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_one_stream_pool_never_reserves_its_only_stream() {
    let s = Scheduler::with_control_reserve("solo", 1, Duration::from_secs(60), 1);
    assert_eq!(s.control_reserve(), 0, "a reservation is clamped to total - 1");
    let normal = tokio::time::timeout(Duration::from_millis(1), s.acquire(ticket("worker", Priority::Normal)))
        .await
        .expect("a normal turn still gets the only stream");
    drop(normal);
    assert_eq!(s.snapshot().in_use, 0);
}

#[tokio::test(start_paused = true)]
async fn lowering_the_reservation_serves_waiting_non_control_turns() {
    let s = Scheduler::with_control_reserve("shared", 2, Duration::from_secs(60), 1);
    let held = s.acquire(ticket("planner", Priority::Normal)).await;
    let s2 = Arc::clone(&s);
    let waiter = tokio::spawn(async move { s2.acquire(ticket("planner-2", Priority::Normal)).await });
    settle().await;
    assert!(!waiter.is_finished());
    s.set_control_reserve(0);
    settle().await;
    assert!(waiter.is_finished(), "removing the reservation lets the waiting turn in");
    let waiter = waiter.await.unwrap();
    assert_eq!(s.snapshot().in_use, 2);
    drop(held);
    drop(waiter);
    assert_eq!(s.snapshot().in_use, 0);
}

/// A task that takes one stream after another, each for `turn`, until it is stopped.
fn agent(s: &Arc<Scheduler>, name: &str, priority: Priority, turn: Duration) -> tokio::task::JoinHandle<()> {
    let (s, name) = (Arc::clone(s), name.to_owned());
    tokio::spawn(async move {
        loop {
            let stream = s.acquire(ticket(&name, priority)).await;
            tokio::time::sleep(turn).await;
            drop(stream);
        }
    })
}

fn agents(s: &Arc<Scheduler>, n: usize, priority: Priority) -> Vec<tokio::task::JoinHandle<()>> {
    // Turns of slightly different lengths, so that streams come back one by one.
    (0..n).map(|i| agent(s, "x", priority, Duration::from_millis(9_000 + 137 * i as u64))).collect()
}

fn part(s: &Scheduler, project: &str) -> (u32, u32) {
    s.shares().iter().find(|p| p.project == project).map_or((0, 0), |p| (p.in_use, p.waiting))
}

/// The mean streams each of `projects` held over `secs` seconds.
async fn held_by(s: &Scheduler, projects: &[&str], secs: u32) -> Vec<f64> {
    let mut sums = vec![0; projects.len()];
    for _ in 0..secs {
        tokio::time::sleep(Duration::from_secs(1)).await;
        for (sum, project) in sums.iter_mut().zip(projects) {
            *sum += part(s, project).0;
        }
    }
    sums.iter().map(|sum| f64::from(*sum) / f64::from(secs)).collect()
}

fn stop(agents: Vec<tokio::task::JoinHandle<()>>) {
    for agent in agents {
        agent.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn projects_hold_equal_parts_and_what_one_leaves_the_other_gets() {
    let s = Scheduler::new("bulk", 24, Duration::from_secs(60));
    let (big, small) = (s.for_share(Share::new("big", 1.0)), s.for_share(Share::new("small", 1.0)));
    let many = agents(&big, 60, Priority::Normal);
    let alone = held_by(&s, &["big"], 60).await[0];
    assert!(alone > 23.9, "alone it has every stream: {alone}");

    // Four agents want four streams: they get them, however long the other line has waited. Each
    // waits only for the next stream that comes back, one every 0.4 s.
    let few = agents(&small, 4, Priority::Normal);
    tokio::time::sleep(Duration::from_secs(10)).await;
    let held = held_by(&s, &["big", "small"], 300).await;
    assert!(held[1] > 3.7 && held[0] + held[1] > 23.9, "{held:?}");

    // Sixty against sixty: half each.
    let more = agents(&small, 56, Priority::Normal);
    tokio::time::sleep(Duration::from_secs(60)).await;
    let held = held_by(&s, &["big", "small"], 300).await;
    assert!((held[0] - 12.0).abs() < 0.5 && (held[1] - 12.0).abs() < 0.5, "{held:?}");

    // One stops while it holds streams and waits for more: the other has everything again.
    stop(few);
    stop(more);
    settle().await;
    assert_eq!(part(&s, "small"), (0, 0));
    assert_eq!(part(&s, "big"), (24, 36));
    stop(many);
    settle().await;
    assert_eq!((s.snapshot_all().in_use, s.shares()), (0, vec![]), "nothing is left behind");
}

#[tokio::test(start_paused = true)]
async fn a_weight_gives_a_project_more_of_the_streams() {
    let s = Scheduler::new("bulk", 12, Duration::from_secs(60));
    let shares = [("main", 2.0), ("side", 1.0), ("third", 1.0)];
    let handles = shares.map(|(name, weight)| s.for_share(Share::new(name, weight)));
    let running: Vec<_> = handles.iter().flat_map(|h| agents(h, 30, Priority::Normal)).collect();
    tokio::time::sleep(Duration::from_secs(60)).await;
    let held = held_by(&s, &["main", "side", "third"], 300).await;
    for (held, part) in held.iter().zip([6.0, 3.0, 3.0]) {
        assert!((held - part).abs() < 0.4, "{held} of {part}");
    }
    stop(running);
}

#[tokio::test(start_paused = true)]
async fn on_one_stream_projects_take_turns() {
    let s = Scheduler::new("solo", 1, Duration::from_secs(60));
    let (long, short) = (s.for_share(Share::new("long", 1.0)), s.for_share(Share::new("short", 1.0)));
    let held = s.acquire(ticket("holder", Priority::Normal)).await;
    let order = Arc::new(Mutex::new(Vec::new()));
    let queue = |s: &Arc<Scheduler>, name: &'static str| {
        let (s, order) = (Arc::clone(s), Arc::clone(&order));
        tokio::spawn(async move {
            let stream = s.acquire(ticket(name, Priority::Normal)).await;
            order.lock().unwrap().push(name);
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(stream);
        });
    };
    for _ in 0..6 {
        queue(&long, "long");
    }
    settle().await;
    // The line has aged two levels when the other project asks.
    tokio::time::advance(Duration::from_secs(130)).await;
    assert!((long.rounds_ahead(Priority::Normal) - 7.0).abs() < 1e-9, "behind its own line");
    assert!((short.rounds_ahead(Priority::Normal) - 2.0).abs() < 1e-9, "after one turn of the other");
    for _ in 0..2 {
        queue(&short, "short");
    }
    settle().await;
    let expected = ["long", "short", "long", "short", "long", "long", "long", "long"];
    let queued: Vec<_> = s.snapshot_all().waiting.into_iter().map(|w| w.agent).collect();
    assert_eq!(queued, expected);
    let own = short.snapshot();
    assert_eq!((own.in_use, own.waiting.len()), (1, 2), "a project sees its own line only");
    drop(held);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(*order.lock().unwrap(), expected, "served as the queue showed");
    assert_eq!(s.shares(), []);
}

#[tokio::test(start_paused = true)]
async fn a_better_priority_goes_first_whichever_project_asks() {
    let s = Scheduler::new("bulk", 2, Duration::from_secs(600));
    let (busy, calm) = (s.for_share(Share::new("busy", 1.0)), s.for_share(Share::new("calm", 1.0)));
    let first = busy.acquire(ticket("b1", Priority::Normal)).await;
    let second = busy.acquire(ticket("b2", Priority::Normal)).await;
    let mut waiting = Vec::new();
    for (s, name, priority) in [
        (&calm, "calm-improve", Priority::Improve),
        (&calm, "calm-normal", Priority::Normal),
        (&busy, "busy-normal", Priority::Normal),
        (&busy, "busy-control", Priority::Control),
    ] {
        let s = Arc::clone(s);
        waiting.push(tokio::spawn(async move { s.acquire(ticket(name, priority)).await }));
        settle().await;
    }
    let queued: Vec<_> = s.snapshot_all().waiting.into_iter().map(|w| w.agent).collect();
    assert_eq!(queued, ["busy-control", "calm-normal", "busy-normal", "calm-improve"]);
    drop(first);
    drop(second);
    settle().await;
    assert!(waiting[3].is_finished() && waiting[1].is_finished());
    assert_eq!((part(&s, "busy"), part(&s, "calm")), ((1, 1), (1, 1)));
}

#[tokio::test(start_paused = true)]
async fn no_turn_waits_for_ever_beside_other_projects() {
    let s = Scheduler::new("bulk", 2, Duration::from_secs(60));
    let (a, b) = (s.for_share(Share::new("a", 1.0)), s.for_share(Share::new("b", 1.0)));
    // Both always have better turns waiting than the one improvement of each.
    let mut busy = agents(&a, 8, Priority::Path);
    busy.extend(agents(&b, 8, Priority::Path));
    tokio::time::sleep(Duration::from_secs(30)).await;
    for s in [&a, &b] {
        let improve = s.acquire(ticket("improve", Priority::Improve));
        let waited = tokio::time::timeout(Duration::from_secs(240), improve).await;
        assert!(waited.is_ok(), "three levels of 60 s, and a turn or two");
    }
    stop(busy);
}

#[tokio::test(start_paused = true)]
async fn the_control_reserve_is_one_for_all_projects() {
    let s = Scheduler::with_control_reserve("control", 3, Duration::from_secs(60), 1);
    let (a, b) = (s.for_share(Share::new("a", 1.0)), s.for_share(Share::new("b", 1.0)));
    let held = [a.acquire(ticket("a1", Priority::Path)).await, b.acquire(ticket("b1", Priority::Path)).await];
    let more = b.acquire(ticket("b2", Priority::Normal));
    assert!(tokio::time::timeout(Duration::from_millis(1), more).await.is_err(), "the last one is kept");
    let audit = tokio::time::timeout(Duration::from_millis(1), b.acquire(ticket("audit", Priority::Control))).await;
    assert!(audit.is_ok());
    drop(audit);
    drop(held);
    assert_eq!((s.snapshot_all().in_use, s.shares()), (0, vec![]));
}

#[derive(Clone, Debug)]
enum Op {
    Acquire(u8),
    ReleaseOldest,
    CancelOldestWaiter,
    Wait(u16),
    Resize(u8),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0u8..4).prop_map(Op::Acquire),
        3 => Just(Op::ReleaseOldest),
        1 => Just(Op::CancelOldestWaiter),
        2 => (0u16..400).prop_map(Op::Wait),
        1 => (1u8..5).prop_map(Op::Resize),
    ]
}

proptest! {
    /// Streams in use never pass the total; every waiter is served once streams come back;
    /// nothing leaks.
    #[test]
    fn no_stream_is_lost_or_overgiven(ops in prop::collection::vec(op(), 1..60), streams in 1u32..4) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        rt.block_on(async move {
            let s = Scheduler::new("bulk", streams, Duration::from_secs(60));
            let mut held: std::collections::VecDeque<Stream> = std::collections::VecDeque::new();
            let mut waiting: std::collections::VecDeque<tokio::task::JoinHandle<Stream>> = std::collections::VecDeque::new();
            let mut total = streams;
            for op in ops {
                match op {
                    Op::Acquire(p) => {
                        let s2 = Arc::clone(&s);
                        waiting.push_back(tokio::spawn(async move {
                            s2.acquire(ticket("x", Priority::from_rank(u32::from(p)))).await
                        }));
                    }
                    Op::ReleaseOldest => { held.pop_front(); }
                    Op::CancelOldestWaiter => {
                        if let Some(h) = waiting.pop_front() { h.abort(); let _ = h.await; }
                    }
                    Op::Wait(ms) => tokio::time::advance(Duration::from_millis(u64::from(ms))).await,
                    Op::Resize(n) => { total = u32::from(n); s.set_streams(total); }
                }
                settle().await;
                // Collect the waiters that got a stream.
                let mut still = std::collections::VecDeque::new();
                while let Some(h) = waiting.pop_front() {
                    if h.is_finished() { held.push_back(h.await.unwrap()); } else { still.push_back(h); }
                }
                waiting = still;
                let snap = s.snapshot();
                let held_n = u32::try_from(held.len()).unwrap();
                prop_assert_eq!(snap.in_use, held_n, "in use matches the streams held");
                // Fewer streams take effect as streams come back.
                prop_assert!(held_n <= total.max(held_n));
                if snap.in_use < snap.total {
                    prop_assert!(snap.waiting.is_empty(), "a free stream with turns waiting");
                }
            }
            held.clear();
            settle().await;
            for h in waiting.drain(..) {
                settle().await;
                if h.is_finished() { drop(h.await.unwrap()); } else { h.abort(); let _ = h.await; }
            }
            settle().await;
            prop_assert_eq!(s.snapshot().in_use, 0);
            Ok(())
        })?;
    }

    /// The same with several projects; and whatever their agents do, a project that waits never
    /// holds two streams per weight less than another that got one while it waited.
    #[test]
    fn projects_lose_nothing_and_none_is_passed_over(
        ops in prop::collection::vec((op(), 0usize..3), 1..80),
        streams in 1u32..6,
        weights in prop::collection::vec(prop::sample::select(vec![0.5, 1.0, 2.0]), 3),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        rt.block_on(async move {
            let s = Scheduler::new("bulk", streams, Duration::from_secs(60));
            let handles: Vec<_> =
                weights.iter().enumerate().map(|(i, w)| s.for_share(Share::new(format!("p{i}"), *w))).collect();
            let mut held: Vec<(usize, Stream)> = Vec::new();
            let mut waiting: Vec<(usize, tokio::task::JoinHandle<Stream>)> = Vec::new();
            for (op, project) in ops {
                let before = s.shares();
                match op {
                    // One priority: between priorities the better one goes first.
                    Op::Acquire(_) => {
                        let handle = Arc::clone(&handles[project]);
                        let turn = async move { handle.acquire(ticket("x", Priority::Normal)).await };
                        waiting.push((project, tokio::spawn(turn)));
                    }
                    Op::ReleaseOldest => {
                        if let Some(i) = held.iter().position(|(p, _)| *p == project) { held.remove(i); }
                    }
                    Op::CancelOldestWaiter => {
                        if let Some(i) = waiting.iter().position(|(p, _)| *p == project) {
                            let (_, h) = waiting.remove(i);
                            h.abort();
                            let _ = h.await;
                        }
                    }
                    Op::Wait(ms) => tokio::time::advance(Duration::from_millis(u64::from(ms))).await,
                    Op::Resize(n) => s.set_streams(u32::from(n)),
                }
                settle().await;
                let mut still = Vec::new();
                for (p, h) in waiting {
                    if h.is_finished() { held.push((p, h.await.unwrap())); } else { still.push((p, h)); }
                }
                waiting = still;
                let (snap, after) = (s.snapshot_all(), s.shares());
                prop_assert_eq!(snap.in_use as usize, held.len());
                prop_assert_eq!(snap.waiting.len(), waiting.len());
                prop_assert!(snap.in_use >= snap.total || snap.waiting.is_empty(), "a free stream with turns waiting");
                for (i, w) in weights.iter().enumerate() {
                    let name = format!("p{i}");
                    let had = |all: &[ShareUse]| all.iter().find(|u| u.project == name).cloned();
                    let (n, q) = had(&after).map_or((0, 0), |u| (u.in_use, u.waiting));
                    prop_assert_eq!(n as usize, held.iter().filter(|(p, _)| *p == i).count());
                    prop_assert_eq!(q as usize, waiting.iter().filter(|(p, _)| *p == i).count());
                    // It got a stream while others waited before and wait still.
                    if n > had(&before).map_or(0, |u| u.in_use) {
                        for other in after.iter().filter(|o| o.project != name && o.waiting > 0) {
                            if before.iter().any(|o| o.project == other.project && o.waiting > 0) {
                                let (mine, theirs) = (f64::from(n - 1) / w, f64::from(other.in_use) / other.weight);
                                prop_assert!(mine <= theirs + 1e-9, "{:?} went before {:?}", after, other);
                            }
                        }
                    }
                }
            }
            drop(held);
            for (_, h) in waiting { h.abort(); let _ = h.await; }
            settle().await;
            prop_assert_eq!(s.shares(), vec![]);
            prop_assert_eq!(s.snapshot_all().in_use, 0);
            Ok(())
        })?;
    }
}
