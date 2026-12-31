//! When the gate looks, what it takes next, and what a failed batch becomes.

use super::wake::{SettleEnd, TICK_GAP, drain, gate_event, worker_change};
use super::*;
use crate::git::MAIN;
use crate::hub::HubEvent;
use crate::run::RunEvent;
use crate::run::gate::GateError;
use crate::run::gate::HOLD_AFTER;
use crate::run::gate::metrics::SlotTable;
use crate::run::gate::parts::Before;
use andaime_store::{FailureClass, LeasePolicy, RecoveryLimits, TaskState, now_ms};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[test]
fn no_more_attempts_run_than_the_eligible_workers_can_check() {
    assert_eq!(GateScheduler::effective_cap_for(4, 3, false), 3);
    assert_eq!(GateScheduler::effective_cap_for(2, 4, false), 2);
    assert_eq!(GateScheduler::effective_cap_for(4, 4, true), 1, "the parallel switch is off");
    assert_eq!(GateScheduler::effective_cap_for(4, 0, false), 1, "no worker yet");
}

/// Idle workers and no call that returns.
struct IdleWorkers(usize);

#[async_trait::async_trait]
impl super::super::GateExec for IdleWorkers {
    fn workers(&self) -> Vec<String> {
        (1..=self.0).map(|n| format!("w-0{n}")).collect()
    }

    async fn exec(
        &self,
        _call: super::super::ExecCall,
        _cancel: &CancellationToken,
    ) -> Result<andaime_core::ToolOutput, GateError> {
        std::future::pending().await
    }
}

async fn scheduler(dir: &std::path::Path, settings: RunSettings) -> GateScheduler {
    let ctx = super::super::tests::test_run(dir, settings).await;
    let workers = usize::try_from(ctx.settings.gate_parallelism).unwrap();
    GateScheduler::new(Gate::new(ctx, std::sync::Arc::new(IdleWorkers(workers))))
}

/// Adds a task to the run and claims it, so that it is open.
async fn open_task(s: &GateScheduler) -> String {
    let store = &s.gate.ctx.store;
    let new = andaime_store::NewTask {
        key: "a".into(),
        cluster: "build".into(),
        title: "a".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: andaime_store::TaskData::default(),
    };
    let id = store.add_tasks(s.gate.ctx.run_id, vec![new]).await.unwrap().unwrap().remove(0);
    assert!(store.claim_task(&id, "builder-01", andaime_store::TaskData::default()).await.unwrap());
    id
}

/// A deadline that passed while its entry waits for something else (a slot, a worker) must
/// not end the next wait at once: the gate would spin until the entry is claimed.
#[tokio::test]
async fn a_deadline_that_passed_does_not_end_the_next_wait() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    let task = open_task(&s).await;
    s.gate.ctx.store.gate_enter(s.gate.ctx.run_id, &task).await.unwrap();
    let mut events = s.gate.ctx.events.subscribe();
    let past = Instant::now();
    s.last_cleanup = past;
    s.retry_after.insert(1, past);
    s.batch_cleanup_retry_after.insert(1, past);
    s.resting.fault("w-09", past - Duration::from_secs(300));
    s.batch_retry_after = Some(past);
    s.room_retry = Some(past);
    s.settle_wait = Some(past);
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(s.next_deadline().is_some_and(|at| at < Instant::now()), "the deadlines are over");
    s.begin_tick(&mut events, &mut None);
    // An entry is open: the run is not idle, and there is nothing to settle again for.
    assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
    assert_eq!(s.next_deadline(), Some(past + CLEANUP_EVERY), "only the next clean-up is left");
}

