use super::runs::{LAST_RUNS, LOGS_KEPT, RUN_COLS};
use super::*;
use crate::testing::store;
use crate::{BatchOptions, NewAgent, NewTask, TaskData};
use serde_json::json;

fn data(says: &str, steps: &[&str]) -> OutcomeData {
    let step = |s: &&str| OutcomeStep { says: (*s).into(), door: "front".into(), ..OutcomeStep::default() };
    OutcomeData {
        says: says.into(),
        kind: "journey".into(),
        steps: steps.iter().map(step).collect(),
        ..OutcomeData::default()
    }
}

fn found(outcome: &str, task: Option<&str>, result: ProofResult, green: u32) -> NewProofRun {
    NewProofRun {
        project: "p".into(),
        outcome: outcome.into(),
        proof: 1,
        recipe: 1,
        commit: "c1".into(),
        worker: "w-1".into(),
        task: task.map(str::to_owned),
        result,
        green,
        detail: String::new(),
        log: "listening".into(),
        began: 1,
        ms: 5,
    }
}

#[tokio::test]
async fn outcomes_come_in_order_and_new_steps_start_the_count_over() {
    let (_dir, s) = store().await;
    s.put_outcome("p", "B", 2, data("b", &["one"])).await.unwrap();
    s.put_outcome("p", "A", 1, data("a", &["one", "two"])).await.unwrap();
    s.put_outcome("q", "A", 1, data("another project's", &["one"])).await.unwrap();
    s.outcome_reached("p", "A", 1).await.unwrap();
    s.outcome_new_approach("p", "A").await.unwrap();
    // New words for the sentence keep what was reached; new steps do not.
    let mut better = data("a, better said", &["one", "two"]);
    better.steps[1].needs = vec!["B".into()];
    s.put_outcome("p", "A", 3, better).await.unwrap();
    let all = s.outcomes("p").await.unwrap();
    assert_eq!(all.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), ["B", "A"]);
    assert_eq!((all[1].best, all[1].approach, all[1].data.says.as_str()), (1, 2, "a, better said"));
    assert_eq!(all[1].data.all_needs().collect::<Vec<_>>(), ["B"]);
    assert_eq!(all[1].data.needs_of(1).count(), 0, "its first step can start");
    s.put_outcome("p", "A", 3, data("a", &["one", "three"])).await.unwrap();
    let a = s.outcomes("p").await.unwrap().remove(1);
    assert_eq!((a.best, a.approach, a.steps()), (0, 1, 2));
}

#[tokio::test]
async fn the_owners_answer_ends_the_wait_and_stays_with_the_outcome() {
    let (_dir, s) = store().await;
    s.put_outcome("p", "A", 1, data("a", &["one"])).await.unwrap();
    assert!(!s.answer_outcome("p", "A", "5 euro").await.unwrap(), "it waits for nothing");
    s.set_outcome_state("p", "A", OutcomeState::Waits, "It needs your prices").await.unwrap();
    assert!(!s.answer_outcome("p", "B", "5 euro").await.unwrap(), "there is no such outcome");
    assert!(s.answer_outcome("p", "A", "5 euro").await.unwrap());
    let a = s.outcomes("p").await.unwrap().remove(0);
    assert_eq!((a.state, a.why.as_str(), a.data.answer.as_str()), (OutcomeState::Active, "", "5 euro"));
    // Better words leave the answer alone.
    s.put_outcome("p", "A", 1, data("a, better said", &["one"])).await.unwrap();
    assert_eq!(s.outcomes("p").await.unwrap()[0].data.answer, "5 euro");

    s.set_outcome_state("p", "A", OutcomeState::Stuck, "nobody could write its test").await.unwrap();
    assert!(s.answer_outcome("p", "A", "6 euro").await.unwrap(), "a word helps where all are stuck");
    let a = s.outcomes("p").await.unwrap().remove(0);
    assert_eq!((a.state, a.data.answer.as_str()), (OutcomeState::Active, "6 euro"));
}

