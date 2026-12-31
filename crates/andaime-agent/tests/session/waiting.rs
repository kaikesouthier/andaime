//! Turns that wait for a stream: who goes first, and who goes elsewhere.

use crate::script::{Answer, Script, finish};
use crate::world::{Book, Host, route, route_on, run_with, spec};
use andaime_agent::{
    Breaker, Ctl, Ended, Gate, Journal, Priority, Role, Routes, Saved, Scheduler, Session, Spec, Stream, Ticket,
    ToolHost,
};
use andaime_core::StreamEvent;
use andaime_provider::{Lane, LimitedProvider, Limiter, Limits, Provider, ProviderError};
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The owner's pause: closed while it is true.
struct Pause(tokio::sync::watch::Sender<bool>);

#[async_trait]
impl Gate for Pause {
    async fn wait(&self, stop: &CancellationToken, abort: &CancellationToken) -> bool {
        let mut paused = self.0.subscribe();
        tokio::select! {
            biased;
            () = stop.cancelled() => false,
            () = abort.cancelled() => false,
            open = paused.wait_for(|paused| !paused) => open.is_ok(),
        }
    }

    async fn is_closed(&self) -> bool {
        *self.0.borrow()
    }
}

#[tokio::test(start_paused = true)]
async fn a_run_paused_while_its_turn_waits_leaves_the_stream_to_others() {
    let ticket =
        |agent: &str| Ticket { agent: agent.into(), what: "a turn".into(), priority: Priority::Normal, unblocks: 0 };
    for resumes in [true, false] {
        let p = Script::new("driftwood", vec![finish("c1")]);
        let mut main = route(&p, "qwen", 50_000);
        main.scheduler = Scheduler::new("bulk", 1, Duration::from_secs(60));
        let scheduler = Arc::clone(&main.scheduler);
        let busy = scheduler.acquire(ticket("other-01")).await;
        let pause = Arc::new(Pause(tokio::sync::watch::Sender::new(false)));
        let ctl = Ctl { gate: Some(Arc::clone(&pause) as Arc<dyn Gate>), ..Ctl::default() };
        let session = Session::new(
            spec(&[]),
            Routes { main, fallback: None, rescue: None, pool: Vec::new() },
            Arc::new(Host::default()) as Arc<dyn ToolHost>,
            Arc::new(Book::default()) as Arc<dyn Journal>,
            Saved::new("task"),
        );
        let running = {
            let ctl = ctl.clone();
            tokio::spawn(async move {
                let (_tx, mut rx) = mpsc::channel(1);
                session.run(&mut rx, &ctl).await
            })
        };
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(scheduler.snapshot().waiting.len(), 1, "its turn waits");
        pause.0.send_replace(true);
        drop(busy);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(p.seen().is_empty(), "a paused run asks the model nothing");
        let now = scheduler.snapshot();
        assert_eq!((now.in_use, now.waiting.len()), (0, 0), "and holds nothing");
        if resumes {
            pause.0.send_replace(false);
            assert_eq!(running.await.unwrap(), Ended::Finished);
            assert_eq!(p.seen().len(), 1);
        } else {
            ctl.stop.cancel();
            assert_eq!(running.await.unwrap(), Ended::Stopped);
        }
        let now = scheduler.snapshot();
        assert_eq!((now.in_use, now.waiting.len()), (0, 0));
    }
}

/// Seen live: an agent that had waited 34 minutes for its answer looked as if it had thought all that time, and was
/// paused for standing still.
#[tokio::test(start_paused = true)]
async fn whoever_waits_in_line_is_queued_until_it_has_its_stream() {
    let p = Script::new("driftwood", vec![finish("c1")]);
    let mut main = route(&p, "qwen", 50_000);
    main.scheduler = Scheduler::new("bulk", 1, Duration::from_secs(60));
    let other = Ticket { agent: "other-01".into(), what: "a turn".into(), priority: Priority::Normal, unblocks: 0 };
    let busy = main.scheduler.acquire(other).await;
    let (routes, book) = (Routes { main, fallback: None, rescue: None, pool: Vec::new() }, Arc::new(Book::default()));
    let running = tokio::spawn({
        let book = Arc::clone(&book);
        async move { run_with(routes, spec(&[]), Saved::new("task"), book, Arc::new(Host::default())).await.ended }
    });
    tokio::time::sleep(Duration::from_secs(34 * 60)).await;
    assert_eq!(*book.doing.lock().unwrap(), ["queued"]);
    drop(busy);
    assert_eq!(running.await.unwrap(), Ended::Finished);
    assert_eq!(book.doing.lock().unwrap()[..3], ["queued", "thinking", "tool"]);
}