/// Agents say something every few seconds, and each time the gate would read the whole run
/// again to find the same. One pass answers everything that was said before it.
#[tokio::test]
async fn only_what_concerns_the_gate_wakes_it_and_not_more_often_than_the_gap() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    let ctx = s.gate.ctx.clone();
    let mut events = ctx.events.subscribe();
    s.last_cleanup = Instant::now();
    s.begin_tick(&mut events, &mut None);
    for _ in 0..20 {
        ctx.emit(RunEvent::Agent { id: "builder-01".into() });
        ctx.emit(RunEvent::Desk);
    }
    let waited = tokio::time::timeout(Duration::from_millis(600), s.wait_next(&mut events, &mut None, None)).await;
    assert!(waited.is_err(), "an agent's activity woke the gate");

    s.begin_tick(&mut events, &mut None);
    let began = Instant::now();
    for _ in 0..20 {
        ctx.emit(RunEvent::Task { id: "T-001".into() });
    }
    assert!(s.wait_next(&mut events, &mut None, None).await);
    assert!(began.elapsed() + Duration::from_millis(20) >= TICK_GAP, "{:?}", began.elapsed());
    s.begin_tick(&mut events, &mut None);
    assert!(drain(&mut events).is_none(), "one pass answers all of them");
}

/// A closed channel answers every receive at once: waiting on it must not become a loop.
#[tokio::test]
async fn a_closed_channel_is_silence_and_only_another_set_of_workers_is_news() {
    let soon = Duration::from_millis(50);
    let (tx, mut events) = broadcast::channel::<RunEvent>(4);
    drop(tx);
    assert!(tokio::time::timeout(soon, gate_event(&mut events)).await.is_err());
    let (tx, mut workers) = broadcast::channel(4);
    tx.send(HubEvent::Workers).unwrap();
    assert!(tokio::time::timeout(soon, worker_change(Some(&mut workers), || false)).await.is_err());
    tx.send(HubEvent::Workers).unwrap();
    assert!(tokio::time::timeout(soon, worker_change(Some(&mut workers), || true)).await.is_ok());
    drop(tx);
    assert!(tokio::time::timeout(soon, worker_change(Some(&mut workers), || true)).await.is_err());
}

/// An idle gate settles once for each thing that happened, not at every pass.
#[tokio::test]
async fn the_gate_settles_again_only_after_news() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    let task = open_task(&s).await;
    let mut events = s.gate.ctx.events.subscribe();
    let settled = |s: &GateScheduler| s.gate.metrics.snapshot(&SlotTable::default()).settle_attempts;
    for _ in 0..3 {
        s.begin_tick(&mut events, &mut None);
        assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
    }
    assert_eq!(settled(&s), 1);
    s.gate.ctx.emit(RunEvent::Agent { id: "builder-01".into() });
    s.begin_tick(&mut events, &mut None);
    assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
    assert_eq!(settled(&s), 1, "an agent's activity settles nothing");
    s.gate.ctx.emit(RunEvent::Task { id: task });
    s.begin_tick(&mut events, &mut None);
    assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
    assert_eq!(settled(&s), 2);
    // A check of main that has to wait is tried again when its time comes, and not before.
    s.settle_wait = Some(Instant::now() + Duration::from_secs(60));
    assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
    assert_eq!(settled(&s), 2);
    s.settle_wait = Some(Instant::now());
    assert!(matches!(s.settle_if_idle().await.unwrap(), SettleEnd::Continue));
    assert_eq!(settled(&s), 3);
}

