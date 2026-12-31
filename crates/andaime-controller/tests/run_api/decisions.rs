//! What the owner decides: answers of the desk, outcomes, and the recipe.

use crate::rig::Rig;
use andaime_store::Store;
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desk_answers_attribute_the_actor_guard_spend_and_race_once() {
    use andaime_store::{CardKind, Matter, NewCard, NewUser, ProjectRole};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    let run_id = rig.ctx.run_id;
    for (id, name) in [("u-alice", "Alice"), ("u-olga", "Olga")] {
        s.create_user(NewUser {
            id,
            username: id,
            display_name: name,
            email: None,
            global_role: andaime_store::GlobalRole::Member,
            metadata: "{}",
        })
        .await
        .unwrap();
    }
    s.set_member("demo", "u-alice", ProjectRole::Operator, "owner").await.unwrap();
    s.set_member("demo", "u-olga", ProjectRole::Owner, "owner").await.unwrap();
    s.create_session_for_user("u-alice", "alice-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    s.create_session_for_user("u-olga", "olga-cookie", Duration::from_secs(600), "password", "password").await.unwrap();
    let (base, http) = (rig.base.clone(), rig.http.clone());
    let add_card = |s: Store, matter: Matter, title: String| async move {
        s.add_card(NewCard {
            run_id,
            kind: CardKind::Decision,
            matter,
            source: "desk".into(),
            title,
            line: String::new(),
            options: json!([{"key": "a", "label": "Yes", "consequence": "ok", "recommended": true, "action": {"kind": "answer"}}]),
            details: String::new(),
            waiting: String::new(),
            covers: Vec::new(),
            asks: Vec::new(),
        })
        .await
        .unwrap()
    };
    let decide = |http: reqwest::Client, base: String, cookie: &'static str, id: i64| async move {
        http.post(format!("{base}/api/decisions/D-{id}"))
            .header("cookie", cookie)
            .header("x-andaime-request", "1")
            .json(&json!({"option": "a"}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };

    // A spend card needs spend approval: an operator is refused, the project owner may answer.
    let spend_id = add_card(s.clone(), Matter::Spend, "Raise the cap?".into()).await;
    assert_eq!(decide(http.clone(), base.clone(), "andaime_session=alice-cookie", spend_id).await, 403);
    assert_eq!(s.card(spend_id).await.unwrap().unwrap().state, andaime_store::CardState::Open);
    assert_eq!(decide(http.clone(), base.clone(), "andaime_session=olga-cookie", spend_id).await, 200);
    let attribution = s.card_attribution(spend_id).await.unwrap().unwrap();
    assert_eq!(attribution.answered_by.as_deref(), Some("u-olga"));
    assert_eq!((attribution.answered_by_name.as_str(), attribution.answered_role.as_str()), ("Olga", "owner"));
    assert_eq!(attribution.answered_via, "cookie");

    // An operator answers an ordinary card; the event names the actor and role, and audit records it.
    let scope_id = add_card(s.clone(), Matter::Scope, "Go past M0?".into()).await;
    assert_eq!(decide(http.clone(), base.clone(), "andaime_session=alice-cookie", scope_id).await, 200);
    let attribution = s.card_attribution(scope_id).await.unwrap().unwrap();
    assert_eq!((attribution.answered_by.as_deref(), attribution.answered_role.as_str()), (Some("u-alice"), "operator"));
    let events = s.recent_events(100).await.unwrap();
    assert!(events.iter().any(|e| e.title == "Alice (operator) decided: Go past M0? → Yes"), "{events:?}");
    let audit = s.audit_for_project("demo", 100).await.unwrap();
    assert!(audit.iter().any(|r| r.action == "desk.answer"
        && r.target == format!("D-{scope_id}")
        && r.actor_user_id.as_deref() == Some("u-alice")
        && r.outcome == andaime_store::AuditOutcome::Ok));
    assert!(audit.iter().any(|r| r.action == "desk.answer" && r.target == format!("D-{spend_id}")));

    // Two answers at once: exactly one wins.
    let race_id = add_card(s.clone(), Matter::Scope, "Which way?".into()).await;
    let (a, b) = tokio::join!(
        decide(http.clone(), base.clone(), "andaime_session=olga-cookie", race_id),
        decide(http.clone(), base.clone(), "andaime_session=olga-cookie", race_id)
    );
    let mut statuses = [a, b];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "one answer wins the atomic claim");
    assert_eq!(s.card_attribution(race_id).await.unwrap().unwrap().answered_by.as_deref(), Some("u-olga"));

    // A project owner who is not a global admin cannot grant the owner role or invite as one.
    let escalation = http
        .post(format!("{base}/api/projects/demo/members"))
        .header("cookie", "andaime_session=olga-cookie")
        .header("x-andaime-request", "1")
        .json(&json!({"user_id": "u-alice", "role": "owner"}))
        .send()
        .await
        .unwrap();
    assert_eq!(escalation.status(), 403);
    let invite_escalation = http
        .post(format!("{base}/api/projects/demo/invitations"))
        .header("cookie", "andaime_session=olga-cookie")
        .header("x-andaime-request", "1")
        .json(&json!({"project_role": "owner"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invite_escalation.status(), 403);
    rig.stop().await;
}

/// An active run's card appears and is answered; a card left open when the run finishes is not
/// offered, and answering it anyway closes it with a clear reason (kept in history).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_card_of_a_finished_run_leaves_the_desk_and_its_answer_is_refused_clearly() {
    use andaime_store::{CardKind, CardState, Matter, NewCard};
    let rig = Rig::start(true).await;
    let s = &rig.store;
    let run_id = rig.ctx.run_id;
    let card = |title: &str| NewCard {
        run_id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "desk".into(),
        title: title.into(),
        line: String::new(),
        options: json!([{"key": "a", "label": "Yes", "consequence": "ok", "recommended": true, "action": {"kind": "answer"}}]),
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
    };

    let active = s.add_card(card("Go past M0?")).await.unwrap();
    let overview = rig.ok("/api/overview").await;
    assert_eq!(overview["desk"]["decisions"][0]["id"], active, "{overview}");
    let (status, body) = rig.post(&format!("/api/decisions/D-{active}"), json!({"option": "a"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(s.card(active).await.unwrap().unwrap().state, CardState::Answered);

    let stale = s.add_card(card("Answer the old question?")).await.unwrap();
    s.finish_run(run_id, None, "tests passed").await.unwrap();
    assert_eq!(rig.ok("/api/overview").await["desk"]["decisions"], json!([]), "a done run offers no open card");

    let (status, body) = rig.post(&format!("/api/decisions/D-{stale}"), json!({"option": "a"})).await;
    assert_eq!(status, 409, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("closed") && error.contains("run is done"), "{error}");
    assert_ne!(error, "the run is done", "the answer says the card is closed, not only that the run ended");
    let row = s.card(stale).await.unwrap().unwrap();
    assert_eq!((row.state, row.closed_why.as_str()), (CardState::Closed, "the run is done"));
    assert!(s.recent_cards(run_id, 10).await.unwrap().iter().any(|c| c.id == stale), "history kept");
    rig.stop().await;
}

/// Pausing a done run takes its ordinary cards off the desk but keeps the owner's look at an
/// outcome, which is offered again once the run is resumed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_and_resuming_a_done_run_keeps_the_look_card() {
    use andaime_store::{CardKind, CardState, Matter, NewCard, RunEnd};
    let rig = Rig::start(true).await;
    let s = &rig.store;
    let run_id = rig.ctx.run_id;
    let card = |title: &str, options: Value| NewCard {
        run_id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "desk".into(),
        title: title.into(),
        line: String::new(),
        options,
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
    };
    let ordinary = s
        .add_card(card(
            "Go on?",
            json!([{"key": "a", "label": "Yes", "consequence": "ok", "recommended": true, "action": {"kind": "answer"}}]),
        ))
        .await
        .unwrap();
    let look = s
        .add_card(card(
            "Have a look",
            json!([
                {"key": "a", "label": "Looks good", "consequence": "counts as done", "recommended": true,
                 "action": {"kind": "look", "id": "L1", "good": true}},
                {"key": "b", "label": "Change it", "consequence": "becomes work", "recommended": false,
                 "action": {"kind": "look", "id": "L1", "good": false}}
            ]),
        ))
        .await
        .unwrap();
    assert!(matches!(s.finish_run(run_id, None, "tests passed").await.unwrap(), RunEnd::Done(_)));

    let (status, body) = rig.post("/api/run/pause", json!({"paused": true})).await;
    assert_eq!(status, 200, "{body}");
    let row = s.card(ordinary).await.unwrap().unwrap();
    assert_eq!((row.state, row.closed_why.as_str()), (CardState::Closed, "the run is done"));
    assert_eq!(s.card(look).await.unwrap().unwrap().state, CardState::Open, "a done run's look survives a pause");

    let (status, body) = rig.post("/api/run/pause", json!({"paused": false})).await;
    assert_eq!(status, 200, "{body}");
    let run = s.run_by_id(run_id).await.unwrap().unwrap();
    let on_desk = andaime_controller::run::desk::cards_on_desk(s, &run).await.unwrap();
    assert_eq!(on_desk.iter().map(|c| c.id).collect::<Vec<_>>(), [look], "the look is offered again");
    rig.stop().await;
}

/// The pause is committed before the desk cards are closed: a cleanup failure is logged and
/// does not fail the request or skip the project state and event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_cleanup_failure_does_not_undo_a_pause() {
    use andaime_store::{CardKind, CardState, Matter, NewCard};
    let rig = Rig::start(true).await;
    let s = &rig.store;
    let run_id = rig.ctx.run_id;
    let card = s
        .add_card(NewCard {
            run_id,
            kind: CardKind::Decision,
            matter: Matter::Scope,
            source: "desk".into(),
            title: "Go on?".into(),
            line: String::new(),
            options: json!([{"key": "a", "label": "Yes", "consequence": "ok", "recommended": true, "action": {"kind": "answer"}}]),
            details: String::new(),
            waiting: String::new(),
            covers: Vec::new(),
            asks: Vec::new(),
        })
        .await
        .unwrap();
    let conn = rusqlite::Connection::open(rig.db_path()).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_desk_card_close BEFORE UPDATE ON desk_cards
         BEGIN SELECT RAISE(ABORT, 'simulated card cleanup failure'); END;",
    )
    .unwrap();

    let (status, body) = rig.post("/api/run/pause", json!({"paused": true})).await;
    assert_eq!(status, 200, "the pause is kept although its card cleanup failed: {body}");
    assert_eq!(body["paused"], true);
    let run = s.run_by_id(run_id).await.unwrap().unwrap();
    assert!(run.paused, "the run is paused");
    assert!(s.recent_events(100).await.unwrap().iter().any(|e| e.title == "Run paused by the owner"));
    assert_eq!(s.card(card).await.unwrap().unwrap().state, CardState::Open, "the card was left for later");
    drop(conn);
    rig.stop().await;
}

/// The owner says what the finished product must do and how it is proven. What cannot be used is
/// refused with the reason, and the Overview shows the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_sets_outcomes_their_proofs_and_the_recipe() {
    let rig = Rig::start(true).await;
    assert_eq!(rig.ok("/api/outcomes").await, json!({"recipe": null, "proofs": {}, "outcomes": null}));
    assert!(rig.ok("/api/overview").await.get("outcomes").is_none(), "a project without outcomes");

    let refused = async |path: &str, body: Value, why: &str| {
        let (code, answer) = rig.post(path, body).await;
        assert!(code == 400 && answer["error"].as_str().unwrap().contains(why), "{path}: {code} {answer}");
    };
    let words = |says: &str, needs: &[&str]| json!({"says": says, "kind": "journey", "needs": needs, "steps": [{"says": "The page opens"}]});
    refused("/api/outcomes/a%20b", json!({"rank": 1, "data": words("x", &[])}), "an outcome's id").await;
    refused("/api/outcomes/A1", json!({"rank": 1, "data": words("", &[])}), "`says` must be one line").await;
    refused("/api/outcomes/A1", json!({"rank": 1, "data": words("x", &["A9"])}), "it needs `A9`").await;
    refused("/api/outcomes/A1", json!({"rank": 1, "data": words("x", &["A1"])}), "it needs `A1`").await;
    let proof = |run: &str, text: &str| json!({"run": run, "files": {"a.py": text}, "secs": 60});
    let body = json!({"rank": 1, "data": words("x", &[]), "proof": proof("", "")});
    refused("/api/outcomes/A1", body, "the proof cannot be used: `run` is empty").await;
    assert!(rig.store.outcomes("demo").await.unwrap().is_empty(), "nothing of a refused one is kept");

    let says = "A visitor makes an account";
    let body = json!({"rank": 1, "data": words(says, &[]), "proof": proof("python3 a.py", &"x".repeat(250_000))});
    assert_eq!(rig.post("/api/outcomes/A1", body).await, (200, json!({"ok": true, "id": "A1", "proof": 1})));
    let body = json!({"rank": 2, "data": words("A customer orders", &["A1"])});
    assert_eq!(rig.post("/api/outcomes/A2", body).await, (200, json!({"ok": true, "id": "A2", "proof": null})));

    // Another place in the order leaves the proof alone; other words have it written again.
    let kept = || async { rig.store.proof("demo", Some("A3")).await.unwrap().is_some() };
    let body = json!({"rank": 3, "data": words("A customer pays", &[]), "proof": proof("python3 a.py", "")});
    assert_eq!(rig.post("/api/outcomes/A3", body).await.0, 200);
    assert_eq!(
        rig.post("/api/outcomes/A3", json!({"rank": 4, "data": words("A customer pays", &["A1"])})).await.0,
        200
    );
    assert!(kept().await);
    assert!(rig.store.set_outcome_state("demo", "A3", andaime_store::OutcomeState::Stuck, "no way").await.unwrap());
    assert_eq!(rig.post("/api/outcomes/A3", json!({"rank": 4, "data": words("Nobody pays twice", &[])})).await.0, 200);
    let row = rig.store.outcomes("demo").await.unwrap().into_iter().find(|o| o.id == "A3").unwrap();
    assert!(!kept().await && row.state == andaime_store::OutcomeState::Active, "{row:?}");
    assert_eq!(rig.post("/api/outcomes/A3/state", json!({"state": "retired"})).await.0, 200);

    let recipe = |file: &str, secs: u32| {
        json!({
            "files": {"fake.py": file}, "build": "true", "build_secs": secs, "start_secs": 30,
            "start": [{"name": "app", "start": "run", "ready": "true"}]
        })
    };
    refused("/api/recipe", recipe("", 0), "`build_secs` must be 1 to").await;
    refused("/api/recipe", recipe(&"x".repeat(200_000), 60), "with the proof of A1").await;
    assert_eq!(rig.post("/api/recipe", recipe("", 60)).await, (200, json!({"ok": true, "version": 1})));

    refused("/api/outcomes/A2/state", json!({"state": "stuck"}), "nobody says so").await;
    assert_eq!(rig.post("/api/outcomes/A9/state", json!({"state": "waits"})).await.0, 404);
    let waits = json!({"state": "waits", "why": "It needs your bank's key"});
    assert_eq!(rig.post("/api/outcomes/A2/state", waits).await.1["changed"], true);
    assert_eq!(rig.post("/api/run/prove", json!(null)).await, (200, json!({"ok": true})));

    let types = rig.ok("/api/specialists").await["types"].clone();
    assert_eq!((&types[0]["key"], &types[0]["state"]), (&json!("red-team"), &json!("waits")), "{types}");

    let shown = rig.ok("/api/outcomes").await;
    assert_eq!((&shown["recipe"], &shown["proofs"]), (&json!(1), &json!({"A1": 1, "A2": null, "A3": null})));
    let overview = rig.ok("/api/overview").await["outcomes"].clone();
    assert_eq!(overview, shown["outcomes"]);
    assert_eq!((&overview["works"], &overview["total"], &overview["resting"]), (&json!(0), &json!(2), &json!(false)));
    let (a1, a2) = (&overview["list"][0], &overview["list"][1]);
    assert_eq!((&a1["says"], &a1["state"], &a1["result"]), (&json!(says), &json!("untested"), &Value::Null));
    assert_eq!((&a2["state"], &a2["why"]), (&json!("waits"), &json!("It needs your bank's key")));
    assert_eq!((&a1["asks"], &a2["asks"]), (&json!(false), &json!(true)));

    refused("/api/outcomes/A2/answer", json!({"text": "  "}), "an answer has 1 to 2000 characters, not 0").await;
    refused("/api/outcomes/A2/answer", json!({"text": "x".repeat(2_001)}), "not 2001").await;
    assert_eq!(rig.post("/api/outcomes/A9/answer", json!({"text": "Yes"})).await.0, 404);
    let answer = json!({"text": " Take the test bank.\n"});
    let run = rig.store.current_run("demo").await.unwrap().id;
    let doubt = format!("doubt.{run}.A2");
    rig.store.set_meta(&doubt, r#"{"proof":1,"at":5,"wrong":["no step names the bank"]}"#).await.unwrap();
    assert_eq!(rig.post("/api/outcomes/A2/answer", answer.clone()).await, (200, json!({"ok": true, "id": "A2"})));
    assert_eq!(rig.post("/api/outcomes/A2/answer", answer).await.0, 409, "it is answered once");
    let a2 = rig.ok("/api/overview").await["outcomes"]["list"][1].clone();
    assert_eq!((&a2["state"], &a2["why"], &a2["asks"]), (&json!("untested"), &json!(""), &json!(false)));
    assert_eq!(rig.store.outcomes("demo").await.unwrap()[1].data.answer, "Take the test bank.");
    let doubt = rig.store.meta(&doubt).await.unwrap().unwrap();
    assert!(doubt.contains(r#""wrong":[]"#), "the owner's word goes before what was found without it: {doubt}");

    // What the owner is to look at waits too, and asks nothing yet.
    let mut look = words("The pages look finished", &[]);
    look["kind"] = json!("approval");
    assert_eq!(rig.post("/api/outcomes/A3", json!({"rank": 3, "data": look})).await.0, 200);
    assert_eq!(rig.post("/api/outcomes/A3/state", json!({"state": "waits"})).await.0, 200);
    let a3 = rig.ok("/api/overview").await["outcomes"]["list"][2].clone();
    assert_eq!((&a3["state"], &a3["asks"]), (&json!("waits"), &json!(false)));
    assert_eq!(rig.post("/api/outcomes/A3/state", json!({"state": "retired"})).await.0, 200);
    assert_eq!(rig.post("/api/outcomes/A2/state", json!({"state": "retired"})).await.0, 200);
    assert_eq!(rig.ok("/api/overview").await["outcomes"]["total"], 1);
}
