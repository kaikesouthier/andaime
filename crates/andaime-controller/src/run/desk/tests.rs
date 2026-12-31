//! The desk on a scripted provider: a question of the overseer becomes one decision card, the
//! machine's own work never becomes one (it goes back to the overseer), and at the budget's cap
//! the desk calls no model while the rules go on.

use super::*;
use crate::run::SpendState;
use crate::run::overseer::ask_owner;
use crate::run::plan::testkit::{Kit, call_answer, text};
use andaime_core::UsageRole;
use andaime_store::NewCard;
use serde_json::{Value, json};

const MINUTE: i64 = 60_000;

fn ask() -> Value {
    json!({
        "matter": "scope",
        "question": "M0 is done. Go on into M1?",
        "options": [
            {"label": "Go on into M1", "consequence": "Planning starts on M1's tasks.", "recommended": true},
            {"label": "Stop at M0", "consequence": "The run winds down after M0.", "recommended": false}
        ],
        "waiting": "Planning M1 waits; M0's checks go on."
    })
}

fn decision(asks: &[&str], covers: &[i64]) -> Value {
    json!({
        "matter": "scope",
        "question": "Go on into M1?",
        "options": [
            {"label": "Go on", "consequence": "M1 planning starts.", "recommended": true,
             "action": "message_overseer", "message": "Go on into M1."},
            {"label": "Stop at M0", "consequence": "The run winds down.", "recommended": false,
             "action": "message_overseer", "message": "Stop at M0."},
            {"label": "Pause the run", "consequence": "Nothing new starts.", "recommended": false, "action": "pause_run"}
        ],
        "waiting": "Planning M1 waits.",
        "asks": asks,
        "covers": covers
    })
}

async fn event(kit: &Kit, level: Level, kind: &'static str, subject: &str, title: &str) -> i64 {
    let e = NewEvent { level, kind, subject: subject.into(), title: title.into(), detail: String::new(), link: "" };
    kit.ctx.store.add_event(e).await.unwrap();
    kit.ctx.store.recent_events(1).await.unwrap()[0].id
}

fn escalations(rx: &mut broadcast::Receiver<RunEvent>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let RunEvent::Escalation { agent, reason } = e {
            out.push((agent, reason));
        }
    }
    out
}