#[tokio::test]
async fn a_failed_batch_is_parted_and_what_clashed_goes_first_later() {
    use super::super::select::tests::{ready_entry, task};
    let dir = tempfile::tempdir().unwrap();
    let settings = RunSettings { gate_batch_size: 4, ..super::super::tests::test_settings() };
    let mut s = scheduler(dir.path(), settings).await;
    let ready: Vec<ReadyEntry> = (1..=5)
        .map(|id| ready_entry(id, &task(&format!("T-00{id}"), TaskState::Gate, &[&format!("{id}.txt")], "normal")))
        .collect();
    let batch = |s: &GateScheduler, ready: &[ReadyEntry], main: &str| {
        s.next_batch(ready, main, false).0.iter().map(|r| r.entry.id).collect::<Vec<_>>()
    };
    let spares = |s: &GateScheduler| s.next_batch(&ready, "m1", false).1.iter().map(|r| r.entry.id).collect::<Vec<_>>();
    assert_eq!(batch(&s, &ready, "m1"), [1, 2, 3, 4], "as many as a batch may have");
    assert_eq!(batch(&s, &[], "m1"), Vec::<i64>::new());
    assert_eq!(spares(&s), [5], "the next in line comes in for one that does not fit");

    // One of 2, 3 and 4 is at fault: each part by itself, and nobody else with it.
    s.parting.part([vec![20, 40], vec![30]], &Before::Nothing);
    assert_eq!(batch(&s, &ready, "m1"), [2, 4]);
    assert_eq!(spares(&s), Vec::<i64>::new(), "a part is checked by itself");
    assert_eq!(batch(&s, &[ready[0].clone(), ready[2].clone()], "m1"), [3], "the first part is checked now");
    // Main fails by itself: the parts would only fail there too, and hide what repairs it.
    s.red_batch = Some(RedBatch { main: "m1".into(), tries: 1, tried: [10, 20, 40].into(), until: None });
    assert_eq!(batch(&s, &ready, "m1"), [5, 1]);
    assert_eq!(batch(&s, &ready[1..4], "m1"), [2, 4], "nothing else is there");
    s.red_batch = None;
    // What passed already lands before all others, and all of it together.
    s.parting.lost_main(&[10, 30, 50]);
    assert_eq!(batch(&s, &ready, "m1"), [1, 3, 5]);
    s.parting = Parting::default();

    // 1 does not merge with the others: they go first, and then it leads.
    s.clashed.insert(10, "m1".into());
    s.clashed.insert(50, "m0".into());
    assert_eq!(batch(&s, &ready, "m1"), [5, 2, 3, 4], "5 clashed on an older main: its turn is now");
    assert_eq!(batch(&s, &ready, "m2"), [1, 5, 2, 3]);
    // With nothing else left, together they would clash for ever.
    s.clashed.insert(20, "m1".into());
    assert_eq!(batch(&s, &ready[..2], "m1"), [1]);
    assert!(s.next_batch(&ready[..2], "m1", true).0.is_empty(), "the others are checked now, and may land");
}

#[tokio::test]
async fn what_is_urgent_is_checked_by_itself_and_before_the_parts_of_a_failed_batch() {
    use super::super::select::tests::{ready_entry, task};
    let dir = tempfile::tempdir().unwrap();
    let settings = RunSettings { gate_batch_size: 4, ..super::super::tests::test_settings() };
    let mut s = scheduler(dir.path(), settings).await;
    let of = |id: i64, mends: u32| {
        let mut task = task(&format!("T-00{id}"), TaskState::Gate, &[&format!("{id}.txt")], "path");
        task.data.mends = mends;
        ready_entry(id, &task)
    };
    let ready = [of(4, 3), of(5, 3), of(6, 1), of(1, 0), of(2, 0), of(3, 0)];
    let batch = |s: &GateScheduler, ready: &[ReadyEntry]| {
        s.next_batch(ready, "m1", true).0.iter().map(|r| r.entry.id).collect::<Vec<_>>()
    };
    s.parting.part([vec![10], vec![20]], &Before::Nothing);
    assert_eq!(batch(&s, &ready), [4, 5], "as urgent as each other");
    assert_eq!(batch(&s, &ready[2..]), [6]);
    assert_eq!(batch(&s, &ready[3..]), [1], "then the parts");
    // Those two failed together: each by itself.
    s.parting.part([vec![40], vec![50]], &Before::Nothing);
    assert_eq!((batch(&s, &ready), batch(&s, &ready[1..])), (vec![4], vec![5]));
    // One that must wait for others to land first is in nobody's way.
    s.clashed.insert(40, "m1".into());
    s.clashed.insert(50, "m1".into());
    assert_eq!(batch(&s, &ready), [6]);
    // Main fails by itself, with this one too. What was not tried yet may repair it.
    s.red_batch = Some(RedBatch { main: "m1".into(), tries: 1, tried: [60].into(), until: None });
    assert_eq!(batch(&s, &ready), [3, 6]);
    s.red_batch = None;
    // What passed already needs the short checks only: it lands first.
    s.parting.lost_main(&[30]);
    assert_eq!(batch(&s, &ready), [3]);
}

