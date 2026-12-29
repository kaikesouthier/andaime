//! An archived project is deleted for good.

use crate::rig::{PATIENCE, Panel, config, make_user, start_controller, valid_project, write_project};
use andaime_store::{AgentState, GlobalRole, NewTask};
use serde_json::json;
use std::time::Duration;

/// Waits until `done` holds: what a deleted project left is cleared behind the request.
async fn soon(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let wait = async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting: {what}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archived_project_is_deleted_for_good_here_and_on_the_workers() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "shop", &valid_project("shop", "sell"));
    write_project(dir.path(), "stays", &valid_project("stays", "stay"));
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    let panel = Panel::new(&ctl);
    let (_, token) = panel.post("/api/tokens", json!({"uses": 1, "ttl_hours": 1})).await;
    let machine = andaime_worker::WorkerConfig {
        controller: format!("127.0.0.1:{}", ctl.worker_addr.port()),
        token: Some(token["token"].as_str().unwrap().to_owned()),
        data_dir: dir.path().join("w/data"),
        workspace: dir.path().join("w/workspace"),
        name: "w".into(),
        labels: vec![],
        slots: 2,
        services_port: 0,
    };
    let workspace = machine.workspace.clone();
    let worker = tokio::spawn(andaime_worker::run(machine, shutdown.clone()));
    soon("the worker is connected", async || !ctl.hub.live_workers().is_empty()).await;

    // Both have worked; the first of them has the plain names.
    for project in ["stays", "shop"] {
        assert_eq!(panel.post(&format!("/api/projects/{project}/start"), json!(null)).await.0, 200);
    }
    let run = ctl.store.current_run("shop").await.unwrap().id;
    let task = NewTask { title: "Sell".into(), cluster: "build".into(), ..NewTask::default() };
    ctl.store.add_tasks(run, vec![task]).await.unwrap().unwrap();
    ctl.store.set_meta("brief.shop", "sell").await.unwrap();
    assert_eq!(ctl.store.agent_prefix("shop").await.unwrap(), "shop_");
    let work = |agent: &str| workspace.join("agents").join(agent).join("T-001/draft.txt");
    for agent in ["shop_builder-01", "builder-01"] {
        std::fs::create_dir_all(work(agent).parent().unwrap()).unwrap();
        std::fs::write(work(agent), "not saved anywhere else").unwrap();
    }
    let (own, repo) = (dir.path().join("data/projects/shop"), dir.path().join("data/repos/shop.git"));
    assert!(own.is_dir() && repo.is_dir());

    // Not while it is active, not by mistake, and not by one who does not own it.
    let (path, meant) = ("/api/projects/shop/delete", json!({"confirm": "shop"}));
    let (status, why) = panel.post(path, meant.clone()).await;
    assert_eq!((status, why["error"].as_str().unwrap().contains("archive it first")), (409, true), "{why}");
    let agent = ctl.store.agents(run).await.unwrap().remove(0).id;
    ctl.store.set_agent_activity(&agent, AgentState::Thinking, "").await.unwrap();
    assert_eq!(panel.post("/api/projects/shop/archive", json!(null)).await.0, 200);
    let rests = ctl.store.agent(&agent).await.unwrap().unwrap();
    assert_eq!(rests.state, AgentState::Idle, "nobody works for an archived project");
    for wrong in [json!({"confirm": "stays"}), json!({"confirm": ""})] {
        assert_eq!(panel.post(path, wrong).await.0, 400);
    }
    let cookie = make_user(&ctl.store, "u-op", "oper", GlobalRole::Member).await;
    let member = |role: &str| json!({"user_id": "u-op", "role": role});
    assert_eq!(panel.post("/api/projects/stays/members", member("operator")).await.0, 200);
    assert_eq!(panel.post("/api/projects/stays/archive", json!(null)).await.0, 200);
    let by_op = panel.post_cookie("/api/projects/stays/delete", &cookie, json!({"confirm": "stays"})).await;
    assert_eq!(by_op.0, 403, "{by_op:?}");
    assert_eq!(panel.post("/api/projects/stays/unarchive", json!(null)).await.0, 200);
    assert!(own.is_dir() && repo.is_dir() && work("shop_builder-01").exists());

    let (status, said) = panel.post(path, meant.clone()).await;
    assert_eq!((status, &said), (200, &json!({"ok": true})));
    assert_eq!(panel.get("/api/projects/shop").await.0, 404);
    assert_eq!(panel.post(path, meant).await.0, 404);
    let (_, list) = panel.get("/api/projects").await;
    let ids: Vec<_> = list.as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["legacy", "stays"]);
    assert!(!own.exists() && !repo.exists());

    // Behind it, all the rest goes; nobody else loses anything.
    soon("all it left is gone", async || {
        let deleted = ctl.store.deleted_projects().await.unwrap().remove(0);
        deleted.runs.is_empty() && deleted.workers.len() == 1
    })
    .await;
    assert_eq!(ctl.store.run_by_id(run).await.unwrap(), None);
    assert_eq!(ctl.store.meta("brief.shop").await.unwrap(), None);
    assert!(!workspace.join("agents/shop_builder-01").exists() && work("builder-01").exists());
    assert_eq!(std::fs::read_dir(dir.path().join("data/deleted")).unwrap().count(), 0);
    let (_, log) = panel.get("/api/audit").await;
    assert!(log.to_string().contains("project.delete"), "{log}");

    // One of the settings' own stays: it would be back after a restart.
    assert_eq!(panel.post("/api/projects/legacy/archive", json!(null)).await.0, 200);
    let (status, why) = panel.post("/api/projects/legacy/delete", json!({"confirm": "legacy"})).await;
    assert_eq!((status, why["error"].as_str().unwrap().contains("andaime.toml")), (409, true), "{why}");

    // Its name is free, and a new one by it has nothing of the old one.
    let anew = json!({"id": "shop", "name": "Shop", "description": "", "goal": "sell again"});
    let (status, made) = panel.post("/api/projects", anew).await;
    assert!(status < 300, "{status} {made}");
    assert_eq!(panel.post("/api/projects/shop/start", json!(null)).await.0, 200);
    assert_eq!(ctl.store.agent_prefix("shop").await.unwrap(), "shop-2_");
    assert_eq!(panel.get("/api/projects/shop").await.1["run"], 1);
    shutdown.cancel();
    worker.await.unwrap().unwrap();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// The controller stopped between the two halves: the folder was away, the store still had the project.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_that_was_cut_short_is_finished_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "shop", &valid_project("shop", "sell"));
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    let panel = Panel::new(&ctl);
    assert_eq!(panel.post("/api/projects/shop/start", json!(null)).await.0, 200);
    assert_eq!(panel.post("/api/projects/shop/archive", json!(null)).await.0, 200);
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();

    let gone = dir.path().join("data/deleted");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::rename(dir.path().join("data/projects/shop"), gone.join("shop.1")).unwrap();
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    soon("the project is deleted", async || {
        let deleted = ctl.store.deleted_projects().await.unwrap();
        deleted.len() == 1 && deleted[0].runs.is_empty() && std::fs::read_dir(&gone).unwrap().count() == 0
    })
    .await;
    assert_eq!(ctl.store.project("shop").await.unwrap(), None);
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}
