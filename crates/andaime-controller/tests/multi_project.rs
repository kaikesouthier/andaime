//! Multi-project M0: config split/legacy mapping, project registry lifecycle, project-scoped
//! HTTP routes and legacy defaults, member/admin visibility and permissions, and the
//! project-scoped `/api/live` socket.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env, ProviderSection, RoleSection};
use andaime_controller::project::ProjectStatus;
use andaime_controller::reading::ReadingSection;
use andaime_controller::run::RunEvent;
use andaime_store::{
    AgentState, CardKind, GlobalRole, Matter, NewCard, NewTask, NewUser, OutcomeData, Store, TaskData,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(30);

fn config(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("data");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.panel_tls = false;
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.project.name = "legacy".into();
    cfg.project.description = "Legacy project".into();
    cfg.providers.insert(
        "bulk".into(),
        ProviderSection {
            base_url_env: Some("T_MULTI_BULK_URL".into()),
            model: "bulk-model".into(),
            ..ProviderSection::default()
        },
    );
    cfg.roles.worker = Some(RoleSection {
        provider: "bulk".into(),
        model: "bulk-model".into(),
        pool: Vec::new(),
        fallback: None,
        rescue: None,
        choices: Vec::new(),
        allow_budgeted: false,
    });
    cfg.validated().unwrap()
}

fn write_project(dir: &Path, id: &str, body: &str) {
    let path = dir.join("data").join("projects").join(id);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("project.toml"), body).unwrap();
}

fn valid_project(id: &str, goal: &str) -> String {
    format!(
        "[project]\nname = \"{id}\"\ndescription = \"Project {id}\"\ngoal = \"{goal}\"\n\
         [[clusters]]\nid = \"build\"\nmaster = \"build\"\nnetwork_profile = \"direct\"\n\
         role = \"builder\"\nagents = 0\n"
    )
}

async fn start_controller(cfg: Config) -> (Controller, CancellationToken) {
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(cfg, Env::default(), shutdown.clone()).await.unwrap();
    (ctl, shutdown)
}

struct Panel {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl Panel {
    fn new(ctl: &Controller) -> Self {
        Self {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base: format!("http://127.0.0.1:{}", ctl.panel_addr.port()),
            token: ctl.owner_token.clone(),
        }
    }

    async fn req(
        &self,
        method: reqwest::Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(cookie) = cookie {
            r = r.header("cookie", cookie).header("x-andaime-request", "1");
        } else {
            r = r.bearer_auth(&self.token);
        }
        if let Some(body) = body {
            r = r.json(&body);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let value = resp.json().await.unwrap_or(Value::Null);
        (status, value)
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.req(reqwest::Method::GET, path, None, None).await
    }

    async fn get_cookie(&self, path: &str, cookie: &str) -> (u16, Value) {
        self.req(reqwest::Method::GET, path, Some(cookie), None).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.req(reqwest::Method::POST, path, None, Some(body)).await
    }

    async fn post_cookie(&self, path: &str, cookie: &str, body: Value) -> (u16, Value) {
        self.req(reqwest::Method::POST, path, Some(cookie), Some(body)).await
    }

    async fn patch(&self, path: &str, body: Value) -> (u16, Value) {
        self.req(reqwest::Method::PATCH, path, None, Some(body)).await
    }
}

async fn make_user(store: &Store, id: &str, username: &str, role: GlobalRole) -> String {
    store
        .create_user(NewUser { id, username, display_name: username, email: None, global_role: role, metadata: "{}" })
        .await
        .unwrap();
    let cookie = format!("{username}-cookie");
    store.create_session_for_user(id, &cookie, Duration::from_secs(600), "password", "password").await.unwrap();
    format!("andaime_session={cookie}")
}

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
async fn projects_are_listed_created_edited_and_scoped_by_role() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    let cfg = config(dir.path());
    let (ctl, shutdown) = start_controller(cfg).await;
    let panel = Panel::new(&ctl);