#[tokio::test]
async fn a_question_of_the_overseer_becomes_one_decision_card() {
    let kit = Kit::new().await;
    let run = kit.ctx.run_id;
    let mut events = kit.ctx.events.subscribe();
    let asked = ask_owner(&kit.ctx, &ask()).await.unwrap();
    assert!(!asked.is_error && asked.content.contains("D-1"), "{}", asked.content);
    assert!(matches!(events.try_recv(), Ok(RunEvent::Desk)), "the desk hears of the question");
    let open = kit.ctx.store.open_cards(run).await.unwrap();
    assert_eq!((open.len(), open[0].source.as_str(), open[0].kind), (1, FROM_OVERSEER, CardKind::Decision));
    assert_eq!(card_options(&open[0])[0].action, Action::Answer);

    kit.script.push(call_answer(&[("c1", "decision_card", decision(&["D-1"], &[]))]));
    kit.script.push(call_answer(&[("c2", "finish_desk", json!({}))]));
    let mut memory = Memory::default();
    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();

    let first = kit.script.seen().remove(0);
    let packet = text(&first.messages[0]);
    assert!(packet.contains("## Questions from the overseer to the owner"), "{packet}");
    assert!(packet.contains("- D-1 (scope): \"M0 is done. Go on into M1?\""), "{packet}");
    assert!(packet.contains("\"Go on into M1\" (recommended)"), "{packet}");
    let tools: Vec<&str> = first.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tools, ["decision_card", "status_card", "finish_desk"]);
    let replies: Vec<String> = kit.script.seen()[1].messages.iter().map(text).collect();
    assert!(replies.iter().any(|r| r.contains("D-2 is on the desk")), "{replies:?}");

    let open = kit.ctx.store.open_cards(run).await.unwrap();
    assert_eq!(open.len(), 1, "the desk's card stands for the overseer's question");
    let card = &open[0];
    assert_eq!((card.id, card.source.as_str(), card.title.as_str()), (2, DESK, "Go on into M1?"));
    assert_eq!(card.asks, [1]);
    let options = card_options(card);
    assert_eq!(options.iter().map(|o| o.key.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
    assert_eq!(options[2].action, Action::PauseRun);
    assert_eq!(kit.ctx.store.merged_cards(2).await.unwrap()[0].id, 1, "the question folds under it");
    let used = kit.models.used.lock().unwrap().clone();
    assert!(!used.is_empty() && used.iter().all(|(role, ..)| *role == UsageRole::Desk), "{used:?}");

    // Nothing new: no model call.
    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();
    assert_eq!(kit.script.requests(), 2);
}

#[tokio::test]
async fn the_machines_own_work_never_becomes_a_card_and_goes_back_to_the_overseer() {
    let kit = Kit::new().await;
    let task = kit.add_task("Parse the config").await;
    kit.add_agent("builder-01").await;
    kit.ctx.store.set_agent_work("builder-01", Some(&task), Some("w-01")).await.unwrap();
    let mut rx = kit.ctx.events.subscribe();
    let failed = event(&kit, Level::Note, "exec", "builder-01", "shell of builder-01 failed on w-01").await;
    event(&kit, Level::Note, "exec", "builder-01", "shell of builder-01 failed on w-01").await;
    event(&kit, Level::Note, "gate", &task, &format!("The merge gate sent back {task}")).await;
    event(&kit, Level::Warn, "watch", "builder-01", "builder-01 paused by the watchdogs").await;

    // Fresh: nothing for the owner, and the machine has had no time yet.
    let mut memory = Memory::default();
    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();
    assert_eq!(kit.script.requests(), 0, "the machine's work starts no desk pass");
    assert!(escalations(&mut rx).is_empty());

    // Still open ten minutes on: handed back to the overseer once, never a card.
    let later = now_ms() + 11 * MINUTE;
    pass(&kit.ctx, &mut memory, later).await.unwrap();
    let told = escalations(&mut rx);
    assert_eq!(told.len(), 1, "{told:?}");
    let (from, reason) = &told[0];
    assert_eq!(from, DESK);
    assert!(!reason.contains("shell of builder-01"), "who made a failed call has its error: {reason}");
    assert!(reason.contains(&format!("The merge gate sent back {task}")), "{reason}");
    assert!(!reason.contains("paused by the watchdogs"), "the watchdogs tell the overseer themselves: {reason}");
    pass(&kit.ctx, &mut memory, later + MINUTE).await.unwrap();
    assert!(escalations(&mut rx).is_empty(), "handed back once");
    assert_eq!(kit.script.requests(), 0);
    assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty());

    // Even a desk that tries cannot put it on a card.
    let triage = rules::gather(&kit.ctx.store, kit.ctx.run_id, HashSet::new(), Vec::new(), now_ms()).await.unwrap();
    let shared = Arc::new(Pass::new(&kit.ctx, &triage, &[], &RunHealth::default()));
    let tools = tools(&shared);
    let caller = Caller { agent: DESK.into(), session: 1, role: Role::Desk, task: None };
    let r = tools[0].call(&kit.ctx, &caller, "x", &decision(&[], &[failed])).await;
    assert!(r.is_error && r.content.contains("the machine's own work"), "{}", r.content);
    let status = json!({"matter": "scope", "headline": "builder-01 keeps failing", "covers": [failed]});
    let r = tools[1].call(&kit.ctx, &caller, "x", &status).await;
    assert!(r.is_error && r.content.contains("the machine's own work"), "{}", r.content);
    let r = tools[0].call(&kit.ctx, &caller, "x", &decision(&[], &[])).await;
    assert!(r.is_error && r.content.contains("nothing needs the owner"), "{}", r.content);
    let r =
        tools[0].call(&kit.ctx, &caller, "x", &json!({"matter": "agents", "question": "Restart builder-01?"})).await;
    assert!(r.is_error && r.content.contains("decide it yourself"), "{}", r.content);
    assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_owner_item_gets_a_status_card_that_leaves_with_it() {
    let kit = Kit::new().await;
    kit.models.set_spend(SpendState::Warn);
    let id = event(&kit, Level::Warn, "budget", "deepseek", "deepseek spend is past its daily target").await;
    let status = json!({"matter": "spend", "headline": "Spend is past today's target", "line": "$2.40 of $5.00.",
                        "covers": [id]});
    kit.script.push(call_answer(&[("c1", "status_card", status)]));
    kit.script.push(call_answer(&[("c2", "finish_desk", json!({}))]));
    let mut memory = Memory::default();
    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();
    let packet = text(&kit.script.seen()[0].messages[0]);
    assert!(packet.contains(&format!("- #{id} [warn, spend] \"deepseek spend is past its daily target\"")), "{packet}");
    let open = kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap();
    assert_eq!((open.len(), open[0].kind, open[0].covers.as_slice()), (1, CardKind::Status, [id].as_slice()));

    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();
    assert_eq!(kit.script.requests(), 2, "a seen item starts no pass again");

    // Back under the target: the item is resolved, and the card leaves with it.
    kit.models.set_spend(SpendState::Normal);
    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();
    assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty());
    assert_eq!(kit.script.requests(), 2);
}