/// The landing lane looks for what is ready, and then waiting entries take the free slots. One
/// that became ready between the two left its slot to a waiting entry, and its batch found none.
#[tokio::test]
async fn a_slot_left_after_the_landing_lane_looked_is_given_away_only_after_it_looks_again() {
    let dir = tempfile::tempdir().unwrap();
    let settings = RunSettings { gate_parallelism: 2, gate_batch_size: 2, ..super::super::tests::test_settings() };
    let mut s = scheduler(dir.path(), settings).await;
    let (store, run) = (s.gate.ctx.store.clone(), s.gate.ctx.run_id);
    let main = s.gate.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let mut attempts = Vec::new();
    for (slot, worker) in [(0, "w-01"), (1, "w-02")] {
        let gate = store.gate_enter(run, &open_task(&s).await).await.unwrap();
        let (dir, branch) = (format!("gate-attempts/demo/{slot}"), format!("gate/{slot}"));
        let carry = andaime_store::AttemptCarry::default();
        let claimed = store.claim_gate_attempt(gate, 0, slot, worker, &dir, &branch, "fp", "", carry);
        let id = claimed.await.unwrap().unwrap().id;
        assert!(store.attempt_record_candidate(id, &main, &main, &main, "tree").await.unwrap());
        attempts.push(id);
    }
    // Its branch does not exist: the gate sends it back as soon as a slot is free for it.
    let waiting = store.gate_enter(run, &open_task(&s).await).await.unwrap();
    let state = async || store.gate_row(waiting).await.unwrap().unwrap().state;
    let before = state().await;

    s.land_ready(false).await.unwrap();
    let timings = andaime_store::AttemptTimings::default();
    assert!(store.attempt_ready(attempts[1], &[], None, None, None, &timings).await.unwrap());
    s.fill_slots(false).await.unwrap();
    assert_eq!(state().await, before, "nobody asked yet whether a batch needs the slot");
    s.land_ready(false).await.unwrap();
    s.fill_slots(false).await.unwrap();
    assert_ne!(state().await, before, "no batch needs it");
}

#[tokio::test]
async fn what_builds_on_open_work_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    let (store, run) = (s.gate.ctx.store.clone(), s.gate.ctx.run_id);
    let below = open_task(&s).await;
    let task = andaime_store::NewTask {
        key: "on".into(),
        cluster: "core".into(),
        title: "The next step".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: andaime_store::TaskData { builds_on: Some(below.clone()), ..andaime_store::TaskData::default() },
    };
    let id = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
    let data = store.task(&id).await.unwrap().unwrap().data;
    assert!(store.claim_task(&id, "builder-01", data).await.unwrap());
    // Its branch does not exist: the gate sends it back as soon as it looks at it.
    let entry = store.gate_enter(run, &id).await.unwrap();
    let state = async || store.gate_row(entry).await.unwrap().unwrap().state;
    let before = state().await;
    s.fill_slots(false).await.unwrap();
    assert_eq!(state().await, before, "the work it builds on is still open");
    store.set_task_state(&below, andaime_store::TaskState::Merged, None).await.unwrap();
    s.fill_slots(false).await.unwrap();
    assert_ne!(state().await, before);
}

