//! Three projects work at once, and each sees and merges only its own.

use crate::rig::{PROJECTS, World, prefix, project, project_of, script, with_playbook, write_project};
use andaime_core::{Picture, ToolOutput};
use andaime_fake::FakeServer;
use andaime_store::{CardKind, Matter, NewCard, NewExec, TaskState};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn projects_run_side_by_side_and_each_sees_only_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(true)).await.unwrap();
    write_project(dir.path(), "shop", &project("shop"));
    write_project(dir.path(), "blog", &project("blog"));
    write_project(dir.path(), "broken", &with_playbook("broken"));
    let mut world = World::start(dir.path(), &fake).await;
    for name in ["shop", "blog"] {
        let (status, started) = world.post(&format!("/api/projects/{name}/start"), json!(null)).await;
        assert_eq!((status, started["project"]["status"].as_str()), (200, Some("running")), "{started}");
    }
    // One that cannot start says why, and the others do not notice.
    let (status, failed) = world.post("/api/projects/broken/start", json!(null)).await;
    assert_ne!(status, 200, "{failed}");
    let broken = world.get("/api/projects/broken").await;
    assert_eq!(broken["status"], "error", "{broken}");
    assert!(broken["error"].as_str().unwrap().contains("build.md"), "{broken}");

    world.worker(dir.path(), "one").await;
    world.worker(dir.path(), "two").await;
    for name in PROJECTS {
        world.planned(name, 2).await;
        assert_eq!(world.status(name).await, "running");
        let agents: Vec<String> = world.agents(name).await.into_iter().map(|a| a.id).collect();
        for role in ["overseer", "master-plan", "desk", "builder-01", "builder-02"] {
            assert!(agents.contains(&format!("{}{role}", prefix(name))), "{name}: {agents:?}");
        }
        assert!(agents.iter().all(|id| id.starts_with(&prefix(name))), "{name}: {agents:?}");
    }
    // The workers are shared, and no project takes one for its own.
    let spread = world.spread(&PROJECTS).await;
    assert_eq!(spread.into_values().collect::<Vec<_>>(), [3, 3]);

    // Something happens in each: the owner holds an agent, called by the name all of them have, and
    // each desk asks a question.
    for name in PROJECTS {
        let (status, held) = world.post(&format!("/api/projects/{name}/agents/builder-01/pause"), json!({})).await;
        assert_eq!(status, 200, "{held}");
        let run = world.run(name);
        let card = NewCard {
            run_id: run.run_id,
            kind: CardKind::Decision,
            matter: Matter::Scope,
            source: "desk".into(),
            title: format!("How should {name} look?"),
            line: String::new(),
            options: json!([]),
            details: String::new(),
            waiting: String::new(),
            covers: Vec::new(),
            asks: Vec::new(),
        };
        run.store.add_card(card).await.unwrap();
        // And an agent looked at the page all of them have.
        let agent = format!("{}builder-02", prefix(name));
        let id = format!("{agent}.99.1.0");
        let look = NewExec {
            id: Some(id.clone()),
            worker_id: world.ctl.hub.live_workers()[0].id.clone(),
            tool: "look".into(),
            input: json!({}),
            cwd: None,
            timeout_secs: 60,
            requested_by: agent,
        };
        run.store.create_exec(look).await.unwrap();
        let picture = Picture {
            label: "/pricing at 1280 px, light".into(),
            file: Some(format!("{}.jpg", name.repeat(8))),
            ..Picture::default()
        };
        let seen = ToolOutput { images: vec![picture], ..ToolOutput::ok("seen") };
        run.store.finish_exec(&id, &seen, 1).await.unwrap();
    }
    for name in PROJECTS {
        let held = world.agents(name).await.into_iter().filter(|a| a.paused_reason == "Paused by the owner.");
        assert_eq!(held.map(|a| a.id).collect::<Vec<_>>(), [format!("{}builder-01", prefix(name))]);
        let said = format!("The owner paused {}builder-01", prefix(name));
        let titles: Vec<String> =
            world.run(name).store.recent_events(200).await.unwrap().into_iter().map(|e| e.title).collect();
        assert_eq!(titles.iter().filter(|t| t.starts_with("The owner paused")).collect::<Vec<_>>(), [&said]);

        let overview = world.get(&format!("/api/projects/{name}/overview")).await;
        let shots = overview["shots"].as_array().unwrap_or_else(|| panic!("{name} has no picture: {overview}"));
        let shown: Vec<_> = shots.iter().map(|s| (&s["agent"], &s["pictures"][0]["file"])).collect();
        let own = (json!(format!("{}builder-02", prefix(name))), json!(format!("{}.jpg", name.repeat(8))));
        assert_eq!(shown, [(&own.0, &own.1)]);
        let overview = overview.to_string();
        assert!(overview.contains(&said) && overview.contains(&format!("How should {name} look?")), "{overview}");
        for other in PROJECTS.into_iter().filter(|other| *other != name) {
            assert!(!overview.contains(&format!("How should {other} look?")), "{name} shows {other}'s: {overview}");
            assert!(!overview.contains(&format!("The file of {other}")), "{name} shows {other}'s: {overview}");
            assert!(other == PROJECTS[0] || !overview.contains(&prefix(other)), "{name} shows {other}'s: {overview}");
        }
    }

    // A list of projects says of each what is done and whether the owner is needed.
    let list = world.get("/api/projects").await;
    for name in PROJECTS {
        let row = list.as_array().unwrap().iter().find(|p| p["id"] == name).unwrap();
        assert_eq!((row["agents_total"].as_u64(), row["waits_for_owner"].as_u64()), (Some(5), Some(1)), "{row}");
        assert_eq!((row["outcomes_total"].as_u64(), row["outcomes_proven"].as_u64()), (Some(0), Some(0)), "{row}");
    }

    // One pauses and one is archived; the third goes on, and is given what they left.
    assert_eq!(world.post("/api/projects/shop/pause", json!({"paused": true})).await.0, 200);
    let (status, archived) = world.post("/api/projects/blog/archive", json!(null)).await;
    assert_eq!(status, 200, "{archived}");
    assert_eq!(world.status("shop").await, "paused");
    assert_eq!(world.status("blog").await, "archived");
    assert_eq!(world.status("linkshort").await, "running");
    assert!(!world.run("linkshort").shutdown.is_cancelled());
    assert!(!world.run("linkshort").store.run_by_id(world.run("linkshort").run_id).await.unwrap().unwrap().paused);
    assert_eq!(world.post("/api/projects/linkshort/agents/builder-01/resume", json!({})).await.0, 200);
    assert_eq!(world.post("/api/projects/shop/pause", json!({"paused": false})).await.0, 200);
    assert_eq!(world.status("shop").await, "running");

    world.stop().await;
    fake.shutdown().await;
}

