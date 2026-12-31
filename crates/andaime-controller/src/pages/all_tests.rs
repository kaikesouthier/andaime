//! What a socket on "All work" is sent, by whose it is and by what changed.

use super::known::LIFE;
use super::*;
use crate::auth::Principal;
use crate::panel::{LIVE_HIDDEN_GAP, LIVE_SLOW_GAP};
use crate::run::RunEvent;
use crate::run::live_rpc::tests::Rig;
use andaime_store::{
    CardKind, Enrollment, GlobalRole, Matter, NewAgent, NewCard, NewTask, NewToken, NewUser, OutcomeData, OutcomeState,
    ProjectRole, TaskData, now_ms,
};
use axum::http::{Extensions, HeaderMap, header};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

fn new_task(key: &str, title: &str) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: title.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    }
}

/// Two projects with two agents, a goal and a question each; `bakery`'s first agent has a task.
async fn two_projects() -> Rig {
    let rig = Rig::start(false).await;
    for (id, name) in [("bakery", "Sunday Bakery"), ("clinic", "Harbor Clinic")] {
        project(&rig, id, name, 2).await;
        let (store, run) = (&rig.state.store, run_of(&rig, id).await);
        let goal = OutcomeData { says: format!("{name} opens"), kind: "journey".into(), ..OutcomeData::default() };
        store.put_outcome(id, "G1", 1, goal).await.unwrap();
        store.set_outcome_state(id, "G1", OutcomeState::Waits, &format!("{name} needs prices")).await.unwrap();
        store.add_card(question(run, &format!("Which colour for {name}?"))).await.unwrap();
        store.add_tasks(run, vec![new_task("a", &format!("Front page of {name}"))]).await.unwrap().unwrap();
        let task = store.tasks(run).await.unwrap().remove(0).id;
        let first = format!("{id}-builder-01");
        store.set_agent_work(&first, Some(&task), Some(&format!("w-of-{id}"))).await.unwrap();
        store.set_agent_activity(&first, AgentState::Thinking, "secret words").await.unwrap();
    }
    rig
}

async fn run_of(rig: &Rig, project: &str) -> i64 {
    rig.state.store.current_run(project).await.unwrap().id
}

async fn project(rig: &Rig, id: &str, name: &str, agents: u32) {
    let nothing = ("", crate::brief::Brief::default());
    rig.state.projects.create_project(id, Some(name), "", nothing, None, (None, None, Vec::new())).await.unwrap();
    let run_id = run_of(rig, id).await;
    for n in 1..=agents {
        let (cluster, role) = ("build".to_owned(), "builder".to_owned());
        let agent = NewAgent { id: format!("{id}-builder-{n:02}"), run_id, cluster, role };
        rig.state.store.upsert_agent(agent).await.unwrap();
    }
}

fn question(run_id: i64, title: &str) -> NewCard {
    NewCard {
        run_id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "desk".into(),
        title: title.into(),
        line: String::new(),
        options: json!([]),
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
    }
}

/// A worker machine that is not connected; its id.
async fn enroll(rig: &Rig) -> String {
    let store = &rig.state.store;
    let ttl = Duration::from_secs(600);
    store.create_token(NewToken { id: "t1", secret: "s", label: "", max_uses: 1, ttl }).await.unwrap();
    let capabilities = json!({"os": "linux", "arch": "x86_64", "hostname": "vm", "cpus": 8, "memory_mb": 16_384,
                              "disk_free_mb": 1, "isolation": "vm", "tools": [], "labels": [], "slots": 1});
    let new = Enrollment { token_id: "t1".into(), secret: "s".into(), name: "vm".into(), capabilities };
    store.enroll_worker(new, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
    store.list_workers().await.unwrap().remove(0).id
}

async fn person(rig: &Rig, id: &str, global_role: GlobalRole, projects: &[&str]) -> Principal {
    let store = &rig.state.store;
    if store.user_by_id(id).await.unwrap().is_none() {
        let new = NewUser { id, username: id, display_name: id, email: None, global_role, metadata: "{}" };
        store.create_user(new).await.unwrap();
    }
    for project in projects {
        store.set_member(project, id, ProjectRole::Viewer, "owner").await.unwrap();
    }
    let cookie = format!("cookie-{}", ulid::Ulid::new());
    store.create_session_for_user(id, &cookie, Duration::from_secs(600), "password", "password").await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, format!("andaime_session={cookie}").parse().unwrap());
    Principal::load(&rig.state, &headers, &Extensions::new()).await.unwrap()
}

