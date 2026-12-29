//! Which agents stand out, and which only wait for a machine.

use super::*;
use crate::run::RunEvent;
use crate::run::overseer::AgentControl;
use crate::run::plan::testkit::Kit;
use crate::run::watch::rules::tests::Session;
use crate::run::watch::run_watch;
use crate::run::watch::testkit::{flagged, vote};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn an_agent_back_from_a_pause_starts_its_stall_clock_again() {
    let kit = Kit::new().await;
    let task = kit.add_task("Parse the config").await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    store.set_agent_work("builder-01", Some(&task), None).await.unwrap();
    let session = store.start_agent_session("builder-01", "task", Some(&task), "packet").await.unwrap();
    let s = Session::default().call(1, "read", json!({"path": "a"}), "x").call(2, "read", json!({"path": "b"}), "y");
    for (seq, _, m) in &s.messages {
        store.put_message("builder-01", session, *seq, &serde_json::to_string(m).unwrap(), None).await.unwrap();
    }
    store.set_agent_hold("builder-01", AgentState::Paused, "a rule").await.unwrap();
    assert!(matches!(check_agent(&kit.ctx, "builder-01", None, false).await.unwrap(), Checked::Away));

    store.set_agent_hold("builder-01", AgentState::Thinking, "").await.unwrap();
    let before = now_ms();
    let got = check_agent(&kit.ctx, "builder-01", None, true).await.unwrap();
    let Checked::Back(mark) = got else {
        panic!("an agent back from a pause gets a new mark, got {got:?}");
    };
    let last = s.messages.last().map(|(seq, _, _)| *seq).unwrap();
    assert_eq!((mark.session, mark.seq), (session, last));
    assert!(mark.at >= before, "the stall is counted from its return");
    // Working all along: the rules run.
    assert!(matches!(check_agent(&kit.ctx, "builder-01", Some(mark), false).await.unwrap(), Checked::Quiet));
}

#[tokio::test]
async fn a_running_task_makes_progress_only_while_its_agent_works_on_it() {
    let kit = Kit::new().await;
    let id = kit.add_task("Parse the config").await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    let progress = async || {
        let task = store.task(&id).await.unwrap().unwrap();
        owner_makes_progress(&kit.ctx, &task).await.unwrap()
    };
    assert!(!progress().await, "a ready task has no agent");
    assert!(store.claim_task(&id, "builder-01", andaime_store::TaskData::default()).await.unwrap());
    store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    assert!(progress().await, "its session is starting");
    store.start_agent_session("builder-01", "task", Some(&id), "packet").await.unwrap();
    assert!(progress().await);
    store.set_agent_hold("builder-01", AgentState::Paused, "a rule").await.unwrap();
    assert!(!progress().await, "a paused agent moves nothing on");
}

/// Seen live: a builder had 17 answers in an hour, for others had the bigger share, and a second one was sent to do
/// the same beside it.
#[tokio::test]
async fn the_time_in_line_for_answers_is_no_work() {
    let kit = Kit::new().await;
    let id = kit.add_task("Parse the config").await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    assert!(store.claim_task(&id, "builder-01", andaime_store::TaskData::default()).await.unwrap());
    store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
    let task = store.task(&id).await.unwrap().unwrap();
    let hour = 3_600_000;
    let now = task.updated_at + hour;
    let minutes = async || worked_on(&kit.ctx, &task, now).await.unwrap() / 60_000;
    assert_eq!(minutes().await, 60, "nothing is known of its session");

    let session = store.start_agent_session("builder-01", "task", Some(&id), "packet").await.unwrap();
    assert!(minutes().await <= 1, "it waits for its first answer all the time");
    let call = &Session::default().call(1, "bash", json!({"command": "make"}), "ok").messages[0];
    store.put_message("builder-01", session, call.0, &serde_json::to_string(&call.2).unwrap(), None).await.unwrap();
    assert!(minutes().await >= 59, "its command runs for an hour");
}

#[tokio::test]
async fn the_watch_flags_an_agent_from_its_stored_turns() {
    let kit = Kit::new().await;
    let task = kit.add_task("Parse the config").await;
    kit.add_agent("builder-01").await;
    let store = &kit.ctx.store;
    store.set_agent_work("builder-01", Some(&task), None).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    let session = store.start_agent_session("builder-01", "task", Some(&task), "packet").await.unwrap();
    let s = Session::default()
        .call(1, "read", json!({"path": "a"}), "Error: a is outside your workspace")
        .call(2, "read", json!({"path": "a"}), "Error: a is outside your workspace")
        .call(3, "read", json!({"path": "a"}), "Error: a is outside your workspace");
    for (seq, _, m) in &s.messages {
        store.put_message("builder-01", session, *seq, &serde_json::to_string(m).unwrap(), None).await.unwrap();
    }
    for d in ["pause", "pause", "pause"] {
        kit.script.push(vote(d));
    }
    let mut events = kit.ctx.events.subscribe();
    let control: Arc<dyn AgentControl> = kit.control.clone();
    let watch = tokio::spawn(run_watch(kit.ctx.clone(), control));
    kit.ctx.emit(RunEvent::Agent { id: "builder-01".into() });
    loop {
        if let RunEvent::Escalation { agent, reason } = events.recv().await.unwrap() {
            assert_eq!(agent, "builder-01");
            assert!(reason.contains("three times in a row"), "{reason}");
            break;
        }
    }
    assert_eq!(kit.script.requests(), 2, "two agree: the third is not asked");
    let digest = crate::run::plan::testkit::text(&kit.script.seen()[0].messages[0]);
    assert!(digest.contains("# Agent builder-01 on T-001: Parse the config"), "{digest}");
    assert!(
        digest.contains("## Stored state\n\nthinking on T-001; doing nothing recorded; last stored activity"),
        "{digest}"
    );
    kit.ctx.shutdown.cancel();
    watch.await.unwrap();
}