    let (status, created) = panel
        .post(
            "/api/projects",
            json!({"id": "newproj", "name": "New Project", "description": "desc", "goal": "ship it", "done_test": "true"}),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!((created["id"].as_str(), created["name"].as_str()), (Some("newproj"), Some("New Project")));
    assert!(created["role"].is_null(), "a global admin has no project-specific role");
    assert!(created["permissions"].as_array().unwrap().iter().any(|p| p == "project.read"));
    let agents = |id: &str| {
        let text = std::fs::read_to_string(dir.path().join(format!("data/projects/{id}/project.toml"))).unwrap();
        let read = Config::parse(&text).unwrap();
        read.clusters.iter().map(|c| (c.id.clone(), c.agents)).collect::<Vec<_>>()
    };
    let team = |build| vec![("build".to_owned(), build), ("research".to_owned(), 10), ("plan".to_owned(), 10)];
    assert_eq!(agents("newproj"), team(10), "nobody said how many");
    assert_eq!(panel.post("/api/projects", json!({"id": "small", "agents": 8})).await.0, 200);
    // A project whose agents and checks reach nothing, from its first moment, and one nobody defined.
    let (status, held) = panel.post("/api/projects", json!({"id": "held", "network": "offline"})).await;
    assert_eq!((status, &held["team"]["network"]), (200, &json!("offline")), "{held}");
    let (status, said) = panel.post("/api/projects", json!({"id": "loose", "network": "offlien"})).await;
    assert_eq!(status, 400, "{said}");
    let (status, held) = panel.patch("/api/projects/held", json!({"network": "direct"})).await;
    assert_eq!((status, &held["team"]["network"]), (200, &json!("direct")), "{held}");
    // Or it names the sites itself, and changes them later.
    for sites in [json!(["tomcat.apache.org"]), json!(["tomcat.apache.org", "*.jenkins.io"])] {
        let (status, held) = panel.patch("/api/projects/held", json!({"sites": sites})).await;
        assert_eq!((status, &held["team"]["sites"]), (200, &sites), "{held}");
        assert_eq!(held["team"]["network"], "own-sites");
    }
    let (status, more) = panel.patch("/api/projects/held", json!({"weight": 3})).await;
    assert_eq!((status, &more["team"]["weight"]), (200, &json!(3.0)), "it gets three times what others get: {more}");
    // What only the owner changes, from the first moment or later.
    let (status, kept) = panel.post("/api/projects", json!({"id": "kept", "owned": ["ci.sh", "check/"]})).await;
    assert_eq!((status, &kept["team"]["owned"]), (200, &json!(["ci.sh", "check/"])), "{kept}");
    let (status, kept) = panel.patch("/api/projects/kept", json!({"owned": ["ci.sh"]})).await;
    assert_eq!((status, &kept["team"]["owned"]), (200, &json!(["ci.sh"])), "{kept}");
    for wrong in [json!({"owned": ["../ci.sh"]}), json!({"owned_from": "0".repeat(40)})] {
        let (status, said) = panel.patch("/api/projects/kept", wrong).await;
        assert_eq!(status, 400, "{said}");
    }
    for wrong in [json!([]), json!(["https://tomcat.apache.org/"])] {
        let (status, said) = panel.patch("/api/projects/held", json!({"sites": wrong})).await;
        assert_eq!(status, 400, "{said}");
    }
    let few = [("build", 6), ("research", 1), ("plan", 1)].map(|(id, agents)| (id.to_owned(), agents));
    assert_eq!(agents("small"), few, "exactly as many as was asked for");
    let small = panel.get("/api/projects/small").await.1["team"].clone();
    assert_eq!((&small["max_agents"], &small["wave_tasks"]), (&json!(8), &json!(0)), "and it stays that small");
    let of = |build, agents, most, wave| {
        let clusters = json!({"build": build, "research": 10, "plan": 10});
        json!({"clusters": clusters, "agents": agents, "max_agents": most, "wave_tasks": wave, "network": "direct", "sites": [], "model": null, "ai_only": [], "fills_in": [], "weight": 1.0, "owned": []})
    };
    assert_eq!(created["team"], of(10, 30, 128, 60), "it finds out and plans first, and may grow");
    for wrong in [0, 1, 257] {
        let (status, said) = panel.post("/api/projects", json!({"id": "wrong", "agents": wrong})).await;
        assert!(status == 400 && said["error"].as_str().unwrap().contains("2 to 256 agents"), "{status} {said}");
    }

    let (status, _) = panel.post("/api/projects", json!({"id": "newproj", "description": "again"})).await;
    assert_eq!(status, 409, "duplicate id");
    let (status, _) = panel.post("/api/projects", json!({"id": "Bad Id"})).await;
    assert_eq!(status, 400, "invalid slug");
    let (status, _) = panel.post("/api/projects", json!({"id": "importer", "import_path": "relative/path"})).await;
    assert_eq!(status, 400, "import path must be absolute");
    let nowhere = json!({"id": "importer", "import_path": dir.path().join("nowhere")});
    let (status, said) = panel.post("/api/projects", nowhere).await;
    assert!(status == 400 && said["error"].as_str().unwrap().contains("sees nothing below /home"), "{status} {said}");
    assert_eq!(panel.get("/api/projects/importer").await.0, 404, "nothing was created");

    let (status, updated) = panel
        .patch("/api/projects/newproj", json!({"description": "changed", "goal": "ship more", "name": "Renamed"}))
        .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!((updated["description"].as_str(), updated["name"].as_str()), (Some("changed"), Some("Renamed")));
    assert_eq!(updated["goal"], "ship more");
    let file = std::fs::read_to_string(dir.path().join("data/projects/newproj/project.toml")).unwrap();
    assert!(file.contains("ship more") && file.contains("changed"), "{file}");

    // An older project gets the same team: what is not said stays as it is.
    let before = panel.get("/api/projects/hostforge").await.1["team"].clone();
    assert_eq!(
        before,
        json!({"clusters": {"build": 0}, "agents": 0, "max_agents": 0, "wave_tasks": 0, "network": "direct", "sites": [], "model": null, "ai_only": [], "fills_in": [], "weight": 1.0, "owned": []})
    );
    let wish = json!({"team": {"build": 7, "research": 10, "plan": 10}, "max_agents": 128, "wave_tasks": 60});
    let (status, grown) = panel.patch("/api/projects/hostforge", wish).await;
    assert_eq!(
        (status, &grown["team"], &grown["takes_effect"]),
        (200, &of(7, 27, 128, 60), &json!("at_the_next_start"))
    );
    assert_eq!((grown["description"].as_str(), grown["goal"].as_str()), (Some("Project hostforge"), Some("ship")));
    for (wrong, why) in [
        (json!({"team": {"kitchen": 3}}), "there is no cluster `kitchen`"),
        (json!({"wave_tasks": 5}), "must be 0, or between 20 and 1000"),
        (json!({"max_agents": 100_000}), "256"),
        (json!({"model": "dear"}), "the settings allow bulk-model"),
        (json!({"fills_in": ["answers/"]}), "needs sandboxes"),
        (json!({"ai_only": ["dear"]}), "`dear` is no AI server and no model"),
        (json!({"weight": 11}), "between 0.1 and 10"),
    ] {
        let (status, said) = panel.patch("/api/projects/hostforge", wrong).await;
        assert!(status == 400 && said["error"].as_str().unwrap().contains(why), "{status} {said}");
    }
    assert_eq!(panel.get("/api/projects/hostforge").await.1["team"], of(7, 27, 128, 60));
    for names in [json!(["bulk-model"]), json!([])] {
        let (status, tied) = panel.patch("/api/projects/hostforge", json!({"ai_only": names})).await;
        assert_eq!((status, &tied["team"]["ai_only"]), (200, &names));
    }
    assert_eq!(panel.get("/api/projects/hostforge/wave").await.0, 404, "it has no wave");

    // Visibility and permissions: members see only their projects, non-members get 404.
    let viewer = make_user(&ctl.store, "u-viewer", "viewer", GlobalRole::Member).await;
    let operator = make_user(&ctl.store, "u-op", "operator", GlobalRole::Member).await;
    let bob = make_user(&ctl.store, "u-bob", "bob", GlobalRole::Member).await;
    assert_eq!(
        panel.post("/api/projects/legacy/members", json!({"user_id": "u-viewer", "role": "viewer"})).await.0,
        200
    );
    assert_eq!(panel.post("/api/projects/legacy/members", json!({"user_id": "u-op", "role": "operator"})).await.0, 200);

    let (status, list) = panel.get_cookie("/api/projects", &viewer).await;
    assert_eq!(status, 200);
    let ids: Vec<&str> = list.as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["legacy"], "a member sees only memberships");
    assert_eq!(list[0]["role"], "viewer");

