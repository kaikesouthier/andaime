use super::*;
use crate::testing::store;
use crate::{AgentState, NewAgent};
use serde_json::json;

fn card(run_id: i64, kind: CardKind, title: &str) -> NewCard {
    NewCard {
        run_id,
        kind,
        matter: Matter::Spend,
        source: "desk".into(),
        title: title.into(),
        line: String::new(),
        options: json!([{"key": "a", "label": "Raise it"}]),
        details: String::new(),
        waiting: String::new(),
        covers: vec![3, 4],
        asks: Vec::new(),
    }
}

#[tokio::test]
async fn a_card_is_answered_once_and_leaves_the_desk() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let id = s.add_card(card(run, CardKind::Decision, "Raise the cap?")).await.unwrap();
    let open = s.open_cards(run).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].id, open[0].kind, open[0].matter), (id, CardKind::Decision, Matter::Spend));
    assert_eq!(open[0].covers, [3, 4]);
    assert_eq!(open[0].options[0]["label"], "Raise it");
    assert!(s.answer_card(id, "a").await.unwrap());
    assert!(!s.answer_card(id, "a").await.unwrap(), "a second answer is refused");
    assert!(!s.close_card(id, "late").await.unwrap());
    let row = s.card(id).await.unwrap().unwrap();
    assert_eq!((row.state, row.answer.as_deref()), (CardState::Answered, Some("a")));
    assert!(s.open_cards(run).await.unwrap().is_empty());
    assert!(s.card(id + 100).await.unwrap().is_none());
    assert!(s.reopen_card(id).await.unwrap(), "an answer whose action failed is taken back");
    assert!(!s.reopen_card(id).await.unwrap(), "only an answered card reopens");
    let row = s.card(id).await.unwrap().unwrap();
    assert_eq!((row.state, row.answer), (CardState::Open, None));
    assert!(s.answer_card(id, "b").await.unwrap());
}

#[tokio::test]
async fn one_answer_settles_an_item_for_every_project() {
    let (_d, s) = store().await;
    let (one, two) = (s.current_run("one").await.unwrap().id, s.current_run("two").await.unwrap().id);
    let asked = s.add_card(card(one, CardKind::Decision, "Pay it?")).await.unwrap();
    let closed = NewCard { covers: vec![9], ..card(one, CardKind::Status, "Workers are away") };
    let closed = s.add_card(closed).await.unwrap();
    assert!(s.close_card(closed, "resolved").await.unwrap());
    assert!(s.settled_covers(two).await.unwrap().is_empty(), "nobody answered, and a closed card is its run's own");
    assert!(s.answer_card(asked, "a").await.unwrap());
    assert_eq!(s.settled_covers(two).await.unwrap(), HashSet::from([3, 4]));
    assert_eq!(s.settled_covers(one).await.unwrap(), HashSet::from([3, 4, 9]));
    assert!(s.reopen_card(asked).await.unwrap(), "its action failed");
    assert!(s.settled_covers(two).await.unwrap().is_empty(), "so it is open for all again");
}

#[tokio::test]
async fn a_card_that_answers_questions_merges_them() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let ask = s.add_card(NewCard { source: "overseer".into(), ..card(run, CardKind::Decision, "Go past M0?") });
    let ask = ask.await.unwrap();
    let other = s.add_card(card(run, CardKind::Status, "Spend past target")).await.unwrap();
    let merged = NewCard { asks: vec![ask], ..card(run, CardKind::Decision, "Continue into M1?") };
    let id = s.add_card(merged).await.unwrap();
    let open: Vec<i64> = s.open_cards(run).await.unwrap().iter().map(|c| c.id).collect();
    assert_eq!(open, [other, id]);
    let folded = s.merged_cards(id).await.unwrap();
    assert_eq!(folded.len(), 1);
    let recent: Vec<i64> = s.recent_cards(run, 2).await.unwrap().iter().map(|c| c.id).collect();
    assert_eq!(recent, [id, other], "newest first, any state");
    assert_eq!((folded[0].id, folded[0].state), (ask, CardState::Merged));
    assert!(s.close_card(other, "resolved").await.unwrap());
    assert_eq!(s.card(other).await.unwrap().unwrap().closed_why, "resolved");
}

#[tokio::test]
async fn the_desk_keeps_a_bounded_number_of_open_cards() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let first = s.add_card(card(run, CardKind::Status, "first")).await.unwrap();
    for i in 0..MAX_OPEN_CARDS {
        s.add_card(card(run, CardKind::Status, &format!("status {i}"))).await.unwrap();
    }
    let open = s.open_cards(run).await.unwrap();
    assert_eq!(open.len(), MAX_OPEN_CARDS as usize);
    assert!(open.iter().all(|c| c.id != first), "the oldest status card made room");
}