#[test]
fn stale_activity_and_idle_task_holding_are_detected() {
    let (mut agent, _) = flagged();
    agent.updated_at = 1_000;
    assert_eq!(last_activity_at(&agent, Some(500)), 1_000, "the row's updated_at wins when newer");
    assert_eq!(last_activity_at(&agent, Some(5_000)), 5_000);
    assert_eq!(last_activity_at(&agent, None), 1_000);

    agent.state = AgentState::Idle;
    let now = 1_000 + 10 * 60_000;
    assert!(idle_with_task_stamp(&agent, now).is_some(), "idle 10m while holding T-001");
    assert!(idle_with_task_stamp(&agent, 1_000 + 4 * 60_000).is_none(), "under the 5 minute threshold");
    agent.state = AgentState::Thinking;
    assert!(idle_with_task_stamp(&agent, now).is_none(), "a working agent is not idle-with-task");
    agent.state = AgentState::Idle;
    agent.task_id = None;
    assert!(idle_with_task_stamp(&agent, now).is_none(), "no task held");
}

#[test]
fn a_call_the_machine_works_on_is_not_the_agents_silence() {
    let (mut agent, _) = flagged();
    agent.updated_at = 0;
    let works = |agent: &AgentRow, minutes: i64| machine_works(agent, minutes * 60_000);
    for (doing, is) in [
        ("finish", true),
        ("finish: the auditor reads it", true),
        ("try_test", true),
        ("shell: finish the build", false),
        ("finished.md", false),
        ("", false),
    ] {
        (agent.state, agent.doing) = (AgentState::Tool, doing.into());
        assert_eq!(works(&agent, 40), is, "{doing}");
        assert!(!works(&agent, 60), "{doing}: after an hour without a word it is stuck");
        agent.state = AgentState::Thinking;
        assert!(!works(&agent, 1), "{doing}");
    }
}

#[tokio::test]
async fn a_worker_working_with_no_task_is_flagged_as_a_ghost_session() {
    let kit = Kit::new().await;
    kit.add_agent("builder-03").await;
    let store = &kit.ctx.store;
    store.set_agent_activity("builder-03", AgentState::Thinking, "old-model").await.unwrap();
    assert!(matches!(check_agent(&kit.ctx, "builder-03", None, false).await.unwrap(), Checked::Away));
    let events = store.recent_events(5).await.unwrap();
    assert!(
        events.iter().any(|e| e.kind == HEALTH_EVENT_KIND && e.subject == "ghost:builder-03" && e.level == Level::Warn),
        "{events:?}"
    );
    // A control agent of `center` works without a task by design: never a ghost.
    store
        .upsert_agent(andaime_store::NewAgent {
            id: "master-plan".into(),
            run_id: kit.ctx.run_id,
            cluster: crate::run::control::CONTROL_CLUSTER.into(),
            role: "planner".into(),
        })
        .await
        .unwrap();
    store.set_agent_activity("master-plan", AgentState::Thinking, "plan").await.unwrap();
    assert!(matches!(check_agent(&kit.ctx, "master-plan", None, false).await.unwrap(), Checked::Away));
    let events = store.recent_events(10).await.unwrap();
    assert!(!events.iter().any(|e| e.subject == "ghost:master-plan"), "{events:?}");
}

#[tokio::test]
async fn an_agent_health_condition_is_noted_once_and_cleared() {
    let kit = Kit::new().await;
    kit.add_agent("builder-01").await;
    let agent = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
    let note = |stamp: &'static str| {
        let ctx = kit.ctx.clone();
        let agent = agent.clone();
        async move {
            note_agent_condition(
                &ctx,
                &agent,
                "stale_working",
                stamp,
                Level::Warn,
                "builder-01 is stale".into(),
                "detail".into(),
            )
            .await;
        }
    };
    note("1:0").await;
    note("1:0").await;
    let health = |events: &[andaime_store::EventRow]| events.iter().filter(|e| e.kind == HEALTH_EVENT_KIND).count();
    let events = kit.ctx.store.recent_events(20).await.unwrap();
    assert_eq!(health(&events), 1, "the same stamp is recorded once: {events:?}");
    assert_eq!(events[0].subject, "stale_working:builder-01");

    clear_agent_condition(&kit.ctx, "builder-01", "stale_working").await;
    clear_agent_condition(&kit.ctx, "builder-01", "stale_working").await;
    let events = kit.ctx.store.recent_events(20).await.unwrap();
    assert_eq!(health(&events), 2, "one enter, one clear: {events:?}");
    assert!(events.iter().any(|e| e.kind == HEALTH_EVENT_KIND && e.title.starts_with(HEALTH_CLEARED_PREFIX)));
    let triage = crate::run::desk::rules::triage(events, &crate::run::desk::rules::Facts::default());
    assert!(triage.machine.iter().all(|i| i.event.kind != HEALTH_EVENT_KIND));

    note("1:1").await;
    let events = kit.ctx.store.recent_events(20).await.unwrap();
    assert_eq!(health(&events), 3, "a later episode is noted again");
}