#[tokio::test]
async fn at_the_cap_the_desk_calls_no_model_and_the_rules_go_on() {
    let kit = Kit::new().await;
    kit.models.set_spend(SpendState::Capped);
    event(&kit, Level::Bad, "budget", "deepseek", "deepseek reached its daily cap").await;
    kit.models.over_budget(ModelRole::Desk, 2);
    let mut memory = Memory::default();
    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();
    pass(&kit.ctx, &mut memory, now_ms()).await.unwrap();
    assert_eq!(kit.script.requests(), 0, "no model past the cap");
    let waits = kit.ctx.store.recent_events(20).await.unwrap();
    let waits: Vec<_> = waits.iter().filter(|e| e.title == "The desk waits for tomorrow").collect();
    assert_eq!(waits.len(), 1, "said once a day");
    assert!(kit.models.used.lock().unwrap().is_empty());
    // The rules still sort the list: the owner's item stands as it is.
    let triage = rules::gather(&kit.ctx.store, kit.ctx.run_id, HashSet::new(), kit.ctx.models.spend(), now_ms());
    let triage = triage.await.unwrap();
    assert_eq!(triage.owner.len(), 1);
    assert_eq!(triage.owner[0].event.title, "deepseek reached its daily cap");
}

#[test]
fn a_question_must_name_an_owners_matter() {
    assert!(fits_matter(Matter::Scope, "M0 is done. Go on into M1?"));
    assert!(fits_matter(Matter::Spend, "Raise today's cap to $8?"));
    assert!(fits_matter(Matter::Approval, "Register the domain at the registrar?"));
    assert!(fits_matter(Matter::Security, "A builder's sandbox reached the internet. Stop the cluster?"));
    assert!(fits_matter(Matter::Infrastructure, "Add a worker with a GPU?"));
    assert!(!fits_matter(Matter::Scope, "builder-03 keeps failing its shell. Restart it?"));
    assert!(!fits_matter(Matter::Security, "T-212 was sent back twice. Split it?"));
    assert!(!fits_matter(Matter::Spend, "Should the watchdogs pause builder-17?"));
}

fn card_with(options: Value) -> CardRow {
    CardRow {
        id: 7,
        run_id: 1,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "desk".into(),
        title: "Go on?".into(),
        line: String::new(),
        options,
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
        state: andaime_store::CardState::Open,
        created_at: 0,
        updated_at: 0,
        answer: None,
        answered_at: None,
        closed_why: String::new(),
    }
}

#[test]
fn unreadable_card_options_are_reported_and_treated_as_none() {
    let valid = card_with(json!([{
        "key": "a",
        "label": "Go on",
        "consequence": "M1 starts.",
        "recommended": true,
        "action": {"kind": "answer"}
    }]));
    let options = card_options(&valid);
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].action, Action::Answer);

    for bad in [json!([{"key": "a", "label": "Go on"}]), Value::Null, json!("nope")] {
        assert!(card_options(&card_with(bad)).is_empty());
    }
}