#[tokio::test]
async fn what_the_owner_said_of_its_looks_holds_until_its_words_change() {
    let (_dir, s) = store().await;
    let looks = |steps: &[&str]| OutcomeData { kind: APPROVAL.into(), ..data("it looks finished", steps) };
    let look = async || s.outcomes("p").await.unwrap().remove(0).data.look;
    s.put_outcome("p", "A", 1, looks(&["the page /pricing"])).await.unwrap();
    assert!(!look().await.is_open(), "nobody asked yet");
    let asked = OwnerLook { asked: 5, ..OwnerLook::default() };
    assert!(asked.is_open() && s.set_owner_look("p", "A", asked.clone()).await.unwrap());
    let yes = OwnerLook { yes: Some("c1".into()), ..asked };
    assert!(!yes.is_open() && s.set_owner_look("p", "A", yes.clone()).await.unwrap());
    // It never comes with the words, and stays with them.
    let forged = OwnerLook { yes: Some("c9".into()), ..OwnerLook::default() };
    s.put_outcome("p", "A", 2, OutcomeData { look: forged.clone(), ..looks(&["the page /pricing"]) }).await.unwrap();
    assert_eq!(look().await, yes);
    s.put_outcome("p", "A", 2, OutcomeData { look: forged.clone(), ..looks(&["the page /plans"]) }).await.unwrap();
    assert_eq!(look().await, OwnerLook::default());

    assert!(s.set_owner_look("p", "A", yes).await.unwrap());
    s.put_outcome("p", "A", 2, data("it looks finished", &["the page /plans"])).await.unwrap();
    assert_eq!(look().await, OwnerLook::default(), "a test says whether that works");
    assert!(!s.set_owner_look("p", "A", forged.clone()).await.unwrap());
    assert!(!s.set_owner_look("p", "B", forged).await.unwrap(), "there is no such outcome");
}

#[tokio::test]
async fn an_outcome_made_active_again_gets_a_first_approach() {
    let (_dir, s) = store().await;
    s.put_outcome("p", "A", 1, data("a", &["one"])).await.unwrap();
    assert!(!s.set_outcome_state("p", "A", OutcomeState::Active, "").await.unwrap(), "it is active");
    s.outcome_new_approach("p", "A").await.unwrap();
    assert!(s.set_outcome_state("p", "A", OutcomeState::Stuck, "step 1 never worked").await.unwrap());
    let a = s.outcomes("p").await.unwrap().remove(0);
    assert_eq!((a.state, a.why.as_str(), a.approach), (OutcomeState::Stuck, "step 1 never worked", 2));
    assert!(s.set_outcome_state("p", "A", OutcomeState::Active, "").await.unwrap());
    let b = s.outcomes("p").await.unwrap().remove(0);
    assert_eq!((b.state, b.why.as_str(), b.approach), (OutcomeState::Active, "", 1));
    assert!(b.mark_at >= a.mark_at);
    assert!(!s.set_outcome_state("p", "Z", OutcomeState::Stuck, "").await.unwrap(), "no such outcome");
}

#[tokio::test]
async fn an_outcome_taken_up_again_goes_on_counting_its_approaches() {
    let (_dir, s) = store().await;
    s.put_outcome("p", "A", 1, data("a", &["one"])).await.unwrap();
    assert!(!s.take_up_outcome("p", "A", true).await.unwrap(), "it is not stuck");
    s.outcome_new_approach("p", "A").await.unwrap();
    for (another, approach) in [(true, 3), (false, 3)] {
        s.set_outcome_state("p", "A", OutcomeState::Stuck, "no").await.unwrap();
        assert!(s.take_up_outcome("p", "A", another).await.unwrap());
        let a = s.outcomes("p").await.unwrap().remove(0);
        assert_eq!((a.state, a.why.as_str(), a.approach), (OutcomeState::Active, "", approach));
    }
}

#[tokio::test]
async fn the_last_good_run_is_one_on_main_with_as_many_steps() {
    let (_dir, s) = store().await;
    assert_eq!(s.last_good_run("p", "A", 1).await.unwrap(), None);
    for (commit, task, result, green) in [
        ("c1", None, ProofResult::Green, 2),
        ("c2", None, ProofResult::Wrong, 1),
        ("c3", None, ProofResult::Broken, 2),
        ("c4", Some("T-1"), ProofResult::Green, 2),
        ("c5", None, ProofResult::Wrong, 0),
        ("c6", None, ProofResult::TimedOut, 0),
    ] {
        let run = NewProofRun { commit: commit.into(), ..found("A", task, result, green) };
        s.add_proof_run(run).await.unwrap();
    }
    let commit = async |green| s.last_good_run("p", "A", green).await.unwrap().map(|r| r.run.commit);
    assert_eq!(commit(2).await.as_deref(), Some("c1"));
    assert_eq!(commit(1).await.as_deref(), Some("c2"));
    assert_eq!(commit(0).await.as_deref(), Some("c5"), "a build timeout is no good run");
    assert_eq!(commit(3).await, None);
}

