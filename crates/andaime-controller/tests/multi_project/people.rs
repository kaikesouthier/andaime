//! Who may see and change which project.

use crate::rig::{PATIENCE, Panel, config, make_user, start_controller, valid_project, write_project};
use andaime_controller::config::Config;
use andaime_controller::project::ProjectStatus;
use andaime_store::{GlobalRole, NewTask, TaskData};
use serde_json::{Value, json};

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
        json!({"clusters": clusters, "agents": agents, "max_agents": most, "wave_tasks": wave, "network": "direct", "sites": [], "model": null, "ai_only": [], "fills_in": [], "reviewer": true, "critic": true, "as_written": false, "weight": 1.0, "standards": "", "owned": []})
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
        json!({"clusters": {"build": 0}, "agents": 0, "max_agents": 0, "wave_tasks": 0, "network": "direct", "sites": [], "model": null, "ai_only": [], "fills_in": [], "reviewer": true, "critic": true, "as_written": false, "weight": 1.0, "standards": "", "owned": []})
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
        (json!({"reviewer": false}), "agents only read"),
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