    let (status, me) = panel.get_cookie("/api/auth/me", &viewer).await;
    assert_eq!(status, 200);
    assert_eq!(me["principal"]["username"], "viewer");
    assert_eq!(me["memberships"][0]["project"], "legacy");
    assert_eq!(me["memberships"][0]["role"], "viewer");
    assert!(me["permissions"].as_array().unwrap().iter().any(|p| p == "project.read"));
    assert!(me["project_permissions"]["legacy"].as_array().unwrap().iter().any(|p| p == "project.read"));
    assert_eq!(me["global_permissions"], json!([]));

    assert_eq!(panel.get_cookie("/api/projects/hostforge", &viewer).await.0, 404);
    assert_eq!(panel.get_cookie("/api/agents?project=hostforge", &viewer).await.0, 404);
    assert_eq!(panel.get_cookie("/api/status?project=hostforge", &viewer).await.0, 404);
    assert_eq!(
        panel.post_cookie("/api/projects", &viewer, json!({"id": "viewer-made"})).await.0,
        403,
        "members cannot create projects"
    );
    // The legacy project is configurable by the admin; a viewer of the project may not configure it.
    assert_eq!(panel.patch("/api/projects/legacy", json!({"description": "legacy edited"})).await.0, 200);
    let (status, _) = panel
        .req(reqwest::Method::PATCH, "/api/projects/legacy", Some(&viewer), Some(json!({"description": "no"})))
        .await;
    assert_eq!(status, 403);

