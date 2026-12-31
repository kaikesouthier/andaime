//! Projects as the settings and their files name them, and controllers that start with them.

use crate::rig::{Live, PATIENCE, Panel, config, start_controller, valid_project, write_project};
use andaime_controller::config::Env;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_loads_legacy_and_new_projects_with_roles_and_rejects_bad_files() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let legacy = cfg.legacy_project_config();
    assert_eq!(legacy.id(), "legacy");
    assert!(!cfg.wants_run_for(&legacy), "the legacy project has no goal, so no run starts at boot");

    let path = dir.path().join("data/projects/hostforge/project.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "[project]\nname = \"hostforge\"\ndescription = \"Hostforge\"\ngoal = \"ship\"\n\
         [[clusters]]\nid = \"build\"\nmaster = \"build\"\nnetwork_profile = \"direct\"\nagents = 0\n\
         [roles]\ndesk = { provider = \"bulk\", model = \"desk-model\" }\n",
    )
    .unwrap();
    let loaded = cfg.load_project_config(&path).unwrap();
    assert_eq!(loaded.id(), "hostforge");
    assert_eq!(loaded.project.goal, "ship");
    assert_eq!(loaded.clusters[0].name, "build", "cluster defaults are filled");
    let effective = cfg.effective_config(&loaded);
    assert_eq!(effective.project.name, "hostforge");
    assert_eq!(effective.base_dir, path.parent().unwrap());
    assert_eq!(effective.roles.get(andaime_controller::run::ModelRole::Desk).unwrap().model, "desk-model");
    assert!(cfg.wants_run_for(&loaded));

    // Playbooks are read relative to the project file, not the controller's andaime.toml.
    std::fs::write(path.parent().unwrap().join("build.md"), "Build carefully.").unwrap();
    std::fs::write(
        &path,
        "[project]\nname = \"hostforge\"\ngoal = \"ship\"\n[[clusters]]\nid = \"build\"\n\
         master = \"build\"\nnetwork_profile = \"direct\"\nplaybook = \"build.md\"\n",
    )
    .unwrap();
    let loaded = cfg.load_project_config(&path).unwrap();
    let effective = cfg.effective_config(&loaded);
    let settings = effective.run_settings(&effective.base_dir).unwrap();
    assert_eq!(settings.clusters[0].playbook.text, "Build carefully.");

    // A per-project file cannot carry provider secrets or keys.
    std::fs::write(&path, "[project]\nname = \"hostforge\"\n[providers.x]\nbase_url = \"https://x\"\n").unwrap();
    let err = cfg.load_project_config(&path).unwrap_err().to_string();
    assert!(err.contains("providers"), "unknown keys are refused: {err}");

    // Invalid project fields are reported with their key.
    let invalid = cfg.parse_project_config_text(
        &path,
        "[project]\nname = \"hostforge\"\n[[clusters]]\nid = \"build\"\nmaster = \"build\"\n\
         network_profile = \"missing-profile\"\n",
    );
    assert!(invalid.is_err());
    assert!(invalid.unwrap_err().to_string().contains("network_profile"));

    // A role override referencing an unknown provider is refused.
    let bad_role = cfg.parse_project_config_text(
        &path,
        "[project]\nname = \"hostforge\"\ngoal = \"x\"\n[roles]\nworker = { provider = \"nope\", model = \"m\" }\n",
    );
    assert!(bad_role.unwrap_err().to_string().contains("roles.worker.provider"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_projects_are_recorded_and_a_collision_fails_startup() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    write_project(
        dir.path(),
        "broken",
        "[project]\nname = \"broken\"\ngoal = \"x\"\n[[clusters]]\nid = \"b\"\nmaster = \"build\"\n\
         network_profile = \"no-such-profile\"\n",
    );
    let cfg = config(dir.path());
    let (ctl, shutdown) = start_controller(cfg).await;
    let panel = Panel::new(&ctl);
    let (status, list) = panel.get("/api/projects").await;
    assert_eq!(status, 200);
    let projects = list.as_array().unwrap();
    let hostforge = projects.iter().find(|p| p["id"] == "hostforge").unwrap();
    assert_eq!((hostforge["status"].as_str(), hostforge["state"].as_str()), (Some("created"), Some("active")));
    let broken = projects.iter().find(|p| p["id"] == "broken").unwrap();
    assert_eq!(broken["status"], "error");
    assert!(broken["error"].as_str().unwrap().contains("network_profile"), "{broken}");
    let (status, broken_detail) = panel.get("/api/projects/broken").await;
    assert_eq!(status, 200, "the error project is readable by an admin: {broken_detail}");
    assert_eq!(broken_detail["status"], "error");
    assert_eq!(panel.get("/api/projects/hostforge/status").await.0, 200);
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();

    // The same id in andaime.toml [project] and projects/<id>/project.toml is a clear startup error.
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "legacy", &valid_project("legacy", "ship"));
    let cfg = config(dir.path());
    let shutdown = CancellationToken::new();
    let err = andaime_controller::start(cfg, Env::default(), shutdown).await.err().unwrap().to_string();
    assert!(err.contains("defined both") && err.contains("legacy"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_default_resolution_and_project_scoped_aliases() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    let cfg = config(dir.path());
    let (ctl, shutdown) = start_controller(cfg).await;
    let panel = Panel::new(&ctl);

    let (_, default_status) = panel.get("/api/status").await;
    assert_eq!(default_status["project"], "legacy", "legacy is the default project");
    let (_, query_status) = panel.get("/api/status?project=hostforge").await;
    assert_eq!(query_status["project"], "hostforge");
    let req = panel
        .http
        .get(format!("{}/api/status", panel.base))
        .header("authorization", format!("Bearer {}", panel.token))
        .header("x-andaime-project", "hostforge")
        .send()
        .await
        .unwrap();
    let header_status: Value = req.json().await.unwrap();
    assert_eq!(header_status["project"], "hostforge", "X-Andaime-Project selects the project");
    let (_, alias_status) = panel.get("/api/projects/hostforge/status").await;
    assert_eq!(alias_status["project"], "hostforge");
    let (_, alias_agents) = panel.get("/api/projects/hostforge/agents").await;
    assert_eq!(alias_agents["agents"], json!([]));
    let (_, alias_tasks) = panel.get("/api/projects/hostforge/tasks").await;
    assert_eq!(alias_tasks["counts"]["total"], 0);
    assert_eq!(panel.get("/api/status?project=nope").await.0, 404);
    assert_eq!(panel.get("/api/projects/nope/status").await.0, 404);

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// Settings without a project used to stand for an empty one, `demo`, which nobody had asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_that_name_no_project_begin_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let none = || {
        let mut cfg = config(dir.path());
        cfg.names_no_project = true;
        cfg
    };
    let (ctl, shutdown) = start_controller(none()).await;
    let panel = Panel::new(&ctl);
    assert_eq!(panel.get("/api/projects").await.1, json!([]));
    assert_eq!(panel.get("/api/providers").await.0, 200, "the providers are there before the first project");
    let mut live = Live::connect(ctl.panel_addr.port(), Some(&ctl.owner_token), None).await;
    live.send(r#"{"type":"watch","page":"overview","detail":null}"#).await;
    live.send(r#"{"type":"request","id":"who","op":"me","args":{}}"#).await;
    let who = live
        .until(|m| {
            assert!(!m["type"].as_str().unwrap().ends_with("_error"), "nothing is missing: {m}");
            m["type"] == "response"
        })
        .await;
    assert_eq!((&who["ok"], &who["data"]["global_role"]), (&json!(true), &json!("admin")), "{who}");
    live.send(r#"{"type":"request","id":"tasks","op":"tasks","args":{}}"#).await;
    assert_eq!(live.until(|m| m["id"] == "tasks").await["status"], 404, "what needs a project says so");

    assert_eq!(panel.post("/api/projects", json!({"id": "first", "name": "The first"})).await.0, 200);
    let (status, overview) = panel.get("/api/overview").await;
    assert_eq!((status, &overview["project"]["name"]), (200, &json!("first")), "the first one is what is meant");
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();

    // One that has had a run stays, for those who worked with it.
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    assert_eq!(ctl.projects.ids(), ["first", "legacy"]);
    ctl.store.current_run("legacy").await.unwrap();
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
    let (ctl, shutdown) = start_controller(none()).await;
    assert_eq!(ctl.projects.ids(), ["first", "legacy"]);
    let (_, first) = Panel::new(&ctl).get("/api/projects/first").await;
    assert_eq!(first["name"], "The first", "two starts later it is still called so");
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// One project stands in Andaime's own settings file, which Andaime never writes. After each restart it had half of its
/// part of the models again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_changed_of_the_project_in_the_settings_file_lasts_until_the_file_says_something_new() {
    let dir = tempfile::tempdir().unwrap();
    // What it says of the weight, what is changed in the panel then, and what counts after the next start.
    let starts = [
        (1.0, Some(json!({"team": {"build": 1}, "weight": 2, "standards": "No tabs."})), 1.0),
        (1.0, None, 2.0),
        (3.0, None, 3.0),
    ];
    for (file, change, counts) in starts {
        let mut cfg = config(dir.path());
        cfg.project.weight = file;
        let (ctl, shutdown) = start_controller(cfg).await;
        let panel = Panel::new(&ctl);
        let team = panel.get("/api/projects/legacy").await.1["team"].clone();
        assert_eq!(team["weight"], json!(counts), "{team}");
        match change {
            Some(change) => {
                let (status, said) = panel.patch("/api/projects/legacy", change).await;
                assert_eq!(status, 200, "{said}");
            }
            None => assert_eq!(team["standards"], "No tabs.", "of that the file says nothing new"),
        }
        shutdown.cancel();
        tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
    }
}
