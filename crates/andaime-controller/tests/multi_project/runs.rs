//! Each project has a run of its own, and shares accounts and reading limits with the others.

use crate::rig::{PATIENCE, Panel, config, make_user, start_controller, valid_project, write_project};
use andaime_controller::config::{Env, ProviderSection};
use andaime_controller::project::ProjectStatus;
use andaime_controller::reading::ReadingSection;
use andaime_store::{CardKind, GlobalRole, Matter, NewCard, OutcomeData};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