#[test]
fn card_actions_say_what_a_click_actually_does() {
    assert_eq!(Action::Answer.does(), "Answers the overseer");
    assert_eq!(Action::MessageOverseer { text: "Go on into M1.".into() }.does(), "Tells the overseer: Go on into M1.");
    assert_eq!(Action::PauseRun.does(), "Pauses the run");
    assert_eq!(Action::ResumeRun.does(), "Resumes the run");
    assert_eq!(Action::PauseCluster { cluster: "core".into() }.does(), "Pauses the cluster core");
    assert_eq!(Action::RestartAgent { agent: "builder-01".into() }.does(), "Restarts builder-01 from its checkpoint");
}

#[tokio::test]
async fn a_status_card_expires_and_closes_after_its_ttl() {
    let kit = Kit::new().await;
    kit.models.set_spend(SpendState::Warn);
    // A flag of the overseer's: a budget alarm would end with the UTC day, before the card does.
    let flag = event(&kit, Level::Warn, "owner", "spend", "The spend needs a look").await;
    let status = json!({"matter": "spend", "headline": "Spend is past today's target", "line": "$2.40 of $5.00.",
                        "covers": [flag]});
    kit.script.push(call_answer(&[("c1", "status_card", status)]));
    kit.script.push(call_answer(&[("c2", "finish_desk", json!({}))]));
    let mut memory = Memory::default();
    let now = now_ms();
    pass(&kit.ctx, &mut memory, now).await.unwrap();
    let open = kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap();
    assert_eq!(open.len(), 1);
    let card_id = open[0].id;

    pass(&kit.ctx, &mut memory, now + STATUS_CARD_TTL_MS + MINUTE).await.unwrap();
    assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty(), "the expired card is closed");
    let closed = kit.ctx.store.card(card_id).await.unwrap().unwrap();
    assert_eq!(closed.state, andaime_store::CardState::Closed);
    assert!(closed.closed_why.contains("expired"), "{}", closed.closed_why);
    assert_eq!(kit.script.requests(), 2, "closing a stale card costs no model pass");
}

#[tokio::test]
async fn a_status_card_whose_claim_later_contradicts_the_gate_is_closed() {
    let kit = Kit::new().await;
    kit.models.set_spend(SpendState::Warn);
    let budget = event(&kit, Level::Warn, "budget", "deepseek", "deepseek spend is past its daily target").await;
    // An empty gate: the claim is true when written.
    let status = json!({"matter": "spend", "headline": "Gate backlog cleared", "line": "The merge gate is empty.",
                        "covers": [budget]});
    kit.script.push(call_answer(&[("c1", "status_card", status)]));
    kit.script.push(call_answer(&[("c2", "finish_desk", json!({}))]));
    let mut memory = Memory::default();
    let now = now_ms();
    pass(&kit.ctx, &mut memory, now).await.unwrap();
    let open = kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap();
    assert_eq!(open.len(), 1);
    let card_id = open[0].id;

    // A task enters the gate while the card still says the gate is clear.
    let task = kit.add_task("Queued at the gate").await;
    kit.ctx.store.gate_enter(kit.ctx.run_id, &task).await.unwrap();
    pass(&kit.ctx, &mut memory, now + MINUTE).await.unwrap();
    assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty(), "the contradicted card is closed");
    let closed = kit.ctx.store.card(card_id).await.unwrap().unwrap();
    assert_eq!(closed.state, andaime_store::CardState::Closed);
    assert!(closed.closed_why.contains("contradict"), "{}", closed.closed_why);
    assert_eq!(kit.script.requests(), 2, "closing a contradicted card costs no model pass");
}

#[tokio::test]
async fn a_new_status_card_may_not_contradict_the_live_facts() {
    let kit = Kit::new().await;
    kit.models.set_spend(SpendState::Warn);
    let budget = event(&kit, Level::Warn, "budget", "deepseek", "deepseek spend is past its daily target").await;
    let task = kit.add_task("Queued at the gate").await;
    kit.ctx.store.gate_enter(kit.ctx.run_id, &task).await.unwrap();
    let triage =
        rules::gather(&kit.ctx.store, kit.ctx.run_id, HashSet::new(), kit.ctx.models.spend(), now_ms()).await.unwrap();
    let health = health_now(&kit.ctx, now_ms()).await.unwrap();
    assert!(health.gate.queued >= 1, "{health:?}");
    let shared = Arc::new(Pass::new(&kit.ctx, &triage, &[], &health));
    let tools = tools(&shared);
    let caller = Caller { agent: DESK.into(), session: 1, role: Role::Desk, task: None };
    let spec = serde_json::to_string(&tools[0].spec().parameters).unwrap();
    assert!(spec.contains("changes nothing on its own"), "{spec}");
    let bad = json!({"matter": "spend", "headline": "Gate backlog cleared", "line": "The merge gate is empty.",
                     "covers": [budget]});
    let r = tools[1].call(&kit.ctx, &caller, "x", &bad).await;
    assert!(r.is_error && r.content.contains("contradict"), "{}", r.content);
    let good = json!({"matter": "spend", "headline": "Spend is past today's target", "line": "$4.20 of the $5.00 cap.",
                      "covers": [budget]});
    let r = tools[1].call(&kit.ctx, &caller, "x", &good).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().len(), 1);
}