#[tokio::test]
async fn a_proof_gains_a_version_only_when_it_changes() {
    let (_dir, s) = store().await;
    assert_eq!(s.proof("p", Some("A")).await.unwrap(), None);
    assert_eq!(s.put_proof("p", Some("A"), json!({"run": "a"}), "owner").await.unwrap(), 1);
    assert_eq!(s.put_proof("p", Some("A"), json!({"run": "a"}), "owner").await.unwrap(), 1);
    assert_eq!(s.put_proof("p", Some("A"), json!({"run": "b"}), "owner").await.unwrap(), 2);
    assert_eq!(s.put_proof("p", None, json!({"build": "make"}), "owner").await.unwrap(), 1, "the recipe's own");
    assert_eq!(s.proof("p", Some("A")).await.unwrap(), Some((2, json!({"run": "b"}))));
    assert_eq!(s.proof("p", None).await.unwrap(), Some((1, json!({"build": "make"}))));
    assert_eq!(s.put_proof("p", None, json!({"build": "just"}), "owner").await.unwrap(), 2);
    assert_eq!(s.recipe_at("p", 1).await.unwrap(), Some(json!({"build": "make"})), "an exam goes on with it");
    assert_eq!(s.recipe_at("p", 3).await.unwrap(), None);
    // One that is taken away is not there; the next one goes on counting.
    assert_eq!(s.dropped_proof("p", "A").await.unwrap(), None);
    s.drop_proof("p", "A", "list").await.unwrap();
    s.drop_proof("p", "A", "list").await.unwrap();
    assert_eq!(s.proof("p", Some("A")).await.unwrap(), None);
    assert_eq!(s.dropped_proof("p", "A").await.unwrap().unwrap().1, json!({"run": "b"}), "who writes the next has it");
    assert_eq!(s.put_proof("p", Some("A"), json!({"run": "b"}), "owner").await.unwrap(), 4);
    assert_eq!(s.dropped_proof("p", "A").await.unwrap(), None);
    assert!(s.proof("p", None).await.unwrap().is_some());
}

#[tokio::test]
async fn the_last_run_on_main_says_how_an_outcome_stands_and_old_logs_go() {
    let (_dir, s) = store().await;
    s.add_proof_run(found("A", None, ProofResult::Wrong, 1)).await.unwrap();
    s.add_proof_run(found("B", None, ProofResult::NotStarted, 0)).await.unwrap();
    s.add_proof_run(found("A", None, ProofResult::Green, 2)).await.unwrap();
    s.add_proof_run(found("A", Some("T-1"), ProofResult::Wrong, 0)).await.unwrap();
    let last = s.last_proof_runs("p").await.unwrap();
    assert_eq!((last["A"].run.result, last["A"].run.green), (ProofResult::Green, 2), "a branch counts for nothing");
    assert_eq!(last["B"].run.result, ProofResult::NotStarted);
    // One that could not be started, whose proof failed, or whose build did not end in time says nothing of what
    // worked before.
    for silent in [ProofResult::NotStarted, ProofResult::Broken, ProofResult::TimedOut] {
        s.add_proof_run(found("C", None, silent, 0)).await.unwrap();
        assert!(s.last_telling_run("p", "C").await.unwrap().is_none());
    }
    s.add_proof_run(found("C", None, ProofResult::Wrong, 1)).await.unwrap();
    s.add_proof_run(found("C", None, ProofResult::NotStarted, 0)).await.unwrap();
    s.add_proof_run(found("C", Some("T-1"), ProofResult::Green, 2)).await.unwrap();
    assert_eq!(s.last_telling_run("p", "C").await.unwrap().unwrap().run.result, ProofResult::Wrong);
    let own = s.proof_runs_of_task("T-1").await.unwrap();
    assert_eq!((own.len(), own[0].run.log.as_str()), (2, "listening"));
    for _ in 0..LOGS_KEPT {
        s.add_proof_run(found("A", None, ProofResult::Green, 2)).await.unwrap();
    }
    assert_eq!(s.proof_runs_of_task("T-1").await.unwrap()[0].run.log, "");
    assert_eq!(s.last_proof_runs("p").await.unwrap()["A"].run.log, "listening");
    assert_eq!(s.last_proof_runs("p").await.unwrap()["B"].run.log, "listening", "another outcome's log stays");
    s.put_proof("p", Some("B"), json!({"run": "b"}), "owner").await.unwrap();
    assert!(s.last_proof_runs("p").await.unwrap().contains_key("B"));
    s.drop_proof("p", "B", "owner").await.unwrap();
    assert!(!s.last_proof_runs("p").await.unwrap().contains_key("B"), "that proof is gone");
    assert!(s.last_proof_runs("p").await.unwrap().contains_key("A"));
}

