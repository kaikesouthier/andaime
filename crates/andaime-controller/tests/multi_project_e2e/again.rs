//! What ran runs again after a restart, and the agents are spread again after a repair.

use crate::rig::{PROJECTS, World, folder, project, script, with_playbook, write_project};
use andaime_fake::FakeServer;
use serde_json::json;
use std::collections::BTreeMap;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_ran_runs_again_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(true)).await.unwrap();
    write_project(dir.path(), "shop", &with_playbook("shop"));
    std::fs::write(folder(dir.path(), "shop").join("build.md"), "Build it.").unwrap();
    write_project(dir.path(), "blog", &project("blog"));
    write_project(dir.path(), "idle", &project("idle"));
    let world = World::start(dir.path(), &fake).await;
    for name in ["shop", "blog"] {
        assert_eq!(world.post(&format!("/api/projects/{name}/start"), json!(null)).await.0, 200);
    }
    let mut before = BTreeMap::new();
    for name in PROJECTS {
        world.planned(name, 2).await;
        let agents: Vec<String> = world.agents(name).await.into_iter().map(|a| a.id).collect();
        before.insert(name, (world.run(name).run_id, agents));
    }
    world.stop().await;

    // All of them, in the runs they were in and with the agents they had. One nobody started stays.
    let world = World::start(dir.path(), &fake).await;
    for name in PROJECTS {
        assert_eq!(world.status(name).await, "running", "{name}");
        let agents: Vec<String> = world.agents(name).await.into_iter().map(|a| a.id).collect();
        assert_eq!(before[name], (world.run(name).run_id, agents), "{name}");
    }
    assert_eq!(world.status("idle").await, "created");
    // What the owner archives, and what cannot start any more, does not come back. The rest does.
    assert_eq!(world.post("/api/projects/blog/archive", json!(null)).await.0, 200);
    world.stop().await;
    std::fs::remove_file(folder(dir.path(), "shop").join("build.md")).unwrap();

    let world = World::start(dir.path(), &fake).await;
    assert_eq!(world.status("linkshort").await, "running");
    assert_eq!(world.status("blog").await, "archived");
    let shop = world.get("/api/projects/shop").await;
    assert_eq!(shop["status"], "error", "{shop}");
    assert!(shop["error"].as_str().unwrap().contains("build.md"), "{shop}");
    let said = world.ctl.store.recent_events(50).await.unwrap();
    let said = said.iter().find(|e| e.title == "shop could not start with the controller").expect("an event");
    assert_eq!(said.run_id, Some(before["shop"].0), "it is in that project's news: {said:?}");
    // Mended, it starts from the panel, and with the next controller again.
    std::fs::write(folder(dir.path(), "shop").join("build.md"), "Build it.").unwrap();
    assert_eq!(world.post("/api/projects/shop/start", json!(null)).await.0, 200);
    assert_eq!(world.status("shop").await, "running");
    world.stop().await;
    let world = World::start(dir.path(), &fake).await;
    assert_eq!(world.status("shop").await, "running");
    world.stop().await;
    fake.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repair_leaves_the_agents_of_every_project_spread_again() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(true)).await.unwrap();
    write_project(dir.path(), "shop", &project("shop"));
    let mut world = World::start(dir.path(), &fake).await;
    assert_eq!(world.post("/api/projects/shop/start", json!(null)).await.0, 200);
    let two = ["linkshort", "shop"];
    world.worker(dir.path(), "one").await;
    world.worker(dir.path(), "two").await;
    world.spread(&two).await;
    // One of each project on each worker. (That a repair waits for the work of both is tested beside
    // `evacuate_worker`: here nobody has any, and the drain alone may move them first.)
    let store = &world.ctl.store;
    for (agent, on) in
        [("builder-01", "w-01"), ("builder-02", "w-02"), ("shop_builder-01", "w-01"), ("shop_builder-02", "w-02")]
    {
        store.set_agent_work(agent, None, Some(on)).await.unwrap();
    }

    let hub = &world.ctl.hub;
    let op = hub.request_worker_operation("w-01", "repair", json!({"reason": "test"})).await.unwrap();
    world.operation(op["id"].as_str().unwrap()).await;
    // It serves both again afterwards.
    world.spread(&two).await;
    world.stop().await;
    fake.shutdown().await;
}