#[tokio::test]
async fn card_answers_record_actor_attribution_and_reopen_clears_it() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let id = s.add_card(card(run, CardKind::Decision, "Raise the cap?")).await.unwrap();
    assert_eq!(s.card_attribution(id).await.unwrap().unwrap(), CardAttribution::default());
    assert!(
        s.answer_card_as(
            id,
            CardAnswer {
                option: "a",
                answered_by: Some("u-maya"),
                answered_by_name: "Maya",
                answered_role: "operator",
                answered_via: "session",
            },
        )
        .await
        .unwrap()
    );
    let attribution = s.card_attribution(id).await.unwrap().unwrap();
    assert_eq!(attribution.answered_by.as_deref(), Some("u-maya"));
    assert_eq!(attribution.answered_by_name, "Maya");
    assert_eq!(attribution.answered_role, "operator");
    assert_eq!(attribution.answered_via, "session");
    assert!(s.reopen_card(id).await.unwrap());
    assert_eq!(s.card_attribution(id).await.unwrap().unwrap(), CardAttribution::default());
    assert!(s.card_attribution(id + 100).await.unwrap().is_none());

    // The legacy wrapper attributes the answer to the owner token.
    assert!(s.answer_card(id, "b").await.unwrap());
    let owner = s.card_attribution(id).await.unwrap().unwrap();
    assert_eq!(
        (owner.answered_by.as_deref(), owner.answered_by_name.as_str(), owner.answered_via.as_str()),
        (Some("owner"), "Owner", "owner_token")
    );
}

#[tokio::test]
async fn cards_of_an_inactive_run_are_not_open_and_close_keeps_history() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let first = s.add_card(card(run, CardKind::Decision, "Go on?")).await.unwrap();
    let second = s.add_card(card(run, CardKind::Status, "Spend is high")).await.unwrap();
    assert_eq!(s.open_cards(run).await.unwrap().len(), 2);

    s.finish_run(run, None, "done").await.unwrap();
    assert!(s.open_cards(run).await.unwrap().is_empty(), "a finished run offers no card");
    assert_eq!(s.open_cards_any(run).await.unwrap().len(), 2, "until they are closed, the rows stay open");

    assert_eq!(s.close_cards(run, "the run is done").await.unwrap(), 2);
    for id in [first, second] {
        let row = s.card(id).await.unwrap().unwrap();
        assert_eq!((row.state, row.closed_why.as_str()), (CardState::Closed, "the run is done"));
    }
    assert_eq!(s.close_cards(run, "again").await.unwrap(), 0, "closing twice changes nothing");
    assert!(s.recent_cards(run, 10).await.unwrap().iter().any(|c| c.id == first), "history keeps the card");
    assert_eq!(s.settled_covers(run).await.unwrap(), HashSet::from([3, 4]), "its covered items stay settled");
}

#[tokio::test]
async fn a_paused_run_offers_no_card_until_it_resumes() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let id = s.add_card(card(run, CardKind::Decision, "Raise the cap?")).await.unwrap();
    s.set_run_paused(run, true).await.unwrap();
    assert!(s.open_cards(run).await.unwrap().is_empty(), "a paused run offers no card");
    assert_eq!(s.open_cards_any(run).await.unwrap().len(), 1);
    s.set_run_paused(run, false).await.unwrap();
    assert_eq!(s.open_cards(run).await.unwrap().remove(0).id, id);
}

#[tokio::test]
async fn inactive_open_cards_are_listed_for_housekeeping() {
    let (_d, s) = store().await;
    let active = s.current_run("active").await.unwrap().id;
    let kept = s.add_card(card(active, CardKind::Decision, "Still open")).await.unwrap();
    let done = s.current_run("done").await.unwrap().id;
    let done_card = s.add_card(card(done, CardKind::Decision, "Finished")).await.unwrap();
    s.finish_run(done, None, "done").await.unwrap();
    let paused = s.current_run("paused").await.unwrap().id;
    let paused_card = s.add_card(card(paused, CardKind::Decision, "Paused")).await.unwrap();
    s.set_run_paused(paused, true).await.unwrap();
    let replaced = s.current_run("replaced").await.unwrap().id;
    let replaced_card = s.add_card(card(replaced, CardKind::Decision, "Replaced")).await.unwrap();
    s.new_run("replaced").await.unwrap();
    s.ensure_project("arch", "Arch").await.unwrap();
    let archived = s.current_run("arch").await.unwrap().id;
    let archived_card = s.add_card(card(archived, CardKind::Decision, "Archived")).await.unwrap();
    s.update_project_state("arch", crate::ProjectState::Archived).await.unwrap();

    let inactive: Vec<i64> = s.open_cards_of_inactive_runs().await.unwrap().into_iter().map(|c| c.id).collect();
    assert_eq!(inactive, [done_card, paused_card, replaced_card, archived_card], "oldest first");
    assert!(!inactive.contains(&kept), "an active run's card stays");
    assert!(s.open_cards(archived).await.unwrap().is_empty(), "an archived project offers no card");
}

#[tokio::test]
async fn attention_facts_read_agents_tasks_and_good_calls() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    s.upsert_agent(NewAgent { id: "builder-01".into(), run_id: run, cluster: "c".into(), role: "builder".into() })
        .await
        .unwrap();
    let facts = s.attention_facts(run, vec!["builder-01".into(), "T-404".into()]).await.unwrap();
    let agent = &facts.agents["builder-01"];
    assert_eq!((agent.state, agent.session_started), (AgentState::Idle, 0));
    assert!(facts.tasks.is_empty() && facts.last_ok_call.is_empty());
}