/// Every page and every pass of the prover asks for these: no row of the thousands of runs, and no
/// proof that is still there, may be read for them.
#[tokio::test]
async fn the_last_runs_are_found_in_their_index_alone() {
    let (_dir, s) = store().await;
    let plan =
        s.db.read(|c| {
            let sql = format!("EXPLAIN QUERY PLAN {}", LAST_RUNS.replace("{RUN_COLS}", RUN_COLS));
            query_all(c, &sql, ["p"], |r| r.get::<_, String>(3), ("prepare", "explain"))
        })
        .await
        .unwrap();
    let of_runs = plan.iter().filter(|l| l.contains("COVERING INDEX proof_runs_on_main")).count();
    assert_eq!(of_runs, 2, "{plan:#?}");
    assert!(plan.iter().any(|l| l.contains("COVERING INDEX proofs_taken_away")), "{plan:#?}");
    assert!(plan.iter().any(|l| l.contains("SEARCH proof_runs USING INTEGER PRIMARY KEY")), "{plan:#?}");
}

/// One read for the whole list says the same as one for each outcome.
#[tokio::test]
async fn the_proofs_and_tasks_of_all_outcomes_come_at_once() {
    let (_dir, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let faults = |n: usize| json!({"pretend": {"faults": vec!["a wrong one"; n]}});
    s.put_proof("p", None, json!({"build": "make"}), "owner").await.unwrap();
    for (outcome, n) in [("A", 2), ("A", 3), ("B", 1), ("C", 0)] {
        s.put_proof("p", Some(outcome), faults(n), "owner").await.unwrap();
    }
    s.put_proof("p", Some("D"), json!({"run": "d"}), "owner").await.unwrap();
    s.put_proof("other", Some("A"), faults(9), "owner").await.unwrap();
    s.drop_proof("p", "B", "owner").await.unwrap();
    let now = s.proofs_now("p").await.unwrap();
    let of = |id: &str| now.get(id).map(|p| (p.version, p.faults));
    assert_eq!(
        [of("A"), of("B"), of("C"), of("D"), of("")],
        [Some((2, 3)), None, Some((1, 0)), Some((1, 0)), Some((1, 0))]
    );

    let task = |key: &str, outcome: Option<&str>| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: key.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { outcome: outcome.map(str::to_owned), ..TaskData::default() },
    };
    let tasks = vec![task("one", Some("A")), task("two", None), task("three", Some("A")), task("four", Some("B"))];
    s.add_tasks(run, tasks).await.unwrap().unwrap();
    let by = s.tasks_by_outcome(run).await.unwrap();
    assert_eq!(by.len(), 2);
    for id in ["A", "B"] {
        assert_eq!(by[id], s.outcome_tasks(run, id).await.unwrap());
    }
    assert_eq!(by["A"].len(), 2);
}

#[tokio::test]
async fn work_on_an_outcome_stays_its_work_when_it_is_split() {
    let (_dir, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let task = |key: &str, outcome: Option<&str>| NewTask {
        key: key.into(),
        cluster: "c".into(),
        title: key.into(),
        kind: "build".into(),
        priority: "path".into(),
        deps: Vec::new(),
        data: TaskData { outcome: outcome.map(str::to_owned), ..TaskData::default() },
    };
    let ids = s.add_tasks(run, vec![task("slice", Some("A")), task("other", None)]).await.unwrap().unwrap();
    let split = BatchOptions { replaces: Some(ids[0].clone()), marker: None };
    let pieces = s.add_tasks_with(run, vec![task("x", None), task("y", None)], split).await.unwrap().unwrap();
    let of: Vec<_> = s.outcome_tasks(run, "A").await.unwrap();
    assert_eq!(of.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), [vec![ids[0].clone()], pieces].concat());
    assert!(of.iter().all(|t| t.data.outcome.as_deref() == Some("A")));
    assert_eq!(of.iter().filter(|t| t.state.is_open()).count(), 2);

    // Who had which of them stays known, whoever has it now.
    for (n, agent) in ["b-1", "b-2", "b-1"].into_iter().enumerate() {
        let agent = NewAgent { id: agent.into(), run_id: run, cluster: "c".into(), role: "builder".into() };
        s.upsert_agent(agent.clone()).await.unwrap();
        let on = if n == 1 { &of[1].id } else { &of[0].id };
        s.start_agent_session(&agent.id, "task", Some(on), "packet").await.unwrap();
    }
    let had = [(of[0].id.clone(), "b-1".to_owned()), (of[1].id.clone(), "b-2".to_owned())];
    assert_eq!(s.outcome_agents(run, "A").await.unwrap(), had);
    assert!(s.outcome_agents(run, "B").await.unwrap().is_empty());
}
