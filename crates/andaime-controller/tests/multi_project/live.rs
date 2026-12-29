//! The live socket of several projects, and the page of all work.

use crate::rig::{Live, PATIENCE, Panel, config, make_user, start_controller, valid_project, write_project};
use andaime_controller::run::RunEvent;
use andaime_store::{AgentState, CardKind, GlobalRole, Matter, NewCard, NewTask, TaskData};
use serde_json::{Value, json};
use std::time::Duration;

/// A tab nobody sees keeps its socket: it costs next to nothing, and is right again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hidden_panel_is_only_told_that_the_socket_lives_until_it_is_seen_again() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    assert_eq!(Panel::new(&ctl).post("/api/projects/hostforge/start", json!(null)).await.0, 200);
    let session = ctl.store.start_agent_session("overseer", "review", None, "packet").await.unwrap();
    ctl.store.put_message("overseer", session, 1, "\"before\"", Some("m")).await.unwrap();

    let token = ctl.owner_token.clone();
    let mut live = Live::connect(ctl.panel_addr.port(), Some(&token), None).await;
    live.send(r#"{"type":"ping"}"#).await;
    live.until(|m| m["type"] == "pong").await;
    live.send(r#"{"type":"watch","project":"hostforge","page":"agents","detail":null}"#).await;
    live.send(r#"{"type":"subscribe","id":"w","project":"hostforge","what":"agent","agent":"overseer"}"#).await;
    let shown = live.until(|m| m["type"] == "transcript").await;
    let newest =
        |msg: &Value| msg["data"]["entries"].as_array().unwrap().iter().filter_map(|e| e["seq"].as_i64()).max();
    let last = newest(&shown);
    live.send(r#"{"type":"visible","on":false}"#).await;
    live.send(r#"{"type":"ping"}"#).await;
    live.until(|m| m["type"] == "pong").await;

    let hidden_at = std::time::Instant::now();
    ctl.store.put_message("overseer", session, 2, "\"meanwhile\"", Some("m")).await.unwrap();
    ctl.store.set_agent_activity("overseer", AgentState::Tool, "reading the log").await.unwrap();
    let hostforge = ctl.projects.runtime("hostforge").unwrap();
    hostforge.ctx.emit(RunEvent::Agent { id: "overseer".into() });
    hostforge.ctx.emit(RunEvent::Desk);
    live.until(|m| {
        assert!(["alive", "projects"].iter().any(|quiet| m["type"] == *quiet), "{m}");
        m["type"] == "alive"
    })
    .await;
    assert!(hidden_at.elapsed() > Duration::from_secs(8), "{:?}", hidden_at.elapsed());

    let seen_at = std::time::Instant::now();
    live.send(r#"{"type":"visible","on":true}"#).await;
    let (mut overview, mut agents, mut transcript) = (false, false, false);
    while !(overview && agents && transcript) {
        let msg = tokio::time::timeout(PATIENCE, live.recv()).await.unwrap();
        match msg["type"].as_str().unwrap() {
            "overview" => overview = true,
            "agents" => {
                let list = msg["data"]["agents"].as_array().unwrap();
                agents = list.iter().any(|a| a["id"] == "overseer" && a["state"] == "tool");
            }
            "transcript" => {
                assert_eq!(msg["data"]["entries"].as_array().unwrap().len(), 1, "only what is new: {msg}");
                transcript = newest(&msg) > last;
            }
            _ => {}
        }
    }
    assert!(seen_at.elapsed() < Duration::from_secs(5), "{:?}", seen_at.elapsed());
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_socket_pushes_projects_scopes_frames_and_revalidates_access() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    write_project(dir.path(), "linkshort", &valid_project("linkshort", "shorten"));
    let cfg = config(dir.path());
    let (ctl, shutdown) = start_controller(cfg).await;
    let panel = Panel::new(&ctl);
    let port = ctl.panel_addr.port();
    let token = ctl.owner_token.clone();

    // Start hostforge so its run has agents to subscribe to.
    assert_eq!(panel.post("/api/projects/hostforge/start", json!(null)).await.0, 200);
    let run = ctl.store.current_run("hostforge").await.unwrap();
    let _ = ctl
        .store
        .add_tasks(
            run.id,
            vec![NewTask {
                key: "first".into(),
                cluster: "build".into(),
                title: "First task".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: vec![],
                data: TaskData::default(),
            }],
        )
        .await
        .unwrap();

    let mut live = Live::connect(port, Some(&token), None).await;
    let projects = live.until(|m| m["type"] == "projects").await;
    let ids: Vec<&str> = projects["data"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["hostforge", "legacy", "linkshort"]);

    // A project-scoped watch switches the socket's project and carries it on frames.
    live.send(r#"{"type":"watch","project":"hostforge","page":"agents","detail":null}"#).await;
    let agents = live.until(|m| m["type"] == "agents").await;
    assert_eq!(agents["project"], "hostforge");
    assert!(agents["data"]["agents"].as_array().unwrap().iter().any(|a| a["id"] == "overseer"));

    // Switching to another project clears the page cache and resends that project's data.
    live.send(r#"{"type":"watch","project":"legacy","page":"agents","detail":null}"#).await;
    let legacy = live.until(|m| m["type"] == "agents" && m["project"] == "legacy").await;
    assert_eq!(legacy["data"]["agents"], json!([]));
    live.send(r#"{"type":"watch","project":"hostforge","page":"agents","detail":null}"#).await;
    let back = live.until(|m| m["type"] == "agents" && m["project"] == "hostforge").await;
    assert!(!back["data"]["agents"].as_array().unwrap().is_empty());

    // Project-scoped read requests and new ops.
    live.send(r#"{"type":"request","id":"r1","project":"linkshort","op":"status","args":{}}"#).await;
    let response = live.until(|m| m["type"] == "response" && m["id"] == "r1").await;
    assert_eq!((response["project"].as_str(), response["ok"].as_bool()), (Some("linkshort"), Some(true)));
    assert_eq!(response["data"]["project"], "linkshort");

    live.send(r#"{"type":"request","id":"r2","project":"hostforge","op":"me","args":{}}"#).await;
    let me = live.until(|m| m["type"] == "response" && m["id"] == "r2").await;
    assert_eq!(me["data"]["global_role"], "admin");
    assert_eq!(me["project"], "hostforge");

    live.send(r#"{"type":"request","id":"r3","op":"projects","args":{}}"#).await;
    let plist = live.until(|m| m["type"] == "response" && m["id"] == "r3").await;
    assert!(plist["data"].as_array().unwrap().iter().any(|p| p["id"] == "hostforge"));

    // Window subscriptions are project-scoped and carry their project on every frame.
    live.send(
        r#"{"type":"subscribe","id":"hostforge:overseer","project":"hostforge","what":"agent","agent":"overseer"}"#,
    )
    .await;
    let transcript = live.until(|m| m["type"] == "transcript" && m["id"] == "hostforge:overseer").await;
    assert_eq!(transcript["project"], "hostforge");
    // A failed subscription for another project reports its own project and leaves the first alive.
    live.send(r#"{"type":"subscribe","id":"legacy:missing","project":"legacy","what":"agent","agent":"nobody"}"#).await;
    let error = live.until(|m| m["type"] == "subscription_error" && m["id"] == "legacy:missing").await;
    assert_eq!((error["project"].as_str(), error["status"].as_u64()), (Some("legacy"), Some(404)));
    let session = ctl.store.start_agent_session("overseer", "review", None, "packet").await.unwrap();
    ctl.store.put_message("overseer", session, 1, "\"hello\"", Some("m")).await.unwrap();
    ctl.projects.runtime("hostforge").unwrap().ctx.emit(RunEvent::Agent { id: "overseer".into() });
    let pushed = live
        .until(|m| {
            m["type"] == "transcript"
                && m["id"] == "hostforge:overseer"
                && m["data"]["entries"].as_array().is_some_and(|e| !e.is_empty())
        })
        .await;
    assert_eq!(pushed["project"], "hostforge");
    // Those requests and windows of other projects left the watched one alone.
    let watched = live.until(|m| m["type"] == "overview").await;
    assert_eq!(watched["project"], "hostforge");
    ctl.store.set_agent_activity("overseer", AgentState::Tool, "reading the log").await.unwrap();
    ctl.projects.runtime("hostforge").unwrap().ctx.emit(RunEvent::Agent { id: "overseer".into() });
    let watched = live.until(|m| m["type"] == "agents").await;
    assert_eq!(watched["project"], "hostforge");

    // Project lifecycle/config changes push a fresh projects frame.
    assert_eq!(panel.post("/api/projects", json!({"id": "pushed", "description": "new"})).await.0, 200);
    let updated = live
        .until(|m| {
            m["type"] == "projects" && m["data"].as_array().is_some_and(|ps| ps.iter().any(|p| p["id"] == "pushed"))
        })
        .await;
    assert!(updated["data"].as_array().unwrap().len() == 4);

    // A named viewer of legacy only: projects list is filtered, other projects 404 on frames.
    let viewer = make_user(&ctl.store, "u-live-viewer", "liveviewer", GlobalRole::Member).await;
    let cookie = viewer.trim_start_matches("andaime_session=");
    assert_eq!(
        panel.post("/api/projects/legacy/members", json!({"user_id": "u-live-viewer", "role": "viewer"})).await.0,
        200
    );
    let mut member = Live::connect(port, None, Some(cookie)).await;
    let list = member.until(|m| m["type"] == "projects").await;
    let ids: Vec<&str> = list["data"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["legacy"]);
    assert_eq!(list["data"][0]["role"], "viewer");

    member.send(r#"{"type":"watch","project":"hostforge","page":"agents","detail":null}"#).await;
    let refused = member.until(|m| m["type"] == "watch_error").await;
    assert_eq!((refused["project"].as_str(), refused["status"].as_u64()), (Some("hostforge"), Some(404)));
    assert_eq!(refused["error"], "no such project");

    member.send(r#"{"type":"request","id":"m1","project":"hostforge","op":"status","args":{}}"#).await;
    let denied = member.until(|m| m["type"] == "response" && m["id"] == "m1").await;
    assert_eq!((denied["ok"].as_bool(), denied["status"].as_u64()), (Some(false), Some(404)));
    assert_eq!(denied["project"], "hostforge");

    member.send(r#"{"type":"subscribe","id":"m2","project":"hostforge","what":"agent","agent":"x"}"#).await;
    let denied_sub = member.until(|m| m["type"] == "subscription_error" && m["id"] == "m2").await;
    assert_eq!((denied_sub["project"].as_str(), denied_sub["status"].as_u64()), (Some("hostforge"), Some(404)));

    // Removing the membership while the socket is open revalidates it: fresh projects frame and
    // a `watch_error` frame for the watched project.
    member.send(r#"{"type":"watch","project":"legacy","page":"agents","detail":null}"#).await;
    let watched = member.until(|m| m["type"] == "agents" && m["project"] == "legacy").await;
    assert_eq!(watched["data"]["agents"], json!([]));
    member.send(r#"{"type":"subscribe","id":"legacy-overseer","what":"worker","worker":"w-01"}"#).await;
    let _ = member.until(|m| m["type"] == "subscription_error" && m["id"] == "legacy-overseer").await;
    assert_eq!(
        panel.req(reqwest::Method::DELETE, "/api/projects/legacy/members/u-live-viewer", None, None).await.0,
        200
    );
    let empty = member.until(|m| m["type"] == "projects" && m["data"].as_array().is_some_and(Vec::is_empty)).await;
    assert_eq!(empty["data"], json!([]));
    let lost = member.until(|m| m["type"] == "watch_error" && m["project"] == "legacy").await;
    assert_eq!(lost["status"], 404);
    // With no project left to follow the socket still says something, or the panel would take it
    // for a dead one and connect again and again.
    member.until(|m| m["type"] == "alive").await;

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// The page of all projects: whole at first, then what changed, each to whom it belongs. The Overview
/// of the chosen project comes once, for the frame of the panel, and then rests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_work_is_one_page_of_every_project_a_person_may_see() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    write_project(dir.path(), "linkshort", &valid_project("linkshort", "shorten"));
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    let panel = Panel::new(&ctl);
    assert_eq!(panel.get("/all").await.0, 200, "the page has an address");
    assert_eq!(panel.post("/api/projects/hostforge/start", json!(null)).await.0, 200);
    let ids = |list: &Value| -> Vec<String> {
        list.as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().to_owned()).collect()
    };

    let port = ctl.panel_addr.port();
    let mut live = Live::connect(port, Some(&ctl.owner_token), None).await;
    live.send(r#"{"type":"watch","project":"hostforge","page":"all","detail":null}"#).await;
    let page = live.until(|m| m["type"] == "all").await;
    let projects = &page["data"]["projects"];
    assert_eq!(ids(projects), ["hostforge", "legacy", "linkshort"]);
    assert_eq!(projects[0]["head"]["overseer"]["id"], "overseer");
    assert_eq!(projects[2]["head"]["status"], "created");
    live.until(|m| m["type"] == "overview" && m["project"] == "hostforge").await;

    let card = NewCard {
        run_id: ctl.store.current_run("hostforge").await.unwrap().id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "desk".into(),
        title: "Which colour?".into(),
        line: String::new(),
        options: json!([]),
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
    };
    ctl.store.add_card(card).await.unwrap();
    ctl.projects.runtime("hostforge").unwrap().ctx.emit(RunEvent::Desk);
    let asked = |m: &Value| m["type"] == "all_changes" && m.to_string().contains("Which colour?");
    let changed = live
        .until(|m| {
            assert_ne!(m["type"], "overview", "{m}");
            asked(m)
        })
        .await;
    assert_eq!(ids(&changed["data"]["projects"]), ["hostforge"], "only the one it happened in: {changed}");

    // Back on a project's page its Overview comes at once, and nothing of the other page any more.
    live.send(r#"{"type":"watch","project":"hostforge","page":"","detail":null}"#).await;
    live.until(|m| m["type"] == "overview").await;

    let cookie = make_user(&ctl.store, "u-ana", "ana", GlobalRole::Member).await;
    let member = json!({"user_id": "u-ana", "role": "viewer"});
    assert_eq!(panel.post("/api/projects/linkshort/members", member).await.0, 200);
    let mut theirs = Live::connect(port, None, Some(cookie.trim_start_matches("andaime_session="))).await;
    // A project that is not theirs, named beside the page, changes nothing.
    theirs.send(r#"{"type":"watch","project":"hostforge","page":"all","detail":null}"#).await;
    let page = theirs.until(|m| m["type"] == "all").await;
    assert_eq!(ids(&page["data"]["projects"]), ["linkshort"]);
    assert_eq!(page["data"]["workers"], json!([]));
    assert!(!page.to_string().contains("hostforge") && !page.to_string().contains("Which colour?"), "{page}");
    assert_eq!(panel.req(reqwest::Method::DELETE, "/api/projects/linkshort/members/u-ana", None, None).await.0, 200);
    let lost = theirs.until(|m| m["type"] == "all_changes").await;
    assert_eq!(lost["data"], json!({"projects": [], "removed": ["linkshort"]}));

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// A page that cannot be built, and a link to an agent or a task that is not there, left the
/// panel loading for ever: the socket said nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_socket_says_why_a_page_or_its_detail_did_not_come() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    write_project(dir.path(), "broken", &valid_project("broken", "ship").replace("direct", "no-such-profile"));
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    let mut live = Live::connect(ctl.panel_addr.port(), Some(&ctl.owner_token), None).await;

    live.send(r#"{"type":"watch","project":"broken","page":"overview","detail":null}"#).await;
    let overview = live.until(|m| m["type"] == "page_error").await;
    assert_eq!(
        (&overview["project"], &overview["page"], &overview["detail"], &overview["status"]),
        (&json!("broken"), &json!("overview"), &Value::Null, &json!(409))
    );
    assert!(overview["error"].as_str().unwrap().contains("configuration error"), "{overview}");

    for (page, detail, error) in [("agents", "nobody", "no such agent"), ("tasks", "T-404", "no such task")] {
        let watch = json!({"type": "watch", "project": "hostforge", "page": page, "detail": detail});
        live.send(&watch.to_string()).await;
        live.until(|m| m["type"] == page).await;
        let missing = live.until(|m| m["type"] == "page_error").await;
        let expected = json!({"type": "page_error", "project": "hostforge", "page": page, "detail": detail,
                              "error": error, "status": 404});
        assert_eq!(missing, expected);
    }
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}