fn on(rig: &Rig) -> Feed {
    let mut feed = Feed::new(false);
    feed.watch(&rig.state, true);
    feed
}

async fn next(feed: &mut Feed, rig: &Rig, who: &Principal) -> Option<Value> {
    feed.message(&rig.state, who).await.map(|text| serde_json::from_str(&text).unwrap())
}

fn ids(list: &Value) -> Vec<&str> {
    list.as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_member_of_one_project_hears_of_no_other() {
    let rig = two_projects().await;
    let worker = enroll(&rig).await;
    let admin = person(&rig, "boss", GlobalRole::Admin, &[]).await;
    let page = next(&mut on(&rig), &rig, &admin).await.unwrap();
    assert_eq!(page["type"], "all");
    assert_eq!(ids(&page["data"]["projects"]), ["bakery", "clinic", "demo"]);
    assert_eq!(page["data"]["workers"], json!([{"id": worker, "state": "offline", "running": 0, "slots": 0}]));

    let member = person(&rig, "ana", GlobalRole::Member, &["bakery"]).await;
    let mut feed = on(&rig);
    let page = next(&mut feed, &rig, &member).await.unwrap();
    let theirs = &page["data"]["projects"];
    assert_eq!(ids(theirs), ["bakery"]);
    assert_eq!(page["data"]["workers"], json!([]), "only the names their own agents carry");
    assert_eq!(theirs[0]["agents"][0]["worker"], "w-of-bakery");
    assert_eq!(theirs[0]["desk"]["cards"][0]["title"], "Which colour for Sunday Bakery?");
    assert_eq!(theirs[0]["desk"]["asks"][0]["why"], "Sunday Bakery needs prices");
    assert_eq!(theirs[0]["head"]["goals"], json!({"works": 0, "looks": 0, "total": 1}));
    let text = page.to_string();
    for word in ["clinic", "Harbor", &format!("\"{worker}\""), "demo", "secret words"] {
        assert!(!text.contains(word), "{word}: {text}");
    }

    // What happens in the other project makes no message.
    rig.state.store.set_agent_activity("clinic-builder-02", AgentState::Tool, "").await.unwrap();
    feed.note("clinic".into(), &RunEvent::Agent { id: "clinic-builder-02".into() });
    assert_eq!(next(&mut feed, &rig, &member).await, None);

    // One that is theirs from now on comes whole, and goes when it is taken away.
    let member = person(&rig, "ana", GlobalRole::Member, &["clinic"]).await;
    let more = next(&mut feed, &rig, &member).await.unwrap();
    assert_eq!((more["type"].as_str(), ids(&more["data"]["projects"])), (Some("all_changes"), vec!["clinic"]));
    assert_eq!(more["data"]["projects"][0]["agents"].as_array().unwrap().len(), 2);
    rig.state.store.remove_member("clinic", "ana").await.unwrap();
    let member = person(&rig, "ana", GlobalRole::Member, &[]).await;
    feed.next = Instant::now() + LIFE;
    feed.person_changed();
    assert!(feed.due(), "it does not wait");
    let less = next(&mut feed, &rig, &member).await.unwrap();
    assert_eq!(less["data"], json!({"projects": [], "removed": ["clinic"]}));
    rig.shutdown.cancel();
}

#[tokio::test]
async fn only_what_changed_goes_out_again() {
    let rig = two_projects().await;
    let admin = person(&rig, "boss", GlobalRole::Admin, &[]).await;
    let mut feed = on(&rig);
    assert!(feed.due());
    next(&mut feed, &rig, &admin).await.unwrap();
    assert!(!feed.due());
    assert_eq!(next(&mut feed, &rig, &admin).await, None, "nothing happened");

    let store = &rig.state.store;
    store.set_agent_activity("bakery-builder-02", AgentState::Tool, "cargo test").await.unwrap();
    assert_eq!(next(&mut feed, &rig, &admin).await, None, "nobody said that something happened");
    feed.note("bakery".into(), &RunEvent::Agent { id: "bakery-builder-02".into() });
    let agent = next(&mut feed, &rig, &admin).await.unwrap();
    let seat = json!({"id": "bakery-builder-02", "state": "tool", "worker": null, "task": null, "title": ""});
    assert_eq!(agent["data"], json!({"projects": [{"id": "bakery", "agents": [seat]}], "removed": []}));

    // A question does not wait, though the desk was read a moment ago.
    let card = store.open_cards(run_of(&rig, "bakery").await).await.unwrap().remove(0);
    assert!(store.close_card(card.id, "answered").await.unwrap());
    feed.note("bakery".into(), &RunEvent::Desk);
    let desk = next(&mut feed, &rig, &admin).await.unwrap();
    let change = &desk["data"]["projects"][0];
    assert_eq!((change["desk"]["cards"].clone(), change.get("agents")), (json!([]), None));

    // A goal waits its turn, and is not forgotten.
    let goal = OutcomeData { says: "Bread is sold".into(), kind: "journey".into(), ..OutcomeData::default() };
    store.put_outcome("bakery", "G2", 2, goal).await.unwrap();
    feed.note("bakery".into(), &RunEvent::Plan);
    assert_eq!(next(&mut feed, &rig, &admin).await, None);
    assert!(feed.dirty, "it is still to be told");
    tokio::time::pause();
    tokio::time::advance(LIVE_SLOW_GAP).await;
    tokio::time::resume();
    let goals = next(&mut feed, &rig, &admin).await.unwrap();
    assert_eq!(goals["data"]["projects"][0]["head"]["goals"]["total"], 2);
    assert!(!feed.dirty && feed.since.is_empty());

    // Watched again it is whole again, and nothing once the page is left.
    feed.watch(&rig.state, true);
    assert_eq!(next(&mut feed, &rig, &admin).await.unwrap()["type"], "all");
    feed.watch(&rig.state, false);
    feed.set_hidden(true);
    feed.set_hidden(false);
    assert!(!feed.is_on() && !feed.due());
    rig.shutdown.cancel();
}

#[tokio::test]
async fn a_hidden_page_waits_and_is_right_at_once_when_it_is_seen_again() {
    let rig = two_projects().await;
    let admin = person(&rig, "boss", GlobalRole::Admin, &[]).await;
    let mut feed = on(&rig);
    next(&mut feed, &rig, &admin).await.unwrap();
    feed.set_hidden(true);
    rig.state.store.set_agent_activity("bakery-builder-02", AgentState::Tool, "").await.unwrap();
    feed.note("bakery".into(), &RunEvent::Agent { id: "bakery-builder-02".into() });
    feed.note("bakery".into(), &RunEvent::Desk);
    assert!(!feed.due() && feed.next > Instant::now() + LIVE_HIDDEN_GAP / 2);
    feed.set_hidden(false);
    assert!(feed.due());
    let page = next(&mut feed, &rig, &admin).await.unwrap();
    assert_eq!(page["data"]["projects"][0]["agents"][0]["state"], "tool");
    rig.shutdown.cancel();
}

#[tokio::test]
async fn a_project_that_does_not_run_has_its_agents_and_nobody_at_work() {
    let rig = two_projects().await;
    let admin = person(&rig, "boss", GlobalRole::Admin, &[]).await;
    let page = next(&mut on(&rig), &rig, &admin).await.unwrap();
    let head = &page["data"]["projects"][0]["head"];
    assert_eq!((&head["name"], &head["status"]), (&json!("Sunday Bakery"), &json!("created")));
    assert_eq!((&head["total"], &head["working"], &head["why"]), (&json!(2), &json!(0), &json!("")));
    assert_eq!(page["data"]["projects"][0]["agents"][0]["title"], "Front page of Sunday Bakery");
    rig.shutdown.cancel();
}

/// The goal: under 10 ms and 30 KB for a push after the first. The time is printed and not judged,
/// as the machine that runs this is not alone; the size is judged.
#[tokio::test]
async fn a_push_with_five_projects_and_three_hundred_agents_is_small() {
    let rig = Rig::start(false).await;
    let names = ["bakery", "clinic", "hostforge", "kingdoms", "ledger"];
    for id in names {
        project(&rig, id, id, 60).await;
        let run = run_of(&rig, id).await;
        for n in 1..=30_u32 {
            let goal = OutcomeData { says: format!("Goal {n}"), kind: "journey".into(), ..OutcomeData::default() };
            rig.state.store.put_outcome(id, &format!("G{n}"), n.into(), goal).await.unwrap();
        }
        let tasks =
            (0..60).map(|n| new_task(&format!("t{n}"), &format!("Task {n}: a page that lists orders"))).collect();
        rig.state.store.add_tasks(run, tasks).await.unwrap().unwrap();
        for (n, task) in rig.state.store.tasks(run).await.unwrap().iter().enumerate() {
            let agent = format!("{id}-builder-{:02}", n + 1);
            rig.state.store.set_agent_work(&agent, Some(&task.id), Some("w-01")).await.unwrap();
        }
    }
    let admin = person(&rig, "boss", GlobalRole::Admin, &[]).await;
    let mut feed = on(&rig);
    let begun = std::time::Instant::now();
    let first = feed.message(&rig.state, &admin).await.unwrap();
    println!("first: {} bytes in {:?}", first.len(), begun.elapsed());
    let (mut took, mut most) = (Duration::ZERO, 0);
    for round in 0..20_usize {
        // Every project moves, and each of its agents every fourth round.
        for id in names {
            for n in (1..=60).filter(|n| n % 4 == round % 4) {
                let state = if round % 8 < 4 { AgentState::Thinking } else { AgentState::Tool };
                rig.state.store.set_agent_activity(&format!("{id}-builder-{n:02}"), state, "").await.unwrap();
            }
            feed.note(id.into(), &RunEvent::Agent { id: String::new() });
        }
        let begun = std::time::Instant::now();
        let push = feed.message(&rig.state, &admin).await.unwrap();
        took += begun.elapsed();
        most = most.max(push.len());
    }
    println!("then: at most {most} bytes, {:?} each", took / 20);
    let begun = std::time::Instant::now();
    assert_eq!(feed.message(&rig.state, &admin).await, None);
    println!("nothing new: {:?}", begun.elapsed());
    for id in names {
        feed.note(id.into(), &RunEvent::Run);
    }
    let begun = std::time::Instant::now();
    assert_eq!(feed.message(&rig.state, &admin).await, None);
    println!("goals, cards and what landed read again: {:?}", begun.elapsed());
    assert!(most < 30_000, "{most} bytes");
    rig.shutdown.cancel();
}

#[tokio::test]
async fn who_may_see_the_providers_sees_the_tokens_of_all_projects_move() {
    let rig = two_projects().await;
    let (admin, member) = (
        person(&rig, "boss", GlobalRole::Admin, &[]).await,
        person(&rig, "ana", GlobalRole::Member, &["bakery"]).await,
    );
    let usage = |read, written| andaime_core::Usage {
        input_tokens: read,
        output_tokens: written,
        ..andaime_core::Usage::default()
    };
    let today = crate::run::budget::utc_day(now_ms());
    for (day, read) in [("2026-01-01", 5000), (today.as_str(), 700)] {
        rig.state
            .store
            .add_usage(day, "p", "m", "worker", Some("bakery"), None, None, &usage(read, 300))
            .await
            .unwrap();
    }

    let mut feed = on(&rig);
    let page = next(&mut feed, &rig, &admin).await.unwrap();
    let numbers = json!({"written_per_sec": 0, "per_min": 0, "total": 6300, "today": 1000});
    assert_eq!(page["data"]["numbers"], numbers);

    // An answer of a model is no event: the page looks by itself.
    let budget = rig.state.projects.model_hub().budget();
    budget.record(andaime_core::UsageRole::Worker, "p", "m", None, &usage(60_000, 6000));
    tokio::time::timeout(Duration::from_secs(5), feed.wait()).await.unwrap();
    let changes = next(&mut feed, &rig, &admin).await.unwrap();
    assert_eq!((&changes["type"], &changes["data"]["projects"]), (&json!("all_changes"), &json!([])));
    assert!(changes["data"]["numbers"]["written_per_sec"].as_u64().unwrap() > 0, "{changes}");
    assert!(changes["data"]["numbers"]["per_min"].as_u64().unwrap() >= 66_000, "{changes}");

    let theirs = next(&mut on(&rig), &rig, &member).await.unwrap();
    assert_eq!(theirs["data"]["numbers"], Value::Null, "a member does not see what the others use");
}