async fn enroll_worker_for_desk(store: &andaime_store::Store, name: &str) -> String {
    let token = format!("t-{name}");
    store
        .create_token(andaime_store::NewToken {
            id: &token,
            secret: "s",
            label: "",
            max_uses: 1,
            ttl: std::time::Duration::from_secs(60),
        })
        .await
        .unwrap();
    let req =
        andaime_store::Enrollment { token_id: token, secret: "s".into(), name: name.into(), capabilities: json!({}) };
    match store.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap() {
        andaime_store::EnrollOutcome::Enrolled { worker_id, .. } => worker_id,
        andaime_store::EnrollOutcome::Refused(p) => panic!("refused: {p:?}"),
    }
}

fn new_card(run_id: i64, title: &str, options: Value, source: &str) -> NewCard {
    NewCard {
        run_id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: source.into(),
        title: title.into(),
        line: String::new(),
        options,
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
    }
}

fn answer_options() -> Value {
    json!([{"key": "a", "label": "Yes", "consequence": "ok", "recommended": true, "action": {"kind": "answer"}}])
}

fn look_options() -> Value {
    json!([
        {"key": "a", "label": "Looks good", "consequence": "counts as done", "recommended": true,
         "action": {"kind": "look", "id": "L1", "good": true}},
        {"key": "b", "label": "Change it", "consequence": "becomes work", "recommended": false,
         "action": {"kind": "look", "id": "L1", "good": false}}
    ])
}

#[tokio::test]
async fn a_done_run_closes_its_cards_and_keeps_the_look_at_an_outcome() {
    let kit = Kit::new().await;
    let run = kit.ctx.run_id;
    let ordinary = kit.ctx.store.add_card(new_card(run, "Go on?", answer_options(), "desk")).await.unwrap();
    let look = kit.ctx.store.add_card(new_card(run, "Have a look", look_options(), "rules")).await.unwrap();
    let finish = crate::run::done::Finish { commit: None, summary: "done".into(), detail: String::new() };
    assert!(matches!(crate::run::done::declare(&kit.ctx, finish).await.unwrap(), andaime_store::RunEnd::Done(_)));

    assert!(kit.ctx.store.open_cards(run).await.unwrap().is_empty(), "a done run offers no open card");
    let row = kit.ctx.store.card(ordinary).await.unwrap().unwrap();
    assert_eq!((row.state, row.closed_why.as_str()), (andaime_store::CardState::Closed, crate::run::done::RUN_DONE));
    assert!(kit.ctx.store.recent_cards(run, 10).await.unwrap().iter().any(|c| c.id == ordinary), "history kept");
    assert_eq!(kit.ctx.store.card(look).await.unwrap().unwrap().state, andaime_store::CardState::Open);
    let done = kit.ctx.store.run_by_id(run).await.unwrap().unwrap();
    let shown = cards_on_desk(&kit.ctx.store, &done).await.unwrap();
    assert_eq!(shown.iter().map(|c| c.id).collect::<Vec<_>>(), [look], "only the owner's look is still offered");
    assert_eq!(close_stale_cards(&kit.ctx.store).await.unwrap(), 0, "housekeeping spares the look");
}