    // An operator runs the project but cannot archive it or create projects.
    let (status, paused) = panel.post_cookie("/api/projects/legacy/pause", &operator, json!({"paused": true})).await;
    assert_eq!(status, 200, "{paused}");
    let (_, legacy) = panel.get("/api/projects/legacy").await;
    assert_eq!((legacy["status"].as_str(), legacy["state"].as_str()), (Some("paused"), Some("paused")));
    let (status, _) = panel.post_cookie("/api/projects/legacy/pause", &operator, json!({"paused": false})).await;
    assert_eq!(status, 200);
    assert_eq!(
        panel.post_cookie("/api/projects/legacy/archive", &operator, json!(null)).await.0,
        403,
        "operator lacks project.manage"
    );
    assert_eq!(
        panel.post_cookie("/api/projects/hostforge/archive", &operator, json!(null)).await.0,
        404,
        "non-member project is hidden"
    );
    assert_eq!(panel.post_cookie("/api/projects", &operator, json!({"id": "op-made"})).await.0, 403);

    // A non-member sees an empty list and 404 on project routes.
    let (status, list) = panel.get_cookie("/api/projects", &bob).await;
    assert_eq!(status, 200);
    assert_eq!(list, json!([]));
    assert_eq!(panel.get_cookie("/api/projects/legacy", &bob).await.0, 404);
    assert_eq!(panel.get_cookie("/api/agents", &bob).await.0, 404);

    // Auditors see every project read-only.
    let auditor = make_user(&ctl.store, "u-aud", "auditor", GlobalRole::Auditor).await;
    let (status, list) = panel.get_cookie("/api/projects", &auditor).await;
    assert_eq!(status, 200);
    assert!(list.as_array().unwrap().len() >= 3);
    assert_eq!(panel.get_cookie("/api/projects/hostforge", &auditor).await.0, 200);
    assert_eq!(
        panel.post_cookie("/api/projects/hostforge/archive", &auditor, json!(null)).await.0,
        403,
        "auditors have no write permission"
    );

    // The gate kill switch: viewers and auditors cannot flip it; an operator can turn it off
    // and back on (enabling additionally needs `run.resume`, which the operator holds).
    let run = ctl.store.current_run("legacy").await.unwrap();
    for (who, cookie) in [("viewer", &viewer), ("auditor", &auditor)] {
        for enabled in [false, true] {
            let (status, body) =
                panel.post_cookie("/api/projects/legacy/gate/parallel", cookie, json!({"enabled": enabled})).await;
            assert_eq!(status, 403, "the {who} cannot set gate parallel enabled={enabled}: {body}");
        }
    }
    let (status, body) =
        panel.post_cookie("/api/projects/legacy/gate/parallel", &operator, json!({"enabled": false})).await;
    assert_eq!(status, 200, "{body}");
    assert!(ctl.store.gate_parallel_off(run.id).await.unwrap(), "the switch is stored on");
    let (status, body) =
        panel.post_cookie("/api/projects/legacy/gate/parallel", &operator, json!({"enabled": true})).await;
    assert_eq!(status, 200, "{body}");
    assert!(!ctl.store.gate_parallel_off(run.id).await.unwrap(), "the switch is cleared");

    // Last owner protections on memberships.
    assert_eq!(panel.post("/api/projects/legacy/members", json!({"user_id": "u-op", "role": "owner"}),).await.0, 200);
    assert_eq!(
        panel
            .req(reqwest::Method::PATCH, "/api/projects/legacy/members/u-op", None, Some(json!({"role": "operator"})),)
            .await
            .0,
        403,
        "the last project owner cannot be demoted"
    );
    assert_eq!(panel.req(reqwest::Method::DELETE, "/api/projects/legacy/members/u-op", None, None).await.0, 403);

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_skills_page_counts_only_what_its_viewer_may_see() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    let (ctl, shutdown) = start_controller(config(dir.path())).await;
    let panel = Panel::new(&ctl);
    let viewer = make_user(&ctl.store, "u-viewer", "viewer", GlobalRole::Member).await;
    let stranger = make_user(&ctl.store, "u-stranger", "stranger", GlobalRole::Member).await;
    assert_eq!(
        panel.post("/api/projects/legacy/members", json!({"user_id": "u-viewer", "role": "viewer"})).await.0,
        200
    );
    for (project, titles) in [("legacy", vec!["Mend the till"]), ("hostforge", vec!["A secret plan", "Another"])] {
        let run = ctl.store.new_run(project).await.unwrap();
        let tasks = titles.iter().enumerate().map(|(n, title)| NewTask {
            key: format!("k{n}"),
            cluster: "build".into(),
            title: (*title).into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { skills: vec!["backend@0000aaaa".into()], ..TaskData::default() },
        });
        ctl.store.add_tasks(run.id, tasks.collect()).await.unwrap().unwrap();
    }