#[tokio::test]
async fn a_red_main_is_tried_less_and_less_until_it_moves() {
    let minutes = |tries| baseline_backoff(tries).as_secs() / 60;
    assert_eq!([1, 2, 3, 4, 5, 6, 40].map(minutes), [1, 2, 4, 8, 16, 30, 30]);
    let dir = tempfile::tempdir().unwrap();
    let mut s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    let later = Instant::now() + Duration::from_secs(600);
    s.retry_after.insert(1, later);
    s.retry_after.insert(2, later);
    s.red_main.insert(1, RedMain { main: "aaaa".into(), tries: 4 });
    s.forget_red_main(Some("aaaa"));
    assert_eq!((s.retry_after.len(), s.red_main.len()), (2, 1), "main is still red");
    s.forget_red_main(Some("bbbb"));
    assert!(s.red_main.is_empty());
    assert_eq!(s.retry_after.keys().collect::<Vec<_>>(), [&2], "only the red main's entry is tried at once");
}

#[test]
fn a_done_test_that_a_check_runs_under_another_command_is_pointed_out() {
    let with = |check: &str, done_test: Option<&str>| {
        let mut settings = super::super::tests::test_settings();
        settings.checks =
            vec![crate::run::Check { name: "ci".into(), command: check.into(), ..crate::run::Check::default() }];
        settings.done_test = done_test.map(str::to_owned);
        repeated_done_test(&settings)
    };
    let hint = with("env CI=1 sh ./ci.sh", Some("sh ./ci.sh")).unwrap();
    assert!(hint.contains("runs again after the check `ci`"), "{hint}");
    assert_eq!(with("sh ./ci.sh ", Some("sh ./ci.sh")), None, "the same command runs once");
    assert_eq!(with("cargo build", Some("sh ./ci.sh")), None);
    assert_eq!(with("cargo build", None), None);
    assert_eq!(with("cargo build", Some(" ")), None);
}

#[tokio::test]
async fn the_owner_hears_once_that_the_tests_run_twice() {
    let dir = tempfile::tempdir().unwrap();
    let s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    for _ in 0..3 {
        say_twice_the_work(&s.gate.ctx, "give both the same command".into()).await;
    }
    let said = s.gate.ctx.store.recent_events(20).await.unwrap();
    let said: Vec<_> = said.into_iter().filter(|e| e.title.starts_with("The same tests run twice")).collect();
    assert_eq!(said.len(), 1);
    assert_eq!((said[0].level, said[0].detail.as_str()), (Level::Warn, "give both the same command"));
}

/// Adds a task, enters it into the gate and supersedes its first attempt with `cause` after
/// `failures` non-task failures, as a streak for the next attempt to carry.
async fn superseded_attempt(
    s: &GateScheduler,
    cause: &str,
    failures: u32,
) -> (andaime_store::TaskRow, andaime_store::GateRow, andaime_store::GateAttemptRow) {
    let store = &s.gate.ctx.store;
    let run = s.gate.ctx.run_id;
    let task = open_task(s).await;
    let gate = store.gate_enter(run, &task).await.unwrap();
    let dir = format!("gate-attempts/demo/{gate}.0.test");
    let branch = format!("gate/{task}.{gate}.0.test");
    let attempt = store
        .claim_gate_attempt(gate, 0, 0, "w-01", &dir, &branch, "fp", "", andaime_store::AttemptCarry::default())
        .await
        .unwrap()
        .unwrap();
    let row = store.attempt_supersede(attempt.id, cause, "the cause", 0, 0, failures).await.unwrap().unwrap();
    let entry = store.gate_row(gate).await.unwrap().unwrap();
    let task = store.task(&task).await.unwrap().unwrap();
    (task, entry, row)
}