/// Seen live: of 115 streams that agents held, 30 were answered. The others waited at the account, stood there as
/// thinking for nine minutes, and were told to do something.
#[tokio::test(start_paused = true)]
async fn whoever_has_a_stream_and_waits_at_the_account_is_queued_too() {
    let p = Script::new("driftwood", vec![finish("c1")]);
    let limiter = Limiter::new("account", Limits { max_concurrency: 1, ..Limits::default() }).unwrap();
    let busy = limiter.acquire(Lane::Bulk, 0).await;
    let provider = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, Arc::clone(&limiter), Lane::Bulk, 1);
    let main = route_on(Arc::new(provider), "qwen", 50_000, 4);
    let scheduler = Arc::clone(&main.scheduler);
    let (routes, book) = (Routes { main, fallback: None, rescue: None, pool: Vec::new() }, Arc::new(Book::default()));
    let running = tokio::spawn({
        let book = Arc::clone(&book);
        async move { run_with(routes, spec(&[]), Saved::new("task"), book, Arc::new(Host::default())).await.ended }
    });
    tokio::time::sleep(Duration::from_secs(9 * 60)).await;
    assert_eq!((scheduler.snapshot().in_use, scheduler.snapshot().waiting.len()), (1, 0), "it has its stream");
    assert_eq!(*book.doing.lock().unwrap(), ["queued"]);
    assert_eq!(limiter.in_line(), [(spec(&[]).agent, Duration::from_secs(9 * 60))]);
    drop(busy);
    assert_eq!(running.await.unwrap(), Ended::Finished);
    assert_eq!(book.doing.lock().unwrap()[..3], ["queued", "thinking", "tool"]);
    assert!(limiter.in_line().is_empty());
}

/// Two routes with one stream each, both taken by others, and `n` sessions that may use either.
struct Crowded {
    main: (Arc<Script>, Arc<Scheduler>),
    other: (Arc<Script>, Arc<Scheduler>),
    taken: (Stream, Stream),
    pause: Arc<Pause>,
    /// Those of the first route and of the other one.
    breakers: [Arc<Breaker>; 2],
    running: Vec<tokio::task::JoinHandle<Ended>>,
}