    let backend = |page: &Value| {
        let skills = page["skills"].as_array().unwrap();
        skills.iter().find(|s| s["name"] == "backend").unwrap()["went"]["tasks"].clone()
    };
    let (status, all) = panel.get("/api/skills?project=legacy").await;
    assert_eq!((status, &all["projects"], backend(&all)), (200, &json!(2), json!(3)), "an admin sees every project");
    let (status, own) = panel.get_cookie("/api/skills?project=legacy", &viewer).await;
    assert_eq!((status, &own["projects"], backend(&own)), (200, &json!(1), json!(1)), "a member their own");
    let (status, opened) = panel.get_cookie("/api/skills/backend?project=legacy", &viewer).await;
    assert_eq!((status, &opened["skill"]["went"]["tasks"]), (200, &json!(1)));
    let text = opened.to_string();
    assert!(text.contains("Mend the till") && !text.contains("secret plan") && !text.contains("hostforge"), "{text}");
    let versions = opened["versions"].as_array().unwrap();
    assert_eq!(versions[1]["went"]["tasks"], 1, "nor are they counted in a version: {versions:?}");

    for path in ["/api/skills", "/api/skills/backend"] {
        assert_eq!(panel.get_cookie(&format!("{path}?project=hostforge"), &viewer).await.0, 404, "{path}");
        assert_eq!(panel.get_cookie(&format!("{path}?project=legacy"), &stranger).await.0, 404, "{path}");
    }
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn projects_under_one_reading_limit_name_their_sites_and_share_its_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.sandbox.enabled = true;
    let limit = ReadingSection { projects: vec!["one".into(), "two".into()], ..ReadingSection::default() };
    cfg.reading.insert("tables".into(), limit);
    let (ctl, shutdown) = start_controller(cfg.validated().unwrap()).await;
    let panel = Panel::new(&ctl);

    // Nothing may lead around the limit, not from the first moment and not later.
    let (status, said) = panel.post("/api/projects", json!({"id": "one"})).await;
    assert!(status == 400 && said["error"].as_str().unwrap().contains("[reading.tables]"), "{status} {said}");
    for id in ["one", "two"] {
        let (status, made) = panel.post("/api/projects", json!({"id": id, "sites": ["docs.example.org"]})).await;
        assert_eq!((status, &made["team"]["sites"]), (200, &json!(["docs.example.org"])), "{made}");
    }
    let (status, said) = panel.patch("/api/projects/one", json!({"network": "direct"})).await;
    assert_eq!(status, 400, "{said}");
    let (status, _) = panel.patch("/api/projects/one", json!({"sites": ["docs.example.org", "example.org"]})).await;
    assert_eq!(status, 200);
    let many: Vec<String> = (0..1000).map(|n| format!("maker-{n}.example.org")).collect();
    let (status, said) = panel.patch("/api/projects/two", json!({"sites": many})).await;
    assert_eq!((status, said["team"]["sites"].as_array().map(Vec::len)), (200, Some(1000)));
    let (status, _) = panel.post("/api/projects", json!({"id": "free"})).await;
    assert_eq!(status, 200, "a project under no limit is as it was");

    let (status, record) = panel.get("/api/projects/two/reading").await;
    assert_eq!((status, &record["name"], &record["sites"]), (200, &json!("tables"), &json!([])));
    assert_eq!(record["projects"], json!(["one", "two"]));
    assert_eq!(panel.get("/api/projects/free/reading").await.0, 404);
    assert_eq!(panel.get("/api/projects/one/reading/requests").await.0, 200);
    let release = "/api/projects/one/reading/release";
    assert_eq!(panel.post(release, json!({})).await, (200, json!({"ok": true, "released": [], "closed": []})));
    for wrong in [json!({"host": "docs.example.org"}), json!({"host": "https://a/"}), json!({"every_secs": 0})] {
        let (status, said) = panel.post(release, wrong).await;
        assert_eq!(status, 400, "{said}");
    }
    let viewer = make_user(&ctl.store, "u-1", "reader", GlobalRole::Member).await;
    assert!(matches!(panel.post_cookie(release, &viewer, json!({})).await.0, 403 | 404));

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_projects_lifecycle_is_its_own_and_it_can_pause_archive_and_open_a_new_run() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    write_project(dir.path(), "linkshort", &valid_project("linkshort", "shorten"));
    write_project(dir.path(), "third", &valid_project("third", "wait"));
    let mut cfg = config(dir.path());
    cfg.controller.max_running_projects = 2;
    let (ctl, shutdown) = start_controller(cfg).await;
    let panel = Panel::new(&ctl);

