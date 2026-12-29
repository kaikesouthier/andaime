//! A session goes on where it stopped.

use super::*;
use crate::agents::testkit::with_agent;

#[tokio::test]
async fn a_session_resumes_from_its_packet_and_checkpoint() {
    let (_d, s, _) = with_agent().await;
    let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
    for seq in 1..=5u64 {
        s.put_message("builder-01", n, seq, &format!("m{seq}"), Some("qwen")).await.unwrap();
    }
    s.put_message("builder-01", n, 5, "m5 again", None).await.unwrap();
    let rows = s.agent_session("builder-01", n).await.unwrap().unwrap();
    assert_eq!(rows.messages.len(), 6);
    assert_eq!(rows.messages[5].1, "m5 again", "a repeat replaces");
    s.put_checkpoint("builder-01", n, 4, "summary").await.unwrap();
    let rows = s.agent_session("builder-01", n).await.unwrap().unwrap();
    let seqs: Vec<u64> = rows.messages.iter().map(|(s, _)| *s).collect();
    assert_eq!(seqs, [0, 4, 5], "the packet and the turns from the checkpoint on");
    assert_eq!(rows.checkpoint, Some((4, "summary".into())));
    assert_eq!((rows.compactions, rows.task_id.as_deref()), (1, Some("T-001")));
    s.end_agent_session("builder-01", n, "finished").await.unwrap();
    assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "finished");
    assert!(s.agent_session("builder-01", 99).await.unwrap().is_none());
}

#[tokio::test]
async fn a_session_is_read_along_after_a_seq_newest_last() {
    let (_d, s, _) = with_agent().await;
    let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
    let ask = r#"{"role":"assistant","tool_calls":[{"id":"c1","name":"read","arguments":"{}"}]}"#;
    s.put_message("builder-01", n, 1, ask, Some("qwen")).await.unwrap();
    for seq in 2..=6u64 {
        s.put_message("builder-01", n, seq, &format!("m{seq}"), None).await.unwrap();
    }
    let seqs = |t: &SessionTail| t.messages.iter().map(|(seq, _, _)| *seq).collect::<Vec<_>>();
    let all = s.session_tail("builder-01", n, None, 100).await.unwrap().unwrap();
    assert_eq!((seqs(&all), all.skipped, all.asked.as_deref()), (vec![0, 1, 2, 3, 4, 5, 6], 0, None));
    assert_eq!((all.kind.as_str(), all.task_id.as_deref(), all.ended.as_str()), ("task", Some("T-001"), ""));
    assert!(all.started_at > 0 && all.messages[0].1 > 0);

    let newest = s.session_tail("builder-01", n, None, 3).await.unwrap().unwrap();
    assert_eq!((seqs(&newest), newest.skipped), (vec![4, 5, 6], 4), "the newest, oldest first");
    let none = s.session_tail("builder-01", n, None, 0).await.unwrap().unwrap();
    assert_eq!((none.messages.len(), none.skipped), (0, 7), "a zero limit still counts what it left out");
    let after = s.session_tail("builder-01", n, Some(2), 100).await.unwrap().unwrap();
    assert_eq!((seqs(&after), after.asked.as_deref()), (vec![3, 4, 5, 6], Some(ask)));
    assert!(s.session_tail("builder-01", n, Some(6), 100).await.unwrap().unwrap().messages.is_empty());

    s.put_checkpoint("builder-01", n, 5, "summary").await.unwrap();
    let compacted = s.session_tail("builder-01", n, None, 100).await.unwrap().unwrap();
    assert_eq!((seqs(&compacted), compacted.checkpoint), (vec![0, 5, 6], Some((5, "summary".into()))));
    assert_eq!(s.session_tail("builder-01", n, Some(5), 100).await.unwrap().unwrap().asked, None);
    assert!(s.session_tail("builder-01", 99, None, 100).await.unwrap().is_none());
}