#[tokio::test]
async fn closing_cards_for_a_paused_done_run_keeps_the_look_at_an_outcome() {
    let kit = Kit::new().await;
    let run = kit.ctx.run_id;
    let ordinary = kit.ctx.store.add_card(new_card(run, "Go on?", answer_options(), "desk")).await.unwrap();
    let look = kit.ctx.store.add_card(new_card(run, "Have a look", look_options(), "rules")).await.unwrap();
    assert!(matches!(
        kit.ctx.store.finish_run(run, None, "tests passed").await.unwrap(),
        andaime_store::RunEnd::Done(_)
    ));
    let row = kit.ctx.store.run_by_id(run).await.unwrap().unwrap();
    assert_eq!(close_cards_for_pause(&kit.ctx.store, &row).await.unwrap(), 1);
    let closed = kit.ctx.store.card(ordinary).await.unwrap().unwrap();
    assert_eq!(
        (closed.state, closed.closed_why.as_str()),
        (andaime_store::CardState::Closed, crate::run::done::RUN_DONE)
    );
    assert_eq!(
        kit.ctx.store.card(look).await.unwrap().unwrap().state,
        andaime_store::CardState::Open,
        "a done run keeps the owner's look at an outcome"
    );
}

#[tokio::test]
async fn housekeeping_closes_cards_of_inactive_runs_and_keeps_active_ones() {
    let kit = Kit::new().await;
    let store = &kit.ctx.store;
    let active = store.add_card(new_card(kit.ctx.run_id, "Active", answer_options(), "desk")).await.unwrap();
    let other = store.current_run("other").await.unwrap().id;
    let paused = store.add_card(new_card(other, "Paused", answer_options(), "desk")).await.unwrap();
    store.set_run_paused(other, true).await.unwrap();
    let done = store.current_run("done").await.unwrap().id;
    let stale = store.add_card(new_card(done, "Done", answer_options(), "desk")).await.unwrap();
    let look = store.add_card(new_card(done, "Look", look_options(), "rules")).await.unwrap();
    store.finish_run(done, None, "done").await.unwrap();

    assert_eq!(close_stale_cards(store).await.unwrap(), 2);
    assert_eq!(store.card(active).await.unwrap().unwrap().state, andaime_store::CardState::Open);
    let row = store.card(paused).await.unwrap().unwrap();
    assert_eq!((row.state, row.closed_why.as_str()), (andaime_store::CardState::Closed, RUN_PAUSED));
    let row = store.card(stale).await.unwrap().unwrap();
    assert_eq!((row.state, row.closed_why.as_str()), (andaime_store::CardState::Closed, crate::run::done::RUN_DONE));
    assert_eq!(store.card(look).await.unwrap().unwrap().state, andaime_store::CardState::Open, "look survives done");
    assert_eq!(close_stale_cards(store).await.unwrap(), 0);
}

#[test]
fn stale_why_names_done_paused_replaced_and_spares_the_look() {
    let run = |done: bool, paused: bool, ended: bool| RunRow {
        id: 1,
        project: "demo".into(),
        started_at: 0,
        ended_at: ended.then_some(1),
        phase: "build".into(),
        paused,
        done_at: done.then_some(1),
        done_commit: None,
        done_summary: None,
    };
    let ordinary = card_with(answer_options());
    let look = card_with(look_options());
    let active = run(false, false, false);
    assert_eq!((stale_why(&ordinary, &active), stale_why(&look, &active)), (None, None));
    let done = run(true, false, false);
    assert_eq!(stale_why(&ordinary, &done), Some(crate::run::done::RUN_DONE));
    assert_eq!(stale_why(&look, &done), None);
    let paused = run(false, true, false);
    assert_eq!((stale_why(&ordinary, &paused), stale_why(&look, &paused)), (Some(RUN_PAUSED), Some(RUN_PAUSED)));
    let replaced = run(false, false, true);
    assert_eq!(
        (stale_why(&ordinary, &replaced), stale_why(&look, &replaced)),
        (Some(RUN_REPLACED), Some(RUN_REPLACED))
    );
}