/// Every bounded non-task fault holds the entry at `HOLD_AFTER` with no send-back charged and
/// tells the overseer; one short still waits. Baseline red main and task faults never hold it.
#[tokio::test]
async fn bounded_non_task_faults_hold_at_the_bound_without_charging_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    let store = &s.gate.ctx.store;
    for cause in [
        "infra",
        "env_command_not_found",
        "env_missing_module",
        "env_toolchain",
        "env_changed",
        "worker_fault",
        "worker_lost_checkout",
        "worker_gone",
        "audit_unavailable",
        "everybodys_tests",
    ] {
        let (task, entry, row) = superseded_attempt(&s, cause, HOLD_AFTER - 1).await;
        assert!(
            !s.gate.hold_if_bounded(&entry, &task, cause, Some(&row), "the cause").await.unwrap(),
            "{cause}: below the bound the entry waits"
        );
        assert_eq!(
            (
                store.task(&task.id).await.unwrap().unwrap().state,
                store.gate_row(entry.id).await.unwrap().unwrap().state
            ),
            (andaime_store::TaskState::Gate, andaime_store::GateState::Checking),
            "{cause}: still waiting"
        );
        let (task, entry, row) = superseded_attempt(&s, cause, HOLD_AFTER).await;
        let mut events = s.gate.ctx.events.subscribe();
        assert!(
            s.gate.hold_if_bounded(&entry, &task, cause, Some(&row), "the cause").await.unwrap(),
            "{cause}: held at the bound"
        );
        let after = store.task(&task.id).await.unwrap().unwrap();
        assert_eq!(
            (after.state, after.data.send_backs, after.data.conflict_send_backs),
            (andaime_store::TaskState::Paused, 0, 0),
            "{cause}: never charged"
        );
        assert!(after.data.recovery_escalated, "{cause}: recovery leaves a gate hold alone");
        let paused_at = after.data.paused_at.unwrap_or_else(|| panic!("{cause}: paused_at is recorded"));
        let failure = after.data.last_failure.clone().unwrap_or_else(|| panic!("{cause}: failure is recorded"));
        assert_eq!(
            (failure.class, failure.cause.as_str(), failure.attempt_id, failure.at),
            (FailureClass::from_gate_cause(cause), cause, Some(row.id), paused_at),
            "{cause}: the real cause and attempt are recorded"
        );
        assert_eq!(after.data.held_for, vec![failure.clone()], "{cause}: held_for keeps why");
        assert_eq!(
            store.gate_failure_of_task(&task.id).await.unwrap(),
            Some((failure.class.as_str().to_owned(), cause.to_owned())),
            "{cause}: the stored class is the real one"
        );
        let limits = RecoveryLimits { max_reissues_per_lineage: 5, paused_retry_after_ms: 0 };
        let actions =
            store.recover_paused_tasks(s.gate.ctx.run_id, &limits, now_ms() + 1, LeasePolicy::Legacy).await.unwrap();
        assert!(actions.is_empty(), "{cause}: recovery leaves it paused: {actions:?}");
        assert_eq!(store.task(&task.id).await.unwrap().unwrap().state, TaskState::Paused, "{cause}");
        assert_eq!(
            store.gate_row(entry.id).await.unwrap().unwrap().state,
            andaime_store::GateState::SentBack,
            "{cause}: the held entry is closed"
        );
        let escalated = std::iter::from_fn(|| events.try_recv().ok()).any(
            |e| matches!(e, RunEvent::Escalation { agent, reason } if agent == "gate" && reason.contains("paused")),
        );
        assert!(escalated, "{cause}: the overseer hears of the hold");
        let recent = store.recent_events(50).await.unwrap();
        assert!(
            recent.iter().any(|e| e.subject == task.id.as_str() && e.title.contains("held by the gate")),
            "{cause}: {recent:?}"
        );
    }
    for cause in [
        "baseline_red_main",
        "check",
        "done_test",
        "conflict",
        "task_branch_changed",
        "plan_changed",
        "below_fails",
        "main_moved_external",
    ] {
        let (task, entry, row) = superseded_attempt(&s, cause, HOLD_AFTER).await;
        assert!(
            !s.gate.hold_if_bounded(&entry, &task, cause, Some(&row), "why").await.unwrap(),
            "{cause} must never hold the task"
        );
        let after = store.task(&task.id).await.unwrap().unwrap();
        assert_eq!((after.state, after.data.send_backs), (andaime_store::TaskState::Gate, 0), "{cause}");
        assert_eq!(
            store.gate_row(entry.id).await.unwrap().unwrap().state,
            andaime_store::GateState::Checking,
            "{cause}"
        );
    }
}