#[tokio::test]
async fn an_ended_session_carries_on_as_the_next_one_with_a_message() {
    let (_d, s, _) = with_agent().await;
    let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
    for seq in 1..=5u64 {
        s.put_message("builder-01", n, seq, &format!("m{seq}"), Some("qwen")).await.unwrap();
    }
    s.put_checkpoint("builder-01", n, 4, "summary").await.unwrap();
    s.end_agent_session("builder-01", n, "finished").await.unwrap();
    let other = s.start_agent_session("builder-01", "task", Some("T-002"), "other").await.unwrap();
    s.end_agent_session("builder-01", other, "finished").await.unwrap();
    assert_eq!(s.last_task_session("builder-01", "task", "T-001").await.unwrap(), Some((n, "finished".into())));

    let next = s.continue_agent_session("builder-01", n, "why").await.unwrap();
    assert_eq!(next, 3, "a new number: the latest session is the one the agent works in");
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().session, next);
    let rows = s.agent_session("builder-01", next).await.unwrap().unwrap();
    let got: Vec<(u64, &str)> = rows.messages.iter().map(|(seq, m)| (*seq, m.as_str())).collect();
    assert_eq!(got, [(0, "packet"), (4, "m4"), (5, "m5"), (6, "why")]);
    assert_eq!((rows.checkpoint, rows.compactions), (Some((4, "summary".into())), 1));
    assert_eq!((rows.task_id.as_deref(), rows.ended.as_str()), (Some("T-001"), ""));
    assert_eq!(s.last_task_session("builder-01", "task", "T-001").await.unwrap(), Some((next, String::new())));
    assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "finished", "the old one stays");
    assert!(s.continue_agent_session("builder-01", 99, "x").await.is_err());
    assert_eq!(s.last_task_session("builder-01", "task", "T-009").await.unwrap(), None);
}

/// Seen live: nine of sixteen builders were lost for good within two days, one for each task that
/// took more turns than a session has. Others finished every one of those tasks.
#[tokio::test]
async fn an_agent_out_of_turns_is_free_and_its_task_is_held_when_it_happens_again() {
    let (_d, s, run) = with_agent().await;
    let task = crate::NewTask { key: "a".into(), cluster: "build".into(), ..crate::NewTask::default() };
    s.add_tasks(run, vec![task]).await.unwrap().unwrap();
    for (expected, state) in
        [(OutOfTurns::Queued, crate::TaskState::Ready), (OutOfTurns::Held, crate::TaskState::Paused)]
    {
        assert!(s.claim_task("T-001", "builder-01", crate::TaskData::default()).await.unwrap());
        s.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
        let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
        s.set_agent_activity("builder-01", AgentState::Tool, "shell").await.unwrap();
        assert_eq!(s.out_of_turns("builder-01", "T-001", n, "200 turns", 2).await.unwrap(), expected);
        let t = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((t.state, t.owner), (state, None));
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.state, a.task_id, a.doing.as_str()), (AgentState::Idle, None, ""));
        assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "out_of_turns");
        let failure = t.data.last_failure.map(|f| (f.class, f.reason));
        assert_eq!(failure, (state == crate::TaskState::Paused).then(|| (FailureClass::TaskCode, "200 turns".into())));
    }

    // Whoever paused the agent meanwhile is still obeyed.
    s.set_agent_hold("builder-01", AgentState::Paused, "Paused by the owner.").await.unwrap();
    assert_eq!(s.out_of_turns("builder-01", "T-001", 2, "x", 2).await.unwrap(), OutOfTurns::MovedOn);
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().state, AgentState::Paused);
}

#[tokio::test]
async fn a_park_never_takes_a_task_that_moved_on() {
    let (_d, s, run) = with_agent().await;
    let task = crate::NewTask { key: "a".into(), cluster: "build".into(), ..crate::NewTask::default() };
    s.add_tasks(run, vec![task]).await.unwrap().unwrap();
    assert!(s.claim_task("T-001", "builder-01", crate::TaskData::default()).await.unwrap());
    s.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
    let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();

    // The task moved to another agent meanwhile: the park ends the session and pauses the
    // agent, but the task stays with its new owner.
    s.set_task_state("T-001", crate::TaskState::Ready, Some(None)).await.unwrap();
    assert!(s.claim_task("T-001", "builder-02", crate::TaskData::default()).await.unwrap());
    assert!(!s.park_agent("builder-01", "T-001", Some((n, "out_of_turns")), "used 50 turns").await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner.as_deref()), (crate::TaskState::Running, Some("builder-02")));
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.state, a.task_id, a.paused_reason.as_str()), (AgentState::Paused, None, "used 50 turns"));
    assert_eq!(s.agent_session("builder-01", n).await.unwrap().unwrap().ended, "out_of_turns");

    // One that used its turns is free again, and its session's task stays where it is.
    s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
    let n = s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
    assert_eq!(s.out_of_turns("builder-01", "T-001", n, "x", 1).await.unwrap(), OutOfTurns::MovedOn);
    assert_eq!(s.task("T-001").await.unwrap().unwrap().owner.as_deref(), Some("builder-02"));

    // Its own task goes back to the queue.
    s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
    assert!(s.release_task("T-001", "builder-02").await.unwrap());
    assert!(!s.release_task("T-001", "builder-02").await.unwrap(), "only a running task");
    assert!(s.claim_task("T-001", "builder-01", crate::TaskData::default()).await.unwrap());
    s.set_agent_work("builder-01", Some("T-001"), None).await.unwrap();
    assert!(s.park_agent("builder-01", "T-001", None, "the checkout failed").await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (crate::TaskState::Ready, None));
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().task_id, None);
}