    let (status, started) = panel.post("/api/projects/hostforge/start", json!(null)).await;
    assert_eq!(status, 200, "{started}");
    assert_eq!(started["project"]["status"], "running");
    assert_eq!(started["project"]["run"], 1);
    assert_eq!(started["project"]["state"], "active");

    // Another starts beside it. More than the setting allows do not, and the owner is told which run.
    let (status, beside) = panel.post("/api/projects/linkshort/start", json!(null)).await;
    assert_eq!((status, beside["project"]["status"].as_str()), (200, Some("running")), "{beside}");
    assert_eq!(panel.post("/api/projects/linkshort/start", json!(null)).await.0, 409, "it runs already");
    let (status, conflict) = panel.post("/api/projects/third/start", json!(null)).await;
    assert_eq!(status, 409, "{conflict}");
    let why = conflict["error"].as_str().unwrap();
    assert!(why.contains("hostforge, linkshort") && why.contains("max_running_projects"), "{why}");
    assert_eq!(panel.get("/api/projects/third").await.1["status"], "created", "it is not half started");

    let (status, overview) = panel.get("/api/projects/hostforge/overview").await;
    assert_eq!(status, 200);
    assert_eq!(overview["project"]["name"], "hostforge");
    let (status, paused) = panel.post("/api/projects/hostforge/pause", json!({"paused": true})).await;
    assert_eq!(status, 200, "{paused}");
    let (_, info) = panel.get("/api/projects/hostforge").await;
    assert_eq!((info["status"].as_str(), info["paused"].as_bool()), (Some("paused"), Some(true)));
    let (status, _) = panel.post("/api/projects/hostforge/pause", json!({"paused": false})).await;
    assert_eq!(status, 200);
    assert_eq!(panel.get("/api/projects/hostforge").await.1["status"], "running");

    // Archive stops the runtime; start and writes are refused until unarchived.
    let (status, archived) = panel.post("/api/projects/hostforge/archive", json!(null)).await;
    assert_eq!(status, 200, "{archived}");
    assert_eq!(
        (archived["project"]["status"].as_str(), archived["project"]["state"].as_str()),
        (Some("archived"), Some("archived"))
    );
    assert_eq!(panel.post("/api/projects/hostforge/start", json!(null)).await.0, 409);
    assert_eq!(panel.post("/api/projects/hostforge/pause", json!({"paused": true})).await.0, 409);
    assert_eq!(panel.patch("/api/projects/hostforge", json!({"description": "x"})).await.0, 409);
    assert_eq!(panel.get("/api/projects/hostforge/overview").await.0, 200, "reads stay available");

    let (status, unarchived) = panel.post("/api/projects/hostforge/unarchive", json!(null)).await;
    assert_eq!(status, 200, "{unarchived}");
    assert_eq!(
        (unarchived["project"]["state"].as_str(), unarchived["project"]["status"].as_str()),
        (Some("active"), Some("created"))
    );
    let (status, restarted) = panel.post("/api/projects/hostforge/start", json!(null)).await;
    assert_eq!(status, 200, "{restarted}");
    assert_eq!(restarted["project"]["status"], "running");

    // A done run stays current; starting needs run/new, which opens run 2.
    let run = ctl.store.current_run("hostforge").await.unwrap();
    ctl.store.finish_run(run.id, Some("abc123"), "tests passed").await.unwrap();
    let (_, info) = panel.get("/api/projects/hostforge").await;
    assert_eq!((info["status"].as_str(), info["done"].as_bool()), (Some("done"), Some(true)));
    let (status, conflict) = panel.post("/api/projects/hostforge/start", json!(null)).await;
    assert_eq!(status, 409, "{conflict}");
    assert!(conflict["error"].as_str().unwrap().contains("run/new"), "{conflict}");
    let (status, next) = panel.post("/api/projects/hostforge/run/new", json!(null)).await;
    assert_eq!(status, 200, "{next}");
    assert_eq!((next["project"]["status"].as_str(), next["project"]["run"].as_u64()), (Some("running"), Some(2)));