async fn crowded(n: usize) -> Crowded {
    let taken = |what: &str| Ticket { agent: "x".into(), what: what.into(), priority: Priority::Normal, unblocks: 0 };
    let (p, q) = (
        Script::new("driftwood", (0..n).map(|_| finish("m")).collect()),
        Script::new("openfield", (0..n).map(|_| finish("o")).collect()),
    );
    let (mut main, mut other) = (route(&p, "qwen", 50_000), route(&q, "small", 50_000));
    main.scheduler = Scheduler::new("main", 1, Duration::from_secs(60));
    other.scheduler = Scheduler::new("other", 1, Duration::from_secs(60));
    let (a, b) = (Arc::clone(&main.scheduler), Arc::clone(&other.scheduler));
    let taken = (a.acquire(taken("a")).await, b.acquire(taken("b")).await);
    let pause = Arc::new(Pause(tokio::sync::watch::Sender::new(false)));
    let breakers = [&main, &other].map(|route| Arc::clone(&route.breaker));
    let routes = Routes { main, fallback: None, rescue: None, pool: vec![other] };
    let mut running = Vec::new();
    for _ in 0..n {
        let session = Session::new(
            spec(&[]),
            routes.clone(),
            Arc::new(Host::default()) as Arc<dyn ToolHost>,
            Arc::new(Book::default()) as Arc<dyn Journal>,
            Saved::new("task"),
        );
        let ctl = Ctl { gate: Some(Arc::clone(&pause) as Arc<dyn Gate>), ..Ctl::default() };
        running.push(tokio::spawn(async move {
            let (_tx, mut rx) = mpsc::channel(1);
            session.run(&mut rx, &ctl).await
        }));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Crowded { main: (p, a), other: (q, b), taken, pause, breakers, running }
}

fn goes_away(breaker: &Breaker) {
    for _ in 0..10 {
        breaker.record(true);
    }
    assert!(breaker.is_open());
}

#[tokio::test(start_paused = true)]
async fn when_a_server_goes_away_all_who_wait_for_it_go_to_the_other_ones_line() {
    let c = crowded(3).await;
    tokio::time::sleep(Duration::from_secs(20)).await;
    let lines = (Arc::clone(&c.main.1), Arc::clone(&c.other.1));
    let waiting = || (lines.0.snapshot().waiting.len(), lines.1.snapshot().waiting.len());
    assert_eq!(waiting(), (2, 1), "the third took the shorter line from the start");
    goes_away(&c.breakers[0]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(waiting(), (0, 3), "nobody finds out by asking the dead one");
    drop(c.taken.0);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!((waiting(), c.main.0.seen().len()), ((0, 3), 0), "a stream free there means nothing now");
    // It answers a turn of somebody else's again: those who wait take its free stream.
    c.breakers[0].record(false);
    for session in c.running {
        assert_eq!(session.await.unwrap(), Ended::Finished);
    }
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (3, 0));
}

#[tokio::test(start_paused = true)]
async fn when_all_servers_went_away_a_turn_stays_where_it_waits() {
    let c = crowded(1).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    goes_away(&c.breakers[1]);
    goes_away(&c.breakers[0]);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!((c.main.1.snapshot().waiting.len(), c.other.1.snapshot().waiting.len()), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn a_turn_in_a_long_line_goes_where_a_stream_is_free() {
    let c = crowded(2).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!((c.main.1.snapshot().waiting.len(), c.other.1.snapshot().waiting.len()), (2, 0), "the usual route");
    drop(c.taken.1);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (0, 2), "one after the other, as it is free");
    for session in c.running {
        assert_eq!(session.await.unwrap(), Ended::Finished);
    }
    let (main, other) = (c.main.1.snapshot(), c.other.1.snapshot());
    assert_eq!((main.waiting.len(), other.waiting.len(), other.in_use), (0, 0, 0), "it left its place in the line");
}

#[tokio::test(start_paused = true)]
async fn a_turn_keeps_its_place_while_nothing_else_is_free() {
    let c = crowded(1).await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    drop(c.taken.0);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn a_paused_run_sends_nothing_to_the_free_route_either() {
    let c = crowded(1).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    c.pause.0.send_replace(true);
    drop(c.taken.1);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!((c.main.0.seen().len(), c.other.0.seen().len()), (0, 0));
    assert_eq!(c.other.1.snapshot().in_use, 0, "and keeps no stream from others");
    c.pause.0.send_replace(false);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(c.main.0.seen().len() + c.other.0.seen().len(), 1);
}

/// Other projects' sessions go by the same breaker: a run that ends is no sign of a sick provider.
#[tokio::test(start_paused = true)]
async fn a_stream_ended_with_its_run_is_no_provider_fault() {
    let ended =
        Answer::Stream(vec![Ok(StreamEvent::TextDelta { text: "Let me".into() }), Err(ProviderError::Cancelled)]);
    let p = Script::new("driftwood", vec![ended, finish("c1")]);
    let main = route(&p, "qwen", 50_000);
    let breaker = Arc::clone(&main.breaker);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let r = run_with(routes, spec(&[]), Saved::new("task"), Arc::default(), Arc::default()).await;
    assert_eq!(r.ended, Ended::Finished, "{:?}", r.ended);
    let snap = breaker.snapshot();
    assert_eq!((snap.bad, snap.turns), (0, 1), "only the good turn counts: {snap:?}");
}

#[tokio::test(start_paused = true)]
async fn a_planner_queues_behind_an_audit_in_the_scheduler() {
    let scheduler = Scheduler::new("control", 1, Duration::from_secs(60));
    let holder = Ticket { agent: "holder".into(), what: "hold".into(), priority: Priority::Normal, unblocks: 0 };
    let held = scheduler.acquire(holder).await;
    let p = Script::new("control-provider", vec![finish("a1"), finish("a2")]);
    let mut main = route(&p, "qwen", 50_000);
    main.scheduler = Arc::clone(&scheduler);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let planner_spec = Spec {
        agent: "master-plan".into(),
        role: Role::Planner,
        ticket: Ticket { agent: "master-plan".into(), what: "plan".into(), priority: Priority::Control, unblocks: 0 },
        ..spec(&[])
    };
    let audit_spec = Spec {
        agent: "master-audit".into(),
        role: Role::Auditor,
        ticket: Ticket { agent: "master-audit".into(), what: "audit".into(), priority: Priority::Control, unblocks: 0 },
        ..spec(&[])
    };
    let planner = {
        let routes = routes.clone();
        tokio::spawn(
            async move { run_with(routes, planner_spec, Saved::new("plan"), Arc::default(), Arc::default()).await },
        )
    };
    for _ in 0..100 {
        if scheduler.snapshot().waiting.len() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(scheduler.snapshot().waiting[0].priority, Priority::Path, "a planner queues below control");
    let audit = {
        let routes = routes.clone();
        tokio::spawn(
            async move { run_with(routes, audit_spec, Saved::new("audit"), Arc::default(), Arc::default()).await },
        )
    };
    for _ in 0..100 {
        if scheduler.snapshot().waiting.len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let waiting: Vec<(String, Priority)> =
        scheduler.snapshot().waiting.into_iter().map(|w| (w.agent, w.priority)).collect();
    assert_eq!(
        waiting,
        [("master-audit".to_owned(), Priority::Control), ("master-plan".to_owned(), Priority::Path),],
        "the audit is served before the planner of the same ticket priority"
    );
    drop(held);
    assert_eq!(planner.await.unwrap().ended, Ended::Finished);
    assert_eq!(audit.await.unwrap().ended, Ended::Finished);
}

/// A session lives for hours: it goes on as urgent as its task is now, not as it was when it began.
#[tokio::test(start_paused = true)]
async fn a_session_is_as_urgent_as_its_task_is_now() {
    let talking = Answer::Partial(vec![Ok(StreamEvent::TextDelta { text: "Building".into() })]);
    let p = Script::new("bulk", vec![talking]);
    let main = route_on(Arc::clone(&p) as Arc<dyn Provider>, "qwen", 50_000, 1);
    let scheduler = Arc::clone(&main.scheduler);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let start = |agent: &str, ctl: Ctl| {
        let ticket = Ticket { agent: agent.into(), what: agent.into(), priority: Priority::Improve, unblocks: 0 };
        let spec = Spec { agent: agent.into(), ticket, ..spec(&[]) };
        let (host, book) = (Arc::new(Host::default()), Arc::new(Book::default()));
        let session = Session::new(spec, routes.clone(), host, book, Saved::new(agent));
        tokio::spawn(async move {
            let (_tx, mut rx) = mpsc::channel(1);
            session.run(&mut rx, &ctl).await
        })
    };
    let raised = Ctl::default();
    raised.urgency.clone().set(Priority::Path);
    let mut sessions = Vec::new();
    for (agent, ctl) in [("builder-1", Ctl::default()), ("builder-2", Ctl::default()), ("builder-3", raised)] {
        sessions.push(start(agent, ctl));
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    }
    let waiting = scheduler.snapshot().waiting;
    let who: Vec<_> = waiting.iter().map(|w| (w.agent.as_str(), w.priority)).collect();
    assert_eq!(who, [("builder-3", Priority::Path), ("builder-2", Priority::Improve)]);
    sessions.iter().for_each(tokio::task::JoinHandle::abort);
}

/// Two streams, one of them kept for control turns. One planner streams and a second one waits
/// for a stream: the second must hold neither the account's other permit nor a start token while
/// it waits, or the audit's reserved stream is of no use.
#[tokio::test(start_paused = true)]
async fn an_audit_starts_at_once_while_a_planner_waits_for_a_stream() {
    let limits = Limits { max_concurrency: 2, max_rps: 0.1, min_rps: 0.02, burst: 2, ..Limits::default() };
    let limiter = Limiter::new("control", limits).unwrap();
    let planning = Answer::Partial(vec![Ok(StreamEvent::TextDelta { text: "Planning".into() })]);
    let p = Script::new("control", vec![planning, finish("a1"), finish("p2")]);
    let provider = LimitedProvider::new(Arc::clone(&p) as Arc<dyn Provider>, Arc::clone(&limiter), Lane::Control, 4);
    let mut main = route_on(Arc::new(provider), "qwen", 50_000, 2);
    main.scheduler = Scheduler::with_control_reserve("control", 2, Duration::from_secs(60), 1);
    let scheduler = Arc::clone(&main.scheduler);
    let routes = Routes { main, fallback: None, rescue: None, pool: Vec::new() };
    let start = |agent: &str, role: Role, ctl: &Ctl| {
        let ticket = Ticket { agent: agent.into(), what: agent.into(), priority: Priority::Control, unblocks: 0 };
        let spec = Spec { agent: agent.into(), role, ticket, ..spec(&[]) };
        let (host, book) = (Arc::new(Host::default()), Arc::new(Book::default()));
        let session = Session::new(spec, routes.clone(), host, book, Saved::new(agent));
        let ctl = ctl.clone();
        tokio::spawn(async move {
            let (_tx, mut rx) = mpsc::channel(1);
            session.run(&mut rx, &ctl).await
        })
    };
    let settle = || async {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    };
    let first_ctl = Ctl::default();
    let first = start("planner-1", Role::Planner, &first_ctl);
    settle().await;
    let second = start("planner-2", Role::Planner, &Ctl::default());
    settle().await;
    assert_eq!((p.seen().len(), scheduler.snapshot().waiting.len()), (1, 1), "one streams, one waits");
    let s = limiter.snapshot();
    assert_eq!((s.in_use, s.requests), (1, 1), "the waiting planner took nothing from the account");

    let asked = tokio::time::Instant::now();
    let audit = start("audit", Role::Auditor, &Ctl::default());
    assert_eq!(audit.await.unwrap(), Ended::Finished);
    assert_eq!(asked.elapsed(), Duration::ZERO, "the audit waits for nobody");

    // The planner is not starved: it goes as soon as the first one's stream is free.
    first_ctl.abort.cancel();
    assert_eq!(first.await.unwrap(), Ended::Stopped);
    assert_eq!(second.await.unwrap(), Ended::Finished);
    assert_eq!((limiter.snapshot().in_use, scheduler.snapshot().in_use), (0, 0), "everything came back");
}