/// Runs git in `dir`, and gives what it printed.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg_attr(not(unix), ignore = "the worker's git and shell tools need unix, as in run_e2e.rs")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_projects_merge_at_once_on_shared_workers() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(false)).await.unwrap();
    for name in ["shop", "blog"] {
        write_project(dir.path(), name, &project_of(name, 1));
    }
    let mut world = World::with(dir.path(), &fake, 1).await;
    for name in PROJECTS {
        let seed = dir.path().join("seed").join(name);
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::write(seed.join("README.md"), format!("{name}\n")).unwrap();
        git(&seed, &["init", "--quiet", "--initial-branch", "main"]);
        git(&seed, &["add", "README.md"]);
        git(&seed, &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "--quiet", "-m", "first"]);
        world.ctl.repos.import(name, &seed).await.unwrap();
    }
    for name in ["shop", "blog"] {
        assert_eq!(world.post(&format!("/api/projects/{name}/start"), json!(null)).await.0, 200);
    }
    // One worker: every checkout of every project is on it.
    world.worker(dir.path(), "one").await;

    for name in PROJECTS {
        let run = world.run(name);
        world
            .until(&format!("the task of {name} to merge"), async || {
                let tasks = run.store.tasks(run.run_id).await.unwrap();
                let done = run.store.run_by_id(run.run_id).await.unwrap().unwrap().is_done();
                // The run is done a moment before its event is written.
                let told = run.store.recent_events(500).await.unwrap().iter().any(|e| e.title == "Run done");
                done && told && tasks.len() == 1 && tasks[0].state == TaskState::Merged
            })
            .await;
    }
    let mut tasks = Vec::new();
    for name in PROJECTS {
        // Main has the project's own file and no other's.
        let files = git(&world.ctl.repos.path(name).unwrap(), &["ls-tree", "--name-only", "main"]);
        assert_eq!(files.lines().collect::<Vec<_>>(), ["README.md", &format!("{name}.txt")]);
        let run = world.run(name);
        let task = run.store.tasks(run.run_id).await.unwrap().remove(0).id;
        // Each wrote in a folder no other project's agent has, though all are called alike.
        let calls = run.store.recent_execs(1000).await.unwrap();
        let wrote: Vec<_> = calls.iter().filter(|e| e.tool == "write").collect();
        let [write] = wrote.as_slice() else { panic!("one write in {name}: {wrote:?}") };
        assert_eq!(write.cwd.as_deref(), Some(format!("agents/{}/{task}", write.requested_by).as_str()));
        assert_eq!(write.requested_by, format!("{}builder-01", prefix(name)));
        let events = run.store.recent_events(500).await.unwrap();
        assert_eq!(events.iter().filter(|e| e.title == "Run done").count(), 1, "{name}: {events:?}");
        tasks.push(task);
    }
    assert_eq!(tasks.iter().collect::<BTreeSet<_>>().len(), 3, "tasks are numbered over all projects");

    // One project goes and the worker is cleaned: what the others' agents have there stays as it was.
    let checkout = |name: &str, task: &str| {
        dir.path().join("one/workspace/agents").join(format!("{}builder-01", prefix(name))).join(task)
    };
    for (name, task) in PROJECTS.iter().zip(&tasks) {
        std::fs::write(checkout(name, task).join("unsaved.txt"), *name).unwrap();
    }
    assert_eq!(world.post("/api/projects/shop/archive", json!(null)).await.0, 200);
    let op = world.ctl.hub.request_worker_operation("w-01", "repair", json!({"reason": "test"})).await.unwrap();
    world.operation(op["id"].as_str().unwrap()).await;
    for (name, task) in PROJECTS.iter().zip(&tasks) {
        let unsaved = std::fs::read_to_string(checkout(name, task).join("unsaved.txt"));
        assert_eq!(unsaved.unwrap(), *name);
    }

    world.stop().await;
    fake.shutdown().await;
}
