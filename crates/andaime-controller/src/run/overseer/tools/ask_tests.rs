//! Only the owner's matters reach the owner.

use super::*;
use crate::run::Caller;
use crate::run::overseer::tools::testkit::question;
use crate::run::overseer::tools::tools;
use crate::run::overseer::{OVERSEER, review_packet};
use crate::run::plan::testkit::Kit;
use andaime_agent::Role;
use andaime_store::{Level, NewEvent};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Arc;

/// Only the owner's matters reach the owner, and only through `ask_owner`: anything else the
/// overseer is told to decide itself.
#[tokio::test]
async fn only_the_owners_matters_reach_the_owner() {
    let kit = Kit::new().await;
    let (overseer, _replans) = kit.overseer();
    let names: Vec<String> = tools(&overseer, &kit.ctx.settings).iter().map(|t| t.spec().name).collect();
    assert!(names.contains(&"ask_owner".to_owned()), "{names:?}");

    let not_a_matter = ask_owner(&kit.ctx, &question("agents", "Restart builder-03?", [true, false])).await;
    assert!(not_a_matter.unwrap_err().content.contains("decide it yourself"));
    let machine = question("scope", "builder-03 keeps failing its shell. Restart it?", [true, false]);
    let r = ask_owner(&kit.ctx, &machine).await.unwrap_err();
    assert!(
        r.content.contains("Stuck or paused agents") && r.content.contains("decide them yourself"),
        "{}",
        r.content
    );
    let two = ask_owner(&kit.ctx, &question("scope", "M0 is done. Go on into M1?", [true, true])).await;
    assert!(two.unwrap_err().content.contains("exactly one"));
    let mut one = question("scope", "M0 is done. Go on into M1?", [true, false]);
    one["options"].as_array_mut().unwrap().pop();
    assert!(ask_owner(&kit.ctx, &one).await.is_err(), "a question has two or three options");
    assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty());

    let mut events = kit.ctx.events.subscribe();
    let ok = question("scope", "M0 is done. Go on into M1?", [true, false]);
    let r = ask_owner(&kit.ctx, &ok).await.unwrap();
    assert!(r.content.starts_with("D-1 is on the owner's desk") && r.content.contains("Go on with everything"));
    assert!(matches!(events.try_recv(), Ok(RunEvent::Desk)));
    let again = ask_owner(&kit.ctx, &ok).await.unwrap();
    assert!(again.content.contains("already (D-1)"), "{}", again.content);
    assert_eq!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().len(), 1);
    let more = ["Raise today's cap?", "Raise the balance floor?", "Spend more on DNS?", "Add a budget?"];
    for (i, q) in more.into_iter().enumerate() {
        let r = ask_owner(&kit.ctx, &question("spend", q, [true, false])).await;
        assert_eq!(r.is_ok(), i < 4, "{q}");
    }
    let r = ask_owner(&kit.ctx, &question("spend", "Raise the monthly budget?", [true, false])).await;
    assert!(r.unwrap_err().content.contains("questions already wait"), "at most {MAX_OPEN_ASKS} at once");

    let digest = review_packet(&kit.ctx, &VecDeque::new(), &std::collections::HashSet::new()).await.unwrap();
    assert!(
        digest.contains("## Questions waiting for the owner\n\n- D-1 (scope): \"M0 is done. Go on into M1?\"; waiting on it: \"The next plan waits.\""),
        "{digest}"
    );
    let card = kit.ctx.store.card(1).await.unwrap().unwrap();
    let picked = &card_options(&card)[0];
    assert_eq!(
        answer_line(&card, picked),
        "Answer to D-1 \"M0 is done. Go on into M1?\": \"Go on into M1\" (Planning starts on M1's tasks.), not \"Stop at M0\"."
    );
    // Answered, it is not asked again.
    assert!(kit.ctx.store.answer_card(1, "a").await.unwrap());
    let r = ask_owner(&kit.ctx, &ok).await.unwrap();
    assert!(r.content.contains("answered this already (D-1)"), "{}", r.content);
}

/// The owner had said that three questions were settled, and they stayed on the desk: the
/// overseer could ask and not take back.
#[tokio::test]
async fn the_overseer_takes_back_its_own_questions_only() {
    let kit = Kit::new().await;
    let (store, run) = (&kit.ctx.store, kit.ctx.run_id);
    let (overseer, _replans) = kit.overseer();
    let tools = tools(&overseer, &kit.ctx.settings);
    let tool = Arc::clone(tools.iter().find(|t| t.spec().name == "withdraw_question").unwrap());
    let caller = Caller { agent: OVERSEER.into(), session: 1, role: Role::Overseer, task: None };
    let withdraw = async |id: &str| {
        tool.call(&kit.ctx, &caller, "x", &json!({"question": id, "reason": "w-03 is healthy again"})).await
    };
    ask_owner(&kit.ctx, &question("scope", "M0 is done. Go on into M1?", [true, false])).await.unwrap();
    let event = |kind: &'static str| NewEvent {
        level: Level::Warn,
        kind,
        subject: "infrastructure".into(),
        title: "w-03 cannot open pages".into(),
        detail: String::new(),
        link: "overview",
    };
    let flag = store.add_event(event("owner")).await.unwrap();
    let budget = store.add_event(event("budget")).await.unwrap();
    for covers in [vec![flag], vec![flag, budget]] {
        let card = NewCard {
            run_id: run,
            kind: CardKind::Decision,
            matter: andaime_store::Matter::Infrastructure,
            source: "desk".into(),
            title: format!("Repair w-03 ({})?", covers.len()),
            line: String::new(),
            options: json!([]),
            details: String::new(),
            waiting: String::new(),
            covers,
            asks: Vec::new(),
        };
        store.add_card(card).await.unwrap();
    }
    let mut events = kit.ctx.events.subscribe();
    assert!(!withdraw("D-1").await.is_error, "its own question");
    assert!(matches!(events.try_recv(), Ok(RunEvent::Desk)));
    assert!(!withdraw("d-2").await.is_error, "the desk's question about its flag");
    let kept = withdraw("D-3").await;
    assert!(kept.is_error && kept.content.contains("not from you"), "{}", kept.content);
    assert!(withdraw("D-1").await.is_error, "gone already");
    assert!(withdraw("the first").await.content.contains("such as D-12"));
    let open: Vec<i64> = store.open_cards(run).await.unwrap().iter().map(|c| c.id).collect();
    assert_eq!(open, [3]);
    let closed = store.card(2).await.unwrap().unwrap();
    assert_eq!(closed.closed_why, "the overseer withdrew it: w-03 is healthy again");
    assert!(store.settled_covers(run).await.unwrap().contains(&flag), "its flag raises no new question");
}