    // What the owner wants changed in a done project is worked on in its next run.
    let run = ctl.store.current_run("hostforge").await.unwrap();
    let look = OutcomeData { says: "It looks good".into(), kind: "approval".into(), ..OutcomeData::default() };
    ctl.store.put_outcome("hostforge", "L1", 1, look).await.unwrap();
    let change = json!({"kind": "look", "id": "L1", "good": false});
    let card = NewCard {
        run_id: run.id,
        kind: CardKind::Decision,
        matter: Matter::Scope,
        source: "rules".into(),
        title: "Have a look: It looks good".into(),
        line: String::new(),
        options: json!([{"key": "b", "label": "", "consequence": "", "recommended": true, "action": change}]),
        details: String::new(),
        waiting: String::new(),
        covers: Vec::new(),
        asks: Vec::new(),
    };
    let card = ctl.store.add_card(card).await.unwrap();
    ctl.store.finish_run(run.id, Some("abc123"), "tests passed").await.unwrap();
    let answer = json!({"option": "b", "text": "Nicer."});
    let (status, said) = panel.post(&format!("/api/projects/hostforge/decisions/D-{card}"), answer).await;
    assert_eq!(status, 200, "{said}");
    let (_, info) = panel.get("/api/projects/hostforge").await;
    assert_eq!((info["status"].as_str(), info["run"].as_u64()), (Some("running"), Some(3)));

    // Stopping the runtime keeps the project's current run; starting again resumes it.
    ctl.projects.stop("hostforge").await.unwrap();
    let stopped = ctl.projects.info("hostforge").await.unwrap().unwrap();
    assert_eq!(stopped.status, ProjectStatus::Created);
    assert_eq!(panel.post("/api/projects/hostforge/start", json!(null)).await.0, 200);
    assert_eq!(panel.get("/api/projects/hostforge").await.1["run"], 3);

    // All that never touched the other one. A project that stops working leaves its place to the next.
    assert_eq!(panel.get("/api/projects/linkshort").await.1["status"], "running");
    assert_eq!(panel.post("/api/projects/hostforge/archive", json!(null)).await.0, 200);
    let (status, third) = panel.post("/api/projects/third/start", json!(null)).await;
    assert_eq!((status, third["project"]["status"].as_str()), (200, Some("running")), "{third}");
    assert_eq!(panel.get("/api/projects/linkshort").await.1["status"], "running");

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// The providers' accounts belong to the controller: a run uses them and gives back what it had, and
/// a provider that cannot be built fails only the project that names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_share_the_controllers_accounts_and_leave_them_as_they_were() {
    let dir = tempfile::tempdir().unwrap();
    let roles = |provider: &str| {
        let model = format!("{{ provider = \"{provider}\", model = \"m\" }}");
        format!("[roles]\nworker = {model}\noverseer = {model}\n")
    };
    write_project(dir.path(), "broken", &(valid_project("broken", "ship") + &roles("unusable")));
    write_project(dir.path(), "good", &(valid_project("good", "ship") + &roles("bulk")));
    let mut cfg = config(dir.path());
    // Nothing answers there: a request fails at once.
    let nowhere =
        ProviderSection { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), ..ProviderSection::default() };
    cfg.providers.insert("bulk".into(), nowhere.clone());
    cfg.providers
        .insert("unusable".into(), ProviderSection { api_key_env: Some("T_MULTI_UNUSABLE_KEY".into()), ..nowhere });
    // No header can carry this key.
    let env = Env::new(HashMap::from([("T_MULTI_UNUSABLE_KEY".to_owned(), "two\nlines".to_owned())]));
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(cfg.validated().unwrap(), env, shutdown.clone()).await.unwrap();
    let panel = Panel::new(&ctl);

    let (status, before) = panel.get("/api/providers?project=good").await;
    assert_eq!(status, 200, "{before}");
    let ready: Vec<_> = before["providers"].as_array().unwrap().iter().map(|p| (&p["id"], &p["ready"])).collect();
    assert_eq!(ready, [(&json!("bulk"), &json!(true)), (&json!("unusable"), &json!(false))], "shown before any run");

    let (status, refused) = panel.post("/api/projects/broken/start", json!(null)).await;
    assert_ne!(status, 200, "{refused}");
    let (status, started) = panel.post("/api/projects/good/start", json!(null)).await;
    assert_eq!(status, 200, "{started}");
    let models = ctl.projects.models("good").unwrap();
    assert!(Arc::ptr_eq(models.hub(), ctl.projects.model_hub()));
    let pool = Arc::clone(models.scheduler("bulk").unwrap());
    assert_eq!(pool.control_reserve(), 1, "for its overseer");