/// Baseline red main keeps waiting on main, is never held or charged, and after
/// `HOLD_AFTER` tries on the same main the owner is told once that main needs repair. Another
/// main starts its own count.
#[tokio::test]
async fn baseline_red_main_keeps_waiting_and_tells_the_owner_after_the_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let s = scheduler(dir.path(), super::super::tests::test_settings()).await;
    let (store, run) = (&s.gate.ctx.store, s.gate.ctx.run_id);
    let task_id = open_task(&s).await;
    let gate = store.gate_enter(run, &task_id).await.unwrap();
    let base = "0123456789abcdef0123456789abcdef01234567";
    let mut events = s.gate.ctx.events.subscribe();
    for attempt_no in 0..HOLD_AFTER {
        let dir = format!("gate-attempts/demo/{gate}.{attempt_no}.test");
        let branch = format!("gate/{task_id}.{gate}.{attempt_no}.test");
        let attempt = store
            .claim_gate_attempt(
                gate,
                attempt_no,
                0,
                "w-01",
                &dir,
                &branch,
                "fp",
                "",
                andaime_store::AttemptCarry::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(store.attempt_record_candidate(attempt.id, base, base, "merged", "tree").await.unwrap());
        assert!(
            store.attempt_supersede(attempt.id, "baseline_red_main", "red on main", 0, 0, 0).await.unwrap().is_some()
        );
        let entry = store.gate_row(gate).await.unwrap().unwrap();
        let tries = s.gate.baseline_tries(&entry, base).await.unwrap();
        assert_eq!(tries, attempt_no + 1, "tries on the same main are counted");
        assert_eq!(store.task(&task_id).await.unwrap().unwrap().state, andaime_store::TaskState::Gate, "never held");
        let reason = "The configured check `build` fails on the base main tree";
        s.gate.tell_main_still_red(&task_id, "entry", base, tries, reason).await;
        s.gate.tell_main_still_red(&task_id, "entry", base, tries, reason).await;
        let recent = store.recent_events(50).await.unwrap();
        let told = recent.iter().filter(|e| e.title == "gate.baseline_red_main_stuck").count();
        if tries < HOLD_AFTER {
            assert_eq!(told, 0, "not told before the threshold ({tries})");
        } else {
            assert_eq!(told, 1, "told once at the threshold");
        }
    }
    let escalations: Vec<String> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|e| match e {
            RunEvent::Escalation { agent, reason } if agent == "gate" => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(escalations.len(), 1, "{escalations:?}");
    assert!(escalations[0].contains("still fails the gate's checks by itself after 5 tries"), "{escalations:?}");
    let other = "abcdef0123456789abcdef0123456789abcdef01";
    let entry = store.gate_row(gate).await.unwrap().unwrap();
    assert_eq!(s.gate.baseline_tries(&entry, other).await.unwrap(), 0, "another main starts its own count");
    let task = store.task(&task_id).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (andaime_store::TaskState::Gate, 0), "never charged");
}