#[tokio::test]
async fn worker_cards_use_real_worker_actions_and_message_only_cannot_promise_them() {
    let kit = Kit::new().await;
    let worker = enroll_worker_for_desk(&kit.ctx.store, "w-02").await;
    let id = event(&kit, Level::Warn, "worker", &worker, &format!("Worker {worker} went offline")).await;
    let triage = rules::gather(&kit.ctx.store, kit.ctx.run_id, HashSet::new(), Vec::new(), now_ms()).await.unwrap();
    let shared = Arc::new(Pass::new(&kit.ctx, &triage, &[], &RunHealth::default()));
    let tools = tools(&shared);
    let caller = Caller { agent: DESK.into(), session: 1, role: Role::Desk, task: None };

    // A D-62-style option: message_overseer promising a drain/reprovision it cannot perform.
    let misleading = json!({
        "matter": "infrastructure",
        "question": "Drain and reprovision the broken worker?",
        "options": [
            {"label": "Drain and reprovision", "consequence": "It leaves the pool and its checkout is rebuilt.",
             "recommended": true, "action": "message_overseer", "message": "Take it out of the pool and reprovision it."},
            {"label": "Leave it", "consequence": "Nothing changes.", "recommended": false,
             "action": "message_overseer", "message": "Leave it."}
        ],
        "covers": [id]
    });
    let r = tools[0].call(&kit.ctx, &caller, "x", &misleading).await;
    assert!(r.is_error && r.content.contains("message_overseer only"), "{}", r.content);
    assert!(kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap().is_empty(), "no misleading card is stored");

    // Real worker actions are accepted and stored as the actions they name.
    let good = json!({
        "matter": "infrastructure",
        "question": "Repair the broken worker?",
        "options": [
            {"label": "Repair worker", "consequence": "Drains, evacuates, repairs and verifies it.",
             "recommended": true, "action": "repair_worker", "target": worker},
            {"label": "Just drain", "consequence": "Running calls finish; it takes no new work.",
             "recommended": false, "action": "drain_worker", "target": worker, "mode": "finish"},
            {"label": "Run doctor", "consequence": "A read-only workspace check.", "recommended": false,
             "action": "doctor_worker", "target": worker}
        ],
        "covers": [id]
    });
    let r = tools[0].call(&kit.ctx, &caller, "x", &good).await;
    assert!(!r.is_error, "{}", r.content);
    let open = kit.ctx.store.open_cards(kit.ctx.run_id).await.unwrap();
    assert_eq!(open.len(), 1);
    let opts = card_options(&open[0]);
    assert_eq!(opts[0].action, Action::RepairWorker { worker: worker.clone() });
    assert_eq!(opts[1].action, Action::DrainWorker { worker: worker.clone(), mode: "finish".into() });
    assert_eq!(opts[2].action, Action::DoctorWorker { worker: worker.clone() });
    assert!(opts[0].action.does().contains("repairs and verifies"), "{}", opts[0].action.does());

    // Evacuate mode, undrain wording, and unknown/revoked targets.
    assert_eq!(
        Action::DrainWorker { worker: "w-02".into(), mode: "evacuate".into() }.does(),
        "Evacuates worker w-02: stops its agents, checkpoints and moves them, then drains it"
    );
    assert_eq!(
        Action::UndrainWorker { worker: "w-02".into() }.does(),
        "Runs the doctor on worker w-02 and undrains it only if healthy"
    );
    assert_eq!(
        Action::DoctorWorker { worker: "w-02".into() }.does(),
        "Runs the workspace doctor on worker w-02 (read-only)"
    );
    let unknown = json!({
        "matter": "infrastructure",
        "question": "Repair a worker that does not exist?",
        "options": [
            {"label": "Repair it", "consequence": "Nothing.", "recommended": true,
             "action": "repair_worker", "target": "w-404"},
            {"label": "Leave it", "consequence": "Nothing.", "recommended": false,
             "action": "message_overseer", "message": "Leave it."}
        ],
        "covers": [id]
    });
    let r = tools[0].call(&kit.ctx, &caller, "x", &unknown).await;
    assert!(r.is_error && r.content.contains("there is no worker"), "{}", r.content);
    let bad_mode = json!({
        "matter": "infrastructure",
        "question": "Drain the broken worker?",
        "options": [
            {"label": "Drain it", "consequence": "Nothing.", "recommended": true,
             "action": "drain_worker", "target": worker, "mode": "stop-now"},
            {"label": "Leave it", "consequence": "Nothing.", "recommended": false,
             "action": "message_overseer", "message": "Leave it."}
        ],
        "covers": [id]
    });
    let r = tools[0].call(&kit.ctx, &caller, "x", &bad_mode).await;
    assert!(r.is_error && r.content.contains("drain mode"), "{}", r.content);
}