    ctl.projects.stop("good").await.unwrap();
    assert_eq!((pool.control_reserve(), pool.snapshot_all().in_use, pool.shares()), (0, 0, vec![]));
    for limiter in ctl.projects.model_hub().limiters() {
        let now = limiter.snapshot();
        assert_eq!((now.in_use, now.queued_bulk + now.queued_control), (0, 0), "{}", now.provider);
    }
    assert_eq!(panel.post("/api/projects/good/start", json!(null)).await.0, 200, "and it can start again");

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// A raw WebSocket client for the plain-HTTP test panel.
struct Live {
    s: TcpStream,
}

impl Live {
    async fn connect(port: u16, bearer: Option<&str>, cookie: Option<&str>) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let auth = match (bearer, cookie) {
            (Some(token), _) => format!("Authorization: Bearer {token}\r\n"),
            (None, Some(cookie)) => {
                format!("Cookie: andaime_session={cookie}\r\nOrigin: http://127.0.0.1:{port}\r\n")
            }
            (None, None) => String::new(),
        };
        let req = format!(
            "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{auth}\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        Self { s }
    }

    async fn send(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [7u8, 1, 9, 3];
        let mut frame = vec![0x81];
        match u8::try_from(payload.len()) {
            Ok(n) if n < 126 => frame.push(0x80 | n),
            _ => {
                frame.push(0x80 | 126);
                frame.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
            }
        }
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        self.s.write_all(&frame).await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        loop {
            let op = self.s.read_u8().await.unwrap() & 0x0f;
            let len = match self.s.read_u8().await.unwrap() & 0x7f {
                126 => u64::from(self.s.read_u16().await.unwrap()),
                127 => self.s.read_u64().await.unwrap(),
                n => u64::from(n),
            };
            let mut payload = vec![0u8; usize::try_from(len).unwrap()];
            self.s.read_exact(&mut payload).await.unwrap();
            if op == 1 {
                return serde_json::from_slice(&payload).unwrap();
            }
        }
    }

    async fn until(&mut self, ok: impl Fn(&Value) -> bool) -> Value {
        let wait = async {
            loop {
                let msg = self.recv().await;
                if ok(&msg) {
                    return msg;
                }
            }
        };
        tokio::time::timeout(PATIENCE, wait).await.unwrap()
    }
}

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn project_members_invitations_and_audit_work_per_project() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), "hostforge", &valid_project("hostforge", "ship"));
    let cfg = config(dir.path());
    let (ctl, shutdown) = start_controller(cfg).await;
    let panel = Panel::new(&ctl);

    let owner = make_user(&ctl.store, "u-owner", "owner2", GlobalRole::Member).await;
    assert_eq!(
        panel.post("/api/projects/hostforge/members", json!({"user_id": "u-owner", "role": "owner"})).await.0,
        200
    );
    // A project owner manages members of that project, not another project.
    let (status, member) =
        panel.post_cookie("/api/projects/hostforge/invitations", &owner, json!({"project_role": "operator"})).await;
    assert_eq!(status, 200, "{member}");
    assert!(member["token"].as_str().is_some());
    let (status, list) = panel.get_cookie("/api/projects/hostforge/members", &owner).await;
    assert_eq!(status, 200);
    assert!(list["members"].as_array().unwrap().iter().any(|m| m["user_id"] == "u-owner"));
    assert_eq!(panel.get_cookie("/api/projects/legacy/members", &owner).await.0, 404);
    assert_eq!(
        panel.post_cookie("/api/projects/legacy/invitations", &owner, json!({"project_role": "viewer"})).await.0,
        404
    );

    // Project audit rows are scoped to the project.
    let (status, audit) = panel.get_cookie("/api/projects/hostforge/audit", &owner).await;
    assert_eq!(status, 200);
    let rows = audit.as_array().unwrap();
    assert!(rows.iter().any(|r| r["action"] == "project.member.set"), "{rows:?}");
    assert!(rows.iter().all(|r| r["project_id"] == "hostforge"), "{rows:?}");
    // A viewer cannot read project audit.
    let viewer = make_user(&ctl.store, "u-view", "viewer3", GlobalRole::Member).await;
    assert_eq!(
        panel.post("/api/projects/hostforge/members", json!({"user_id": "u-view", "role": "viewer"})).await.0,
        200
    );
    assert_eq!(panel.get_cookie("/api/projects/hostforge/audit", &viewer).await.0, 403);

    let info = ctl.projects.info("hostforge").await.unwrap().unwrap();
    assert_eq!(info.status, ProjectStatus::Created);

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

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