/// A pooled ready attempt that keeps failing to land for a bounded fault (its merge candidate
/// vanished: a worker fault) counts the failures on new attempts, and the landing lane holds the
/// entry at `HOLD_AFTER` instead of looping for ever.
#[tokio::test]
async fn a_pooled_landing_fault_is_bounded_and_holds_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let settings = RunSettings { gate_batch_size: 2, ..super::super::tests::test_settings() };
    let mut s = scheduler(dir.path(), settings).await;
    let (store, run) = (s.gate.ctx.store.clone(), s.gate.ctx.run_id);
    let task = open_task(&s).await;
    let gate = store.gate_enter(run, &task).await.unwrap();
    let mut data = store.task(&task).await.unwrap().unwrap().data;
    data.branch = format!("task/{task}");
    data.files = vec!["a.txt".into()];
    data.actual_files = data.files.clone();
    store.set_task_data(&task, &data).await.unwrap();
    let task_row = store.task(&task).await.unwrap().unwrap();
    let main = s.gate.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let repo = s.gate.ctx.repos.path("demo").unwrap();
    let home = dir.path().join("home");
    let git = |args: &[&str]| super::super::tests::test_git(&repo, &home, args);
    let tree = git(&["rev-parse", &format!("{main}^{{tree}}")]);
    let head = git(&["commit-tree", &tree, "-p", &main, "-m", "work"]);
    git(&["update-ref", &format!("refs/heads/task/{task}"), &head]);
    let fp = crate::run::repo::plan_fingerprint(&s.gate.ctx.settings, &task_row);
    for round in 0..HOLD_AFTER {
        let latest = store.latest_gate_attempt(gate).await.unwrap();
        let carry = match latest.as_ref() {
            Some(row)
                if row.state == andaime_store::AttemptState::Superseded
                    && crate::run::gate::failure::bounds_retries(&row.cause) =>
            {
                andaime_store::AttemptCarry::from_latest(Some(row))
            }
            _ => andaime_store::AttemptCarry::default(),
        };
        let dir = format!("gate-attempts/demo/{gate}.{round}.test");
        let branch = format!("gate/{task}.{gate}.{round}.test");
        let attempt =
            store.claim_gate_attempt(gate, round, 0, "w-01", &dir, &branch, &fp, "", carry).await.unwrap().unwrap();
        // The recorded merge candidate is the task head, not the two-parent merge of main and it.
        assert!(store.attempt_record_candidate(attempt.id, &main, &head, &head, &tree).await.unwrap());
        assert!(
            store
                .attempt_ready(attempt.id, &[], None, None, None, &andaime_store::AttemptTimings::default())
                .await
                .unwrap()
        );
        s.land_ready(false).await.unwrap();
        let last = store.gate_attempt(attempt.id).await.unwrap().unwrap();
        assert_eq!(
            (last.state, last.cause.as_str(), last.failures),
            (andaime_store::AttemptState::Superseded, "worker_fault", round + 1),
            "try {}",
            round + 1
        );
    }
    let task_row = store.task(&task).await.unwrap().unwrap();
    assert_eq!((task_row.state, task_row.data.send_backs), (TaskState::Paused, 0), "held, never sent back");
    let entry = store.gate_row(gate).await.unwrap().unwrap();
    assert_eq!(entry.state, andaime_store::GateState::SentBack, "the held entry is closed");
    assert!(entry.reason.contains(&format!("could not check {task} {HOLD_AFTER} times in a row")), "{}", entry.reason);
    assert!(entry.reason.contains("merge candidate"), "{}", entry.reason);
    let attempts = store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), usize::try_from(HOLD_AFTER).unwrap(), "one attempt per landing try");
    assert!(
        attempts.iter().all(|a| a.state == andaime_store::AttemptState::Superseded && a.cause == "worker_fault"),
        "{attempts:?}"
    );
    let last = attempts.iter().max_by_key(|a| a.attempt_no).unwrap();
    assert_eq!(last.failures, HOLD_AFTER);
    let failure = task_row.data.last_failure.clone().expect("the hold records its cause");
    assert_eq!(
        (failure.class, failure.cause.as_str(), failure.attempt_id),
        (FailureClass::WorkerInfra, "worker_fault", Some(last.id))
    );
    assert_eq!(task_row.data.held_for, vec![failure]);
    assert!(task_row.data.recovery_escalated, "automatic recovery leaves the held task alone");
    let recent = store.recent_events(50).await.unwrap();
    assert!(recent.iter().any(|e| e.title.contains("held by the gate")), "{recent:?}");
}