/// What is looked up for a subject is what a read of every agent, task and call of the run
/// says about it, and the last good call is one step in its index.
#[tokio::test]
async fn attention_facts_by_subject_are_the_whole_runs_facts_about_it() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    let other = s.current_run("other").await.unwrap().id;
    s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at) VALUES ('w-01', 1, 'n', 'f', 't', 1);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES
                     ('T-001', {run}, 'c', 't', 'running', 10), ('T-002', {run}, 'c', 't', 'merged', 20),
                     ('T-003', {run}, 'c', 't', 'gate', 30), ('T-004', {other}, 'c', 't', 'running', 40);
                 INSERT INTO agents (id, run_id, cluster, role, state, updated_at, worker_id, task_id) VALUES
                     ('builder-01', {run}, 'c', 'builder', 'tool', 1, 'w-01', 'T-001'),
                     ('builder-02', {run}, 'c', 'builder', 'paused', 1, NULL, NULL),
                     ('builder-03', {run}, 'c', 'builder', 'idle', 1, NULL, 'T-404'),
                     ('builder-04', {other}, 'c', 'builder', 'tool', 1, 'w-01', 'T-004');
                 INSERT INTO agent_sessions (agent_id, session, kind, started_at) VALUES
                     ('builder-01', 1, 'task', 5), ('builder-01', 2, 'task', 15), ('builder-02', 1, 'task', 7);
                 INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at, done_at) VALUES
                     ('a', 'w-01', 'shell', '{{}}', 1, 'done', 'builder-01', 11, 12),
                     ('b', 'w-01', 'shell', '{{}}', 1, 'done', 'builder-01', 13, 14),
                     ('c', 'w-01', 'shell', '{{}}', 1, 'failed', 'builder-01', 15, 16),
                     ('d', 'w-01', 'shell', '{{}}', 1, 'sent', 'builder-02', 17, NULL),
                     ('e', 'w-01', 'shell', '{{}}', 1, 'done', 'gate', 18, 19);"
            ))
            .ctx("seed")
        })
        .await
        .unwrap();

    let whole =
        s.db.read(move |c| {
            let mut whole = AttentionFacts::default();
            let read = ("prepare", "read");
            let agents = query_all(
                c,
                "SELECT a.id, a.state, a.worker_id, a.task_id,
                            COALESCE((SELECT MAX(s.started_at) FROM agent_sessions s WHERE s.agent_id = a.id), 0)
                     FROM agents a WHERE a.run_id = ?1",
                [run],
                |r| {
                    let fact = AgentFact {
                        state: r.get(1)?,
                        worker_id: r.get(2)?,
                        task_id: r.get(3)?,
                        session_started: r.get(4)?,
                    };
                    Ok((r.get(0)?, fact))
                },
                read,
            )?;
            whole.agents = agents.into_iter().collect();
            let tasks = "SELECT id, state, updated_at FROM tasks WHERE run_id = ?1";
            whole.tasks =
                query_all(c, tasks, [run], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))), read)?.into_iter().collect();
            let calls = "SELECT requested_by, MAX(done_at) FROM execs WHERE state = 'done' GROUP BY requested_by";
            whole.last_ok_call = query_all(c, calls, [], |r| Ok((r.get(0)?, r.get(1)?)), read)?.into_iter().collect();
            Ok(whole)
        })
        .await
        .unwrap();
    for subject in ["builder-01", "builder-02", "builder-03", "builder-04", "T-001", "T-002", "T-003", "T-004", "w-01"]
    {
        let facts = s.attention_facts(run, vec![subject.into()]).await.unwrap();
        assert_eq!(facts.agents.get(subject), whole.agents.get(subject), "{subject}");
        let agent = whole.agents.get(subject);
        // Only an agent's own calls are asked about.
        let ok = agent.and_then(|_| whole.last_ok_call.get(subject));
        assert_eq!(facts.last_ok_call.get(subject), ok, "{subject}");
        for task in [Some(subject), agent.and_then(|a| a.task_id.as_deref())].into_iter().flatten() {
            assert_eq!(facts.tasks.get(task), whole.tasks.get(task), "{subject}: {task}");
        }
    }
    assert_eq!(whole.last_ok_call["builder-01"], 14);
    assert!(s.attention_facts(run, Vec::new()).await.unwrap().agents.is_empty(), "nothing else is read");

    let plan: Vec<String> =
        s.db.read(|c| {
            query_all(
                c,
                &format!("EXPLAIN QUERY PLAN {LAST_OK_CALL}"),
                ["builder-01"],
                |r| r.get(3),
                ("prepare a plan", "read a plan"),
            )
        })
        .await
        .unwrap();
    assert!(plan.iter().any(|l| l.contains("COVERING INDEX execs_last_ok (requested_by=?)")), "{plan:?}");
}
